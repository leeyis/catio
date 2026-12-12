//! SSH 客户端连接路径：ClientHandler + connect/authenticate 核心 + Tauri 命令。
//!
//! russh 0.61.2（ring 后端）已确认的客户端 API：
//!   * `russh::client::connect(Arc<Config>, addrs, handler) -> Result<Handle<H>, H::Error>`
//!   * `Handler::check_server_key(&mut self, &russh::keys::ssh_key::PublicKey)
//!     -> impl Future<Output = Result<bool, Self::Error>> + Send`（默认拒绝所有 key）
//!   * `handle.authenticate_password(user, pw) -> Result<AuthResult, russh::Error>`，
//!     成功判定用 `AuthResult::success()`。
//!   * `pubkey.fingerprint(HashAlg::default())` → `Fingerprint`，`Display` 形如
//!     `SHA256:...`。
//!   * `handle.disconnect(Disconnect::ByApplication, "", "en") -> Result<(), russh::Error>`。

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use russh::client::{self, Handle};
use russh::keys::ssh_key;
use russh::keys::PrivateKeyWithHashAlg;

use crate::ssh::ids::IdGen;
use crate::ssh::manager::{ReconnectControl, Session, SessionManager};
use crate::ssh::SshError;

static SESS_IDS: IdGen = IdGen::new("sess");

/// Records the most recent `known_hosts` mismatch `(expected, actual)` per `host:port`
/// so callers of `connect_checked` (such as `db::transport`) can surface structured
/// `DbError::HostKeyMismatch { host_port, expected, actual }` without breaking
/// `SshError::HostKeyMismatch`'s unit-variant contract.
fn mismatch_details() -> &'static std::sync::Mutex<HashMap<String, (String, String)>> {
    static MAP: std::sync::OnceLock<std::sync::Mutex<HashMap<String, (String, String)>>> =
        std::sync::OnceLock::new();
    MAP.get_or_init(|| std::sync::Mutex::new(HashMap::new()))
}

fn record_mismatch_detail(host_port: String, expected: String, actual: String) {
    if let Ok(mut guard) = mismatch_details().lock() {
        if guard.len() > 256 {
            guard.clear();
        }
        guard.insert(host_port, (expected, actual));
    }
}

pub(crate) fn take_mismatch_detail(host_port: &str) -> Option<(String, String)> {
    mismatch_details().lock().ok()?.remove(host_port)
}

/// Records an untrusted jump host fingerprint per `jump_host:jump_port` so
/// `db::transport` can surface the exact jump hop in `DbError::HostKeyUnknown`.
fn untrusted_jumps() -> &'static std::sync::Mutex<HashMap<String, String>> {
    static MAP: std::sync::OnceLock<std::sync::Mutex<HashMap<String, String>>> =
        std::sync::OnceLock::new();
    MAP.get_or_init(|| std::sync::Mutex::new(HashMap::new()))
}

fn record_untrusted_jump(host_port: String, fingerprint: String) {
    if let Ok(mut guard) = untrusted_jumps().lock() {
        if guard.len() > 256 {
            guard.clear();
        }
        guard.insert(host_port, fingerprint);
    }
}

pub(crate) fn take_untrusted_jump(host_port: &str) -> Option<String> {
    untrusted_jumps().lock().ok()?.remove(host_port)
}

fn verify_host_key_against_dir(
    known_hosts_dir: Option<&std::path::Path>,
    host: &str,
    port: u16,
    fingerprint: &str,
) -> Result<bool, SshError> {
    let Some(dir) = known_hosts_dir else {
        return Ok(true);
    };
    let host_port = format!("{host}:{port}");
    let path = dir.join("known_hosts");
    let map = std::fs::read_to_string(&path)
        .map(|s| crate::ssh::knownhosts::parse(&s))
        .unwrap_or_default();
    match crate::ssh::knownhosts::verify(&map, &host_port, fingerprint) {
        crate::ssh::knownhosts::Verdict::Trusted => Ok(true),
        crate::ssh::knownhosts::Verdict::Unknown => Ok(false),
        crate::ssh::knownhosts::Verdict::Mismatch => {
            let expected = map.get(&host_port).cloned().unwrap_or_default();
            record_mismatch_detail(host_port, expected, fingerprint.to_string());
            Err(SshError::HostKeyMismatch)
        }
    }
}

/// 客户端 KEX 算法偏好顺序。相对 russh 默认(`SAFE_KEX_ORDER`)做两处优化:
///   1. **补上 `ecdh-sha2-nistp*`**——russh 虽编译了该实现却未在默认列表提供;
///   2. 把**固定小群 DH**(`group14`=2048bit 最快、`group16`=4096bit)排到
///      `group-exchange` 与大群(`group15/17/18`,最大 8192bit)**之前**。
/// 根因:部分安全加固/FIPS 的服务端(如 ESXi 的 OpenSSH)禁用 curve25519,按 russh
/// 默认顺序协商会落到 group-exchange / 8192bit 大群,而 russh 纯 Rust 模幂极慢(实测
/// 单次 KEX 达 13s)。补 ecdh + 优先小群,可让这类服务端走快速路径,且不影响现代服务端
/// (仍优先 mlkem/curve25519)。扩展项(EXT-INFO / strict-kex)与默认保持一致。
const KEX_ORDER: &[russh::kex::Name] = &[
    russh::kex::MLKEM768X25519_SHA256,
    russh::kex::CURVE25519,
    russh::kex::CURVE25519_PRE_RFC_8731,
    russh::kex::ECDH_SHA2_NISTP256,
    russh::kex::ECDH_SHA2_NISTP384,
    russh::kex::ECDH_SHA2_NISTP521,
    russh::kex::DH_G14_SHA256,
    russh::kex::DH_G16_SHA512,
    russh::kex::DH_GEX_SHA256,
    russh::kex::DH_G15_SHA512,
    russh::kex::DH_G17_SHA512,
    russh::kex::DH_G18_SHA512,
    russh::kex::EXTENSION_SUPPORT_AS_CLIENT,
    russh::kex::EXTENSION_SUPPORT_AS_SERVER,
    russh::kex::EXTENSION_OPENSSH_STRICT_KEX_AS_CLIENT,
    russh::kex::EXTENSION_OPENSSH_STRICT_KEX_AS_SERVER,
];

/// 认证方式。serde 判别联合：{ "method": "password" } / { "method": "keyFile", "path": "..." }
#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "method", rename_all = "camelCase")]
pub enum AuthMethod {
    Password,
    KeyFile { path: String },
}

/// 跳板（bastion / jump）主机参数。语义同 `ssh -J jump target`：先连跳板、认证，
/// 再经跳板的 direct-tcpip channel 连到最终目标。`secret` 同样仅驻留内存。
#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JumpSpec {
    pub host: String,
    pub port: u16,
    pub user: String,
    pub auth: AuthMethod,
    pub secret: Option<String>,
    /// 可选二次认证密码（公钥部分通过后，服务端要求继续 password / keyboard-interactive）。
    #[serde(default)]
    pub second_factor: Option<String>,
}

// 手写 Debug 以遮蔽跳板 secret——理由同 ConnectArgs。
impl std::fmt::Debug for JumpSpec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("JumpSpec")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("user", &self.user)
            .field("auth", &self.auth)
            .field("secret", &self.secret.as_ref().map(|_| "<redacted>"))
            .field(
                "second_factor",
                &self.second_factor.as_ref().map(|_| "<redacted>"),
            )
            .finish()
    }
}

