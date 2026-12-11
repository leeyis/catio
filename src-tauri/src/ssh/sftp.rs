//! 远端文件浏览与传输 —— 元数据操作基于 SSH **exec**（照搬 Reach 的实现，MIT），
//! 上传/下载优先走 **SFTP 子系统**（分段并行），失败回退 exec + base64。
//!
//!   * 列目录：`ls -lA --time-style=+%s`，解析输出拿到 名称/类型/大小/属主/属组/
//!     权限/修改时间（[`parse_ls_output`] 为纯函数，单测覆盖）。
//!     仍走 exec：`ls -lA` 直接给到 tooltip 所需的属主/属组名称，SFTP `read_dir`
//!     只给数字 uid/gid，切换会造成回归。
//!   * 上传 / 下载：先试 `open_sftp`，成功则按大小走分段并行 / 单流 SFTP
//!     （[`crate::ssh::sftp_transfer`]）；`open_sftp` 失败（子系统不支持，如 ESXi ash）
//!     → 回退到现有 exec + base64 单流（[`upload_stream`] / [`download_stream`]）。
//!     进度按字节节流后经 `transfer-progress-{id}` 事件发出。
//!   * mkdir / rm / mv / touch / realpath：对应 shell 命令（仍走 exec）。

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

use base64::Engine;
use russh::client::Msg;
use russh::{Channel, ChannelMsg};
use serde::Serialize;
use tauri::Emitter;
use tokio_util::sync::CancellationToken;

use crate::events::EventSink;
use crate::ssh::manager::SessionManager;
use crate::ssh::sftp_transfer::{
    classify_sftp_attrs, empty_attrs_with_mode, DownloadOutcome, SftpFileKind,
};
use crate::ssh::SshError;

/// 上传结果：汇报写入字节数以及本次是否经临时文件完成了原子替换。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UploadOutcome {
    pub bytes_written: u64,
    pub atomic: bool,
}

// ─── 数据类型 ────────────────────────────────────────────────────────────────

/// 远端目录项。serde camelCase 匹配前端 `SftpItem`。
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SftpItem {
    pub name: String,
    pub path: String,
    /// "dir" | "file" | "link"
    #[serde(rename = "type")]
    pub kind: String,
    /// 字节数（目录为 0）。
    pub size: u64,
    /// 修改时间（unix 秒；无法解析为 0）。
    pub modified: u64,
    /// 权限串，如 "drwxr-xr-x"。
    pub permissions: String,
    pub owner: String,
    pub group: String,
}

/// 一次传输的进度。serde camelCase 匹配前端监听载荷。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TransferProgress {
    pub id: String,
    pub filename: String,
    pub bytes_transferred: u64,
    pub total_bytes: u64,
    pub percent: f64,
}

/// 远端文件内容（在线编辑读取）。serde camelCase 匹配前端 `RemoteFileContent`。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteFileContent {
    /// UTF-8 文本（lossy 解码）；二进制时为空串。
    pub content: String,
    /// 是否二进制（前 8KiB 含 NUL 字节）。
    pub is_binary: bool,
    /// 远端文件总字节数。
    pub size: u64,
    /// 修改时间（unix 秒），保存时的冲突检测基准。
    pub modified: Option<i64>,
    /// 权限位（低 12 位八进制），写回时还原。
    pub mode: Option<u32>,
    /// 内容是否因超过上限被截断（仅作只读预览）。
    pub truncated: bool,
}

/// 在线编辑可读取的最大字节数（5MB）；超过则只读预览，提示走下载。
const EDIT_MAX_BYTES: u64 = 5 * 1024 * 1024;
/// 在线编辑读取的单次 SFTP read 长度。
const EDIT_RW_CHUNK: usize = 32 * 1024;

/// 单调递增的传输 id 计数器（避免引入 uuid 依赖）。
static TRANSFER_SEQ: AtomicU64 = AtomicU64::new(1);

fn next_transfer_id() -> String {
    format!("xfer-{}", TRANSFER_SEQ.fetch_add(1, Ordering::Relaxed))
}

/// 每次传输的原始数据块（48KiB，3 的倍数 → base64 无中段填充）。
const CHUNK: usize = 48 * 1024;
/// 进度事件节流阈值：累计该字节数才发一次。
const PROGRESS_STEP: u64 = 256 * 1024;

// ─── 纯函数 ──────────────────────────────────────────────────────────────────