/// 连接参数。`secret` 是密码或私钥口令——仅驻留内存，绝不持久化、绝不回传。
#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConnectArgs {
    pub host: String,
    pub port: u16,
    pub user: String,
    pub auth: AuthMethod,
    pub secret: Option<String>,
    /// 可选二次认证密码（如服务端配置 `AuthenticationMethods publickey,password`
    /// 或 `publickey,keyboard-interactive` 时所需的账号密码）。仅驻留内存、绝不持久化。
    #[serde(default)]
    pub second_factor: Option<String>,
    /// 可选跳板链（v1 仅支持单跳）。`None` → 直连（与历史行为逐字节等价）。
    #[serde(default)]
    pub jump: Option<JumpSpec>,
}

// 手写 Debug 以遮蔽 secret——避免密码经 panic/trace/崩溃上报泄露。
impl std::fmt::Debug for ConnectArgs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConnectArgs")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("user", &self.user)
            .field("auth", &self.auth)
            .field("secret", &self.secret.as_ref().map(|_| "<redacted>"))
            .field(
                "second_factor",
                &self.second_factor.as_ref().map(|_| "<redacted>"),
            )
            .field("jump", &self.jump)
            .finish()
    }
}

/// 连接结果。不含任何 secret。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ConnectResult {
    pub session_id: String,
    pub host_key_fingerprint: String,
    pub host_key_trusted: bool,
}

/// R（远程/反向）转发的路由表：远端 bind 端口 → 该端口的隧道任务接收端。
/// 服务端为每个反向连接打开一个 `forwarded-tcpip` channel 到本客户端，
/// `server_channel_open_forwarded_tcpip` 据 `connected_port` 查表后把 channel
/// 投递给对应隧道任务。空表（默认）时所有 forwarded channel 都被丢弃，因此
/// 仅做连接/PTY/SFTP 的会话不受影响。
pub type ForwardedRoutes = Arc<
    std::sync::Mutex<HashMap<u32, tokio::sync::mpsc::UnboundedSender<russh::Channel<client::Msg>>>>,
>;

/// 客户端 Handler：在 `check_server_key` 中捕获服务端主机密钥指纹；持有 R 转发路由表；
/// 并维护连接物理断开标志（`Handler::disconnected` 与 `Drop` 双保险置位，规避 `russh` 在
/// `stream_write.shutdown().await?` 早退时跳过 `disconnected()` 回调的问题）。
/// 刻意不实现 `Clone`，避免临时副本 drop 误将活跃连接标记为断开。
#[derive(Default)]
pub struct ClientHandler {
    pub fingerprint: Arc<std::sync::Mutex<Option<String>>>,
    pub forwarded: ForwardedRoutes,
    pub disconnected: Arc<AtomicBool>,
}

impl ClientHandler {
    fn with_forwarded(forwarded: ForwardedRoutes) -> Self {
        Self {
            fingerprint: Arc::new(std::sync::Mutex::new(None)),
            forwarded,
            disconnected: Arc::new(AtomicBool::new(false)),
        }
    }
}

impl Drop for ClientHandler {
    fn drop(&mut self) {
        self.disconnected.store(true, Ordering::Release);
    }
}

impl client::Handler for ClientHandler {
    type Error = russh::Error;

    async fn check_server_key(
        &mut self,
        server_public_key: &ssh_key::PublicKey,
    ) -> Result<bool, Self::Error> {
        // 形如 "SHA256:..."。HashAlg::default() == Sha256。
        let fp = server_public_key
            .fingerprint(ssh_key::HashAlg::default())
            .to_string();
        // 可靠写入：本槽仅此一处写、单写者，poison 只可能源于他处 panic，
        // 此时宁可显式 panic 也不要静默丢指纹。
        *self.fingerprint.lock().expect("fingerprint mutex poisoned") = Some(fp);
        // 一律接受（TOFU 校验在 connect_checked 层完成）。
        Ok(true)
    }

    /// 服务端为远程转发新连接打开 forwarded-tcpip channel 时被调用。按
    /// `connected_port`（远端 bind 端口）查路由表，命中则把 channel 交给该
    /// 隧道任务；无路由则丢弃（返回 Ok，不报错、不 panic、不阻塞）。
    async fn server_channel_open_forwarded_tcpip(
        &mut self,
        channel: russh::Channel<client::Msg>,
        _connected_address: &str,
        connected_port: u32,
        _originator_address: &str,
        _originator_port: u32,
        _session: &mut client::Session,
    ) -> Result<(), Self::Error> {
        // 锁仅用于查表+clone sender，立即释放；send 在锁外执行。
        let tx = self
            .forwarded
            .lock()
            .ok()
            .and_then(|map| map.get(&connected_port).cloned());
        if let Some(tx) = tx {
            // 接收端关闭即隧道已撤销：忽略 send 失败，丢弃 channel。
            let _ = tx.send(channel);
        }
        Ok(())
    }

    async fn disconnected(
        &mut self,
        reason: client::DisconnectReason<Self::Error>,
    ) -> Result<(), Self::Error> {
        self.disconnected.store(true, Ordering::Release);
        match reason {
            client::DisconnectReason::ReceivedDisconnect(_) => Ok(()),
            client::DisconnectReason::Error(e) => Err(e),
        }
    }
}

// ─── 私有共享核心：只做 TCP 握手 + 认证 ─────────────────────────────────────

/// 用 `keyboard-interactive` 方法做密码认证：对服务端下发的每个 prompt 都以
/// 同一密码作答。部分 SSH 服务端(典型如 ESXi 的 dropbear)仅接受
/// keyboard-interactive 的密码认证、拒绝 `password` 方法；OpenSSH 命令行也是据此
/// 自动回退的，这里复刻同样行为。返回是否认证成功。
async fn authenticate_keyboard_interactive(
    handle: &mut Handle<ClientHandler>,
    user: &str,
    password: &str,
) -> Result<bool, SshError> {
    use russh::client::KeyboardInteractiveAuthResponse;
    let mut res = handle
        .authenticate_keyboard_interactive_start(user.to_string(), None)
        .await
        .map_err(|e| SshError::Io(e.to_string()))?;
    // 上限防御:正常流程仅 1 轮(单个 "Password:" prompt)。服务端若异常地反复
    // 下发 InfoRequest,靠此上限兜底(超限即判失败),杜绝理论上的死循环。
    for _ in 0..16 {
        match res {
            KeyboardInteractiveAuthResponse::Success => return Ok(true),
            KeyboardInteractiveAuthResponse::Failure { .. } => return Ok(false),
            KeyboardInteractiveAuthResponse::InfoRequest { prompts, .. } => {
                // 每个 prompt 都用同一密码作答；无 prompt(仅 banner)则回空 vec。
                let responses = prompts.iter().map(|_| password.to_string()).collect();
                res = handle
                    .authenticate_keyboard_interactive_respond(responses)
                    .await
                    .map_err(|e| SshError::Io(e.to_string()))?;
            }
        }
    }
    Ok(false)
}

/// 按服务端声明的 `methods` 集合执行密码认证（`password` 优先，回退 `keyboard-interactive`）。
/// 空集（个别实现不返回列表）时两种都按序尝试以保证兼容性。
/// 既用于常规密码登录（`authenticate_with_password`），也用于公钥部分通过（`partial_success`）
/// 后的二次认证（如 `AuthenticationMethods publickey,password` / `publickey,keyboard-interactive`）。
async fn authenticate_password_for_methods(
    handle: &mut Handle<ClientHandler>,
    user: &str,
    password: &str,
    methods: &russh::MethodSet,
) -> Result<bool, SshError> {
    let unknown = methods.is_empty();
    if (unknown || methods.contains(&russh::MethodKind::Password))
        && handle
            .authenticate_password(user, password)
            .await
            .map_err(|e| SshError::Io(e.to_string()))?
            .success()
    {
        return Ok(true);
    }
    if (unknown || methods.contains(&russh::MethodKind::KeyboardInteractive))
        && authenticate_keyboard_interactive(handle, user, password).await?
    {
        return Ok(true);
    }
    Ok(false)
}

/// 密码认证:先用 `none` 方法探测服务端**声明接受**的认证方法,再只尝试其中可用于
/// 密码登录的方法。这正是 OpenSSH 的做法,目的有二:
///   1. 避免对不接受 `password` 的服务端(典型如 ESXi 的 dropbear)做无谓的 `password`
///      失败尝试——后者会触发服务端的失败惩罚延迟(实测十余秒),拖慢连接与测试连接;
///   2. 仍能覆盖"仅 `keyboard-interactive`"的服务端(ESXi)。
/// 顺序上优先 `password`(与历史行为一致、不改变常规 Linux 的认证路径),其未被声明或
/// 失败时回退 `keyboard-interactive`。
async fn authenticate_with_password(
    handle: &mut Handle<ClientHandler>,
    user: &str,
    password: &str,
) -> Result<bool, SshError> {
    // none 探测:服务端无需认证则直接成功;否则拿到它建议的后续方法集。
    let methods = match handle
        .authenticate_none(user.to_string())
        .await
        .map_err(|e| SshError::Io(e.to_string()))?
    {
        client::AuthResult::Success => return Ok(true),
        client::AuthResult::Failure {
            remaining_methods, ..
        } => remaining_methods,
    };
    authenticate_password_for_methods(handle, user, password, &methods).await
}

/// 规范化私钥文件路径：去除首尾空白与成对引号，并展开前缀 `~` / `~/` / `~\`。
fn resolve_key_path_with_home(raw: &str, home: Option<PathBuf>) -> Result<PathBuf, SshError> {
    let mut trimmed = raw.trim();
    if trimmed.len() >= 2
        && ((trimmed.starts_with('"') && trimmed.ends_with('"'))
            || (trimmed.starts_with('\'') && trimmed.ends_with('\'')))
    {
        trimmed = trimmed[1..trimmed.len() - 1].trim();
    }
    if trimmed.is_empty() {
        return Err(SshError::Io("key file path is empty".into()));
    }
    if trimmed == "~" {
        let dir = home.ok_or_else(|| SshError::Io("cannot resolve home directory for ~".into()))?;
        return Ok(dir);
    }
    if let Some(rest) = trimmed
        .strip_prefix("~/")
        .or_else(|| trimmed.strip_prefix("~\\"))
    {
        let dir = home.ok_or_else(|| SshError::Io("cannot resolve home directory for ~".into()))?;
        return Ok(dir.join(rest));
    }
    Ok(PathBuf::from(trimmed))
}

fn resolve_key_path(raw: &str) -> Result<PathBuf, SshError> {
    let home = dirs::home_dir().or_else(|| {
        std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .map(PathBuf::from)
    });
    resolve_key_path_with_home(raw, home)
}

/// 清理私钥文本中常见的复制/跨平台噪音：UTF-8 BOM、CRLF 与 PEM 行首尾空白。
/// 对 PuTTY PPK 仅做 BOM 与换行规范化，避免破坏 `Comment: ` 等头部字段格式。
fn normalize_key_material(raw: &str) -> String {
    let no_bom = raw.strip_prefix('\u{feff}').unwrap_or(raw);
    let trimmed_start = no_bom.trim_start();
    if trimmed_start.starts_with("PuTTY-User-Key-File-") {
        return trimmed_start.replace("\r\n", "\n");
    }
    no_bom
        .lines()
        .map(str::trim)
        .collect::<Vec<_>>()
        .join("\n")
}

/// 判断规范化后的私钥文本是否带有加密标记（覆盖 OpenSSH / PKCS#8 / PEM / PPK）。
fn is_encrypted_key_material(normalized: &str) -> bool {
    if normalized.contains("-----BEGIN ENCRYPTED PRIVATE KEY-----")
        || normalized.contains("Proc-Type: 4,ENCRYPTED")
        || normalized.contains("DEK-Info:")
    {
        return true;
    }
    if normalized.starts_with("PuTTY-User-Key-File-") {
        for line in normalized.lines() {
            if let Some(val) = line.strip_prefix("Encryption:") {
                return !val.trim().eq_ignore_ascii_case("none");
            }
        }
    }
    false
}

/// 解码私钥内容并返回 `(PrivateKey, was_encrypted)`。
/// 先以 `None` 口令尝试解析，避免 russh 对未加密 PKCS#8 在收到非空 `secret` 时误走解密分支报错，
/// 同时准确区分"未加密密钥"与"需要口令的加密密钥"。
fn decode_private_key_material(
    raw: &str,
    passphrase: Option<&str>,
) -> Result<(russh::keys::PrivateKey, bool), SshError> {
    let normalized = normalize_key_material(raw);
    let passphrase = passphrase.filter(|s| !s.is_empty());

    match russh::keys::decode_secret_key(&normalized, None) {
        Ok(key) => Ok((key, false)),
        Err(err)
            if matches!(err, russh::keys::Error::KeyIsEncrypted)
                || is_encrypted_key_material(&normalized) =>
        {
            match passphrase {
                Some(pw) => russh::keys::decode_secret_key(&normalized, Some(pw))
                    .map(|key| (key, true))
                    .map_err(|_| SshError::AuthFailed),
                None => Err(SshError::PassphraseRequired),
            }
        }
        Err(err) => Err(SshError::Io(format!("invalid private key: {err}"))),
    }
}

fn load_private_key(
    path: &str,
    passphrase: Option<&str>,
) -> Result<(russh::keys::PrivateKey, bool), SshError> {
    let resolved = resolve_key_path(path)?;
    let raw = std::fs::read_to_string(&resolved).map_err(|e| {
        SshError::Io(format!(
            "failed to read key file {}: {e}",
            resolved.display()
        ))
    })?;
    decode_private_key_material(&raw, passphrase)
}

/// 解析公钥部分通过（`partial_success`）后用于二次认证的账号密码。
/// 优先使用显式 `second_factor`；仅当私钥本身未加密时才允许回退到 `secret`（兼容用户在
/// 单口令框中直接填账号密码或通过 vault 单凭据缓存重连的场景）。若私钥已加密，则 `secret`
/// 是私钥口令，绝不误当作账号密码发送。
fn resolve_second_factor_password<'a>(
    was_encrypted: bool,
    secret: Option<&'a str>,
    second_factor: Option<&'a str>,
) -> Option<&'a str> {
    second_factor
        .filter(|s| !s.is_empty())
        .or_else(|| (!was_encrypted).then_some(secret).flatten().filter(|s| !s.is_empty()))
}