/// 单引号转义，安全用于 shell。
fn shell_escape(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

pub(crate) fn reject_nul(s: &str, label: &str) -> Result<(), SshError> {
    if s.contains('\0') {
        return Err(SshError::Io(format!("{label} must not contain NUL bytes")));
    }
    Ok(())
}

pub(crate) fn random_tmp_path(target: &str) -> String {
    format!("{target}.catio.{:016x}.tmp", rand::random::<u64>())
}

fn random_local_part_path(local: &str) -> String {
    format!("{local}.catio.{:016x}.part", rand::random::<u64>())
}

fn is_sftp_no_such_file(err: &russh_sftp::client::error::Error) -> bool {
    matches!(
        err,
        russh_sftp::client::error::Error::Status(status)
            if status.status_code == russh_sftp::protocol::StatusCode::NoSuchFile
    )
}

/// 仅允许对「父目录不可写/权限被拒」的 `tmp_path` 创建失败降级为原地覆写；
/// 绝不对磁盘满（ENOSPC）、本地 I/O 错误、连接断开、取消或中段写失败降级原地 `TRUNCATE` 原文件。
fn is_sftp_permission_or_create_denied(err: &SshError) -> bool {
    match err {
        SshError::Sftp(msg) => {
            let low = msg.to_ascii_lowercase();
            // 明确排除空间不足/配额/IO/断连
            if low.contains("no space")
                || low.contains("enospc")
                || low.contains("disk full")
                || low.contains("quota")
                || low.contains("timed out")
                || low.contains("closed")
                || low.contains("eof")
            {
                return false;
            }
            low.contains("permission")
                || low.contains("denied")
                || low.contains("read-only")
                || low.contains("readonly")
                || low.contains("access")
        }
        _ => false,
    }
}

fn is_sftp_subsystem_unavailable(err: &SshError) -> bool {
    !matches!(err, SshError::Cancelled | SshError::NotFound(_))
}

fn bridge_cancel_arc(flag: &Arc<AtomicBool>) -> (CancellationToken, tokio::task::JoinHandle<()>) {
    let token = CancellationToken::new();
    let flag_clone = flag.clone();
    let token_clone = token.clone();
    let handle = tokio::spawn(async move {
        while !flag_clone.load(Ordering::Relaxed) {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        token_clone.cancel();
    });
    (token, handle)
}

fn is_exec_unavailable_or_missing_ls(err: &SshError) -> bool {
    match err {
        SshError::ChannelOpenFailed(_) => true,
        SshError::Sftp(msg) | SshError::Io(msg) => {
            msg.contains("exited with code 127") || msg.contains("rejected exec request")
        }
        _ => false,
    }
}

fn format_unix_perms(perms: u32) -> String {
    let kind = match perms & 0o170000 {
        0o040000 => 'd',
        0o120000 => 'l',
        0o020000 => 'c',
        0o060000 => 'b',
        0o010000 => 'p',
        0o140000 => 's',
        _ => '-',
    };
    let mut s = String::with_capacity(10);
    s.push(kind);
    for shift in [6, 3, 0] {
        let bits = (perms >> shift) & 0o7;
        s.push(if bits & 4 != 0 { 'r' } else { '-' });
        s.push(if bits & 2 != 0 { 'w' } else { '-' });
        s.push(if bits & 1 != 0 { 'x' } else { '-' });
    }
    s
}

/// 取路径最后一段作为文件名。
fn basename(path: &str) -> String {
    let trimmed = path.trim_end_matches('/');
    match trimmed.rsplit('/').next() {
        Some(s) if !s.is_empty() => s.to_string(),
        _ => trimmed.to_string(),
    }
}

/// 解析 `ls -lA --time-style=+%s`（或回退的标准 `ls -lA`）输出为目录项列表。
///
/// 行格式：`perms links owner group size <epoch|月 日 时> name...`。
/// 对 `--time-style=+%s`，第 6 列是 epoch；否则是月份（取 0 时间）。
/// 跳过 `.`/`..`/`total` 行；软链 `name -> target` 取 `->` 前的名字。
pub fn parse_ls_output(output: &str, base_path: &str) -> Vec<SftpItem> {
    let base = if base_path.ends_with('/') {
        base_path.to_string()
    } else {
        format!("{}/", base_path)
    };

    let mut items = Vec::new();
    for line in output.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with("total") {
            continue;
        }
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() < 7 {
            continue;
        }
        let permissions = parts[0];
        // 首字符必须是合法文件类型标记。
        if !permissions.starts_with(|c: char| "d-lcbps".contains(c)) {
            continue;
        }
        let kind = match permissions.chars().next() {
            Some('d') => "dir",
            Some('l') => "link",
            _ => "file",
        };
        let size: u64 = parts[4].parse().unwrap_or(0);
        let owner = parts[2].to_string();
        let group = parts[3].to_string();

        // 第 6 列是 epoch（数字）→ 时间风格输出；否则是标准月份。
        let (modified, name) = if let Ok(ts) = parts[5].parse::<u64>() {
            (ts, parts[6..].join(" "))
        } else if parts.len() >= 9 {
            (0u64, parts[8..].join(" "))
        } else {
            (0u64, parts[parts.len() - 1].to_string())
        };

        if name == "." || name == ".." || name.is_empty() {
            continue;
        }
        // 软链：取 " -> " 之前的名字。
        let clean_name = match name.find(" -> ") {
            Some(idx) => name[..idx].to_string(),
            None => name,
        };

        items.push(SftpItem {
            path: format!("{}{}", base, clean_name),
            name: clean_name,
            kind: kind.to_string(),
            size: if kind == "dir" { 0 } else { size },
            modified,
            permissions: permissions.to_string(),
            owner,
            group,
        });
    }

    // 目录在前，再按名称（忽略大小写）排序。
    items.sort_by(|a, b| {
        let a_dir = a.kind == "dir";
        let b_dir = b.kind == "dir";
        b_dir
            .cmp(&a_dir)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
    items
}

// ─── exec 包装（短暂持锁取 handle，跑命令）──────────────────────────────────

/// 列目录。先用 `ls -lA -- <dir/>` + `run_raw_bytes_on_manager(512 KiB)`：
/// - 对非 `/` 路径补尾 `/` 自动解引用目录软链（如 macOS `/tmp`、`/var`、`/etc`）且对普通文件准确报 `Not a directory`；
/// - 512 KiB 输出上限避免 64 KiB `exec_checked` 静默截断大目录；
/// - 仅在远端拒绝 exec 或无 `ls`（退出码 127）时回退 SFTP `read_dir`。
pub async fn list_directory(
    mgr: &SessionManager,
    session_id: &str,
    path: &str,
) -> Result<Vec<SftpItem>, SshError> {
    list_directory_with_cancel(mgr, session_id, path, None).await
}

pub async fn list_directory_with_cancel(
    mgr: &SessionManager,
    session_id: &str,
    path: &str,
    cancel: Option<&CancellationToken>,
) -> Result<Vec<SftpItem>, SshError> {
    reject_nul(path, "path")?;
    let fallback = CancellationToken::new();
    let token = cancel.unwrap_or(&fallback);
    // 非 `/` 路径补尾 `/`：对目录软链解引用列出目录项，对普通文件让 `ls` 返回非零退出码而非返回自身一行。
    let ls_target = if path.is_empty() || path == "/" || path.ends_with('/') {
        path.to_string()
    } else {
        format!("{path}/")
    };
    let esc = shell_escape(&ls_target);
    let cmd = format!(
        "ls -lA --time-style=+%s -- {esc} 2>/dev/null || ls -lA -- {esc}",
        esc = esc
    );
    let exec_res = crate::ssh::exec::run_raw_bytes_on_manager(
        mgr,
        session_id,
        &cmd,
        Some(std::time::Duration::from_secs(30)),
        512 * 1024,
        token,
    )
    .await;

    let ls_err = match exec_res {
        Ok(res) => match res.status {
            crate::ssh::exec::ExecTermStatus::Completed => match res.exit_code {
                Some(0) | None if res.exit_signal.is_none() => {
                    // 若 512 KiB 触发截断，丢弃最后一个 '\n' 后的残余半行，防残缺条目混入排序前部。
                    let slice = if res.stdout_truncated {
                        match res.stdout.iter().rposition(|&b| b == b'\n') {
                            Some(pos) => &res.stdout[..pos],
                            None => &[][..],
                        }
                    } else {
                        &res.stdout[..]
                    };
                    let out = String::from_utf8_lossy(slice);
                    return Ok(parse_ls_output(&out, path));
                }
                Some(code) => {
                    let detail = res.stderr.trim();
                    let msg = if detail.is_empty() {
                        format!("remote command exited with code {code}")
                    } else {
                        format!("remote command exited with code {code}: {detail}")
                    };
                    SshError::Sftp(msg)
                }
                None => SshError::Sftp(format!(
                    "remote command killed by signal {}",
                    res.exit_signal.unwrap_or_default()
                )),
            },
            crate::ssh::exec::ExecTermStatus::ExecFailed => {
                SshError::ChannelOpenFailed("remote server rejected exec request".into())
            }
            crate::ssh::exec::ExecTermStatus::Cancelled => return Err(SshError::Cancelled),
            crate::ssh::exec::ExecTermStatus::TimedOut => {
                return Err(SshError::TimedOut {
                    partial: String::new(),
                });
            }
            crate::ssh::exec::ExecTermStatus::ConnectionLost => return Err(SshError::ChannelClosed),
        },
        Err(e) => e,
    };

    if is_exec_unavailable_or_missing_ls(&ls_err) {
        list_directory_via_sftp(mgr, session_id, path, token).await
    } else {
        Err(ls_err)
    }
}

async fn list_directory_via_sftp(
    mgr: &SessionManager,
    session_id: &str,
    path: &str,
    cancel: &CancellationToken,
) -> Result<Vec<SftpItem>, SshError> {
    let sftp = crate::ssh::sftp_transfer::open_sftp_with_cancel(mgr, session_id, cancel).await?;
    let entries = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(SshError::Cancelled),
        res = tokio::time::timeout(
            std::time::Duration::from_secs(READ_TIMEOUT_SECS),
            sftp.read_dir(path),
        ) => {
            res.map_err(|_| SshError::Io("sftp read_dir timed out".into()))?
               .map_err(|e| SshError::Sftp(e.to_string()))?
        }
    };
    let base = if path.ends_with('/') {
        path.to_string()
    } else {
        format!("{path}/")
    };
    let mut items = Vec::new();
    for entry in entries {
        let name = entry.file_name();
        if name == "." || name == ".." || name.is_empty() {
            continue;
        }
        let attrs = entry.metadata();
        let kind = match classify_sftp_attrs(&attrs) {
            SftpFileKind::Dir => "dir",
            SftpFileKind::Symlink => "link",
            _ => "file",
        };
        let perms = attrs.permissions.map(format_unix_perms).unwrap_or_default();
        let owner = attrs
            .user
            .clone()
            .or_else(|| attrs.uid.map(|u| u.to_string()))
            .unwrap_or_default();
        let group = attrs
            .group
            .clone()
            .or_else(|| attrs.gid.map(|g| g.to_string()))
            .unwrap_or_default();
        items.push(SftpItem {
            path: format!("{base}{name}"),
            name,
            kind: kind.to_string(),
            size: if kind == "dir" {
                0
            } else {
                attrs.size.unwrap_or(0)
            },
            modified: attrs.mtime.map(|m| m as u64).unwrap_or(0),
            permissions: perms,
            owner,
            group,
        });
    }
    items.sort_by(|a, b| {
        let a_dir = a.kind == "dir";
        let b_dir = b.kind == "dir";
        b_dir
            .cmp(&a_dir)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
    Ok(items)
}

/// 解析为绝对路径（地址栏展示用）。`.` → 家目录。
pub async fn realpath(
    mgr: &SessionManager,
    session_id: &str,
    path: &str,
) -> Result<String, SshError> {
    reject_nul(path, "path")?;
    let esc = shell_escape(path);
    let cmd = format!(
        "cd -- {esc} 2>/dev/null && pwd || readlink -f -- {esc} 2>/dev/null || echo {esc}",
        esc = esc
    );
    let out = exec(mgr, session_id, &cmd).await?;
    let resolved = out.lines().next().unwrap_or("").trim().to_string();
    Ok(if resolved.is_empty() {
        path.to_string()
    } else {
        resolved
    })
}

/// 在会话上跑一条不检退出码的探测命令。
async fn exec(mgr: &SessionManager, session_id: &str, cmd: &str) -> Result<String, SshError> {
    exec_cancellable(mgr, session_id, cmd, None).await
}

async fn exec_cancellable(
    mgr: &SessionManager,
    session_id: &str,
    cmd: &str,
    cancel: Option<&AtomicBool>,
) -> Result<String, SshError> {
    let sess = mgr
        .get_cancellable(session_id, cancel)
        .await
        .ok_or_else(|| {
            if cancel.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
                SshError::Cancelled
            } else {
                SshError::NotFound(session_id.to_string())
            }
        })?;
    crate::ssh::exec::run_on_session_cancellable(&sess, cmd, None, cancel).await
}

/// 严格校验退出码与 `Failure` 的 exec 封装：供所有变更/探测命令使用，杜绝静默假成功。
pub(crate) async fn exec_checked(
    mgr: &SessionManager,
    session_id: &str,
    cmd: &str,
) -> Result<String, SshError> {
    let res = crate::ssh::exec::run_checked_on_manager(mgr, session_id, cmd, None).await?;
    Ok(res.stdout)
}

async fn exec_checked_with_cancel(
    mgr: &SessionManager,
    session_id: &str,
    cmd: &str,
    cancel: &Arc<AtomicBool>,
) -> Result<String, SshError> {
    let (token, guard) = bridge_cancel_arc(cancel);
    let res = crate::ssh::exec::run_checked_on_manager(mgr, session_id, cmd, Some(&token)).await;
    guard.abort();
    Ok(res?.stdout)
}

/// 短暂持锁打开一个 exec channel（流式传输用，随后释放锁，channel 独立运行）。
async fn open_exec_channel_cancellable(
    mgr: &SessionManager,
    session_id: &str,
    cmd: &str,
    cancel: Option<&AtomicBool>,
) -> Result<Channel<Msg>, SshError> {
    let sess = mgr
        .get_cancellable(session_id, cancel)
        .await
        .ok_or_else(|| {
            if cancel.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
                SshError::Cancelled
            } else {
                SshError::NotFound(session_id.to_string())
            }
        })?;
    let channel = {
        let guard = sess.lock().await;
        crate::ssh::exec::open_session_channel_bounded(&guard.handle).await?
    };
    if let Err(e) = channel.exec(true, cmd.to_string()).await {
        let _ = channel.close().await;
        return Err(SshError::Sftp(e.to_string()));
    }
    Ok(channel)
}

// ─── 流式传输 ────────────────────────────────────────────────────────────────

/// 上传（exec + base64 回退流）：本地文件 → 远端 `base64 -d > path`，48KiB 原始块流式 base64。
/// 返回 `Ok(true)` 表示被取消，`Ok(false)` 表示正常完成。
///
/// `on_progress(done)` 在起始（0）、每跨 `PROGRESS_STEP` 字节、末尾（total）各回调一次，
/// 与 SFTP 引擎的回调约定一致；调用方负责把字节进度转成事件（见 `progress_sink_emitter`）。
pub async fn upload_stream<F>(
    mut channel: Channel<Msg>,
    local_path: &str,
    total_bytes: u64,
    cancel: Arc<AtomicBool>,
    mut on_progress: F,
) -> Result<bool, SshError>
where
    F: FnMut(u64),
{
    use tokio::io::AsyncReadExt;

    on_progress(0);

    let mut file = match tokio::fs::File::open(local_path).await {
        Ok(f) => f,
        Err(e) => {
            let _ = channel.close().await;
            return Err(SshError::Io(e.to_string()));
        }
    };

    let mut buf = vec![0u8; CHUNK];
    let mut sent: u64 = 0;
    let mut last_emit: u64 = 0;
    loop {
        if cancel.load(Ordering::Relaxed) {
            let _ = channel.eof().await;
            let _ = channel.close().await;
            return Ok(true);
        }
        // 尽量填满 CHUNK（除最后一块外保证为 48KiB 的整块 → base64 无中段填充）。
        let mut filled = 0;
        while filled < CHUNK {
            let n = match file.read(&mut buf[filled..]).await {
                Ok(n) => n,
                Err(e) => {
                    let _ = channel.close().await;
                    return Err(SshError::Io(e.to_string()));
                }
            };
            if n == 0 {
                break;
            }
            filled += n;
        }
        if filled == 0 {
            break;
        }
        let mut b64 = base64::engine::general_purpose::STANDARD.encode(&buf[..filled]);
        b64.push('\n');
        if let Err(e) = channel.data(b64.as_bytes()).await {
            let _ = channel.close().await;
            return Err(SshError::Sftp(e.to_string()));
        }
        sent += filled as u64;
        if sent - last_emit >= PROGRESS_STEP || filled < CHUNK {
            last_emit = sent;
            on_progress(sent);
        }
        if filled < CHUNK {
            break;
        }
    }

    if let Err(e) = channel.eof().await {
        let _ = channel.close().await;
        return Err(SshError::Sftp(e.to_string()));
    }
    wait_exit(&mut channel).await?;
    on_progress(total_bytes);
    Ok(false)
}

/// 下载（exec + base64 回退流）：远端 `base64 path` → 本地文件，按完整 base64 行解码写入。
/// 返回 `Ok(true)` 表示被取消，`Ok(false)` 表示正常完成。
///
/// `on_progress(done)` 约定同 [`upload_stream`]：起始 0、每跨 `PROGRESS_STEP`、末尾各回调一次。
/// 下载侧总字节数由远端流自然界定（读到 EOF 即止），无需传入 `total`。
pub async fn download_stream<F>(
    channel: Channel<Msg>,
    local_path: &str,
    cancel: Arc<AtomicBool>,
    on_progress: F,
) -> Result<bool, SshError>
where
    F: FnMut(u64),
{
    let outcome = download_stream_with_outcome(channel, local_path, cancel, on_progress).await?;
    Ok(outcome.cancelled)
}

pub async fn download_stream_with_outcome<F>(
    mut channel: Channel<Msg>,
    local_path: &str,
    cancel: Arc<AtomicBool>,
    mut on_progress: F,
) -> Result<DownloadOutcome, SshError>
where
    F: FnMut(u64),
{
    use tokio::io::AsyncWriteExt;

    on_progress(0);

    let mut file = match tokio::fs::File::create(local_path).await {
        Ok(f) => f,
        Err(e) => {
            let _ = channel.close().await;
            return Err(SshError::Io(e.to_string()));
        }
    };

    let mut b64_buf = String::new();
    let mut written: u64 = 0;
    let mut last_emit: u64 = 0;
    let mut stderr = String::new();
    let mut exit_code: Option<u32> = None;
    let mut got_eof = false;
    let mut got_exit = false;
    let mut stream_dropped = false;

    let res: Result<bool, SshError> = async {
        loop {
            if cancel.load(Ordering::Relaxed) {
                let _ = channel.close().await;
                return Ok(true);
            }
            // 500ms 超时轮询，使取消即使在数据停滞时也能及时响应。
            let msg = match tokio::time::timeout(
                std::time::Duration::from_millis(500),
                channel.wait(),
            )
            .await
            {
                Ok(m) => m,
                Err(_) => continue,
            };
            match msg {
                Some(ChannelMsg::Data { ref data }) => {
                    b64_buf.push_str(&String::from_utf8_lossy(data));
                    while let Some(nl) = b64_buf.find('\n') {
                        let line: String = b64_buf[..nl]
                            .chars()
                            .filter(|c| !c.is_whitespace())
                            .collect();
                        b64_buf = b64_buf[nl + 1..].to_string();
                        if line.is_empty() {
                            continue;
                        }
                        let decoded = base64::engine::general_purpose::STANDARD
                            .decode(&line)
                            .map_err(|e| SshError::Sftp(e.to_string()))?;
                        file.write_all(&decoded)
                            .await
                            .map_err(|e| SshError::Io(e.to_string()))?;
                        written += decoded.len() as u64;
                    }
                    if written - last_emit >= PROGRESS_STEP {
                        last_emit = written;
                        on_progress(written);
                    }
                }
                Some(ChannelMsg::ExtendedData { ref data, .. }) => {
                    stderr.push_str(&String::from_utf8_lossy(data));
                }
                Some(ChannelMsg::Failure) => {
                    let _ = channel.close().await;
                    return Err(SshError::Sftp("remote server rejected download exec".into()));
                }
                Some(ChannelMsg::Eof) => {
                    got_eof = true;
                    if got_exit {
                        break;
                    }
                }
                Some(ChannelMsg::ExitStatus { exit_status }) => {
                    exit_code = Some(exit_status);
                    got_exit = true;
                    if got_eof {
                        break;
                    }
                }
                Some(ChannelMsg::Close) => break,
                None => {
                    stream_dropped = true;
                    break;
                }
                _ => {}
            }
        }

        if let Some(code) = exit_code {
            if code != 0 {
                let msg = stderr.trim();
                return Err(SshError::Sftp(if msg.is_empty() {
                    format!("remote download exited with code {code}")
                } else {
                    msg.to_string()
                }));
            }
        } else if !got_eof || stream_dropped {
            // 中途异常断流且未收到 ExitStatus/正常 Close：绝不提交截断损坏的半成品！
            return Err(SshError::ChannelClosed);
        }

        // 解码尾部残余。
        let tail: String = b64_buf.chars().filter(|c| !c.is_whitespace()).collect();
        if !tail.is_empty() {
            let decoded = base64::engine::general_purpose::STANDARD
                .decode(&tail)
                .map_err(|e| SshError::Sftp(e.to_string()))?;
            file.write_all(&decoded)
                .await
                .map_err(|e| SshError::Io(e.to_string()))?;
            written += decoded.len() as u64;
        }
        file.flush()
            .await
            .map_err(|e| SshError::Io(e.to_string()))?;
        Ok(false)
    }
    .await;

    drop(file);
    match res {
        Ok(true) => {
            let _ = tokio::fs::remove_file(local_path).await;
            Ok(DownloadOutcome {
                cancelled: true,
                bytes_written: 0,
            })
        }
        Ok(false) => {
            on_progress(written);
            Ok(DownloadOutcome {
                cancelled: false,
                bytes_written: written,
            })
        }
        Err(e) => {
            let _ = channel.close().await;
            let _ = tokio::fs::remove_file(local_path).await;
            Err(e)
        }
    }
}

// ─── 命令层分发：先试 SFTP 子系统，失败回退 exec + base64 ───────────────────

/// 上传分发（带单次 `tmp_path` 跨重试复用 + 软链/只读父目录/SFTP-only 安全降级）：
/// 返回 `Ok((cancelled, atomic))`。
#[allow(clippy::too_many_arguments)]
async fn upload_once(
    mgr: &SessionManager,
    sink: &Arc<dyn EventSink>,
    session_id: &str,
    local_path: &str,
    remote_path: &str,
    tmp_path: &str,
    total_bytes: u64,
    filename: &str,
    transfer_id: &str,
    cancel: Arc<AtomicBool>,
) -> Result<(bool, bool), SshError> {
    match crate::ssh::sftp_transfer::open_sftp_cancellable(
        mgr,
        session_id,
        Some(cancel.as_ref()),
    )
    .await
    {
        Ok(sftp) => {
            let sftp = Arc::new(sftp);
            let (target_existed, is_symlink, orig_mode) =
                match sftp.symlink_metadata(remote_path).await {
                    Ok(attrs) => {
                        let kind = classify_sftp_attrs(&attrs);
                        if kind == SftpFileKind::Dir {
                            return Err(SshError::Sftp(format!(
                                "remote path is a directory: {remote_path}"
                            )));
                        }
                        let mode = attrs.permissions.map(|p| p & 0o777);
                        (true, kind == SftpFileKind::Symlink, mode)
                    }
                    Err(_) => (false, false, None),
                };

            // 软链不走 mv -f（否则会破坏软链本身），改为原地覆写且严禁失败删原文件。
            if is_symlink {
                let on_progress = progress_sink_emitter(sink, transfer_id, filename, total_bytes);
                let cancelled = if total_bytes == 0 {
                    use russh_sftp::protocol::OpenFlags;
                    use tokio::io::AsyncWriteExt;
                    let mut f = sftp
                        .open_with_flags(
                            remote_path,
                            OpenFlags::CREATE | OpenFlags::TRUNCATE | OpenFlags::WRITE,
                        )
                        .await
                        .map_err(|e| SshError::Sftp(e.to_string()))?;
                    f.shutdown()
                        .await
                        .map_err(|e| SshError::Sftp(e.to_string()))?;
                    on_progress(0);
                    false
                } else {
                    crate::ssh::sftp_transfer::upload_dispatch_with_options(
                        sftp,
                        local_path,
                        remote_path,
                        total_bytes,
                        cancel,
                        false,
                        on_progress,
                    )
                    .await?
                };
                return Ok((cancelled, false));
            }

            // 非软链：先向 tmp_path 写入，再尝试原子提交。
            // 严禁对 ENOSPC / 取消 / 本地 I/O 错误 / 中段写入失败降级原地 TRUNCATE 原文件！
            // 仅允许在「父目录不可写无法创建 tmp_path」或「SFTP-only 覆写无 exec 跑 mv -f」时降级原地写。
            enum TmpStageOutcome {
                Cancelled,
                CommittedAtomic,
                FallbackInPlace,
            }

            let stage: Result<TmpStageOutcome, SshError> = async {
                if cancel.load(Ordering::Relaxed) {
                    return Ok(TmpStageOutcome::Cancelled);
                }

                // 阶段 A：预先验证能否在目标父目录创建 tmp_path（只有此处因权限被拒才允许降级原地写）。
                if total_bytes == 0 {
                    use russh_sftp::protocol::OpenFlags;
                    use tokio::io::AsyncWriteExt;
                    let on_progress = progress_sink_emitter(sink, transfer_id, filename, total_bytes);
                    match sftp
                        .open_with_flags(
                            tmp_path,
                            OpenFlags::CREATE | OpenFlags::TRUNCATE | OpenFlags::WRITE,
                        )
                        .await
                    {
                        Ok(mut f) => {
                            f.shutdown()
                                .await
                                .map_err(|e| SshError::Sftp(e.to_string()))?;
                            on_progress(0);
                        }
                        Err(e) => {
                            let err = SshError::Sftp(e.to_string());
                            if target_existed && is_sftp_permission_or_create_denied(&err) {
                                return Ok(TmpStageOutcome::FallbackInPlace);
                            }
                            return Err(err);
                        }
                    }
                } else {
                    // 先轻量探测 tmp_path 创建权限；若父目录只读/无权创建立即识别并安全降级原地写，
                    // 一旦创建成功进入数据流写，后续任何 ENOSPC / I/O 错误绝不降级清零原文件！
                    use russh_sftp::protocol::OpenFlags;
                    use tokio::io::AsyncWriteExt;
                    match sftp
                        .open_with_flags(
                            tmp_path,
                            OpenFlags::CREATE | OpenFlags::TRUNCATE | OpenFlags::WRITE,
                        )
                        .await
                    {
                        Ok(mut f) => {
                            let _ = f.shutdown().await;
                        }
                        Err(e) => {
                            let err = SshError::Sftp(e.to_string());
                            if target_existed && is_sftp_permission_or_create_denied(&err) {
                                return Ok(TmpStageOutcome::FallbackInPlace);
                            }
                            return Err(err);
                        }
                    }
                    let on_progress = progress_sink_emitter(sink, transfer_id, filename, total_bytes);
                    let cancelled = crate::ssh::sftp_transfer::upload_dispatch_with_options(
                        sftp.clone(),
                        local_path,
                        tmp_path,
                        total_bytes,
                        cancel.clone(),
                        false, // 跨重试保留 tmp 槽位；由外层终态/不可重试路径清理
                        on_progress,
                    )
                    .await?;
                    if cancelled {
                        let _ = sftp.remove_file(tmp_path).await;
                        return Ok(TmpStageOutcome::Cancelled);
                    }
                }

                if cancel.load(Ordering::Relaxed) {
                    let _ = sftp.remove_file(tmp_path).await;
                    return Ok(TmpStageOutcome::Cancelled);
                }

                if let Some(m) = orig_mode {
                    // best-effort 还原原有权限（兼容禁 setstat 的 SFTP 服务端）。
                    let _ = sftp.set_metadata(tmp_path, empty_attrs_with_mode(m)).await;
                }

                // 阶段 B：原子替换提交。
                if !target_existed && sftp.rename(tmp_path, remote_path).await.is_ok() {
                    return Ok(TmpStageOutcome::CommittedAtomic);
                }
                let mv = format!(
                    "mv -f -- {} {}",
                    shell_escape(tmp_path),
                    shell_escape(remote_path)
                );
                match exec_checked_with_cancel(mgr, session_id, &mv, &cancel).await {
                    Ok(_) => Ok(TmpStageOutcome::CommittedAtomic),
                    Err(SshError::Cancelled) => {
                        let _ = sftp.remove_file(tmp_path).await;
                        Ok(TmpStageOutcome::Cancelled)
                    }
                    Err(err) if is_exec_unavailable_or_missing_ls(&err) => {
                        // SFTP-only 覆写场景无 exec 跑 mv -f：清理 tmp 后降级原地覆写。
                        let _ = sftp.remove_file(tmp_path).await;
                        Ok(TmpStageOutcome::FallbackInPlace)
                    }
                    Err(err) => {
                        if !retryable_transfer_error(&err) {
                            let _ = sftp.remove_file(tmp_path).await;
                        }
                        Err(err)
                    }
                }
            }
            .await;

            match stage? {
                TmpStageOutcome::Cancelled => return Ok((true, true)),
                TmpStageOutcome::CommittedAtomic => return Ok((false, true)),
                TmpStageOutcome::FallbackInPlace => {}
            }

            if cancel.load(Ordering::Relaxed) {
                return Ok((true, false));
            }

            // 降级原地覆写：remove_on_failure = !target_existed，严禁删除已有原文件。
            let on_progress = progress_sink_emitter(sink, transfer_id, filename, total_bytes);
            let cancelled = if total_bytes == 0 {
                use russh_sftp::protocol::OpenFlags;
                use tokio::io::AsyncWriteExt;
                let mut f = sftp
                    .open_with_flags(
                        remote_path,
                        OpenFlags::CREATE | OpenFlags::TRUNCATE | OpenFlags::WRITE,
                    )
                    .await
                    .map_err(|e| SshError::Sftp(e.to_string()))?;
                f.shutdown()
                    .await
                    .map_err(|e| SshError::Sftp(e.to_string()))?;
                on_progress(0);
                false
            } else {
                crate::ssh::sftp_transfer::upload_dispatch_with_options(
                    sftp,
                    local_path,
                    remote_path,
                    total_bytes,
                    cancel,
                    !target_existed,
                    on_progress,
                )
                .await
                .map_err(|e| {
                    if target_existed {
                        SshError::Sftp(format!(
                            "{e} (non-atomic in-place fallback; original file was preserved from deletion but may be partially overwritten)"
                        ))
                    } else {
                        e
                    }
                })?
            };
            Ok((cancelled, false))
        }
        Err(e) if !is_sftp_subsystem_unavailable(&e) => Err(e),
        // 子系统不可用：回退到 exec + base64 写 tmp 再 mv -f 原子替换。
        Err(_) => {
            if total_bytes == 0 {
                let cmd = format!(": > {}", shell_escape(tmp_path));
                exec_checked_with_cancel(mgr, session_id, &cmd, &cancel).await?;
                let mv = format!(
                    "mv -f -- {} {}",
                    shell_escape(tmp_path),
                    shell_escape(remote_path)
                );
                if let Err(e) = exec_checked_with_cancel(mgr, session_id, &mv, &cancel).await {
                    let _ = exec_checked(
                        mgr,
                        session_id,
                        &format!("rm -f -- {}", shell_escape(tmp_path)),
                    )
                    .await;
                    return Err(e);
                }
                let on_progress = progress_sink_emitter(sink, transfer_id, filename, 0);
                on_progress(0);
                return Ok((false, true));
            }
            let cmd = format!("base64 -d > {}", shell_escape(tmp_path));
            let channel = open_exec_channel_cancellable(
                mgr,
                session_id,
                &cmd,
                Some(cancel.as_ref()),
            )
            .await?;
            let on_progress = progress_sink_emitter(sink, transfer_id, filename, total_bytes);
            let cancelled =
                upload_stream(channel, local_path, total_bytes, cancel.clone(), on_progress).await?;
            if cancelled {
                let _ = exec_checked(
                    mgr,
                    session_id,
                    &format!("rm -f -- {}", shell_escape(tmp_path)),
                )
                .await;
                return Ok((true, true));
            }
            let mv = format!(
                "mv -f -- {} {}",
                shell_escape(tmp_path),
                shell_escape(remote_path)
            );
            if let Err(e) = exec_checked_with_cancel(mgr, session_id, &mv, &cancel).await {
                let _ = exec_checked(
                    mgr,
                    session_id,
                    &format!("rm -f -- {}", shell_escape(tmp_path)),
                )
                .await;
                return Err(e);
            }
            Ok((false, true))
        }
    }
}

/// 探测远端下载目标：优先 SFTP `metadata` 检验存在/非目录/非特殊文件（保留 `Option<u64>` 大小）；
/// 无 SFTP 时用 POSIX `test -f <esc> && test -r <esc>` 严格校验存在可读（无 `--`）。
async fn probe_remote_download_target(
    mgr: &SessionManager,
    session_id: &str,
    remote_path: &str,
    cancel: &Arc<AtomicBool>,
) -> Result<Option<u64>, SshError> {
    reject_nul(remote_path, "remotePath")?;
    match crate::ssh::sftp_transfer::open_sftp_cancellable(
        mgr,
        session_id,
        Some(cancel.as_ref()),
    )
    .await
    {
        Ok(sftp) => {
            let attrs = sftp.metadata(remote_path).await.map_err(|e| {
                SshError::Sftp(format!("cannot access remote path '{remote_path}': {e}"))
            })?;
            match classify_sftp_attrs(&attrs) {
                SftpFileKind::Dir => {
                    return Err(SshError::Sftp(format!(
                        "remote path is a directory, not a file: {remote_path}"
                    )));
                }
                SftpFileKind::Other => {
                    return Err(SshError::Sftp(format!(
                        "remote path is not a regular file: {remote_path}"
                    )));
                }
                SftpFileKind::Regular | SftpFileKind::Symlink | SftpFileKind::Unknown => {}
            }
            Ok(attrs.size)
        }
        Err(SshError::NotFound(id)) => Err(SshError::NotFound(id)),
        Err(SshError::Cancelled) => Err(SshError::Cancelled),
        Err(_) => {
            let esc = shell_escape(remote_path);
            // POSIX `test -f <esc> && test -r <esc>`（不加 `--`：POSIX `test` 不支持 `--`）。
            let check_cmd = format!("test -f {esc} && test -r {esc}");
            exec_checked_with_cancel(mgr, session_id, &check_cmd, cancel)
                .await
                .map_err(|_| {
                    SshError::Sftp(format!(
                        "remote file does not exist or is not readable: {remote_path}"
                    ))
                })?;
            let stat_cmd = format!("stat -c%s {esc} 2>/dev/null || stat -f%z {esc} 2>/dev/null");
            let size_out = exec_cancellable(mgr, session_id, &stat_cmd, Some(cancel.as_ref()))
                .await
                .unwrap_or_default();
            Ok(size_out.trim().parse::<u64>().ok())
        }
    }
}

/// 下载分发（支持 `size_hint: Option<u64>` 与 POSIX `base64 < <esc>` 全平台回退）。
#[allow(clippy::too_many_arguments)]
async fn download_once(
    mgr: &SessionManager,
    sink: &Arc<dyn EventSink>,
    session_id: &str,
    remote_path: &str,
    local_part_path: &str,
    size_hint: Option<u64>,
    filename: &str,
    transfer_id: &str,
    cancel: Arc<AtomicBool>,
) -> Result<DownloadOutcome, SshError> {
    let progress_total = size_hint.unwrap_or(0);
    match crate::ssh::sftp_transfer::open_sftp_cancellable(
        mgr,
        session_id,
        Some(cancel.as_ref()),
    )
    .await
    {
        Ok(sftp) => {
            let on_progress = progress_sink_emitter(sink, transfer_id, filename, progress_total);
            crate::ssh::sftp_transfer::download_dispatch_with_outcome(
                Arc::new(sftp),
                remote_path,
                local_part_path,
                size_hint,
                cancel,
                on_progress,
            )
            .await
        }
        Err(e) if !is_sftp_subsystem_unavailable(&e) => Err(e),
        Err(_) => {
            // 全平台 POSIX 重定向 `base64 < <esc>`：无选项注入且兼容 Linux/macOS/BusyBox。
            let cmd = format!("base64 < {}", shell_escape(remote_path));
            let channel = open_exec_channel_cancellable(
                mgr,
                session_id,
                &cmd,
                Some(cancel.as_ref()),
            )
            .await?;
            let on_progress = progress_sink_emitter(sink, transfer_id, filename, progress_total);
            download_stream_with_outcome(channel, local_part_path, cancel, on_progress).await
        }
    }
}

fn transfer_retry_backoff(attempt: u32) -> std::time::Duration {
    std::time::Duration::from_secs((1u64 << attempt.min(5)).min(30))
}

fn retryable_transfer_error(error: &SshError) -> bool {
    match error {
        SshError::HostUnreachable(_) | SshError::ChannelClosed | SshError::TimedOut { .. } => true,
        SshError::Io(message) | SshError::Sftp(message) => {
            let message = message.to_ascii_lowercase();
            [
                "timeout",
                "timed out",
                "channel closed",
                "connection closed",
                "connection reset",
                "connection aborted",
                "not connected",
                "broken pipe",
                "unexpected eof",
                "early eof",
                "channel eof",
                "elapsed",
                "disconnected",
                "disconnect",
                "send failed",
                "senderror",
            ]
            .iter()
            .any(|needle| message.contains(needle))
        }
        _ => false,
    }
}

async fn wait_cancel(cancel: &AtomicBool) {
    while !cancel.load(Ordering::Relaxed) {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
}

async fn retry_delay_or_cancel(delay: std::time::Duration, cancel: &AtomicBool) -> bool {
    tokio::select! {
        _ = tokio::time::sleep(delay) => false,
        _ = wait_cancel(cancel) => true,
    }
}

async fn mirror_cancel(source: Arc<AtomicBool>, target: Arc<AtomicBool>) {
    wait_cancel(source.as_ref()).await;
    target.store(true, Ordering::Relaxed);
}

/// 一次物理传输失败时复用同一 `tmp_path` 重试；没有总时长上限。
/// 返回 `Ok((cancelled, atomic))`。
#[allow(clippy::too_many_arguments)]
async fn upload_dispatch_or_fallback(
    mgr: &SessionManager,
    sink: &Arc<dyn EventSink>,
    session_id: &str,
    local_path: &str,
    remote_path: &str,
    total_bytes: u64,
    filename: &str,
    transfer_id: &str,
    cancel: Arc<AtomicBool>,
) -> Result<(bool, bool), SshError> {
    // 跨重试只生成一次临时文件名，断线重连后覆写同一临时文件，杜绝 GB 级孤儿 .tmp 残留。
    let tmp_path = random_tmp_path(remote_path);
    let mut attempt = 0u32;
    loop {
        if cancel.load(Ordering::Relaxed) {
            cleanup_remote_tmp(mgr, session_id, &tmp_path).await;
            return Ok((true, true));
        }
        let attempt_cancel = Arc::new(AtomicBool::new(false));
        let mirror = tokio::spawn(mirror_cancel(cancel.clone(), attempt_cancel.clone()));
        let result = upload_once(
            mgr,
            sink,
            session_id,
            local_path,
            remote_path,
            &tmp_path,
            total_bytes,
            filename,
            transfer_id,
            attempt_cancel,
        )
        .await;
        mirror.abort();

        if cancel.load(Ordering::Relaxed) {
            cleanup_remote_tmp(mgr, session_id, &tmp_path).await;
            return Ok((true, true));
        }
        match result {
            Ok((false, atomic)) => return Ok((false, atomic)),
            Ok((true, _)) => {}
            Err(error) => {
                let retry = retryable_transfer_error(&error)
                    || mgr.is_reconnecting_or_closed(session_id).await;
                if !retry {
                    cleanup_remote_tmp(mgr, session_id, &tmp_path).await;
                    return Err(error);
                }
            }
        }

        let delay = transfer_retry_backoff(attempt);
        attempt = attempt.saturating_add(1);
        if retry_delay_or_cancel(delay, cancel.as_ref()).await {
            cleanup_remote_tmp(mgr, session_id, &tmp_path).await;
            return Ok((true, true));
        }
    }
}

/// 清理远端残留 `.tmp` 临时文件（严格非阻塞重连 + 3s 短超时）：
/// 若当前会话已断开或正处于 `Reconnecting`，直接跳过，绝不让取消上传永久挂起在重连循环里。
async fn cleanup_remote_tmp(mgr: &SessionManager, session_id: &str, tmp_path: &str) {
    let Some(snap) = mgr.session_snapshot(session_id) else {
        return;
    };
    if snap.health != crate::ssh::manager::SessionHealth::Connected {
        return;
    }
    let cancel = CancellationToken::new();
    let cancel_bg = cancel.clone();
    let res = tokio::time::timeout(std::time::Duration::from_secs(3), async {
        if let Ok(sftp) =
            crate::ssh::sftp_transfer::open_sftp_with_cancel(mgr, session_id, &cancel).await
        {
            let _ = sftp.remove_file(tmp_path).await;
        } else {
            // 无 SFTP 子系统（如 ESXi ash）时回退 exec `rm -f --` 清理残留 `.tmp`。
            let _ = crate::ssh::exec::run_checked_on_manager(
                mgr,
                session_id,
                &format!("rm -f -- {}", shell_escape(tmp_path)),
                Some(&cancel),
            )
            .await;
        }
    })
    .await;
    if res.is_err() {
        cancel_bg.cancel();
    }
}

#[allow(clippy::too_many_arguments)]
async fn download_dispatch_or_fallback(
    mgr: &SessionManager,
    sink: &Arc<dyn EventSink>,
    session_id: &str,
    remote_path: &str,
    local_path: &str,
    size_hint: Option<u64>,
    filename: &str,
    transfer_id: &str,
    cancel: Arc<AtomicBool>,
) -> Result<DownloadOutcome, SshError> {
    let part_path = random_local_part_path(local_path);
    let mut attempt = 0u32;
    loop {
        if cancel.load(Ordering::Relaxed) {
            let _ = tokio::fs::remove_file(&part_path).await;
            return Ok(DownloadOutcome {
                cancelled: true,
                bytes_written: 0,
            });
        }
        let attempt_cancel = Arc::new(AtomicBool::new(false));
        let mirror = tokio::spawn(mirror_cancel(cancel.clone(), attempt_cancel.clone()));
        let result = download_once(
            mgr,
            sink,
            session_id,
            remote_path,
            &part_path,
            size_hint,
            filename,
            transfer_id,
            attempt_cancel,
        )
        .await;
        mirror.abort();

        if cancel.load(Ordering::Relaxed) {
            let _ = tokio::fs::remove_file(&part_path).await;
            return Ok(DownloadOutcome {
                cancelled: true,
                bytes_written: 0,
            });
        }
        match result {
            Ok(outcome) if !outcome.cancelled => {
                // 本地先落同目录 .part，全部写完后原子重命名提交，失败绝不破坏已有本地文件。
                if let Err(e) = tokio::fs::rename(&part_path, local_path).await {
                    let _ = tokio::fs::remove_file(&part_path).await;
                    return Err(SshError::Io(e.to_string()));
                }
                return Ok(outcome);
            }
            Ok(_) => {}
            Err(error) => {
                let _ = tokio::fs::remove_file(&part_path).await;
                let retry = retryable_transfer_error(&error)
                    || mgr.is_reconnecting_or_closed(session_id).await;
                if !retry {
                    return Err(error);
                }
            }
        }

        let delay = transfer_retry_backoff(attempt);
        attempt = attempt.saturating_add(1);
        if retry_delay_or_cancel(delay, cancel.as_ref()).await {
            let _ = tokio::fs::remove_file(&part_path).await;
            return Ok(DownloadOutcome {
                cancelled: true,
                bytes_written: 0,
            });
        }
    }
}

/// 构造一个把 SFTP 引擎的字节进度回调转成 `transfer-progress-{id}` 事件的闭包。
/// 满足 `upload_dispatch`/`download_dispatch` 要求的 `Fn(u64) + Send + Sync + 'static`。
/// 走 transport-agnostic 的 [`EventSink`]：桌面端传 `TauriSink`（`emit` 即 `app.emit`，事件载荷
/// 字节级一致），server 端传 no-op sink（P3a 不发，P3b 接 WS hub）。
fn progress_sink_emitter(
    sink: &Arc<dyn EventSink>,
    transfer_id: &str,
    filename: &str,
    total: u64,
) -> impl Fn(u64) + Send + Sync + 'static {
    let sink = sink.clone();
    let transfer_id = transfer_id.to_string();
    let filename = filename.to_string();
    move |done| {
        let percent = if total > 0 {
            (done as f64 / total as f64 * 100.0).min(100.0)
        } else {
            100.0
        };
        sink.emit(
            &format!("transfer-progress-{}", transfer_id),
            serde_json::to_value(TransferProgress {
                id: transfer_id.clone(),
                filename: filename.clone(),
                bytes_transferred: done,
                total_bytes: total,
                percent,
            })
            .unwrap_or_default(),
        );
    }
}

// ─── 阻塞式传输（供 MCP 等非 UI 调用方：等待完成、不发进度事件）─────────────

/// 上传本地文件到远端，等待完成后返回字节数。复用流式上传核心。
pub async fn upload_blocking(
    mgr: &SessionManager,
    session_id: &str,
    local_path: &str,
    remote_path: &str,
    sink: &Arc<dyn EventSink>,
) -> Result<u64, SshError> {
    let cancel = Arc::new(AtomicBool::new(false));
    upload_blocking_cancellable(mgr, session_id, local_path, remote_path, sink, cancel).await
}

pub async fn upload_blocking_cancellable(
    mgr: &SessionManager,
    session_id: &str,
    local_path: &str,
    remote_path: &str,
    sink: &Arc<dyn EventSink>,
    cancel: Arc<AtomicBool>,
) -> Result<u64, SshError> {
    Ok(upload_blocking_with_outcome(mgr, session_id, local_path, remote_path, sink, cancel)
        .await?
        .bytes_written)
}

pub async fn upload_blocking_with_outcome(
    mgr: &SessionManager,
    session_id: &str,
    local_path: &str,
    remote_path: &str,
    sink: &Arc<dyn EventSink>,
    cancel: Arc<AtomicBool>,
) -> Result<UploadOutcome, SshError> {
    reject_nul(local_path, "localPath")?;
    reject_nul(remote_path, "remotePath")?;
    if remote_path.trim().is_empty() || remote_path.ends_with('/') {
        return Err(SshError::Sftp(format!(
            "remotePath must be a file path, not a directory: '{remote_path}'"
        )));
    }
    let transfer_id = next_transfer_id();
    mgr.register_transfer(transfer_id.clone(), cancel.clone()).await;
    let result = async {
        let meta = tokio::fs::metadata(local_path)
            .await
            .map_err(|e| SshError::Io(e.to_string()))?;
        if meta.is_dir() {
            return Err(SshError::Io(format!(
                "localPath is a directory, not a file: '{local_path}'"
            )));
        }
        let total_bytes = meta.len();
        let filename = basename(local_path);
        let (cancelled, atomic) = upload_dispatch_or_fallback(
            mgr,
            sink,
            session_id,
            local_path,
            remote_path,
            total_bytes,
            &filename,
            &transfer_id,
            cancel.clone(),
        )
        .await?;
        if cancelled {
            return Err(SshError::Cancelled);
        }
        Ok(UploadOutcome {
            bytes_written: total_bytes,
            atomic,
        })
    }
    .await;
    mgr.unregister_transfer(&transfer_id).await;
    result
}

/// 下载远端文件到本地，等待完成后返回字节数。复用流式下载核心。
pub async fn download_blocking(
    mgr: &SessionManager,
    session_id: &str,
    remote_path: &str,
    local_path: &str,
    sink: &Arc<dyn EventSink>,
) -> Result<u64, SshError> {
    let cancel = Arc::new(AtomicBool::new(false));
    download_blocking_cancellable(mgr, session_id, remote_path, local_path, sink, cancel).await
}

pub async fn download_blocking_cancellable(
    mgr: &SessionManager,
    session_id: &str,
    remote_path: &str,
    local_path: &str,
    sink: &Arc<dyn EventSink>,
    cancel: Arc<AtomicBool>,
) -> Result<u64, SshError> {
    reject_nul(remote_path, "remotePath")?;
    reject_nul(local_path, "localPath")?;
    let transfer_id = next_transfer_id();
    mgr.register_transfer(transfer_id.clone(), cancel.clone()).await;
    let result = async {
        let size_hint =
            probe_remote_download_target(mgr, session_id, remote_path, &cancel).await?;
        let filename = basename(remote_path);
        let outcome = download_dispatch_or_fallback(
            mgr,
            sink,
            session_id,
            remote_path,
            local_path,
            size_hint,
            &filename,
            &transfer_id,
            cancel.clone(),
        )
        .await?;
        if outcome.cancelled {
            return Err(SshError::Cancelled);
        }
        Ok(outcome.bytes_written)
    }
    .await;
    mgr.unregister_transfer(&transfer_id).await;
    result
}

/// 等待远端命令结束并校验退出码（上传用）。
async fn wait_exit(channel: &mut Channel<Msg>) -> Result<(), SshError> {
    let mut stderr = String::new();
    let mut exit: Option<u32> = None;
    let mut got_eof = false;
    let mut got_exit = false;
    let mut stream_dropped = false;
    loop {
        match channel.wait().await {
            Some(ChannelMsg::ExtendedData { ref data, .. }) => {
                stderr.push_str(&String::from_utf8_lossy(data));
            }
            Some(ChannelMsg::Failure) => {
                let _ = channel.close().await;
                return Err(SshError::Sftp("remote server rejected upload exec".into()));
            }
            Some(ChannelMsg::Eof) => {
                got_eof = true;
                if got_exit {
                    break;
                }
            }
            Some(ChannelMsg::ExitStatus { exit_status }) => {
                exit = Some(exit_status);
                got_exit = true;
                if got_eof {
                    break;
                }
            }
            Some(ChannelMsg::Close) => break,
            None => {
                stream_dropped = true;
                break;
            }
            _ => {}
        }
    }
    if let Some(code) = exit {
        if code != 0 {
            let msg = stderr.trim();
            return Err(SshError::Sftp(if msg.is_empty() {
                format!("远端命令退出码 {}", code)
            } else {
                msg.to_string()
            }));
        }
    } else if !got_eof || stream_dropped {
        return Err(SshError::ChannelClosed);
    }
    Ok(())
}

// ─── Tauri 命令 ──────────────────────────────────────────────────────────────

/// 列出远端目录。
#[tauri::command]
pub async fn sftp_list(
    session_id: String,
    path: String,
    mgr: tauri::State<'_, std::sync::Arc<SessionManager>>,
) -> Result<Vec<SftpItem>, SshError> {
    list_directory(&mgr, &session_id, &path).await
}

/// 解析绝对路径（地址栏初始化 / 校验用）。
#[tauri::command]
pub async fn sftp_realpath(
    session_id: String,
    path: String,
    mgr: tauri::State<'_, std::sync::Arc<SessionManager>>,
) -> Result<String, SshError> {
    realpath(&mgr, &session_id, &path).await
}

/// 上传：立即返回 transfer_id，后台流式传输，进度经 `transfer-progress-{id}`、
/// 完成经 `transfer-complete-{id}`、出错经 `transfer-error-{id}` 事件发出。
#[tauri::command]
pub async fn sftp_upload<R: tauri::Runtime>(
    session_id: String,
    local_path: String,
    remote_path: String,
    app: tauri::AppHandle<R>,
    mgr: tauri::State<'_, std::sync::Arc<SessionManager>>,
) -> Result<String, SshError> {
    let total_bytes = tokio::fs::metadata(&local_path)
        .await
        .map_err(|e| SshError::Io(e.to_string()))?
        .len();
    let filename = basename(&local_path);

    let id = next_transfer_id();

    spawn_sftp_upload(
        app,
        Arc::clone(mgr.inner()),
        id.clone(),
        session_id,
        local_path,
        remote_path,
        total_bytes,
        filename,
    )
    .await;
    Ok(id)
}

#[allow(clippy::too_many_arguments)]
async fn spawn_sftp_upload<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    mgr: Arc<SessionManager>,
    id: String,
    session_id: String,
    local_path: String,
    remote_path: String,
    total_bytes: u64,
    filename: String,
) {
    let cancel = Arc::new(AtomicBool::new(false));
    mgr.register_transfer(id.clone(), cancel.clone()).await;

    tauri::async_runtime::spawn(async move {
        // TauriSink::emit == app.emit, so `transfer-progress-{id}` + payload are byte-identical.
        let sink: Arc<dyn EventSink> = Arc::new(crate::events::TauriSink(app.clone()));
        let result = upload_dispatch_or_fallback(
            &mgr,
            &sink,
            &session_id,
            &local_path,
            &remote_path,
            total_bytes,
            &filename,
            &id,
            cancel,
        )
        .await
        .map(|(cancelled, _atomic)| cancelled);
        mgr.unregister_transfer(&id).await;
        dispatch_outcome(&app, &id, result);
    });
}

/// 下载：立即返回 transfer_id，后台流式传输（事件同上传）。
#[tauri::command]
pub async fn sftp_download<R: tauri::Runtime>(
    session_id: String,
    remote_path: String,
    local_path: String,
    app: tauri::AppHandle<R>,
    mgr: tauri::State<'_, std::sync::Arc<SessionManager>>,
) -> Result<String, SshError> {
    reject_nul(&remote_path, "remotePath")?;
    reject_nul(&local_path, "localPath")?;
    let filename = basename(&remote_path);
    let id = next_transfer_id();
    let probe_cancel = Arc::new(AtomicBool::new(false));
    let size_hint =
        probe_remote_download_target(&mgr, &session_id, &remote_path, &probe_cancel).await?;

    spawn_sftp_download(
        app,
        Arc::clone(mgr.inner()),
        id.clone(),
        session_id,
        remote_path,
        local_path,
        size_hint,
        filename,
    )
    .await;
    Ok(id)
}

#[allow(clippy::too_many_arguments)]
async fn spawn_sftp_download<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    mgr: Arc<SessionManager>,
    id: String,
    session_id: String,
    remote_path: String,
    local_path: String,
    size_hint: Option<u64>,
    filename: String,
) {
    let cancel = Arc::new(AtomicBool::new(false));
    mgr.register_transfer(id.clone(), cancel.clone()).await;

    tauri::async_runtime::spawn(async move {
        // TauriSink::emit == app.emit, so `transfer-progress-{id}` + payload are byte-identical.
        let sink: Arc<dyn EventSink> = Arc::new(crate::events::TauriSink(app.clone()));
        let result = download_dispatch_or_fallback(
            &mgr,
            &sink,
            &session_id,
            &remote_path,
            &local_path,
            size_hint,
            &filename,
            &id,
            cancel,
        )
        .await
        .map(|o| o.cancelled);
        mgr.unregister_transfer(&id).await;
        dispatch_outcome(&app, &id, result);
    });
}