/// 预先准备认证材料：在建立网络连线前加载/校验本地私钥，缺失文件或缺少口令时立即返回，
/// 避免对远端产生无谓的未认证断开（防止触发 fail2ban / MaxStartups）。
enum PreparedAuth<'a> {
    Password(&'a str),
    KeyFile {
        key: Arc<russh::keys::PrivateKey>,
        was_encrypted: bool,
        secret: Option<&'a str>,
        second_factor: Option<&'a str>,
    },
}

fn prepare_auth<'a>(
    auth: &'a AuthMethod,
    secret: Option<&'a str>,
    second_factor: Option<&'a str>,
) -> Result<PreparedAuth<'a>, SshError> {
    match auth {
        AuthMethod::Password => Ok(PreparedAuth::Password(secret.unwrap_or(""))),
        AuthMethod::KeyFile { path } => {
            let (key, was_encrypted) = load_private_key(path, secret)?;
            Ok(PreparedAuth::KeyFile {
                key: Arc::new(key),
                was_encrypted,
                secret,
                second_factor,
            })
        }
    }
}

/// 执行公钥认证。对 RSA 私钥优先采用服务端 `server-sig-algs` 协商出的 SHA-2 算法
/// （修复现代 OpenSSH 8.8+ 默认禁用 legacy `ssh-rsa` SHA-1 导致 RSA 私钥失败的问题）；
/// 服务端未通告 `server-sig-algs` 时按 `rsa-sha2-512` → `rsa-sha2-256` → `ssh-rsa` 依次尝试。
async fn authenticate_publickey_best(
    handle: &mut Handle<ClientHandler>,
    user: &str,
    key: Arc<russh::keys::PrivateKey>,
) -> Result<client::AuthResult, SshError> {
    if !key.algorithm().is_rsa() {
        let key_with_alg = PrivateKeyWithHashAlg::new(key, None);
        return handle
            .authenticate_publickey(user, key_with_alg)
            .await
            .map_err(|e| SshError::Io(e.to_string()));
    }

    let candidates: Vec<Option<ssh_key::HashAlg>> = match handle.best_supported_rsa_hash().await {
        Ok(Some(alg)) => vec![alg],
        Ok(None) => vec![
            Some(ssh_key::HashAlg::Sha512),
            Some(ssh_key::HashAlg::Sha256),
            None,
        ],
        Err(e) => return Err(SshError::Io(e.to_string())),
    };

    let mut last_res = client::AuthResult::Failure {
        remaining_methods: russh::MethodSet::empty(),
        partial_success: false,
    };
    for alg in candidates {
        let key_with_alg = PrivateKeyWithHashAlg::new(key.clone(), alg);
        let res = handle
            .authenticate_publickey(user, key_with_alg)
            .await
            .map_err(|e| SshError::Io(e.to_string()))?;
        match &res {
            client::AuthResult::Success => return Ok(res),
            client::AuthResult::Failure {
                partial_success: true,
                ..
            } => return Ok(res),
            client::AuthResult::Failure { .. } => {
                last_res = res;
            }
        }
    }
    Ok(last_res)
}

/// 根据公钥认证结果决定后续动作（纯函数，便于完整覆盖 RFC 4252 `partial_success` 状态机）。
#[derive(Debug, PartialEq, Eq)]
enum KeyAuthNext<'a> {
    Done(bool),
    ContinuePassword {
        password: &'a str,
        methods: russh::MethodSet,
    },
    RequireAdditionalAuth,
}

fn decide_after_publickey<'a>(
    res: client::AuthResult,
    was_encrypted: bool,
    secret: Option<&'a str>,
    second_factor: Option<&'a str>,
) -> KeyAuthNext<'a> {
    match res {
        client::AuthResult::Success => KeyAuthNext::Done(true),
        client::AuthResult::Failure {
            remaining_methods,
            partial_success: true,
        } => {
            let accepts_password = remaining_methods.is_empty()
                || remaining_methods.contains(&russh::MethodKind::Password)
                || remaining_methods.contains(&russh::MethodKind::KeyboardInteractive);
            if !accepts_password {
                return KeyAuthNext::Done(false);
            }
            match resolve_second_factor_password(was_encrypted, secret, second_factor) {
                Some(password) => KeyAuthNext::ContinuePassword {
                    password,
                    methods: remaining_methods,
                },
                None => KeyAuthNext::RequireAdditionalAuth,
            }
        }
        client::AuthResult::Failure {
            partial_success: false,
            ..
        } => KeyAuthNext::Done(false),
    }
}

/// 对一个已建立的 handle 执行认证（密码或私钥，含公钥后的双因素密码/keyboard-interactive 续认证）。
/// 跳板与目标共用此逻辑，避免重复。`secret` / `second_factor` 仅传入、不记录。
async fn authenticate_prepared(
    handle: &mut Handle<ClientHandler>,
    user: &str,
    prepared: PreparedAuth<'_>,
) -> Result<bool, SshError> {
    match prepared {
        PreparedAuth::Password(pw) => authenticate_with_password(handle, user, pw).await,
        PreparedAuth::KeyFile {
            key,
            was_encrypted,
            secret,
            second_factor,
        } => {
            let res = authenticate_publickey_best(handle, user, key).await?;
            match decide_after_publickey(res, was_encrypted, secret, second_factor) {
                KeyAuthNext::Done(ok) => Ok(ok),
                KeyAuthNext::RequireAdditionalAuth => Err(SshError::AdditionalAuthRequired),
                KeyAuthNext::ContinuePassword { password, methods } => {
                    authenticate_password_for_methods(handle, user, password, &methods).await
                }
            }
        }
    }
}

fn build_client_config() -> Arc<client::Config> {
    // 逻辑会话不设空闲/业务超时；keepalive 仅用于探测 NAT/失效的物理 socket。
    // russh 在 `alive_timeouts > keepalive_max` 时断开（30s × (6 + 1) = 210s），相比原先的
    // 3 次（恰为 120s）能容忍大文件拷贝/导出期间的高负载与瞬时拥塞，避免在 120s 处误判掉线。
    let mut config = client::Config::default();
    config.inactivity_timeout = None;
    config.keepalive_interval = Some(std::time::Duration::from_secs(30));
    config.keepalive_max = 6;
    // 见 KEX_ORDER 说明:优化密钥交换算法偏好,修复禁用 curve25519 的服务端(如 ESXi)
    // 落到慢速大群 DH 导致的十余秒 KEX 卡顿。直连与 jump 路径共用此 config。
    config.preferred = russh::Preferred {
        kex: std::borrow::Cow::Borrowed(KEX_ORDER),
        ..Default::default()
    };
    Arc::new(config)
}