/// 根据传输结果发出对应的终态事件：完成 / 取消 / 出错。
fn dispatch_outcome<R: tauri::Runtime>(app: &tauri::AppHandle<R>, tid: &str, result: Result<bool, SshError>) {
    match result {
        Ok(false) => {
            let _ = app.emit(&format!("transfer-complete-{}", tid), ());
        }
        Ok(true) => {
            let _ = app.emit(&format!("transfer-cancelled-{}", tid), ());
        }
        Err(e) => {
            let _ = app.emit(&format!("transfer-error-{}", tid), e.to_string());
        }
    }
}

/// 取消一个进行中的传输（置取消标志；流循环会尽快停止）。
#[tauri::command]
pub async fn sftp_transfer_cancel(
    transfer_id: String,
    mgr: tauri::State<'_, std::sync::Arc<SessionManager>>,
) -> Result<(), SshError> {
    mgr.cancel_transfer(&transfer_id).await;
    Ok(())
}

/// 新建远端目录。
#[tauri::command]
pub async fn sftp_mkdir(
    session_id: String,
    path: String,
    mgr: tauri::State<'_, std::sync::Arc<SessionManager>>,
) -> Result<(), SshError> {
    sftp_mkdir_core(&mgr, &session_id, &path).await
}

pub async fn sftp_mkdir_core(
    mgr: &SessionManager,
    session_id: &str,
    path: &str,
) -> Result<(), SshError> {
    reject_nul(path, "path")?;
    // `--` stops a path beginning with `-` from being parsed as an option (shell_escape blocks
    // shell injection but not option injection).
    exec_checked(
        mgr,
        session_id,
        &format!("mkdir -p -- {}", shell_escape(path)),
    )
    .await?;
    Ok(())
}

/// Reject catastrophic delete targets — even within the user's own (shared, Phase-1) session, the
/// HTTP file API must not let `/`, `.`, `~`, or a top-level system dir be `rm -rf`'d.
fn is_dangerous_delete_path(path: &str) -> bool {
    let p = path.trim().trim_end_matches('/');
    matches!(
        p,
        "" | "/"
            | "."
            | ".."
            | "~"
            | "~/*"
            | "/root"
            | "/home"
            | "/etc"
            | "/usr"
            | "/var"
            | "/bin"
            | "/sbin"
            | "/lib"
            | "/lib64"
            | "/boot"
            | "/dev"
            | "/proc"
            | "/sys"
            | "/opt"
    ) || p == "~"
        || path.trim() == "~/"
}

/// 重命名/移动。
#[tauri::command]
pub async fn sftp_rename(
    session_id: String,
    from: String,
    to: String,
    mgr: tauri::State<'_, std::sync::Arc<SessionManager>>,
) -> Result<(), SshError> {
    sftp_rename_core(&mgr, &session_id, &from, &to).await
}

pub async fn sftp_rename_core(
    mgr: &SessionManager,
    session_id: &str,
    from: &str,
    to: &str,
) -> Result<(), SshError> {
    reject_nul(from, "from")?;
    reject_nul(to, "to")?;
    exec_checked(
        mgr,
        session_id,
        &format!("mv -- {} {}", shell_escape(from), shell_escape(to)),
    )
    .await?;
    Ok(())
}