/// 在任意 `AsyncRead + AsyncWrite` 字节流（例如桌面端 `ProxyCommand` 子进程 stdio）上执行
/// 完整 SSH 握手、`known_hosts` 校验与认证。
pub(crate) async fn connect_over_stream_checked<S>(
    args: &ConnectArgs,
    stream: S,
    known_hosts_dir: Option<&std::path::Path>,
) -> Result<(Handle<ClientHandler>, String, bool), SshError>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let prepared = prepare_auth(
        &args.auth,
        args.secret.as_deref(),
        args.second_factor.as_deref(),
    )?;
    let config = build_client_config();
    let handler = ClientHandler::default();
    let fp_slot = handler.fingerprint.clone();

    let mut handle = client::connect_stream(config, stream, handler)
        .await
        .map_err(|e| SshError::HostUnreachable(e.to_string()))?;

    let fingerprint = fp_slot
        .lock()
        .ok()
        .and_then(|g| g.clone())
        .unwrap_or_default();

    let trusted = match verify_host_key_against_dir(known_hosts_dir, &args.host, args.port, &fingerprint) {
        Ok(t) => t,
        Err(err) => {
            handle
                .disconnect(russh::Disconnect::ByApplication, "", "en")
                .await
                .ok();
            return Err(err);
        }
    };

    if !authenticate_prepared(&mut handle, &args.user, prepared).await? {
        handle
            .disconnect(russh::Disconnect::ByApplication, "", "en")
            .await
            .ok();
        return Err(SshError::AuthFailed);
    }

    Ok((handle, fingerprint, trusted))
}

/// 建立 SSH 连接、执行 `known_hosts` 校验（含跳板主机与目标主机）并完成认证，
/// 成功后返回 `(handle, fingerprint, forwarded, jump, trusted, disconnected)`。
///
/// - `args.jump = None` → 直连（与历史行为逐字节等价），`jump` 返回 `None`。
/// - `args.jump = Some(j)` → 先连跳板、校验跳板 `known_hosts`（Mismatch 立即断连拒绝）、
///   认证跳板，再经其 direct-tcpip channel `connect_stream` 到目标、校验目标 `known_hosts`
///   并认证。`trusted = jump_trusted && target_trusted`。返回的 jump handle 必须由调用方保活——
///   它一旦 drop，direct-tcpip channel/stream（即目标会话的传输）随之断开。
async fn connect_core_with_forwarded(
    args: &ConnectArgs,
    known_hosts_dir: Option<&std::path::Path>,
    target_forwarded: Option<ForwardedRoutes>,
) -> Result<
    (
        Handle<ClientHandler>,
        String,
        ForwardedRoutes,
        Option<Handle<ClientHandler>>,
        bool,
        Arc<AtomicBool>,
    ),
    SshError,
> {
    let config = build_client_config();

    match &args.jump {
        // ── 直连路径（与历史行为等价）─────────────────────────────────────
        None => {
            let prepared = prepare_auth(
                &args.auth,
                args.secret.as_deref(),
                args.second_factor.as_deref(),
            )?;

            let handler = target_forwarded
                .clone()
                .map(ClientHandler::with_forwarded)
                .unwrap_or_default();
            let fp_slot = handler.fingerprint.clone();
            let forwarded = handler.forwarded.clone();
            let disconnected = handler.disconnected.clone();

            let mut handle = client::connect(config, (args.host.as_str(), args.port), handler)
                .await
                .map_err(|e| SshError::HostUnreachable(e.to_string()))?;

            let fingerprint = fp_slot
                .lock()
                .ok()
                .and_then(|g| g.clone())
                .unwrap_or_default();

            let trusted = match verify_host_key_against_dir(
                known_hosts_dir,
                &args.host,
                args.port,
                &fingerprint,
            ) {
                Ok(t) => t,
                Err(err) => {
                    handle
                        .disconnect(russh::Disconnect::ByApplication, "", "en")
                        .await
                        .ok();
                    return Err(err);
                }
            };

            if !authenticate_prepared(&mut handle, &args.user, prepared).await? {
                handle
                    .disconnect(russh::Disconnect::ByApplication, "", "en")
                    .await
                    .ok();
                return Err(SshError::AuthFailed);
            }

            Ok((handle, fingerprint, forwarded, None, trusted, disconnected))
        }

        // ── 跳板路径：connect(jump)→verify_kh(jump)→auth(jump)→direct-tcpip→connect_stream→verify_kh(target)→auth(target) ──
        Some(j) => {
            let jump_prepared =
                prepare_auth(&j.auth, j.secret.as_deref(), j.second_factor.as_deref())?;

            // 1. 连接跳板主机并校验跳板主机密钥（Mismatch 立即断连，绝不发送跳板凭据）。
            let jump_handler = ClientHandler::default();
            let jump_fp_slot = jump_handler.fingerprint.clone();
            let mut jump_handle = client::connect(
                config.clone(),
                (j.host.as_str(), j.port),
                jump_handler,
            )
            .await
            .map_err(|e| SshError::HostUnreachable(format!("jump: {e}")))?;

            let jump_fingerprint = jump_fp_slot
                .lock()
                .ok()
                .and_then(|g| g.clone())
                .unwrap_or_default();

            let jump_trusted = match verify_host_key_against_dir(
                known_hosts_dir,
                &j.host,
                j.port,
                &jump_fingerprint,
            ) {
                Ok(true) => true,
                Ok(false) => {
                    record_untrusted_jump(format!("{}:{}", j.host, j.port), jump_fingerprint);
                    false
                }
                Err(err) => {
                    jump_handle
                        .disconnect(russh::Disconnect::ByApplication, "", "en")
                        .await
                        .ok();
                    return Err(err);
                }
            };

            if !authenticate_prepared(&mut jump_handle, &j.user, jump_prepared).await? {
                jump_handle
                    .disconnect(russh::Disconnect::ByApplication, "", "en")
                    .await
                    .ok();
                // 认证失败发生在跳板这一跳。
                return Err(SshError::AuthFailed);
            }

            let target_prepared = prepare_auth(
                &args.auth,
                args.secret.as_deref(),
                args.second_factor.as_deref(),
            )?;

            // 2. 经跳板打开到目标的 direct-tcpip channel，取其字节流。
            let ch = jump_handle
                .channel_open_direct_tcpip(args.host.clone(), args.port as u32, "127.0.0.1", 0)
                .await
                .map_err(|e| SshError::Tunnel(format!("jump->target: {e}")))?;
            let stream = ch.into_stream();

            // 3. 在该流上对目标运行一条全新的 SSH 客户端会话、校验 known_hosts 并认证。
            let target_handler = target_forwarded
                .clone()
                .map(ClientHandler::with_forwarded)
                .unwrap_or_default();
            let fp_slot = target_handler.fingerprint.clone();
            let forwarded = target_handler.forwarded.clone();
            let disconnected = target_handler.disconnected.clone();

            let mut handle = client::connect_stream(config, stream, target_handler)
                .await
                .map_err(|e| SshError::HostUnreachable(format!("target: {e}")))?;

            let fingerprint = fp_slot
                .lock()
                .ok()
                .and_then(|g| g.clone())
                .unwrap_or_default();

            let target_trusted = match verify_host_key_against_dir(
                known_hosts_dir,
                &args.host,
                args.port,
                &fingerprint,
            ) {
                Ok(t) => t,
                Err(err) => {
                    handle
                        .disconnect(russh::Disconnect::ByApplication, "", "en")
                        .await
                        .ok();
                    jump_handle
                        .disconnect(russh::Disconnect::ByApplication, "", "en")
                        .await
                        .ok();
                    return Err(err);
                }
            };

            if !authenticate_prepared(&mut handle, &args.user, target_prepared).await? {
                handle
                    .disconnect(russh::Disconnect::ByApplication, "", "en")
                    .await
                    .ok();
                jump_handle
                    .disconnect(russh::Disconnect::ByApplication, "", "en")
                    .await
                    .ok();
                return Err(SshError::AuthFailed);
            }

            // 4. 把跳板 handle 一并返回，由调用方保活，维持 direct-tcpip 通道。
            Ok((
                handle,
                fingerprint,
                forwarded,
                Some(jump_handle),
                jump_trusted && target_trusted,
                disconnected,
            ))
        }
    }
}