/// 删除文件或目录（递归）。
#[tauri::command]
pub async fn sftp_delete(
    session_id: String,
    path: String,
    is_dir: bool,
    mgr: tauri::State<'_, std::sync::Arc<SessionManager>>,
) -> Result<(), SshError> {
    let _ = is_dir; // rm -rf 同时适用文件与目录；保留参数兼容前端签名。
    sftp_delete_core(&mgr, &session_id, &path).await
}

pub async fn sftp_delete_core(
    mgr: &SessionManager,
    session_id: &str,
    path: &str,
) -> Result<(), SshError> {
    reject_nul(path, "path")?;
    if is_dangerous_delete_path(path) {
        return Err(SshError::Io(format!("拒绝删除危险路径: {path}")));
    }
    exec_checked(
        mgr,
        session_id,
        &format!("rm -rf -- {}", shell_escape(path)),
    )
    .await?;
    Ok(())
}

/// 新建空文件。
#[tauri::command]
pub async fn sftp_touch(
    session_id: String,
    path: String,
    mgr: tauri::State<'_, std::sync::Arc<SessionManager>>,
) -> Result<(), SshError> {
    sftp_touch_core(&mgr, &session_id, &path).await
}

pub async fn sftp_touch_core(
    mgr: &SessionManager,
    session_id: &str,
    path: &str,
) -> Result<(), SshError> {
    reject_nul(path, "path")?;
    exec_checked(mgr, session_id, &format!("touch -- {}", shell_escape(path))).await?;
    Ok(())
}

/// 读取远端文件内容到内存（在线编辑）。内容传输走 SFTP 子系统；
/// 返回大小 / 修改时间 / 权限位用于保存时的冲突检测与权限还原。
///
/// - `max_bytes` 缺省取 [`EDIT_MAX_BYTES`]；超限只读取前 `max_bytes` 字节并置 `truncated`。
/// - 前 8KiB 含 NUL 字节即判定二进制，`content` 留空、`is_binary = true`，前端引导走下载。
#[tauri::command]
pub async fn sftp_read_file(
    session_id: String,
    path: String,
    max_bytes: Option<u64>,
    mgr: tauri::State<'_, std::sync::Arc<SessionManager>>,
) -> Result<RemoteFileContent, SshError> {
    sftp_read_file_core(&mgr, session_id, path, max_bytes).await
}

pub async fn sftp_read_file_core(
    mgr: &SessionManager,
    session_id: String,
    path: String,
    max_bytes: Option<u64>,
) -> Result<RemoteFileContent, SshError> {
    use russh_sftp::protocol::OpenFlags;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let limit = max_bytes.unwrap_or(EDIT_MAX_BYTES);
    let sftp = crate::ssh::sftp_transfer::open_sftp(mgr, &session_id).await?;

    let attrs = sftp
        .metadata(path.as_str())
        .await
        .map_err(|e| SshError::Sftp(e.to_string()))?;
    let size = attrs.size.unwrap_or(0);
    let modified = attrs.mtime.map(|m| m as i64);
    let mode = attrs.permissions.map(|p| p & 0o7777);

    // 读取至多 limit+1 字节以判断是否截断。
    let mut remote = sftp
        .open_with_flags(path.as_str(), OpenFlags::READ)
        .await
        .map_err(|e| SshError::Sftp(e.to_string()))?;
    let cap = limit.saturating_add(1) as usize;
    let mut buf: Vec<u8> = Vec::new();
    let mut chunk = vec![0u8; EDIT_RW_CHUNK];
    loop {
        let n = remote
            .read(&mut chunk)
            .await
            .map_err(|e| SshError::Sftp(e.to_string()))?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
        if buf.len() >= cap {
            break;
        }
    }
    let _ = remote.shutdown().await;

    let truncated = buf.len() as u64 > limit;
    if truncated {
        buf.truncate(limit as usize);
    }

    // 二进制判定：前 8KiB 含 NUL 字节即视为二进制（git 同款启发，对截断鲁棒）。
    let probe_len = buf.len().min(8192);
    let is_binary = buf[..probe_len].contains(&0);

    Ok(RemoteFileContent {
        content: if is_binary {
            String::new()
        } else {
            String::from_utf8_lossy(&buf).into_owned()
        },
        is_binary,
        size,
        modified,
        mode,
        truncated,
    })
}

/// 写回远端文件内容（在线编辑保存）。
///
/// 1. 冲突检测：`base_modified` 与远端当前 mtime 不一致 → 返回 [`SshError::Conflict`]，前端弹冲突提示。
/// 2. 原子写：先写临时文件 `<path>.catio.tmp`（SFTP），再 `mv -f` 覆盖目标
///    （SFTP v3 rename 不保证可覆盖已存在文件，故走 exec mv，与 mkdir/rename 同一架构）。
/// 3. 还原权限位（临时文件以默认权限创建）。
/// 4. 返回新的 mtime，作为下次保存的冲突检测基准。
#[tauri::command]
pub async fn sftp_write_file(
    session_id: String,
    path: String,
    content: String,
    base_modified: Option<i64>,
    mode: Option<u32>,
    mgr: tauri::State<'_, std::sync::Arc<SessionManager>>,
) -> Result<i64, SshError> {
    sftp_write_file_core(&mgr, session_id, path, content, base_modified, mode).await
}

pub async fn sftp_write_file_core(
    mgr: &SessionManager,
    session_id: String,
    path: String,
    content: String,
    base_modified: Option<i64>,
    mode: Option<u32>,
) -> Result<i64, SshError> {
    sftp_write_file_strict(mgr, &session_id, &path, &content, base_modified, None, mode).await
}