// ─── 公开 API ─────────────────────────────────────────────────────────────────

/// 可测试核心：建立 SSH 连接、完成认证，成功后返回
/// (handle, fingerprint, forwarded, jump)。命令与集成测试共用此函数（DRY）。
/// 包装 `connect_checked(args, None)` 并丢弃 trusted 布尔。
///
/// 注意：跳板路径下第 4 个返回值 `Some(jump_handle)` **必须**被调用方保活
/// （存进 Session 或就地持有）——它一旦 drop，目标会话的传输（经跳板的
/// direct-tcpip 流）即断开。直连路径下为 `None`。
pub async fn connect_authenticated(
    args: &ConnectArgs,
) -> Result<
    (
        Handle<ClientHandler>,
        String,
        ForwardedRoutes,
        Option<Handle<ClientHandler>>,
    ),
    SshError,
> {
    let (handle, fp, forwarded, jump, _trusted) = connect_checked(args, None).await?;
    Ok((handle, fp, forwarded, jump))
}

/// 带 TOFU 校验的连接函数。
///
/// - `known_hosts_dir = None` → accept-any（等同 A4 行为，保留向后兼容）。
/// - `known_hosts_dir = Some(dir)` → 读取 `dir/known_hosts`，执行 verify：
///   - `Trusted`  → `Ok((handle, fp, true))`
///   - `Unknown`  → `Ok((handle, fp, false))`（前端将提示用户信任）
///   - `Mismatch` → 断开连接，返回 `Err(SshError::HostKeyMismatch)`
pub async fn connect_checked(
    args: &ConnectArgs,
    known_hosts_dir: Option<&std::path::Path>,
) -> Result<
    (
        Handle<ClientHandler>,
        String,
        ForwardedRoutes,
        Option<Handle<ClientHandler>>,
        bool,
    ),
    SshError,
> {
    let (handle, fp, forwarded, jump, trusted, _disconnected) =
        connect_checked_with_forwarded(args, known_hosts_dir, None).await?;
    Ok((handle, fp, forwarded, jump, trusted))
}

/// 带 TOFU 校验并返回物理断连标志（供 Desktop / Server 注册无锁会话健康态）。
pub async fn connect_checked_with_health(
    args: &ConnectArgs,
    known_hosts_dir: Option<&std::path::Path>,
) -> Result<
    (
        Handle<ClientHandler>,
        String,
        ForwardedRoutes,
        Option<Handle<ClientHandler>>,
        bool,
        Arc<AtomicBool>,
    ),
    SshError,
> {
    connect_checked_with_forwarded(args, known_hosts_dir, None).await
}

async fn connect_checked_with_forwarded(
    args: &ConnectArgs,
    known_hosts_dir: Option<&std::path::Path>,
    forwarded: Option<ForwardedRoutes>,
) -> Result<
    (
        Handle<ClientHandler>,
        String,
        ForwardedRoutes,
        Option<Handle<ClientHandler>>,
        bool,
        Arc<AtomicBool>,
    ),
    SshError,
> {
    connect_core_with_forwarded(args, known_hosts_dir, forwarded).await
}

/// 第一次失败后等待 1 秒，随后 2/4/8/16 秒，30 秒封顶；无限重试直到用户断开。
fn reconnect_backoff(attempt: u32) -> Duration {
    Duration::from_secs((1u64 << attempt.min(5)).min(30))
}

const RECONNECT_ATTEMPT_TIMEOUT: Duration = Duration::from_secs(30);

async fn supervise_reconnect(
    session: Arc<tokio::sync::Mutex<Session>>,
    args: ConnectArgs,
    known_hosts_dir: PathBuf,
    control: Arc<ReconnectControl>,
    disconnected_slot: Arc<std::sync::Mutex<Arc<AtomicBool>>>,
) {
    loop {
        tokio::time::sleep(Duration::from_millis(500)).await;
        if control.is_stopped() {
            return;
        }

        let physical_closed = {
            let guard = session.lock().await;
            guard.handle.is_closed()
        };
        if !physical_closed {
            continue;
        }

        control.mark_reconnecting();
        let mut attempt = 0u32;
        loop {
            if control.is_stopped() {
                return;
            }
            // 复用同一 R 转发路由表，避免重连后 handler 与现有 tunnel 路由脱节。
            let forwarded = { session.lock().await.forwarded.clone() };
            let reconnect = tokio::time::timeout(
                RECONNECT_ATTEMPT_TIMEOUT,
                connect_checked_with_forwarded(
                    &args,
                    Some(known_hosts_dir.as_path()),
                    Some(forwarded),
                ),
            )
            .await;
            match reconnect {
                Ok(Ok((handle, _fingerprint, forwarded, jump, _trusted, new_disconnected))) => {
                    if control.is_stopped() {
                        let _ = handle
                            .disconnect(russh::Disconnect::ByApplication, "", "en")
                            .await;
                        return;
                    }
                    {
                        let mut guard = session.lock().await;
                        guard.handle = handle;
                        guard.forwarded = forwarded;
                        guard._jump = jump;
                    }
                    // 严格先换新连接的 disconnected 标志，再 mark_connected(Release)，
                    // 与 session_snapshot() 先 Acquire phase 再读 slot 配对消除窗口期误报。
                    if let Ok(mut slot) = disconnected_slot.lock() {
                        *slot = new_disconnected;
                    }
                    control.mark_connected();
                    break;
                }
                Ok(Err(_)) | Err(_) => {
                    let delay = reconnect_backoff(attempt);
                    attempt = attempt.saturating_add(1);
                    tokio::time::sleep(delay).await;
                }
            }
        }
    }
}

// ─── 连接测试 ───────────────────────────────────────────────────────────────

/// 连接测试结果。不含任何 secret。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TestResult {
    pub ok: bool,
    pub latency_ms: u64,
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_kind: Option<String>,
}

/// 可测试核心：用 `args`（含 secret）建立连接 + 认证，随即断开。
/// 不存会话、不写 known_hosts（connect_authenticated 接受任意主机密钥）、不记录 secret。
/// `ssh_test` 命令是它的薄包装，使其无需 Tauri State 即可被集成测试。
pub async fn test_connection(args: ConnectArgs) -> TestResult {
    let start = std::time::Instant::now();
    match connect_authenticated(&args).await {
        Ok((handle, _fp, _forwarded, _jump)) => {
            let _ = handle
                .disconnect(russh::Disconnect::ByApplication, "", "en")
                .await;
            // _jump 在此作用域结束时 drop——连接测试随即断开，无需保活。
            TestResult {
                ok: true,
                latency_ms: start.elapsed().as_millis() as u64,
                error: None,
                error_kind: None,
            }
        }
        Err(e) => TestResult {
            ok: false,
            latency_ms: start.elapsed().as_millis() as u64,
            error: Some(e.to_string()),
            error_kind: Some(e.kind_name().to_string()),
        },
    }
}

// ─── Tauri 命令 ───────────────────────────────────────────────────────────────

/// 测试一条 SSH 连接：连接 + 认证后立即断开，返回是否成功与往返耗时。
/// 不存会话、不写 known_hosts、不回传也不记录 secret。
#[tauri::command]
pub async fn ssh_test(args: ConnectArgs) -> Result<TestResult, SshError> {
    Ok(test_connection(args).await)
}

/// 建立 SSH 连接（密码认证）。成功后存入 SessionManager 并返回会话信息。
#[tauri::command]
pub async fn ssh_connect(
    args: ConnectArgs,
    mgr: tauri::State<'_, std::sync::Arc<SessionManager>>,
    app: tauri::AppHandle,
) -> Result<ConnectResult, SshError> {
    use tauri::Manager;
    let dir = app
        .path()
        .app_data_dir()
        .map_err(|e| SshError::Io(e.to_string()))?;
    std::fs::create_dir_all(&dir).map_err(|e| SshError::Io(e.to_string()))?;

    let (handle, fingerprint, forwarded, jump, host_key_trusted, disconnected) =
        connect_checked_with_health(&args, Some(dir.as_path())).await?;

    let session_id = SESS_IDS.next();
    let (session, disconnected_slot) = mgr
        .insert_with_health_and_port(
            session_id.clone(),
            Session {
                handle,
                host: args.host.clone(),
                user: args.user.clone(),
                terms: std::collections::HashMap::new(),
                forwarded,
                // 保活跳板 handle（若有），维持目标会话经跳板的 direct-tcpip 传输。
                _jump: jump,
            },
            disconnected,
            Some(args.port),
        )
        .await;

    // secret 只由监督任务保留在进程内存中，不持久化、不记录；用户主动 ssh_disconnect
    // 时 manager 会 stop + abort 此任务，逻辑会话才真正结束。
    let reconnect = Arc::new(ReconnectControl::connected());
    let task = tokio::spawn(supervise_reconnect(
        session,
        args,
        dir,
        reconnect.clone(),
        disconnected_slot,
    ));
    mgr.register_reconnect(session_id.clone(), reconnect, task.abort_handle())
        .await;

    Ok(ConnectResult {
        session_id,
        host_key_fingerprint: fingerprint,
        host_key_trusted,
    })
}

/// 断开并移除一条会话。会话不存在时返回 NotFound。
///
/// 清理顺序：先中止并移除该会话的周期监控任务（若有；无则 no-op），
/// 再从 manager 移除会话本身。移除 `Session` 会 drop 其 `terms` 中的所有
/// mpsc 发送端——各终端 owner 任务在 channel 关闭时自行结束，故无需显式处理。
///
/// 已知限制：隧道（tunnels）以隧道 id 为键、不与会话生命周期绑定，故断开会话
/// 时**不会**自动关闭其隧道。用户须经 `tunnel_close` 主动关闭。
#[tauri::command]
pub async fn ssh_disconnect(
    session_id: String,
    mgr: tauri::State<'_, std::sync::Arc<SessionManager>>,
) -> Result<(), SshError> {
    // 先中止监控任务，避免它在已死的 handle 上继续 exec。无监控任务时为 no-op。
    mgr.remove_monitor(&session_id).await;

    // 再移除会话；不存在则 NotFound（监控已在上一步清理）。
    let sess = mgr
        .remove(&session_id)
        .await
        .ok_or_else(|| SshError::NotFound(session_id.clone()))?;

    let sess = sess.lock().await;
    sess.handle
        .disconnect(russh::Disconnect::ByApplication, "", "en")
        .await
        .ok();
    Ok(())
}