/// 带完整安全护栏的原子远端写（供 UI 与 MCP `write_remote_file`/`edit_remote_file` 共用）：
/// - 拒 `\0`、尾部 `/`、目录与特殊文件；软链先 `canonicalize` 解析真实目标（保活软链，拒悬空软链）；
/// - 传入 `base_modified` 但目标不存在时严格返回 `SshError::Conflict`；支持附加 `base_size` 联合防秒级 mtime 碰撞；
/// - 临时文件随机命名，一步以 `0600` 创建并写入，再按显式 `mode` 或继承原权限 `0o777` 还原权限后 `exec_checked("mv -f -- ...")` 原子替换。
pub async fn sftp_write_file_strict(
    mgr: &SessionManager,
    session_id: &str,
    path: &str,
    content: &str,
    base_modified: Option<i64>,
    base_size: Option<u64>,
    mode: Option<u32>,
) -> Result<i64, SshError> {
    let cancel = CancellationToken::new();
    sftp_write_file_strict_with_cancel(
        mgr,
        session_id,
        path,
        content,
        base_modified,
        base_size,
        mode,
        &cancel,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub async fn sftp_write_file_strict_with_cancel(
    mgr: &SessionManager,
    session_id: &str,
    path: &str,
    content: &str,
    base_modified: Option<i64>,
    base_size: Option<u64>,
    mode: Option<u32>,
    cancel: &CancellationToken,
) -> Result<i64, SshError> {
    use russh_sftp::protocol::OpenFlags;
    use tokio::io::AsyncWriteExt;

    reject_nul(path, "path")?;
    if path.trim().is_empty() || path.ends_with('/') {
        return Err(SshError::Sftp(format!(
            "path must be a file path, not a directory: '{path}'"
        )));
    }
    if cancel.is_cancelled() {
        return Err(SshError::Cancelled);
    }

    let sftp = crate::ssh::sftp_transfer::open_sftp_with_cancel(mgr, session_id, cancel).await?;

    // 1. 探测目标类型、软链解析、冲突校验与原权限继承。
    //    仅把精确的 `StatusCode::NoSuchFile` 视为文件不存在，绝不将 PermissionDenied/超时误判为 Conflict 或新建！
    let mut target_path = path.to_string();
    let mut inherited_mode: Option<u32> = None;
    match sftp.symlink_metadata(path).await {
        Ok(attrs) => {
            let kind = classify_sftp_attrs(&attrs);
            match kind {
                SftpFileKind::Dir => {
                    return Err(SshError::Sftp(format!("remote path is a directory: {path}")));
                }
                SftpFileKind::Other => {
                    return Err(SshError::Sftp(format!(
                        "remote path is a special file and cannot be overwritten: {path}"
                    )));
                }
                SftpFileKind::Symlink => {
                    // 解析软链真实目标（拒悬空软链），在真实目标同目录做原子替换，不销毁软链本身。
                    target_path = sftp.canonicalize(path).await.map_err(|e| {
                        SshError::Sftp(format!("cannot resolve symlink '{path}': {e}"))
                    })?;
                    let real_attrs = sftp.metadata(target_path.as_str()).await.map_err(|e| {
                        SshError::Sftp(format!("dangling or unreadable symlink target '{path}': {e}"))
                    })?;
                    if matches!(
                        classify_sftp_attrs(&real_attrs),
                        SftpFileKind::Dir | SftpFileKind::Other
                    ) {
                        return Err(SshError::Sftp(format!(
                            "symlink target is not a regular file: {path}"
                        )));
                    }
                    if let Some(base) = base_modified {
                        if real_attrs.mtime.map(|m| m as i64) != Some(base) {
                            return Err(SshError::Conflict);
                        }
                    }
                    if let Some(sz) = base_size {
                        if real_attrs.size != Some(sz) {
                            return Err(SshError::Conflict);
                        }
                    }
                    inherited_mode = real_attrs.permissions.map(|p| p & 0o777);
                }
                SftpFileKind::Regular | SftpFileKind::Unknown => {
                    if let Some(base) = base_modified {
                        if attrs.mtime.map(|m| m as i64) != Some(base) {
                            return Err(SshError::Conflict);
                        }
                    }
                    if let Some(sz) = base_size {
                        if attrs.size != Some(sz) {
                            return Err(SshError::Conflict);
                        }
                    }
                    inherited_mode = attrs.permissions.map(|p| p & 0o777);
                }
            }
        }
        Err(e) if is_sftp_no_such_file(&e) => {
            // 传入 expectedMtime 但目标文件确实不存在 → 严格报冲突而非静默新建。
            if base_modified.is_some() || base_size.is_some() {
                return Err(SshError::Conflict);
            }
        }
        Err(e) => {
            return Err(SshError::Sftp(format!("cannot stat '{path}': {e}")));
        }
    }

    if cancel.is_cancelled() {
        return Err(SshError::Cancelled);
    }

    // 2. 一步以 0600 创建并写入随机临时文件（防止敏感文件在落盘瞬间世界可读）。
    let tmp = random_tmp_path(&target_path);
    let write_res: Result<(), SshError> = async {
        let mut f = sftp
            .open_with_flags_and_attributes(
                tmp.as_str(),
                OpenFlags::CREATE | OpenFlags::EXCLUDE | OpenFlags::WRITE,
                empty_attrs_with_mode(0o600),
            )
            .await
            .map_err(|e| SshError::Sftp(e.to_string()))?;
        let _ = f.set_metadata(empty_attrs_with_mode(0o600)).await;
        f.write_all(content.as_bytes())
            .await
            .map_err(|e| SshError::Sftp(e.to_string()))?;
        f.shutdown()
            .await
            .map_err(|e| SshError::Sftp(e.to_string()))?;
        Ok(())
    }
    .await;
    if let Err(e) = write_res {
        let _ = sftp.remove_file(tmp.as_str()).await;
        return Err(e);
    }

    // 3. 设目标权限位（显式 mode 优先，否则继承原文件 mode & 0o777）。
    let effective_mode = mode.map(|m| m & 0o777).or(inherited_mode);
    if let Some(m) = effective_mode {
        if sftp.set_metadata(tmp.as_str(), empty_attrs_with_mode(m)).await.is_err() {
            // macOS BSD `chmod` 不支持模式之后的 `--`；为相对路径加 `./` 前缀全平台防 `-` 选项注入。
            let safe_tmp = if tmp.starts_with('/') || tmp.starts_with("./") {
                tmp.clone()
            } else {
                format!("./{tmp}")
            };
            let _ = crate::ssh::exec::run_checked_on_manager(
                mgr,
                session_id,
                &format!("chmod {:o} {}", m, shell_escape(&safe_tmp)),
                Some(cancel),
            )
            .await;
        }
    }

    // 4. 原子替换目标（strict run_checked_on_manager + 透传取消）；失败必清理临时文件。
    let mv = format!("mv -f -- {} {}", shell_escape(&tmp), shell_escape(&target_path));
    if let Err(e) = crate::ssh::exec::run_checked_on_manager(mgr, session_id, &mv, Some(cancel)).await
    {
        // 目标尚不存在且非取消时允许回退纯 SFTP rename（兼容 SFTP-only 新建文件）。
        if !matches!(e, SshError::Cancelled)
            && inherited_mode.is_none()
            && sftp.rename(tmp.as_str(), target_path.as_str()).await.is_ok()
        {
            // ok
        } else {
            let _ = sftp.remove_file(tmp.as_str()).await;
            return Err(e);
        }
    }

    // 5. 返回新 mtime。
    let attrs = sftp
        .metadata(target_path.as_str())
        .await
        .map_err(|e| SshError::Sftp(e.to_string()))?;
    Ok(attrs.mtime.map(|m| m as i64).unwrap_or(0))
}

// ─── Web 端字节级读写（download / upload HTTP 端点用）─────────────────────────

/// 单次下载/上传字节上限(512 MiB)。Phase-1 全量缓冲,封顶以防 OOM。
pub const MAX_TRANSFER_BYTES: usize = 512 * 1024 * 1024;
/// 单次 SFTP 读阻塞超时:防 FIFO/特殊文件(/dev/zero、某些 /proc)读操作永久挂起 server task。
const READ_TIMEOUT_SECS: u64 = 30;

/// 把远端文件读入内存(web 下载端点用)。带上限 + 每次读超时:超过 [`MAX_TRANSFER_BYTES`] 即拒绝
/// (防超大文件/`/dev/zero` 之类的 OOM),单次读阻塞超时即报错(防 FIFO/特殊文件挂起)。
pub async fn read_remote_bytes(
    mgr: &SessionManager,
    session_id: &str,
    path: &str,
) -> Result<Vec<u8>, SshError> {
    use russh_sftp::protocol::OpenFlags;
    use std::time::Duration;
    use tokio::io::AsyncReadExt;
    let sftp = crate::ssh::sftp_transfer::open_sftp(mgr, session_id).await?;
    let mut remote = sftp
        .open_with_flags(path, OpenFlags::READ)
        .await
        .map_err(|e| SshError::Sftp(e.to_string()))?;
    let mut buf = Vec::new();
    let mut chunk = vec![0u8; 64 * 1024];
    loop {
        let n = tokio::time::timeout(
            Duration::from_secs(READ_TIMEOUT_SECS),
            remote.read(&mut chunk),
        )
        .await
        .map_err(|_| SshError::Io("下载读取超时(可能是特殊文件)".into()))?
        .map_err(|e| SshError::Sftp(e.to_string()))?;
        if n == 0 {
            break;
        }
        if buf.len() + n > MAX_TRANSFER_BYTES {
            return Err(SshError::Io("文件超出下载上限(512 MiB)".into()));
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    Ok(buf)
}

/// 把字节原子写入远端文件(web 上传端点用)。先写临时文件 `<path>.catio.upload.tmp`(SFTP),
/// 再 `mv -f` 覆盖目标——与在线编辑保存同语义,避免上传中断把已有文件截断/写半截。
pub async fn write_remote_bytes(
    mgr: &SessionManager,
    session_id: &str,
    path: &str,
    bytes: &[u8],
) -> Result<(), SshError> {
    use russh_sftp::protocol::OpenFlags;
    use tokio::io::AsyncWriteExt;
    if bytes.len() > MAX_TRANSFER_BYTES {
        return Err(SshError::Io("文件超出上传上限(512 MiB)".into()));
    }
    let sftp = crate::ssh::sftp_transfer::open_sftp(mgr, session_id).await?;
    let tmp = random_tmp_path(path);
    {
        let mut f = sftp
            .open_with_flags(
                tmp.as_str(),
                OpenFlags::CREATE | OpenFlags::TRUNCATE | OpenFlags::WRITE,
            )
            .await
            .map_err(|e| SshError::Sftp(e.to_string()))?;
        if let Err(e) = f.write_all(bytes).await {
            let _ = sftp.remove_file(tmp.as_str()).await;
            return Err(SshError::Sftp(e.to_string()));
        }
        f.shutdown()
            .await
            .map_err(|e| SshError::Sftp(e.to_string()))?;
    }
    let mv = format!("mv -f -- {} {}", shell_escape(&tmp), shell_escape(path));
    if let Err(e) = exec_checked(mgr, session_id, &mv).await {
        let _ = sftp.remove_file(tmp.as_str()).await;
        return Err(e);
    }
    Ok(())
}

/// Stream an upload to the remote file CHUNK BY CHUNK (atomic temp + `mv`), without ever holding
/// the whole file in memory — so multi-GB uploads work and don't OOM the server. No size cap (the
/// remote disk is the bound), matching the desktop SFTP path. Returns the total bytes written.
pub async fn write_remote_stream<S, B>(
    mgr: &SessionManager,
    session_id: &str,
    path: &str,
    mut stream: S,
    max_bytes: Option<u64>,
) -> Result<u64, SshError>
where
    S: futures_util::Stream<Item = Result<B, std::io::Error>> + Unpin,
    B: AsRef<[u8]>,
{
    use futures_util::StreamExt;
    use russh_sftp::protocol::OpenFlags;
    use tokio::io::AsyncWriteExt;
    let sftp = crate::ssh::sftp_transfer::open_sftp(mgr, session_id).await?;
    let tmp = random_tmp_path(path);
    // Stream into the temp file inside an inner scope so the file handle `f` is dropped (closed)
    // before any cleanup remove_file — several SFTP servers refuse to delete a still-open file, and
    // this way EVERY error path (write / stream / shutdown / cap-exceeded) cleans up uniformly.
    let written: Result<u64, SshError> = async {
        let mut f = sftp
            .open_with_flags(
                tmp.as_str(),
                OpenFlags::CREATE | OpenFlags::TRUNCATE | OpenFlags::WRITE,
            )
            .await
            .map_err(|e| SshError::Sftp(e.to_string()))?;
        let mut total: u64 = 0;
        while let Some(item) = stream.next().await {
            let chunk = item.map_err(|e| SshError::Io(e.to_string()))?;
            total += chunk.as_ref().len() as u64;
            if let Some(max) = max_bytes {
                if total > max {
                    return Err(SshError::Io(format!("上传超出服务器上限({max} 字节)")));
                }
            }
            f.write_all(chunk.as_ref())
                .await
                .map_err(|e| SshError::Sftp(e.to_string()))?;
        }
        f.shutdown()
            .await
            .map_err(|e| SshError::Sftp(e.to_string()))?;
        Ok(total)
    }
    .await; // `f` dropped here (scope end), so the temp file is closed before any remove below.
    let total = match written {
        Ok(t) => t,
        Err(e) => {
            let _ = sftp.remove_file(tmp.as_str()).await;
            return Err(e);
        }
    };
    let mv = format!("mv -f -- {} {}", shell_escape(&tmp), shell_escape(path));
    if let Err(e) = exec_checked(mgr, session_id, &mv).await {
        let _ = sftp.remove_file(tmp.as_str()).await;
        return Err(e);
    }
    Ok(total)
}

// ─── MCP 结构化远端文件工具核心（M3：read / edit / write / list_directory）───

pub const MCP_READ_DEFAULT_MAX_BYTES: usize = 64 * 1024;
pub const MCP_READ_HARD_MAX_BYTES: usize = 512 * 1024;
pub const MCP_READ_MIN_MAX_BYTES: usize = 512;
const MCP_READ_LARGE_THRESHOLD: u64 = 2 * 1024 * 1024;
const MCP_READ_STREAM_SCAN_CAP: usize = 16 * 1024 * 1024;
pub const MCP_EDIT_MAX_FILE_BYTES: usize = 2 * 1024 * 1024;
pub const MCP_WRITE_MAX_BYTES: usize = 512 * 1024;
pub const MCP_LIST_DEFAULT_LIMIT: usize = 200;
pub const MCP_LIST_HARD_LIMIT: usize = 1000;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteFileReadResult {
    pub path: String,
    pub content: String,
    pub start_line: u64,
    pub end_line: u64,
    pub bytes_returned: usize,
    pub truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_size: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub modified: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteFileEditResult {
    pub path: String,
    pub changed: bool,
    pub replacements: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub modified: Option<i64>,
    pub bytes: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteFileWriteResult {
    pub path: String,
    pub bytes: u64,
    pub modified: i64,
    pub atomic: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteListDirResult {
    pub path: String,
    pub entries: Vec<SftpItem>,
    pub total_entries: usize,
    pub truncated: bool,
}

fn contains_binary_nul(bytes: &[u8]) -> bool {
    let check_len = bytes.len().min(8 * 1024);
    bytes[..check_len].contains(&0)
}

async fn sftp_read_chunk_bounded(
    file: &mut russh_sftp::client::fs::File,
    buf: &mut [u8],
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<usize, SshError> {
    use tokio::io::AsyncReadExt;
    tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(SshError::Cancelled),
        res = tokio::time::timeout(
            std::time::Duration::from_secs(READ_TIMEOUT_SECS),
            file.read(buf),
        ) => {
            res.map_err(|_| SshError::Io("remote file read timed out (possible FIFO or special file)".into()))?
               .map_err(|e| SshError::Sftp(e.to_string()))
        }
    }
}

/// 构造大文件（>2 MiB）行范围读取的 `LC_ALL=C awk` 命令：
/// - 使用 POSIX stdin 重定向 `< <path>` 而非位置参数，彻底杜绝含 `=` 的文件名（如 `a=b.log`）
///   被 awk 解析为变量赋值而静默返空；
/// - 脚本内部按字节计数，触达 `lim` 后裁剪并**主动 `exit 0`**，避免 `SIGPIPE` 误报错。
fn build_awk_range_cmd(path: &str, start_line: u64, end_line: Option<u64>, limit: usize) -> String {
    let e = end_line.unwrap_or(0);
    format!(
        "LC_ALL=C awk -v s={start_line} -v e={e} -v lim={limit} 'NR < s {{ next }} e > 0 && NR > e {{ exit 0 }} {{ line = $0 ORS; n = length(line); if (tot + n >= lim) {{ rem = lim - tot; if (rem > 0) printf \"%s\", substr(line, 1, rem); exit 0 }} printf \"%s\", line; tot += n }}' < {}",
        shell_escape(path)
    )
}

fn compute_end_line(start_line: u64, content: &str) -> u64 {
    if content.is_empty() {
        return start_line.saturating_sub(1);
    }
    let newlines = content.bytes().filter(|&b| b == b'\n').count() as u64;
    if content.ends_with('\n') {
        start_line + newlines.saturating_sub(1)
    } else {
        start_line + newlines
    }
}

fn find_match_line_numbers(content: &str, needle: &str, max_samples: usize) -> (usize, Vec<usize>) {
    let mut total = 0usize;
    let mut lines = Vec::new();
    let mut line_no = 1usize;
    let mut prev_pos = 0usize;
    let mut search_from = 0usize;

    while let Some(rel) = content[search_from..].find(needle) {
        let abs = search_from + rel;
        line_no += content[prev_pos..abs].bytes().filter(|&b| b == b'\n').count();
        prev_pos = abs;
        total += 1;
        if lines.len() < max_samples {
            lines.push(line_no);
        }
        // 不重叠推进（与 Rust `str::replace` 语义一致）
        search_from = abs + needle.len();
    }
    (total, lines)
}

/// 解析 Unix 权限参数：同时接受整数（如 `420` / `0o644`）或八进制字符串（如 `"0644"` / `"644"`）。
/// 限制为标准权限位 `0..=0o777`（拒绝 setuid/setgid/sticky 位，与落盘生效权限保持严格一致）。
pub fn parse_remote_mode_value(val: &serde_json::Value) -> Result<u32, String> {
    if let Some(n) = val.as_u64() {
        if n > 0o777 {
            return Err(format!("invalid mode {n}: must be <= 0o777 (511); setuid/setgid bits are not permitted"));
        }
        return Ok(n as u32);
    }
    if let Some(s) = val.as_str() {
        let trimmed = s.trim().trim_start_matches("0o").trim_start_matches("0O");
        if trimmed.is_empty() || !trimmed.bytes().all(|b| (b'0'..=b'7').contains(&b)) {
            return Err(format!("invalid octal mode '{s}': expected e.g. '0644' or '0600'"));
        }
        let n = u32::from_str_radix(trimmed, 8)
            .map_err(|_| format!("invalid octal mode '{s}'"))?;
        if n > 0o777 {
            return Err(format!("invalid mode '{s}': must be <= 0777; setuid/setgid bits are not permitted"));
        }
        return Ok(n);
    }
    Err("'mode' must be an octal string (e.g. '0644') or integer".into())
}

/// MCP `read_remote_file`：支持按行范围与字节上限安全读远端文本文件。
pub async fn read_remote_file_mcp(
    mgr: &SessionManager,
    session_id: &str,
    path: &str,
    start_line: Option<u64>,
    end_line: Option<u64>,
    max_bytes: usize,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<RemoteFileReadResult, SshError> {
    use russh_sftp::protocol::OpenFlags;

    reject_nul(path, "path")?;
    if path.trim().is_empty() {
        return Err(SshError::Sftp("'path' must not be empty".into()));
    }
    if let Some(s) = start_line {
        if s < 1 {
            return Err(SshError::Sftp("'startLine' must be >= 1".into()));
        }
    }
    let eff_start = start_line.unwrap_or(1);
    if let Some(e) = end_line {
        if e < eff_start {
            return Err(SshError::Sftp(format!(
                "'endLine' ({e}) must be >= 'startLine' ({eff_start})"
            )));
        }
    }
    let cap = max_bytes.clamp(MCP_READ_MIN_MAX_BYTES, MCP_READ_HARD_MAX_BYTES);

    let sftp = crate::ssh::sftp_transfer::open_sftp_with_cancel(mgr, session_id, cancel).await?;
    let attrs = sftp
        .metadata(path)
        .await
        .map_err(|e| SshError::Sftp(format!("cannot stat '{path}': {e}")))?;
    match classify_sftp_attrs(&attrs) {
        SftpFileKind::Dir => {
            return Err(SshError::Sftp(format!(
                "remote path is a directory, not a file: '{path}' (use list_directory instead)"
            )));
        }
        SftpFileKind::Other => {
            return Err(SshError::Sftp(format!(
                "remote path is a special file (FIFO/socket/device) and cannot be read safely: '{path}'"
            )));
        }
        SftpFileKind::Regular | SftpFileKind::Symlink | SftpFileKind::Unknown => {}
    }

    let total_size = attrs.size;
    let modified = attrs.mtime.map(|m| m as i64);
    let mode = attrs.permissions.map(|p| format!("{:04o}", p & 0o7777));

    // 路径 1：未指定行范围 → 直接 SFTP 读至 `cap + 1`（最快且 100% 兼容 SFTP-only）。
    if start_line.is_none() && end_line.is_none() {
        let mut f = sftp
            .open_with_flags(path, OpenFlags::READ)
            .await
            .map_err(|e| SshError::Sftp(format!("cannot open '{path}': {e}")))?;
        let mut collected = Vec::with_capacity(cap.min(64 * 1024));
        let mut chunk = vec![0u8; 32 * 1024];
        let mut truncated = false;
        while collected.len() <= cap {
            let need = (cap + 1 - collected.len()).min(chunk.len());
            let n = sftp_read_chunk_bounded(&mut f, &mut chunk[..need], cancel).await?;
            if n == 0 {
                break;
            }
            collected.extend_from_slice(&chunk[..n]);
        }
        if contains_binary_nul(&collected) {
            return Err(SshError::Sftp(format!(
                "'{path}' appears to be a binary file (contains NUL bytes); cannot read as text"
            )));
        }
        if collected.len() > cap {
            truncated = true;
            collected.truncate(cap);
            let safe = crate::ssh::exec::utf8_safe_prefix_len(&collected);
            collected.truncate(safe);
        }
        let content = String::from_utf8_lossy(&collected).into_owned();
        let bytes_returned = content.len();
        let end_l = compute_end_line(1, &content);
        return Ok(RemoteFileReadResult {
            path: path.to_string(),
            content,
            start_line: 1,
            end_line: end_l,
            bytes_returned,
            truncated,
            total_size,
            modified,
            mode,
        });
    }

    // 路径 2：指定了行范围，且文件 > 2 MiB → 先 SFTP 采样前 8 KiB 判二进制，再优先有界 awk，
    // 不可用时无缝回退 SFTP 流式行扫描（上限扫 16 MiB）。
    if total_size.is_some_and(|sz| sz > MCP_READ_LARGE_THRESHOLD) {
        let mut probe_f = sftp
            .open_with_flags(path, OpenFlags::READ)
            .await
            .map_err(|e| SshError::Sftp(format!("cannot open '{path}': {e}")))?;
        let mut head = vec![0u8; 8 * 1024];
        let n = sftp_read_chunk_bounded(&mut probe_f, &mut head, cancel).await?;
        if contains_binary_nul(&head[..n]) {
            return Err(SshError::Sftp(format!(
                "'{path}' appears to be a binary file (contains NUL bytes); cannot read as text"
            )));
        }
        drop(probe_f);

        let awk_cmd = build_awk_range_cmd(path, eff_start, end_line, cap + 1);
        // 经 `run_raw_bytes_on_manager` 无损收取至 `cap + 1024` 原始字节（绕过 256 KiB HeadTailBuffer 钳位，
        // 保证 512 KiB 大范围读取绝不被中段篡改）。
        let exec_res = crate::ssh::exec::run_raw_bytes_on_manager(
            mgr,
            session_id,
            &awk_cmd,
            Some(std::time::Duration::from_secs(READ_TIMEOUT_SECS)),
            cap + 1024,
            cancel,
        )
        .await;

        match exec_res {
            Err(SshError::Cancelled) => return Err(SshError::Cancelled),
            Ok(r) if r.status == crate::ssh::exec::ExecTermStatus::Cancelled => {
                return Err(SshError::Cancelled);
            }
            Ok(r) if r.status == crate::ssh::exec::ExecTermStatus::Completed && r.exit_code == Some(0) => {
                let mut bytes = r.stdout;
                let mut truncated = r.stdout_truncated;
                if bytes.len() > cap {
                    truncated = true;
                    bytes.truncate(cap);
                    let safe = crate::ssh::exec::utf8_safe_prefix_len(&bytes);
                    bytes.truncate(safe);
                }
                let content = String::from_utf8_lossy(&bytes).into_owned();
                let bytes_returned = content.len();
                let end_l = compute_end_line(eff_start, &content);
                return Ok(RemoteFileReadResult {
                    path: path.to_string(),
                    content,
                    start_line: eff_start,
                    end_line: end_l,
                    bytes_returned,
                    truncated,
                    total_size,
                    modified,
                    mode,
                });
            }
            _ => {}
        }
    }

    // 路径 3：<= 2 MiB（或 awk 不可用时的安全回退）→ SFTP 流式跳行读取（最多扫 16 MiB）。
    let mut f = sftp
        .open_with_flags(path, OpenFlags::READ)
        .await
        .map_err(|e| SshError::Sftp(format!("cannot open '{path}': {e}")))?;
    let mut chunk = vec![0u8; 32 * 1024];
    let mut collected = Vec::with_capacity(cap.min(64 * 1024));
    let mut scanned = 0usize;
    let mut cur_line = 1u64;
    let mut truncated = false;
    let mut binary_checked_bytes = 0usize;

    'outer: loop {
        let n = sftp_read_chunk_bounded(&mut f, &mut chunk, cancel).await?;
        if n == 0 {
            break;
        }
        // 超过 16 MiB 扫描上限且确实还有后续字节可读时才置 truncated = true（精确处理恰好 16 MiB 边界）。
        if scanned >= MCP_READ_STREAM_SCAN_CAP {
            truncated = true;
            break;
        }
        // 完整检查前 8 KiB 是否含 NUL（不受首块 SFTP read 返回小于 8 KiB 影响）。
        if binary_checked_bytes < 8 * 1024 {
            let check_n = n.min(8 * 1024 - binary_checked_bytes);
            if chunk[..check_n].contains(&0) {
                return Err(SshError::Sftp(format!(
                    "'{path}' appears to be a binary file (contains NUL bytes); cannot read as text"
                )));
            }
            binary_checked_bytes += check_n;
        }

        let allowed = n.min(MCP_READ_STREAM_SCAN_CAP - scanned);
        let mut i = 0usize;
        while i < allowed {
            if let Some(e) = end_line {
                if cur_line > e {
                    break 'outer;
                }
            }
            let b = chunk[i];
            if cur_line >= eff_start {
                if collected.len() >= cap + 1 {
                    truncated = true;
                    break 'outer;
                }
                collected.push(b);
            }
            if b == b'\n' {
                cur_line += 1;
            }
            i += 1;
        }

        scanned += allowed;
        if allowed < n {
            // 当前块自身越过 16 MiB 扫描边界且仍有剩余未扫描字节。
            truncated = true;
            break;
        }
    }

    if collected.len() > cap {
        truncated = true;
        collected.truncate(cap);
        let safe = crate::ssh::exec::utf8_safe_prefix_len(&collected);
        collected.truncate(safe);
    }

    let content = String::from_utf8_lossy(&collected).into_owned();
    let bytes_returned = content.len();
    let end_l = compute_end_line(eff_start, &content);
    Ok(RemoteFileReadResult {
        path: path.to_string(),
        content,
        start_line: eff_start,
        end_line: end_l,
        bytes_returned,
        truncated,
        total_size,
        modified,
        mode,
    })
}

/// MCP `edit_remote_file`：精确子串查找替换，强制严格 UTF-8、2 MiB 硬上限、软链保活与
/// `(mtime, size)` 自动双字段乐观锁，底层复用 `sftp_write_file_strict`。
#[allow(clippy::too_many_arguments)]
pub async fn edit_remote_file_mcp(
    mgr: &SessionManager,
    session_id: &str,
    path: &str,
    old_text: &str,
    new_text: &str,
    expected_mtime: Option<i64>,
    replace_all: bool,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<RemoteFileEditResult, SshError> {
    use russh_sftp::protocol::OpenFlags;

    reject_nul(path, "path")?;
    if path.trim().is_empty() || path.ends_with('/') {
        return Err(SshError::Sftp(format!(
            "path must be a file path, not a directory: '{path}'"
        )));
    }
    if old_text.is_empty() {
        return Err(SshError::Sftp("'oldText' must not be empty".into()));
    }
    if old_text == new_text {
        return Ok(RemoteFileEditResult {
            path: path.to_string(),
            changed: false,
            replacements: 0,
            modified: None,
            bytes: 0,
            hint: Some("oldText and newText are identical; no write performed".into()),
        });
    }

    let sftp = crate::ssh::sftp_transfer::open_sftp_with_cancel(mgr, session_id, cancel).await?;
    let sym_attrs = sftp
        .symlink_metadata(path)
        .await
        .map_err(|e| SshError::Sftp(format!("cannot stat '{path}': {e}")))?;

    let (real_path, attrs) = match classify_sftp_attrs(&sym_attrs) {
        SftpFileKind::Dir => {
            return Err(SshError::Sftp(format!("remote path is a directory: '{path}'")));
        }
        SftpFileKind::Other => {
            return Err(SshError::Sftp(format!(
                "remote path is a special file and cannot be edited: '{path}'"
            )));
        }
        SftpFileKind::Symlink => {
            let resolved = sftp
                .canonicalize(path)
                .await
                .map_err(|e| SshError::Sftp(format!("cannot resolve symlink '{path}': {e}")))?;
            let real_attrs = sftp.metadata(resolved.as_str()).await.map_err(|e| {
                SshError::Sftp(format!("dangling or unreadable symlink target '{path}': {e}"))
            })?;
            if matches!(
                classify_sftp_attrs(&real_attrs),
                SftpFileKind::Dir | SftpFileKind::Other
            ) {
                return Err(SshError::Sftp(format!(
                    "symlink target is not a regular file: '{path}'"
                )));
            }
            (resolved, real_attrs)
        }
        SftpFileKind::Regular | SftpFileKind::Unknown => (path.to_string(), sym_attrs),
    };

    if let Some(sz) = attrs.size {
        if sz > MCP_EDIT_MAX_FILE_BYTES as u64 {
            return Err(SshError::Sftp(format!(
                "file '{path}' is {sz} bytes, exceeding edit_remote_file limit of {MCP_EDIT_MAX_FILE_BYTES} bytes"
            )));
        }
    }

    let orig_mtime = attrs.mtime.map(|m| m as i64);
    let orig_size = attrs.size;
    if let Some(exp) = expected_mtime {
        if orig_mtime != Some(exp) {
            return Err(SshError::Conflict);
        }
    }

    // 流式读取至多 `2 MiB + 1`，防 stat 省略 size 或文件并发增长致 OOM。
    let mut f = sftp
        .open_with_flags(real_path.as_str(), OpenFlags::READ)
        .await
        .map_err(|e| SshError::Sftp(format!("cannot open '{path}': {e}")))?;
    let mut raw = Vec::new();
    let mut chunk = vec![0u8; 64 * 1024];
    loop {
        let n = sftp_read_chunk_bounded(&mut f, &mut chunk, cancel).await?;
        if n == 0 {
            break;
        }
        if raw.len() + n > MCP_EDIT_MAX_FILE_BYTES {
            return Err(SshError::Sftp(format!(
                "file '{path}' exceeds edit_remote_file limit of {MCP_EDIT_MAX_FILE_BYTES} bytes"
            )));
        }
        raw.extend_from_slice(&chunk[..n]);
    }
    drop(f);
    drop(sftp);

    if raw.contains(&0) {
        return Err(SshError::Sftp(format!(
            "'{path}' appears to be a binary file (contains NUL bytes); cannot edit as text"
        )));
    }
    // 强制严格 UTF-8（严禁 `from_utf8_lossy` 静默破坏 GBK/Latin-1 等非 UTF-8 文件）。
    let text = std::str::from_utf8(&raw).map_err(|e| {
        SshError::Sftp(format!(
            "'{path}' is not valid UTF-8 ({e}); refusing to edit to avoid corrupting file encoding"
        ))
    })?;

    let (count, sample_lines) = find_match_line_numbers(text, old_text, 5);
    if count == 0 {
        let crlf_hint = if text.contains("\r\n") && !old_text.contains("\r\n") && old_text.contains('\n') {
            " (hint: remote file uses CRLF '\\r\\n' line endings while oldText uses LF '\\n')"
        } else {
            ""
        };
        return Err(SshError::Sftp(format!(
            "oldText not found in '{path}'{crlf_hint}"
        )));
    }
    if count > 1 && !replace_all {
        let lines_str = sample_lines
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join(", ");
        return Err(SshError::Sftp(format!(
            "oldText matched {count} times in '{path}' (first occurrences at lines: {lines_str}); provide more surrounding context or set replaceAll=true"
        )));
    }

    let (updated, replacements) = if replace_all {
        (text.replace(old_text, new_text), count)
    } else {
        (text.replacen(old_text, new_text, 1), 1)
    };

    // 复用 sftp_write_file_strict_with_cancel，传入自动捕获的 `(orig_mtime, orig_size)` 双字段乐观锁与取消令牌！
    let new_mtime = sftp_write_file_strict_with_cancel(
        mgr,
        session_id,
        path,
        &updated,
        orig_mtime,
        orig_size,
        None,
        cancel,
    )
    .await?;

    Ok(RemoteFileEditResult {
        path: path.to_string(),
        changed: true,
        replacements,
        modified: Some(new_mtime),
        bytes: updated.len() as u64,
        hint: None,
    })
}

/// MCP `write_remote_file`：受控文本写入（≤512 KiB），支持 `createParents`（跳过 `""`/`"/"`）、
/// `expectedMtime` 与显式/继承权限，底层复用 `sftp_write_file_strict_with_cancel`。
#[allow(clippy::too_many_arguments)]
pub async fn write_remote_file_mcp(
    mgr: &SessionManager,
    session_id: &str,
    path: &str,
    content: &str,
    expected_mtime: Option<i64>,
    mode: Option<u32>,
    create_parents: bool,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<RemoteFileWriteResult, SshError> {
    reject_nul(path, "path")?;
    if path.trim().is_empty() || path.ends_with('/') {
        return Err(SshError::Sftp(format!(
            "path must be a file path, not a directory: '{path}'"
        )));
    }
    if content.len() > MCP_WRITE_MAX_BYTES {
        return Err(SshError::Sftp(format!(
            "'content' is {} bytes, exceeding write_remote_file limit of {MCP_WRITE_MAX_BYTES} bytes",
            content.len()
        )));
    }

    // 若同时传了 expectedMtime 与 createParents：先校验冲突再 mkdir，防止预期冲突时留下一串空目录！
    if create_parents && expected_mtime.is_some() {
        let sftp = crate::ssh::sftp_transfer::open_sftp_with_cancel(mgr, session_id, cancel).await?;
        match sftp.metadata(path).await {
            Ok(attrs) if attrs.mtime.map(|m| m as i64) == expected_mtime => {}
            Ok(_) => return Err(SshError::Conflict),
            Err(e) if is_sftp_no_such_file(&e) => return Err(SshError::Conflict),
            Err(e) => return Err(SshError::Sftp(format!("cannot stat '{path}': {e}"))),
        }
    }

    if create_parents {
        if let Some((parent, _)) = path.rsplit_once('/') {
            let parent_trimmed = parent.trim_end_matches('/');
            if !parent_trimmed.is_empty() {
                let cmd = format!("mkdir -p -- {}", shell_escape(parent_trimmed));
                if let Err(e) =
                    crate::ssh::exec::run_checked_on_manager(mgr, session_id, &cmd, Some(cancel))
                        .await
                {
                    // 仅在 exec 被拒时尝试 SFTP 单级 mkdir 兜底
                    if matches!(e, SshError::ChannelOpenFailed(_)) {
                        let sftp =
                            crate::ssh::sftp_transfer::open_sftp_with_cancel(mgr, session_id, cancel)
                                .await?;
                        let _ = sftp.create_dir(parent_trimmed).await;
                    } else {
                        return Err(e);
                    }
                }
            }
        }
    }

    let new_mtime = sftp_write_file_strict_with_cancel(
        mgr,
        session_id,
        path,
        content,
        expected_mtime,
        None,
        mode,
        cancel,
    )
    .await?;

    Ok(RemoteFileWriteResult {
        path: path.to_string(),
        bytes: content.len() as u64,
        modified: new_mtime,
        atomic: true,
    })
}

/// MCP `list_directory`：复用 M1-A 已加固的 `list_directory_with_cancel` 并按 `limit`（默认 200，上限 1000）分页截断。
pub async fn list_directory_mcp(
    mgr: &SessionManager,
    session_id: &str,
    path: &str,
    limit: usize,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<RemoteListDirResult, SshError> {
    reject_nul(path, "path")?;
    if path.trim().is_empty() {
        return Err(SshError::Sftp("'path' must not be empty".into()));
    }
    let cap = limit.clamp(1, MCP_LIST_HARD_LIMIT);
    let mut entries = list_directory_with_cancel(mgr, session_id, path, Some(cancel)).await?;
    let total_entries = entries.len();
    let truncated = total_entries > cap;
    if truncated {
        entries.truncate(cap);
    }
    Ok(RemoteListDirResult {
        path: path.to_string(),
        entries,
        total_entries,
        truncated,
    })
}

// ─── 单元测试（纯函数 parse_ls_output）────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transfer_retry_backoff_is_exponential_and_capped() {
        let seconds = (0..8)
            .map(|attempt| transfer_retry_backoff(attempt).as_secs())
            .collect::<Vec<_>>();
        assert_eq!(seconds, vec![1, 2, 4, 8, 16, 30, 30, 30]);
    }

    #[test]
    fn retries_transport_stalls_but_not_permanent_remote_errors() {
        assert!(retryable_transfer_error(&SshError::Sftp("Elapsed(())".into())));
        assert!(retryable_transfer_error(&SshError::Io("connection reset by peer".into())));
        assert!(!retryable_transfer_error(&SshError::Sftp("permission denied".into())));
        assert!(!retryable_transfer_error(&SshError::NotFound("sess-1".into())));
    }

    #[test]
    fn dangerous_delete_paths_are_rejected() {
        for p in [
            "", "/", ".", "..", "~", "~/", "/home", "/root", "/etc", "/usr/", "/", "  /  ",
        ] {
            assert!(is_dangerous_delete_path(p), "should reject {p:?}");
        }
        // Normal user paths are allowed.
        for p in [
            "/home/alice/notes.txt",
            "/tmp/x",
            "/home/alice/dir",
            "relative/file",
        ] {
            assert!(!is_dangerous_delete_path(p), "should allow {p:?}");
        }
    }

    #[test]
    fn parses_epoch_time_style_with_owner_group() {
        let out = "total 12\n\
            drwxr-xr-x 2 root root 4096 1717800000 .config\n\
            -rw-r--r-- 1 alice users 1536 1717801234 notes.txt\n";
        let items = parse_ls_output(out, "/home/alice");
        assert_eq!(items.len(), 2);
        // 目录在前。
        assert_eq!(items[0].name, ".config");
        assert_eq!(items[0].kind, "dir");
        assert_eq!(items[0].size, 0);
        assert_eq!(items[0].owner, "root");
        assert_eq!(items[0].group, "root");
        assert_eq!(items[0].path, "/home/alice/.config");
        let f = &items[1];
        assert_eq!(f.name, "notes.txt");
        assert_eq!(f.kind, "file");
        assert_eq!(f.size, 1536);
        assert_eq!(f.modified, 1717801234);
        assert_eq!(f.owner, "alice");
        assert_eq!(f.group, "users");
        assert_eq!(f.permissions, "-rw-r--r--");
    }

    #[test]
    fn skips_dot_entries_and_total_line() {
        let out = "total 4\n\
            drwxr-xr-x 5 root root 4096 1717800000 .\n\
            drwxr-xr-x 3 root root 4096 1717800000 ..\n\
            -rw-r--r-- 1 root root 0 1717800000 keep\n";
        let items = parse_ls_output(out, "/x");
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].name, "keep");
    }

    #[test]
    fn handles_symlink_and_spaces_in_name() {
        let out = "lrwxrwxrwx 1 root root 7 1717800000 link -> /tmp/x\n\
            -rw-r--r-- 1 root root 10 1717800000 my file.txt\n";
        let items = parse_ls_output(out, "/x/");
        let link = items.iter().find(|i| i.name == "link").expect("link");
        assert_eq!(link.kind, "link");
        let spaced = items
            .iter()
            .find(|i| i.name == "my file.txt")
            .expect("spaced");
        assert_eq!(spaced.path, "/x/my file.txt");
    }

    #[test]
    fn falls_back_to_standard_ls_without_epoch() {
        // 无 --time-style 的标准格式：月 日 时 在 5/6/7 列，名字从第 9 列起。
        let out = "-rw-r--r-- 1 root root 100 Jun  8 16:08 app.log\n";
        let items = parse_ls_output(out, "/var/log");
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].name, "app.log");
        assert_eq!(items[0].modified, 0);
        assert_eq!(items[0].size, 100);
    }

    #[test]
    fn basename_takes_last_segment() {
        assert_eq!(basename("/a/b/c.txt"), "c.txt");
        assert_eq!(basename("/a/b/"), "b");
        assert_eq!(basename("plain"), "plain");
    }

    #[test]
    fn m3_helpers_parse_mode_locate_match_lines_and_build_safe_awk() {
        assert_eq!(parse_remote_mode_value(&serde_json::json!("0644")).unwrap(), 0o644);
        assert_eq!(parse_remote_mode_value(&serde_json::json!("600")).unwrap(), 0o600);
        assert_eq!(parse_remote_mode_value(&serde_json::json!(0o755)).unwrap(), 0o755);
        assert!(parse_remote_mode_value(&serde_json::json!("0888")).is_err());
        assert!(parse_remote_mode_value(&serde_json::json!("4755")).is_err(), "must reject setuid bits");
        assert!(parse_remote_mode_value(&serde_json::json!(99999)).is_err());

        let doc = "alpha\nfoo\nbeta\nfoo\ngamma\nfoo\nfoo\nfoo\nfoo\n";
        let (total, lines) = find_match_line_numbers(doc, "foo", 5);
        assert_eq!(total, 6);
        assert_eq!(lines, vec![2, 4, 6, 7, 8]);

        assert_eq!(compute_end_line(1, "a\nb\n"), 2);
        assert_eq!(compute_end_line(5, "a\nb"), 6);
        assert_eq!(compute_end_line(1, ""), 0);

        let cmd = build_awk_range_cmd("/tmp/it's=x.log", 10, Some(20), 65537);
        assert!(cmd.starts_with("LC_ALL=C awk -v s=10 -v e=20 -v lim=65537 "));
        assert!(cmd.contains("exit 0"));
        assert!(cmd.contains("< '/tmp/it'\\''s=x.log'"), "must redirect via stdin to prevent awk var=val injection: {cmd}");
    }

    #[tokio::test]
    async fn sftp_upload_and_download_use_registered_arc_session_manager_without_panicking() {
        use tauri::{Listener, Manager};

        // Match lib.rs run(): SessionManager is managed as Arc<SessionManager>, never bare SessionManager.
        // Previously the spawned upload/download tasks called app.state::<SessionManager>(), which
        // panicked and aborted the Windows release app on every non-empty file download (e.g. .key).
        let app = tauri::test::mock_builder()
            .manage(Arc::new(SessionManager::default()))
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .unwrap();
        let mgr_state = app.state::<Arc<SessionManager>>();

        let tmp = tempfile::tempdir().unwrap();
        let upload_src = tmp.path().join("client.key");
        std::fs::write(&upload_src, b"-----BEGIN OPENSSH PRIVATE KEY-----\n").unwrap();

        let up_id = next_transfer_id();
        let (up_tx, up_rx) = tokio::sync::oneshot::channel::<String>();
        let up_tx = std::sync::Mutex::new(Some(up_tx));
        app.listen(format!("transfer-error-{up_id}"), move |ev| {
            if let Some(tx) = up_tx.lock().unwrap().take() {
                let _ = tx.send(ev.payload().to_string());
            }
        });
        spawn_sftp_upload(
            app.handle().clone(),
            Arc::clone(mgr_state.inner()),
            up_id,
            "missing-sess".into(),
            upload_src.to_string_lossy().into_owned(),
            "/tmp/client.key".into(),
            36,
            "client.key".into(),
        )
        .await;
        let up_payload = tokio::time::timeout(std::time::Duration::from_secs(3), up_rx)
            .await
            .expect("spawned upload task must finish instead of panicking")
            .unwrap();
        assert!(up_payload.contains("missing-sess"), "expected NotFound error event, got: {up_payload}");

        // Exercise the exact spawned download task with a pre-registered listener.
        let dl_id = next_transfer_id();
        let (dl_tx, dl_rx) = tokio::sync::oneshot::channel::<String>();
        let dl_tx = std::sync::Mutex::new(Some(dl_tx));
        app.listen(format!("transfer-error-{dl_id}"), move |ev| {
            if let Some(tx) = dl_tx.lock().unwrap().take() {
                let _ = tx.send(ev.payload().to_string());
            }
        });
        let dl_dest = tmp.path().join("downloaded.key");
        spawn_sftp_download(
            app.handle().clone(),
            Arc::clone(mgr_state.inner()),
            dl_id,
            "missing-sess".into(),
            "/etc/ssl/server.key".into(),
            dl_dest.to_string_lossy().into_owned(),
            Some(1024),
            "server.key".into(),
        )
        .await;

        let dl_payload = tokio::time::timeout(std::time::Duration::from_secs(3), dl_rx)
            .await
            .expect("spawned download task must finish instead of panicking")
            .unwrap();
        assert!(dl_payload.contains("missing-sess"), "expected NotFound error event, got: {dl_payload}");

        // Also invoke the Tauri command wrapper directly with the registered State<Arc<SessionManager>>.
        let cmd_id = sftp_upload(
            "missing-sess".into(),
            upload_src.to_string_lossy().into_owned(),
            "/tmp/client2.key".into(),
            app.handle().clone(),
            mgr_state,
        )
        .await
        .unwrap();
        assert!(!cmd_id.is_empty());
    }
}