/// 将主机密钥指纹写入 known_hosts（TOFU 信任操作）。
#[tauri::command]
pub async fn ssh_trust_host(
    host_port: String,
    fingerprint: String,
    app: tauri::AppHandle,
) -> Result<(), SshError> {
    use tauri::Manager;
    let dir = app
        .path()
        .app_data_dir()
        .map_err(|e| SshError::Io(e.to_string()))?;
    std::fs::create_dir_all(&dir).map_err(|e| SshError::Io(e.to_string()))?;
    let path = dir.join("known_hosts");
    let mut map = std::fs::read_to_string(&path)
        .map(|s| crate::ssh::knownhosts::parse(&s))
        .unwrap_or_default();
    map.insert(host_port, fingerprint);
    std::fs::write(&path, crate::ssh::knownhosts::serialize(&map))
        .map_err(|e| SshError::Io(e.to_string()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        decide_after_publickey, decode_private_key_material, reconnect_backoff,
        resolve_key_path_with_home, resolve_second_factor_password, AuthMethod, ConnectArgs,
        JumpSpec, KeyAuthNext, KEX_ORDER,
    };
    use crate::ssh::SshError;
    use russh::keys::{Algorithm, PrivateKey};
    use std::path::PathBuf;

    fn pos(name: russh::kex::Name) -> usize {
        KEX_ORDER
            .iter()
            .position(|k| *k == name)
            .unwrap_or_else(|| panic!("KEX_ORDER 缺少算法 {name:?}"))
    }

    // 性能根因回归:快速算法必须排在慢速大群 DH 之前,且 ecdh 必须在场。
    // 否则禁用 curve25519 的服务端(如 ESXi 的 OpenSSH)会落到慢速 KEX、连接卡十余秒。
    #[test]
    fn fast_kex_precede_slow_dh() {
        // ecdh-nistp256 必须存在——这是修复 ESXi 等禁用 curve25519 服务端的关键。
        let ecdh = pos(russh::kex::ECDH_SHA2_NISTP256);
        // 现代服务端的快速路径仍在。
        let _ = pos(russh::kex::CURVE25519);
        // 快速 EC 必须排在 group-exchange 与最大群(8192bit)之前。
        assert!(ecdh < pos(russh::kex::DH_GEX_SHA256), "ecdh 应先于 DH_GEX");
        assert!(ecdh < pos(russh::kex::DH_G18_SHA512), "ecdh 应先于 group18");
        // 最快的固定群 group14(2048bit)必须排在 group-exchange 与大群之前。
        let g14 = pos(russh::kex::DH_G14_SHA256);
        assert!(
            g14 < pos(russh::kex::DH_GEX_SHA256),
            "group14 应先于 DH_GEX"
        );
        assert!(
            g14 < pos(russh::kex::DH_G18_SHA512),
            "group14 应先于 group18"
        );
    }

    #[test]
    fn reconnect_backoff_is_exponential_and_capped() {
        let seconds = (0..8)
            .map(|attempt| reconnect_backoff(attempt).as_secs())
            .collect::<Vec<_>>();
        assert_eq!(seconds, vec![1, 2, 4, 8, 16, 30, 30, 30]);
    }

    #[test]
    fn resolve_key_path_expands_tilde_and_strips_quotes() {
        let home = Some(PathBuf::from("/Users/tester"));
        assert_eq!(
            resolve_key_path_with_home("~/.ssh/id_ed25519", home.clone()).unwrap(),
            PathBuf::from("/Users/tester/.ssh/id_ed25519")
        );
        assert_eq!(
            resolve_key_path_with_home("~", home.clone()).unwrap(),
            PathBuf::from("/Users/tester")
        );
        assert_eq!(
            resolve_key_path_with_home("  '~/.ssh/my key.pem'  ", home.clone()).unwrap(),
            PathBuf::from("/Users/tester/.ssh/my key.pem")
        );
        assert_eq!(
            resolve_key_path_with_home("\"/tmp/test.key\"", home.clone()).unwrap(),
            PathBuf::from("/tmp/test.key")
        );
        assert!(resolve_key_path_with_home("   ", home).is_err());
    }

    #[test]
    fn decode_handles_bom_crlf_and_trailing_spaces() {
        let key = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).unwrap();
        let pem = key.to_openssh(russh::keys::ssh_key::LineEnding::LF).unwrap();
        let dirty = format!(
            "\u{feff}{}",
            pem.lines()
                .map(|line| format!("  {line}  "))
                .collect::<Vec<_>>()
                .join("\r\n")
        );
        let (decoded, encrypted) = decode_private_key_material(&dirty, None).unwrap();
        assert!(!encrypted);
        assert_eq!(decoded.public_key(), key.public_key());
    }

    #[test]
    fn decode_unencrypted_pkcs8_ignores_unrelated_secret() {
        let key = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).unwrap();
        let mut buf = Vec::new();
        russh::keys::encode_pkcs8_pem(&key, &mut buf).unwrap();
        let pem = String::from_utf8(buf).unwrap();

        let (decoded, encrypted) =
            decode_private_key_material(&pem, Some("account-password-not-passphrase")).unwrap();
        assert!(!encrypted);
        assert_eq!(decoded.public_key(), key.public_key());
    }

    #[test]
    fn decode_encrypted_openssh_and_pkcs8_keys_report_passphrase_states() {
        let key = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).unwrap();
        let enc_openssh = key
            .encrypt(&mut rand::rng(), "my-passphrase")
            .unwrap()
            .to_openssh(russh::keys::ssh_key::LineEnding::LF)
            .unwrap()
            .to_string();

        assert!(matches!(
            decode_private_key_material(&enc_openssh, None),
            Err(SshError::PassphraseRequired)
        ));
        assert!(matches!(
            decode_private_key_material(&enc_openssh, Some("")),
            Err(SshError::PassphraseRequired)
        ));
        assert!(matches!(
            decode_private_key_material(&enc_openssh, Some("wrong")),
            Err(SshError::AuthFailed)
        ));
        let (decoded, encrypted) =
            decode_private_key_material(&enc_openssh, Some("my-passphrase")).unwrap();
        assert!(encrypted);
        assert_eq!(decoded.public_key(), key.public_key());

        let mut pkcs8_buf = Vec::new();
        russh::keys::encode_pkcs8_pem_encrypted(&key, b"pkcs8-pass", 2, &mut pkcs8_buf).unwrap();
        let enc_pkcs8 = String::from_utf8(pkcs8_buf).unwrap();

        assert!(matches!(
            decode_private_key_material(&enc_pkcs8, None),
            Err(SshError::PassphraseRequired)
        ));
        assert!(matches!(
            decode_private_key_material(&enc_pkcs8, Some("wrong")),
            Err(SshError::AuthFailed)
        ));
        let (decoded2, encrypted2) =
            decode_private_key_material(&enc_pkcs8, Some("pkcs8-pass")).unwrap();
        assert!(encrypted2);
        assert_eq!(decoded2.public_key(), key.public_key());
    }

    #[test]
    fn second_factor_resolution_never_leaks_key_passphrase_as_password() {
        assert_eq!(
            resolve_second_factor_password(false, Some("linux-pw"), None),
            Some("linux-pw")
        );
        assert_eq!(
            resolve_second_factor_password(true, Some("key-passphrase"), None),
            None
        );
        assert_eq!(
            resolve_second_factor_password(true, Some("key-passphrase"), Some("linux-pw")),
            Some("linux-pw")
        );
        assert_eq!(
            resolve_second_factor_password(false, Some("old"), Some("explicit")),
            Some("explicit")
        );
        assert_eq!(
            resolve_second_factor_password(false, Some(""), Some("")),
            None
        );
    }

    #[test]
    fn decide_after_publickey_handles_partial_success_and_remaining_methods() {
        use russh::client::AuthResult;
        use russh::{MethodKind, MethodSet};

        assert_eq!(
            decide_after_publickey(AuthResult::Success, false, None, None),
            KeyAuthNext::Done(true)
        );
        assert_eq!(
            decide_after_publickey(
                AuthResult::Failure {
                    remaining_methods: MethodSet::from(&[MethodKind::Password][..]),
                    partial_success: false,
                },
                false,
                Some("pw"),
                Some("pw"),
            ),
            KeyAuthNext::Done(false)
        );
        // 公钥部分通过 + 未加密密钥 + 显式 second_factor → 续认证密码
        let pw_only = MethodSet::from(&[MethodKind::Password][..]);
        assert_eq!(
            decide_after_publickey(
                AuthResult::Failure {
                    remaining_methods: pw_only.clone(),
                    partial_success: true,
                },
                false,
                None,
                Some("linux-pw"),
            ),
            KeyAuthNext::ContinuePassword {
                password: "linux-pw",
                methods: pw_only.clone(),
            }
        );
        // 公钥部分通过 + 未加密密钥 + secret 槽位填了账号密码 → 自动复用
        let kbd_only = MethodSet::from(&[MethodKind::KeyboardInteractive][..]);
        assert_eq!(
            decide_after_publickey(
                AuthResult::Failure {
                    remaining_methods: kbd_only.clone(),
                    partial_success: true,
                },
                false,
                Some("linux-pw"),
                None,
            ),
            KeyAuthNext::ContinuePassword {
                password: "linux-pw",
                methods: kbd_only,
            }
        );
        // 公钥部分通过 + 加密密钥（secret 为私钥口令）+ 未填 second_factor → 触发二次认证提示
        assert_eq!(
            decide_after_publickey(
                AuthResult::Failure {
                    remaining_methods: pw_only.clone(),
                    partial_success: true,
                },
                true,
                Some("key-passphrase"),
                None,
            ),
            KeyAuthNext::RequireAdditionalAuth
        );
        // 公钥部分通过 + 未填任何密码 → 触发二次认证提示
        assert_eq!(
            decide_after_publickey(
                AuthResult::Failure {
                    remaining_methods: pw_only,
                    partial_success: true,
                },
                false,
                None,
                None,
            ),
            KeyAuthNext::RequireAdditionalAuth
        );
        // 服务端要求非密码类的后续认证（如 hostbased）→ 不误弹密码框，直接返回 false
        assert_eq!(
            decide_after_publickey(
                AuthResult::Failure {
                    remaining_methods: MethodSet::from(&[MethodKind::HostBased][..]),
                    partial_success: true,
                },
                false,
                None,
                Some("pw"),
            ),
            KeyAuthNext::Done(false)
        );
    }

    #[test]
    fn debug_redacts_secret_and_second_factor() {
        let args = ConnectArgs {
            host: "127.0.0.1".into(),
            port: 22,
            user: "admin".into(),
            auth: AuthMethod::KeyFile {
                path: "/tmp/k".into(),
            },
            secret: Some("super-passphrase".into()),
            second_factor: Some("super-linux-pw".into()),
            jump: Some(JumpSpec {
                host: "bastion".into(),
                port: 22,
                user: "jump".into(),
                auth: AuthMethod::Password,
                secret: Some("jump-secret".into()),
                second_factor: Some("jump-2fa".into()),
            }),
        };
        let dbg = format!("{args:?}");
        assert!(!dbg.contains("super-passphrase"));
        assert!(!dbg.contains("super-linux-pw"));
        assert!(!dbg.contains("jump-secret"));
        assert!(!dbg.contains("jump-2fa"));
        assert!(dbg.contains("<redacted>"));
    }
}
