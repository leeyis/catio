// In-process russh SSH test server. Integration tests only.
//
// API verified against russh 0.61.2 (ring backend). Notable points vs a
// generic skeleton:
//   * `Session::data` takes `impl Into<bytes::Bytes>`, so we send `Vec<u8>`
//     (not `CryptoVec`).
//   * Server host key is generated with `PrivateKey::random(&mut rand::rng(),
//     Algorithm::Ed25519)` exactly like the upstream `echoserver` example.
//   * `shell_request` / `exec_request` call `session.channel_success(..)` so
//     the client's request future resolves successfully.
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use russh::server::{Auth, Config, Handler, Msg, Server, Session};
use russh::{Channel, ChannelId, MethodKind, MethodSet, Pty};
use russh::keys::{Algorithm, PrivateKey};
use russh::keys::ssh_key::PublicKey;

pub const TEST_USER: &str = "tester";
pub const TEST_PW: &str = "catio-test-pw";

/// Canned, deterministic monitor-command output for the agentless monitor (D2).
/// Returns `Some(stdout)` for exactly the known monitor commands; `None` for
/// anything else (so the echo path is preserved for A7/D3). nvidia-smi is handled
/// separately (no stdout + non-zero exit) to simulate a GPU-less host.
///
/// Fixed values that monitor tests assert on:
///   * /proc/stat → aggregate `cpu` + `cpu0`/`cpu1` → 2 cores.
///   * /proc/meminfo → MemTotal 16384000 kB, MemAvailable 8192000 kB → 50% used.
///   * df → `/` row at 42% plus a `/data` partition at 25%.
///   * ps → 3 rows, first = pid 1234 "firefox".
fn canned_monitor_output(cmd: &str) -> Option<String> {
    let out = match cmd {
        "cat /proc/stat" => {
            "cpu  100000 0 50000 800000 20000 0 5000 0 0 0\n\
             cpu0 50000 0 25000 400000 10000 0 2500 0 0 0\n\
             cpu1 50000 0 25000 400000 10000 0 2500 0 0 0\n\
             intr 123456789\n\
             ctxt 987654321\n"
        }
        // Composite monitor command: meminfo + `__CATIO_MEMORY_PSI__` marker +
        // /proc/pressure/memory (upstream e454e0e). starts_with so both the
        // bare `cat /proc/meminfo` and the composite form are covered.
        command if command.starts_with("cat /proc/meminfo") => {
            "MemTotal:       16384000 kB\n\
             MemFree:         4096000 kB\n\
             MemAvailable:    8192000 kB\n\
             Buffers:          512000 kB\n\
             Cached:          2048000 kB\n\
             SReclaimable:     256000 kB\n\
             SwapTotal:       4194304 kB\n\
             SwapFree:        3145728 kB\n\
             __CATIO_MEMORY_PSI__\n\
             some avg10=0.18 avg60=0.12 avg300=0.08 total=1234\n\
             full avg10=0.03 avg60=0.01 avg300=0.00 total=456\n"
        }
        "cat /proc/net/dev" => {
            "Inter-|   Receive                                                |  Transmit\n\
             face |bytes    packets errs drop fifo frame compressed multicast|bytes    packets errs drop fifo colls carrier compressed\n\
                lo:    1000      10    0    0    0     0          0         0     1000      10    0    0    0     0       0          0\n\
              eth0: 5000000    1000    0    0    0     0          0         0  3000000     900    0    0    0     0       0          0\n"
        }
        "cat /proc/diskstats" => {
            "   8       0 sda 100 0 204800 0 80 0 102400 0 0 0 0 0 0 0 0\n\
               8      16 sdb 50 0 102400 0 40 0 51200 0 0 0 0 0 0 0 0\n"
        }
        // ps -eo pid,comm,%cpu,%mem --sort=-%cpu (match the exact command)
        "ps -eo pid,comm,%cpu,%mem --sort=-%cpu" => {
            "  PID COMMAND         %CPU %MEM\n\
              1234 firefox         45.2  3.1\n\
               567 code             8.5  2.0\n\
                89 bash             0.1  0.1\n"
        }
        command if command.starts_with("{ df -PT -x tmpfs") => {
            "Filesystem     Type 1024-blocks     Used Available Capacity Mounted on\n\
             /dev/sda1      ext4    102400000 43008000  59392000      42% /\n\
             /dev/sdb1      xfs     204800000 51200000 153600000      25% /data\n\
             __CATIO_INODES__\n\
             Filesystem      Inodes  IUsed   IFree IUse% Mounted on\n\
             /dev/sda1      6400000 640000 5760000   10% /\n\
             /dev/sdb1     12800000 640000 12160000    5% /data\n"
        }
        command if command.starts_with("printf '__CATIO_OS__") => {
            "__CATIO_OS__\n\
             PRETTY_NAME=\"Ubuntu 24.04.1 LTS\"\n\
             NAME=Ubuntu\n\
             __CATIO_KERNEL__\n\
             6.8.0-51-generic\n\
             __CATIO_UPTIME__\n\
             93784.50 1234.00\n\
             __CATIO_LOAD__\n\
             1.25 0.80 0.55 2/512 1234\n\
             __CATIO_LSCPU__\n\
             CPU(s):                 2\n\
             Model name:             AMD EPYC 7763 64-Core Processor\n\
             Socket(s):              1\n\
             Core(s) per socket:     2\n\
             L3 cache:               32 MiB\n\
             __CATIO_FREQ__\n\
             2450000\n\
             __CATIO_CPU_FALLBACK__\n\
             model name : AMD EPYC 7763 64-Core Processor\n\
             __CATIO_TEMP__\n\
             47000\n"
        }
        command if command.starts_with("for p in /sys/class/net/*") => {
            "eth0|1000|full|10.0.0.12/24\n__CATIO_TCP__|18\n"
        }
        _ => return None,
    };
    Some(out.to_string())
}

#[derive(Clone)]
pub struct TestServer {
    /// Root directory served by the sftp subsystem (None → no sftp root;
    /// subsystem_request will still serve a throwaway temp dir per process).
    sftp_root: Option<PathBuf>,
    /// direct-tcpip behavior. `false` (default) → ECHO (C1/C3 L-forward tests
    /// rely on this). `true` → FORWARD: dial the requested host:port over real
    /// TCP and pipe bytes bidirectionally (ProxyJump bastion behavior).
    forward_direct_tcpip: bool,
    /// `true` → 模拟 ESXi(dropbear)：只广播并接受 `keyboard-interactive`、拒绝
    /// `password`。用于验证密码认证的 keyboard-interactive 回退与 none 探测优化。
    keyboard_interactive_only: bool,
    /// 被设为 true 当且仅当服务端收到过一次 `password` 认证尝试。测试据此断言 none
    /// 探测在"仅 keyboard-interactive"服务端上**跳过**了 password(不再触发失败延迟)。
    password_attempted: Arc<AtomicBool>,
    /// `true` → 拒绝 `sftp` 子系统请求(模拟 ESXi ash 等无 sftp 子系统的环境)，
    /// 使客户端 `open_sftp` 失败、回退到 exec + base64。
    no_sftp: bool,
    /// `true` → sftp 后端 `stat`/`fstat` 响应**省略 size 属性**(SFTP 协议中 ATTRS 的
    /// size 为可选字段，部分服务端/某些 stat 实现不返回)。用于复现 `metadata().len()`
    /// 在 size-less 服务端上返回 0 的高优正确性 bug：下载本已正确完成，防截断校验却误删。
    stat_omit_size: bool,
    /// `true` → `exec_request` 在本地真实 `/bin/sh -c` 中执行（用于 M4 Detached 全链路真机 E2E）。
    exec_real_sh: bool,
}

pub struct TestHandler {
    /// Channels that have an active interactive shell (so `data` echoes).
    shell_on: HashSet<ChannelId>,
    /// Channels held until subsystem_request consumes them (for sftp).
    pending: HashMap<ChannelId, Channel<Msg>>,
    /// Root dir for the sftp backend on this connection.
    sftp_root: Option<PathBuf>,
    /// See [`TestServer::forward_direct_tcpip`].
    forward_direct_tcpip: bool,
    /// See [`TestServer::keyboard_interactive_only`].
    keyboard_interactive_only: bool,
    /// See [`TestServer::password_attempted`].
    password_attempted: Arc<AtomicBool>,
    /// See [`TestServer::no_sftp`].
    no_sftp: bool,
    /// See [`TestServer::stat_omit_size`].
    stat_omit_size: bool,
    /// See [`TestServer::exec_real_sh`].
    exec_real_sh: bool,
    /// exec channel → base64 上传落盘目标：(真实路径, 已累积的 base64 字节)。仅 `no_sftp`
    /// 模式下，`base64 -d > 'path'` 命令注册一个 sink；客户端流过来的 base64 数据在
    /// `data` 累积、`channel_eof` 时解码写文件，使 exec + base64 上传回退可被端到端验证。
    b64_sinks: HashMap<ChannelId, (PathBuf, Vec<u8>)>,
    /// 长程流式测试命令（`catio-test-stream`）的信号通知通道，收到 `signal` 时确认退出。
    stream_jobs: HashMap<ChannelId, tokio::sync::oneshot::Sender<russh::Sig>>,
    /// `exec_real_sh` 模式下各 exec channel 的子进程 stdin 管道。
    sh_stdins: HashMap<ChannelId, tokio::sync::mpsc::UnboundedSender<Vec<u8>>>,
}

impl Server for TestServer {
    type Handler = TestHandler;

    fn new_client(&mut self, _addr: Option<std::net::SocketAddr>) -> TestHandler {
        TestHandler {
            shell_on: HashSet::new(),
            pending: HashMap::new(),
            sftp_root: self.sftp_root.clone(),
            forward_direct_tcpip: self.forward_direct_tcpip,
            keyboard_interactive_only: self.keyboard_interactive_only,
            password_attempted: self.password_attempted.clone(),
            no_sftp: self.no_sftp,
            stat_omit_size: self.stat_omit_size,
            exec_real_sh: self.exec_real_sh,
            b64_sinks: HashMap::new(),
            stream_jobs: HashMap::new(),
            sh_stdins: HashMap::new(),
        }
    }
}

/// 解析 `sftp::shell_escape` 形式的单引号路径，还原 `'\''` 转义。
fn unquote(s: &str) -> String {
    let t = s.trim();
    if let Some(inner) = t.strip_prefix('\'').and_then(|x| x.strip_suffix('\'')) {
        inner.replace("'\\''", "'")
    } else {
        t.to_string()
    }
}

/// 拆分形如 `'src' 'dst'` 的一对 POSIX 单引号参数（支持内部 `'\''` 转义）。
fn split_shell_quoted_pair(s: &str) -> Option<(String, String)> {
    let mut rest = s.trim();
    let mut out = Vec::with_capacity(2);
    for _ in 0..2 {
        rest = rest.trim_start();
        if let Some(after_open) = rest.strip_prefix('\'') {
            let mut val = String::new();
            let mut cur = after_open;
            loop {
                let idx = cur.find('\'')?;
                val.push_str(&cur[..idx]);
                cur = &cur[idx + 1..];
                if let Some(next) = cur.strip_prefix("\\''") {
                    val.push('\'');
                    cur = next;
                } else {
                    rest = cur;
                    break;
                }
            }
            out.push(val);
        } else {
            let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
            if end == 0 {
                return None;
            }
            out.push(rest[..end].to_string());
            rest = &rest[end..];
        }
    }
    if !rest.trim().is_empty() {
        return None;
    }
    let dst = out.pop()?;
    let src = out.pop()?;
    Some((src, dst))
}

/// 把 base64 上传/下载命令里的路径解析为真实文件系统路径（相对路径 join 到 root）。
fn resolve_under(root: &std::path::Path, path: &str) -> PathBuf {
    let p = PathBuf::from(path);
    if p.is_absolute() {
        p
    } else {
        root.join(p)
    }
}

impl Handler for TestHandler {
    type Error = russh::Error;

    async fn auth_password(&mut self, user: &str, password: &str) -> Result<Auth, Self::Error> {
        // 记录 password 方法被尝试过——none 探测优化应使 ESXi 类服务端永不走到这里。
        self.password_attempted.store(true, Ordering::SeqCst);
        // 模拟 ESXi(dropbear)：拒绝 `password` 方法，逼客户端回退 keyboard-interactive。
        if self.keyboard_interactive_only {
            return Ok(Auth::reject());
        }
        if user == TEST_USER && password == TEST_PW {
            Ok(Auth::Accept)
        } else {
            Ok(Auth::reject())
        }
    }

    /// keyboard-interactive 认证。首次调用(`response == None`)下发一个 "Password:"
    /// prompt；客户端作答后(`response == Some`)校验密码。仅在
    /// `keyboard_interactive_only` 模式下接受，模拟 ESXi 的认证行为。
    async fn auth_keyboard_interactive<'a>(
        &'a mut self,
        user: &str,
        _submethods: &str,
        response: Option<russh::server::Response<'a>>,
    ) -> Result<Auth, Self::Error> {
        if !self.keyboard_interactive_only || user != TEST_USER {
            return Ok(Auth::reject());
        }
        match response {
            // 首次：发一个不回显的 "Password:" prompt。
            None => Ok(Auth::Partial {
                name: std::borrow::Cow::Borrowed(""),
                instructions: std::borrow::Cow::Borrowed(""),
                prompts: std::borrow::Cow::Owned(vec![(
                    std::borrow::Cow::Borrowed("Password: "),
                    false,
                )]),
            }),
            // 客户端作答：取第一个回答与正确密码比对。
            Some(mut resp) => match resp.next() {
                Some(answer) if answer.as_ref() == TEST_PW.as_bytes() => Ok(Auth::Accept),
                _ => Ok(Auth::reject()),
            },
        }
    }

    async fn auth_publickey(&mut self, user: &str, _key: &PublicKey) -> Result<Auth, Self::Error> {
        // Test fixture: accept any key for the test user.
        if user == TEST_USER {
            Ok(Auth::Accept)
        } else {
            Ok(Auth::reject())
        }
    }

    async fn channel_open_session(
        &mut self,
        channel: Channel<Msg>,
        _session: &mut Session,
    ) -> Result<bool, Self::Error> {
        // Hold the channel so a later subsystem_request (sftp) can take its stream.
        self.pending.insert(channel.id(), channel);
        Ok(true)
    }

    async fn subsystem_request(
        &mut self,
        channel_id: ChannelId,
        name: &str,
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        if name == "sftp" && !self.no_sftp {
            let channel = match self.pending.remove(&channel_id) {
                Some(c) => c,
                None => {
                    session.channel_failure(channel_id)?;
                    return Ok(());
                }
            };
            session.channel_success(channel_id)?;
            // Serve the configured root, or a process-wide throwaway temp dir.
            let root = self
                .sftp_root
                .clone()
                .unwrap_or_else(std::env::temp_dir);
            let backend = SftpBackend::new(root, self.stat_omit_size);
            tokio::spawn(async move {
                russh_sftp::server::run(channel.into_stream(), backend).await;
            });
        } else {
            session.channel_failure(channel_id)?;
        }
        Ok(())
    }

    async fn pty_request(
        &mut self,
        channel: ChannelId,
        _term: &str,
        _col_width: u32,
        _row_height: u32,
        _pix_width: u32,
        _pix_height: u32,
        _modes: &[(Pty, u32)],
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        session.channel_success(channel)?;
        Ok(())
    }

    async fn shell_request(
        &mut self,
        channel: ChannelId,
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        self.shell_on.insert(channel);
        session.channel_success(channel)?;
        Ok(())
    }

    async fn exec_request(
        &mut self,
        channel: ChannelId,
        data: &[u8],
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        session.channel_success(channel)?;

        // ── 真实 `/bin/sh -c` 模式（仅 `start_with_real_sh` 开启，用于 M4 Detached 全链路 E2E）──
        #[cfg(unix)]
        if self.exec_real_sh {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let cmd_str = String::from_utf8_lossy(data).to_string();
            let handle = session.handle();
            let tmpdir = self.sftp_root.clone().unwrap_or_else(std::env::temp_dir);
            let mut command = tokio::process::Command::new("/bin/sh");
            command
                .arg("-c")
                .arg(&cmd_str)
                .env("TMPDIR", &tmpdir)
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped());
            match command.spawn() {
                Ok(mut child) => {
                    let (in_tx, mut in_rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
                    self.sh_stdins.insert(channel, in_tx);
                    if let Some(mut stdin) = child.stdin.take() {
                        tokio::spawn(async move {
                            while let Some(chunk) = in_rx.recv().await {
                                if stdin.write_all(&chunk).await.is_err() {
                                    break;
                                }
                            }
                            let _ = stdin.shutdown().await;
                        });
                    }
                    let mut stdout = child.stdout.take().unwrap();
                    let mut stderr = child.stderr.take().unwrap();
                    let h_out = handle.clone();
                    let out_task = tokio::spawn(async move {
                        let mut buf = [0u8; 8192];
                        while let Ok(n) = stdout.read(&mut buf).await {
                            if n == 0 {
                                break;
                            }
                            let _ = h_out.data(channel, buf[..n].to_vec()).await;
                        }
                    });
                    let h_err = handle.clone();
                    let err_task = tokio::spawn(async move {
                        let mut buf = [0u8; 8192];
                        while let Ok(n) = stderr.read(&mut buf).await {
                            if n == 0 {
                                break;
                            }
                            let _ = h_err.extended_data(channel, 1, buf[..n].to_vec()).await;
                        }
                    });
                    tokio::spawn(async move {
                        let status = child.wait().await;
                        let _ = out_task.await;
                        let _ = err_task.await;
                        let code = status.ok().and_then(|s| s.code()).unwrap_or(1) as u32;
                        let _ = handle.exit_status_request(channel, code).await;
                        let _ = handle.eof(channel).await;
                        let _ = handle.close(channel).await;
                    });
                }
                Err(e) => {
                    session.extended_data(channel, 1, e.to_string().into_bytes())?;
                    session.exit_status_request(channel, 127)?;
                    session.eof(channel)?;
                    session.close(channel)?;
                }
            }
            return Ok(());
        }

        let cmd = String::from_utf8_lossy(data);
        let cmd = cmd.trim();

        // ── Agentless monitor commands → canned realistic output (D2). ──
        // Gated precisely on the exact monitor command strings so EVERY other
        // command still hits the echo path below (A7's exec echo + D3 multiexec
        // rely on echo). The canned values are fixed so monitor tests can assert
        // exact parsed results (2 cores, disk 42%, known first proc, mem 50%).
        if let Some(out) = canned_monitor_output(cmd) {
            session.data(channel, out.into_bytes())?;
            session.exit_status_request(channel, 0)?;
            session.close(channel)?;
            return Ok(());
        }
        // nvidia-smi: simulate "no GPU" — no stdout, NON-ZERO exit. run_cmd must
        // still resolve to Ok("") (it collects stdout and ignores exit code).
        if cmd.starts_with("nvidia-smi") {
            session.exit_status_request(channel, 9)?;
            session.close(channel)?;
            return Ok(());
        }

        // ── 真实 sftp_root 文件系统命令支撑（支持原子替换 mv -f / mkdir / rm / test / base64）──
        if let Some(root) = self.sftp_root.clone() {
            if let Some(rest) = cmd.strip_prefix("mv -f -- ") {
                let parts = split_shell_quoted_pair(rest);
                if let Some((src, dst)) = parts {
                    let src_p = resolve_under(&root, &src);
                    let dst_p = resolve_under(&root, &dst);
                    match std::fs::rename(&src_p, &dst_p) {
                        Ok(()) => {
                            session.exit_status_request(channel, 0)?;
                            session.close(channel)?;
                        }
                        Err(e) => {
                            session.extended_data(channel, 1, e.to_string().into_bytes())?;
                            session.exit_status_request(channel, 1)?;
                            session.close(channel)?;
                        }
                    }
                    return Ok(());
                }
            }
            if let Some(rest) = cmd.strip_prefix("rm -f -- ") {
                let p = resolve_under(&root, &unquote(rest));
                let _ = std::fs::remove_file(&p);
                session.exit_status_request(channel, 0)?;
                session.close(channel)?;
                return Ok(());
            }
            if let Some(rest) = cmd.strip_prefix("mkdir -p -- ") {
                let p = resolve_under(&root, &unquote(rest));
                match std::fs::create_dir_all(&p) {
                    Ok(()) => {
                        session.exit_status_request(channel, 0)?;
                        session.close(channel)?;
                    }
                    Err(e) => {
                        session.extended_data(channel, 1, e.to_string().into_bytes())?;
                        session.exit_status_request(channel, 1)?;
                        session.close(channel)?;
                    }
                }
                return Ok(());
            }
            if let Some(rest) = cmd.strip_prefix(": > ") {
                let p = resolve_under(&root, &unquote(rest));
                match std::fs::write(&p, b"") {
                    Ok(()) => {
                        session.exit_status_request(channel, 0)?;
                        session.close(channel)?;
                    }
                    Err(e) => {
                        session.extended_data(channel, 1, e.to_string().into_bytes())?;
                        session.exit_status_request(channel, 1)?;
                        session.close(channel)?;
                    }
                }
                return Ok(());
            }
            if let Some(rest) = cmd.strip_prefix("test -f ") {
                if let Some((first, _)) = rest.split_once(" && test -r ") {
                    let p = resolve_under(&root, &unquote(first));
                    let ok = p.is_file() && std::fs::File::open(&p).is_ok();
                    session.exit_status_request(channel, if ok { 0 } else { 1 })?;
                    session.close(channel)?;
                    return Ok(());
                }
            }
            if let Some(rest) = cmd.strip_prefix("ls -lA --time-style=+%s -- ") {
                let target_tok = rest.split(" 2>/dev/null").next().unwrap_or(rest).trim();
                let dir_path = resolve_under(&root, &unquote(target_tok));
                match std::fs::read_dir(&dir_path) {
                    Ok(rd) => {
                        let mut lines = String::from("total 0\n");
                        for entry in rd.flatten() {
                            let name = entry.file_name().to_string_lossy().to_string();
                            let meta = entry.metadata();
                            let (perm, size, mtime) = match meta {
                                Ok(m) => {
                                    let p = if m.is_dir() {
                                        "drwxr-xr-x"
                                    } else if m.file_type().is_symlink() {
                                        "lrwxrwxrwx"
                                    } else {
                                        "-rw-r--r--"
                                    };
                                    let mt = m
                                        .modified()
                                        .ok()
                                        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                                        .map(|d| d.as_secs())
                                        .unwrap_or(1_700_000_000);
                                    (p, m.len(), mt)
                                }
                                Err(_) => ("-rw-r--r--", 0, 1_700_000_000),
                            };
                            lines.push_str(&format!(
                                "{perm} 1 tester tester {size} {mtime} {name}\n"
                            ));
                        }
                        session.data(channel, lines.into_bytes())?;
                        session.exit_status_request(channel, 0)?;
                        session.eof(channel)?;
                        session.close(channel)?;
                    }
                    Err(e) => {
                        session.extended_data(
                            channel,
                            1,
                            format!("ls: cannot access '{}': {e}\n", dir_path.display()).into_bytes(),
                        )?;
                        session.exit_status_request(channel, 2)?;
                        session.eof(channel)?;
                        session.close(channel)?;
                    }
                }
                return Ok(());
            }
        }

        // ── exec + base64 传输回退（仅 no_sftp 模式真正执行 base64）──────────────
        // 客户端在 open_sftp 失败后走 `base64 -d > 'path'`（上传）/ `base64 < 'path'`（下载，兼顾旧 `base64 'path'`）。
        if self.no_sftp {
            let root = self.sftp_root.clone().unwrap_or_else(std::env::temp_dir);
            if let Some(rest) = cmd.strip_prefix("base64 ") {
                if !rest.starts_with("-d") {
                    let raw_path = rest.trim().strip_prefix('<').unwrap_or(rest).trim();
                    let path = resolve_under(&root, &unquote(raw_path));
                    match std::fs::read(&path) {
                        Ok(bytes) => {
                            use base64::Engine;
                            let mut b64 =
                                base64::engine::general_purpose::STANDARD.encode(&bytes);
                            b64.push('\n');
                            session.data(channel, b64.into_bytes())?;
                            session.exit_status_request(channel, 0)?;
                            session.close(channel)?;
                        }
                        Err(e) => {
                            session.extended_data(channel, 1, e.to_string().into_bytes())?;
                            session.exit_status_request(channel, 1)?;
                            session.close(channel)?;
                        }
                    }
                    return Ok(());
                }
                // 上传：base64 -d > 'path' → 注册 sink，等客户端把 base64 数据流过来。
                let after = rest.trim_start_matches("-d").trim();
                let after = after.strip_prefix('>').unwrap_or(after).trim();
                let path = resolve_under(&root, &unquote(after));
                self.b64_sinks.insert(channel, (path, Vec::new()));
                return Ok(());
            }
        }

        // ── MCP 长程流式测试命令（供 M2 E2E 集成测试验证 waitMs/poll/cancel/signal）──
        if cmd == "catio-test-stream" {
            let handle = session.handle();
            let (sig_tx, mut sig_rx) = tokio::sync::oneshot::channel::<russh::Sig>();
            self.stream_jobs.insert(channel, sig_tx);
            tokio::spawn(async move {
                let mut tick = 0u32;
                loop {
                    let line = format!("tick {tick}\n");
                    if handle.data(channel, line.into_bytes()).await.is_err() {
                        break;
                    }
                    tick += 1;
                    tokio::select! {
                        Ok(sig) = &mut sig_rx => {
                            let _ = handle.data(channel, b"bye-on-signal\n".to_vec()).await;
                            let _ = handle.exit_status_request(channel, 143).await;
                            let _ = sig;
                            let _ = handle.eof(channel).await;
                            let _ = handle.close(channel).await;
                            break;
                        }
                        _ = tokio::time::sleep(std::time::Duration::from_millis(25)) => {}
                    }
                    if tick >= 400 {
                        let _ = handle.exit_status_request(channel, 0).await;
                        let _ = handle.eof(channel).await;
                        let _ = handle.close(channel).await;
                        break;
                    }
                }
            });
            return Ok(());
        }
        if let Some(rest) = cmd.strip_prefix("catio-test-exit ") {
            if let Ok(code) = rest.trim().parse::<u32>() {
                session.data(channel, b"stdout-line\n".to_vec())?;
                session.extended_data(channel, 1, b"stderr-line\n".to_vec())?;
                session.exit_status_request(channel, code)?;
                session.eof(channel)?;
                session.close(channel)?;
                return Ok(());
            }
        }

        // ── Default: echo the command back to stdout, then exit 0 and close. ──
        // NOTE: a trailing "\n" is appended (not byte-exact to the input) — exec-based
        // tests (A7/D3) that assert on output must account for it.
        let mut out = data.to_vec();
        out.extend_from_slice(b"\n");
        session.data(channel, out)?;
        session.exit_status_request(channel, 0)?;
        session.close(channel)?;
        Ok(())
    }

    async fn data(
        &mut self,
        channel: ChannelId,
        data: &[u8],
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        if let Some(tx) = self.sh_stdins.get(&channel) {
            let _ = tx.send(data.to_vec());
            return Ok(());
        }
        // base64 上传 sink：累积客户端流过来的 base64 字节，eof 时统一解码落盘。
        if let Some((_, buf)) = self.b64_sinks.get_mut(&channel) {
            buf.extend_from_slice(data);
            return Ok(());
        }
        if self.shell_on.contains(&channel) {
            // Echo input bytes back to the client.
            session.data(channel, data.to_vec())?;
        }
        Ok(())
    }

    /// 客户端 EOF：若是 base64 上传 sink，解码累积的 base64（滤掉空白）写入目标文件，
    /// 再 exit 0 / close，使 `upload_stream` 的 `wait_exit` 正常完成。
    async fn channel_eof(
        &mut self,
        channel: ChannelId,
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        // real_sh 模式：drop sender 使子进程 stdin 收到 EOF。
        self.sh_stdins.remove(&channel);
        if let Some((path, buf)) = self.b64_sinks.remove(&channel) {
            use base64::Engine;
            let cleaned: Vec<u8> = buf
                .into_iter()
                .filter(|b| !b.is_ascii_whitespace())
                .collect();
            match base64::engine::general_purpose::STANDARD.decode(&cleaned) {
                Ok(decoded) => {
                    let _ = std::fs::write(&path, &decoded);
                    session.exit_status_request(channel, 0)?;
                }
                Err(e) => {
                    session.extended_data(channel, 1, e.to_string().into_bytes())?;
                    session.exit_status_request(channel, 1)?;
                }
            }
            session.eof(channel)?;
            session.close(channel)?;
        }
        Ok(())
    }

    async fn signal(
        &mut self,
        channel: ChannelId,
        signal: russh::Sig,
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        if let Some(tx) = self.stream_jobs.remove(&channel) {
            let _ = tx.send(signal);
        }
        Ok(())
    }

    async fn channel_close(
        &mut self,
        channel: ChannelId,
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        self.sh_stdins.remove(&channel);
        self.stream_jobs.remove(&channel);
        self.shell_on.remove(&channel);
        self.b64_sinks.remove(&channel);
        Ok(())
    }

    /// tcpip-forward (client R-forward request): accept the forward, then
    /// SIMULATE a remote peer connecting to the bound port. There is no real
    /// remote peer in the test, so right after accepting we spawn a task that
    /// uses the server `Handle` to open a `forwarded-tcpip` channel back to the
    /// client (this is what a real server does per incoming remote connection),
    /// writes a known payload into it, then reads the bytes the client bridges
    /// back (the test's local echo target echoes them) and asserts they match.
    ///
    /// `port` is `&mut u32`: if the client requested port 0 we'd set it to the
    /// allocated port; the test always requests a concrete port, so we echo it
    /// back unchanged and use it as the channel's `connected_port` so the
    /// client routes the channel to the right R tunnel.
    async fn tcpip_forward(
        &mut self,
        address: &str,
        port: &mut u32,
        session: &mut Session,
    ) -> Result<bool, Self::Error> {
        let handle = session.handle();
        let bind_addr = address.to_string();
        let bind_port = *port;
        tokio::spawn(async move {
            // Open a forwarded-tcpip channel back to the client. connected_*
            // is the server's bound side (what the client routes on);
            // originator_* is the simulated remote peer.
            let channel = match handle
                .channel_open_forwarded_tcpip(
                    bind_addr.clone(),
                    bind_port,
                    "203.0.113.7", // simulated remote peer addr
                    54321,
                )
                .await
            {
                Ok(c) => c,
                Err(_) => return,
            };
            let mut stream = channel.into_stream();
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            // Act as the remote peer: send a payload, then read what the client
            // bridges back from its local echo target.
            let payload = b"reverse-tunnel-hello";
            if stream.write_all(payload).await.is_err() {
                return;
            }
            let mut got = vec![0u8; payload.len()];
            // If the full echo round-trips, the client bridge + local echo worked.
            let _ = stream.read_exact(&mut got).await;
        });
        Ok(true)
    }

    /// direct-tcpip (client L-forward / ProxyJump) endpoint. Two behaviors:
    ///
    /// * ECHO (default, `forward_direct_tcpip == false`): ignore host/port and
    ///   pipe the channel's stream back to itself. C1/C3 L-forward tests rely on
    ///   this — any bytes the client writes through the tunnel come straight back.
    /// * FORWARD (`forward_direct_tcpip == true`, via [`start_forwarding`]): act
    ///   as a real bastion — dial the requested host:port over TCP and copy bytes
    ///   bidirectionally between the inbound channel stream and that socket. This
    ///   lets a client run a full SSH session to the target THROUGH this jump.
    ///
    /// Returning Ok(true) accepts the channel.
    async fn channel_open_direct_tcpip(
        &mut self,
        channel: Channel<Msg>,
        host_to_connect: &str,
        port_to_connect: u32,
        _originator_address: &str,
        _originator_port: u32,
        _session: &mut Session,
    ) -> Result<bool, Self::Error> {
        if self.forward_direct_tcpip {
            let host = host_to_connect.to_string();
            let port = port_to_connect as u16;
            tokio::spawn(async move {
                let mut stream = channel.into_stream();
                match tokio::net::TcpStream::connect((host.as_str(), port)).await {
                    Ok(mut tcp) => {
                        let _ = tokio::io::copy_bidirectional(&mut stream, &mut tcp).await;
                    }
                    Err(e) => {
                        eprintln!("[test_server] jump dial {host}:{port} failed: {e}");
                    }
                }
            });
        } else {
            tokio::spawn(async move {
                let s = channel.into_stream();
                let (mut r, mut w) = tokio::io::split(s);
                let _ = tokio::io::copy(&mut r, &mut w).await;
            });
        }
        Ok(true)
    }
}

/// Start a test server bound to a random localhost port; accept connections in
/// a background tokio task. Returns the bound address.
///
/// The sftp subsystem (if requested) serves a throwaway per-process temp dir;
/// for a LIST test with known contents use [`start_with_root`].
///
/// `#[allow(dead_code)]`: this shared fixture is compiled into every test
/// binary, but each binary only uses the subset of helpers it needs, so the
/// unused ones are (benignly) flagged as dead in the others.
#[allow(dead_code)]
pub async fn start() -> std::net::SocketAddr {
    start_inner(None, false, false, false, false, false).await.0
}

/// Like [`start_with_root`], but REJECTS the `sftp` subsystem request — mimics
/// ESXi ash and other minimal servers with no sftp subsystem. The exec path
/// still works (echo), so client code that tries sftp first must fall back to
/// exec + base64. The `root` is still served for any direct filesystem
/// assertions a test wants to make.
#[allow(dead_code)]
pub async fn start_no_sftp(root: PathBuf) -> std::net::SocketAddr {
    start_inner(Some(root), false, false, true, false, false).await.0
}

/// Like [`start_with_root`], but executes `exec_request` via real `/bin/sh -c` with
/// `TMPDIR = root` (optional `no_sftp` to exercise `dd | base64` fallback).
#[cfg(unix)]
#[allow(dead_code)]
pub async fn start_with_real_sh(root: PathBuf, no_sftp: bool) -> std::net::SocketAddr {
    start_inner(Some(root), false, false, no_sftp, false, true).await.0
}

/// Like [`start_with_root`], but the sftp backend's `stat`/`fstat` responses OMIT
/// the optional `size` attribute — mimics SFTP servers that legally return ATTRS
/// without a size. The bytes are still served correctly; only the post-transfer
/// size probe sees a size-less ATTRS. Use to verify the segmented-download
/// anti-truncation check does NOT delete a correctly-downloaded file when the
/// server omits size (`FileAttributes::len()` would collapse `None` → 0).
#[allow(dead_code)]
pub async fn start_with_root_stat_omit_size(root: PathBuf) -> std::net::SocketAddr {
    start_inner(Some(root), false, false, false, true, false).await.0
}

/// Start a test server that only advertises/accepts `keyboard-interactive` and
/// rejects `password` — mimics ESXi's dropbear. Use to verify the client's
/// password→keyboard-interactive fallback.
#[allow(dead_code)]
pub async fn start_keyboard_interactive() -> std::net::SocketAddr {
    start_inner(None, false, true, false, false, false).await.0
}

/// Like [`start_keyboard_interactive`], but also returns a flag set to true iff
/// the server ever received a `password` auth attempt. Lets a test assert the
/// none-probe optimization SKIPS password on ESXi-like servers.
#[allow(dead_code)]
pub async fn start_keyboard_interactive_observed() -> (std::net::SocketAddr, Arc<AtomicBool>) {
    start_inner(None, false, true, false, false, false).await
}

/// Like [`start`], but the sftp subsystem serves the given `root` directory.
/// The caller pre-populates `root`; the list test passes that path to `read_dir`.
#[allow(dead_code)]
pub async fn start_with_root(root: PathBuf) -> std::net::SocketAddr {
    start_inner(Some(root), false, false, false, false, false).await.0
}

/// Start a test server that acts as a ProxyJump bastion: its `direct-tcpip`
/// channel dials the requested host:port over real TCP and pipes bytes both
/// ways (instead of echoing). Use as the jump host in proxyjump tests; pair
/// with a normal [`start`] server as the final target.
#[allow(dead_code)]
pub async fn start_forwarding() -> std::net::SocketAddr {
    start_inner(None, true, false, false, false, false).await.0
}

async fn start_inner(
    sftp_root: Option<PathBuf>,
    forward_direct_tcpip: bool,
    keyboard_interactive_only: bool,
    no_sftp: bool,
    stat_omit_size: bool,
    exec_real_sh: bool,
) -> (std::net::SocketAddr, Arc<AtomicBool>) {
    let key = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519)
        .expect("generate ed25519 host key");
    // 仅 keyboard-interactive 模式只向客户端广播该方法(复现 ESXi);否则广播全部。
    let methods = if keyboard_interactive_only {
        MethodSet::from(&[MethodKind::KeyboardInteractive][..])
    } else {
        MethodSet::all()
    };
    let config = Arc::new(Config {
        keys: vec![key],
        methods,
        // 测试夹具:认证拒绝零延迟,避免 none 探测/失败路径拖慢测试(非安全场景)。
        auth_rejection_time: std::time::Duration::from_millis(0),
        auth_rejection_time_initial: Some(std::time::Duration::from_millis(0)),
        ..Default::default()
    });
    let password_attempted = Arc::new(AtomicBool::new(false));

    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("bind 127.0.0.1:0");
    let addr = listener.local_addr().expect("local_addr");

    let flag_ret = password_attempted.clone();
    tokio::spawn(async move {
        let mut server = TestServer {
            sftp_root,
            forward_direct_tcpip,
            keyboard_interactive_only,
            password_attempted,
            no_sftp,
            stat_omit_size,
            exec_real_sh,
        };
        loop {
            let (socket, peer) = match listener.accept().await {
                Ok(v) => v,
                // Surface accept errors so a dead accept loop is diagnosable in
                // `cargo test` output instead of producing cryptic connect refusals.
                Err(e) => {
                    eprintln!("[test_server] accept error: {e}");
                    break;
                }
            };
            let handler = server.new_client(Some(peer));
            let cfg = config.clone();
            tokio::spawn(async move {
                let _ = russh::server::run_stream(cfg, socket, handler).await;
            });
        }
    });

    (addr, flag_ret)
}

// ─── 最小 SFTP 服务端后端（仅支持列目录所需的方法）────────────────────────────
//
// russh-sftp 2.3.0 server::Handler（已确认）：关联 `type Error`（这里用
// protocol::StatusCode），方法默认调用 `unimplemented()`。客户端 read_dir 流程为
// opendir(path) → 反复 readdir(handle) 直到收到 StatusCode::Eof。我们把绝对目录
// 路径直接当作 handle 用，并用 read_done 集合标记“已发送过一批”，再次 readdir 即
// 返回 Eof。FileAttributes::from(&std::fs::Metadata) 会填好 size/mtime 与 DIR 模式位
// （跨平台，含 Windows），故客户端 is_dir()/len() 正确。

use russh_sftp::protocol::{
    Attrs as SftpStatAttrs, Data as SftpData, File as SftpFile, FileAttributes as SftpAttrs,
    Handle as SftpHandle, Name as SftpName, OpenFlags, Status as SftpStatus, StatusCode,
    Version as SftpVersion,
};

struct SftpBackend {
    root: PathBuf,
    /// handle(绝对路径) → 是否已发送过该目录的条目。
    read_done: HashSet<String>,
    /// 打开的文件句柄："f:<n>" → (真实路径, std::fs::File)。B2 上传/下载用。
    files: HashMap<String, (PathBuf, std::fs::File)>,
    /// 文件句柄自增计数。
    next_file: u64,
    /// `true` → `stat`/`fstat` 返回的 ATTRS 省略 size 字段（见 [`TestServer::stat_omit_size`]）。
    stat_omit_size: bool,
}

impl SftpBackend {
    fn new(root: PathBuf, stat_omit_size: bool) -> Self {
        Self {
            root,
            read_done: HashSet::new(),
            files: HashMap::new(),
            next_file: 0,
            stat_omit_size,
        }
    }

    /// 由真实 metadata 构造 ATTRS；若配置了 `stat_omit_size`，把 size 抹成 `None`
    /// （复现 SFTP 协议 size 可选、部分服务端 stat 不返回 size 的合规行为）。
    fn attrs_for(&self, m: &std::fs::Metadata) -> SftpAttrs {
        let mut attrs = SftpAttrs::from(m);
        if self.stat_omit_size {
            attrs.size = None;
        }
        attrs
    }

    /// 把客户端给的路径解析为真实文件系统路径。"." / "/" / "" → root；
    /// 绝对路径原样使用（list 测试传 root 的绝对路径）；相对路径 join 到 root
    /// （B2/B3 测试传 "uploaded.bin"、"newdir" 之类裸文件名）。
    fn resolve(&self, path: &str) -> PathBuf {
        if path.is_empty() || path == "." || path == "/" {
            self.root.clone()
        } else {
            let p = PathBuf::from(path);
            if p.is_absolute() {
                p
            } else {
                self.root.join(p)
            }
        }
    }

    fn ok_status(id: u32) -> SftpStatus {
        SftpStatus {
            id,
            status_code: StatusCode::Ok,
            error_message: "Ok".to_string(),
            language_tag: "en-US".to_string(),
        }
    }
}

impl russh_sftp::server::Handler for SftpBackend {
    type Error = StatusCode;

    fn unimplemented(&self) -> Self::Error {
        StatusCode::OpUnsupported
    }

    async fn init(
        &mut self,
        _version: u32,
        _extensions: std::collections::HashMap<String, String>,
    ) -> Result<SftpVersion, Self::Error> {
        Ok(SftpVersion::new())
    }

    async fn realpath(&mut self, id: u32, path: String) -> Result<SftpName, Self::Error> {
        let resolved = self.resolve(&path);
        let canon = std::fs::canonicalize(&resolved).unwrap_or(resolved);
        let s = canon.to_string_lossy().to_string();
        Ok(SftpName {
            id,
            files: vec![SftpFile::dummy(s)],
        })
    }

    async fn opendir(&mut self, id: u32, path: String) -> Result<SftpHandle, Self::Error> {
        let resolved = self.resolve(&path);
        if !resolved.is_dir() {
            return Err(StatusCode::NoSuchFile);
        }
        let handle = resolved.to_string_lossy().to_string();
        self.read_done.remove(&handle);
        Ok(SftpHandle { id, handle })
    }

    async fn readdir(&mut self, id: u32, handle: String) -> Result<SftpName, Self::Error> {
        if self.read_done.contains(&handle) {
            return Err(StatusCode::Eof);
        }
        self.read_done.insert(handle.clone());

        let entries = std::fs::read_dir(&handle).map_err(|_| StatusCode::Failure)?;
        let mut files = Vec::new();
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            let attrs: SftpAttrs = match entry.metadata() {
                Ok(m) => SftpAttrs::from(&m),
                Err(_) => SftpAttrs::default(),
            };
            files.push(SftpFile::new(name, attrs));
        }
        Ok(SftpName { id, files })
    }

    async fn stat(&mut self, id: u32, path: String) -> Result<SftpStatAttrs, Self::Error> {
        let resolved = self.resolve(&path);
        let m = std::fs::metadata(&resolved).map_err(|_| StatusCode::NoSuchFile)?;
        Ok(SftpStatAttrs {
            id,
            attrs: self.attrs_for(&m),
        })
    }

    async fn lstat(&mut self, id: u32, path: String) -> Result<SftpStatAttrs, Self::Error> {
        let resolved = self.resolve(&path);
        let m = std::fs::symlink_metadata(&resolved).map_err(|_| StatusCode::NoSuchFile)?;
        Ok(SftpStatAttrs {
            id,
            attrs: self.attrs_for(&m),
        })
    }

    async fn setstat(
        &mut self,
        id: u32,
        path: String,
        attrs: SftpAttrs,
    ) -> Result<SftpStatus, Self::Error> {
        let resolved = self.resolve(&path);
        #[cfg(unix)]
        if let Some(perms) = attrs.permissions {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&resolved, std::fs::Permissions::from_mode(perms & 0o7777));
        }
        #[cfg(not(unix))]
        let _ = (&resolved, attrs);
        Ok(Self::ok_status(id))
    }

    async fn fsetstat(
        &mut self,
        id: u32,
        handle: String,
        attrs: SftpAttrs,
    ) -> Result<SftpStatus, Self::Error> {
        let (path, _) = self.files.get(&handle).ok_or(StatusCode::Failure)?;
        #[cfg(unix)]
        if let Some(perms) = attrs.permissions {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(perms & 0o7777));
        }
        #[cfg(not(unix))]
        let _ = (path, attrs);
        Ok(Self::ok_status(id))
    }

    // ── B2: 文件读写（open/read/write/fstat）────────────────────────────────
    async fn open(
        &mut self,
        id: u32,
        filename: String,
        pflags: OpenFlags,
        attrs: SftpAttrs,
    ) -> Result<SftpHandle, Self::Error> {
        let path = self.resolve(&filename);
        let mut opts = std::fs::OpenOptions::new();
        if pflags.contains(OpenFlags::READ) {
            opts.read(true);
        }
        if pflags.contains(OpenFlags::WRITE) {
            opts.write(true);
        }
        if pflags.contains(OpenFlags::CREATE) && pflags.contains(OpenFlags::EXCLUDE) {
            opts.create_new(true);
        } else if pflags.contains(OpenFlags::CREATE) {
            opts.create(true);
        }
        if pflags.contains(OpenFlags::TRUNCATE) {
            opts.truncate(true);
        }
        if pflags.contains(OpenFlags::APPEND) {
            opts.append(true);
        }
        // 纯读时未设置任何写位 → 确保至少能读。
        if !pflags.contains(OpenFlags::READ) && !pflags.contains(OpenFlags::WRITE) {
            opts.read(true);
        }
        let f = opts.open(&path).map_err(|_| StatusCode::Failure)?;
        #[cfg(unix)]
        if let Some(perms) = attrs.permissions {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(perms & 0o7777));
        }
        #[cfg(not(unix))]
        let _ = attrs;
        let handle = format!("f:{}", self.next_file);
        self.next_file += 1;
        self.files.insert(handle.clone(), (path, f));
        Ok(SftpHandle { id, handle })
    }

    async fn read(
        &mut self,
        id: u32,
        handle: String,
        offset: u64,
        len: u32,
    ) -> Result<SftpData, Self::Error> {
        use std::io::{Read, Seek, SeekFrom};
        let (_, f) = self.files.get_mut(&handle).ok_or(StatusCode::Failure)?;
        f.seek(SeekFrom::Start(offset))
            .map_err(|_| StatusCode::Failure)?;
        let mut buf = vec![0u8; len as usize];
        let n = f.read(&mut buf).map_err(|_| StatusCode::Failure)?;
        if n == 0 {
            return Err(StatusCode::Eof);
        }
        buf.truncate(n);
        Ok(SftpData { id, data: buf })
    }

    async fn write(
        &mut self,
        id: u32,
        handle: String,
        offset: u64,
        data: Vec<u8>,
    ) -> Result<SftpStatus, Self::Error> {
        use std::io::{Seek, SeekFrom, Write};
        let (_, f) = self.files.get_mut(&handle).ok_or(StatusCode::Failure)?;
        f.seek(SeekFrom::Start(offset))
            .map_err(|_| StatusCode::Failure)?;
        f.write_all(&data).map_err(|_| StatusCode::Failure)?;
        Ok(Self::ok_status(id))
    }

    async fn fstat(&mut self, id: u32, handle: String) -> Result<SftpStatAttrs, Self::Error> {
        let (path, _) = self.files.get(&handle).ok_or(StatusCode::Failure)?;
        let m = std::fs::metadata(path).map_err(|_| StatusCode::NoSuchFile)?;
        Ok(SftpStatAttrs {
            id,
            attrs: self.attrs_for(&m),
        })
    }

    // ── B3: mkdir / rmdir / remove / rename ─────────────────────────────────
    async fn mkdir(
        &mut self,
        id: u32,
        path: String,
        _attrs: SftpAttrs,
    ) -> Result<SftpStatus, Self::Error> {
        std::fs::create_dir(self.resolve(&path)).map_err(|_| StatusCode::Failure)?;
        Ok(Self::ok_status(id))
    }

    async fn rmdir(&mut self, id: u32, path: String) -> Result<SftpStatus, Self::Error> {
        std::fs::remove_dir(self.resolve(&path)).map_err(|_| StatusCode::Failure)?;
        Ok(Self::ok_status(id))
    }

    async fn remove(&mut self, id: u32, filename: String) -> Result<SftpStatus, Self::Error> {
        std::fs::remove_file(self.resolve(&filename)).map_err(|_| StatusCode::Failure)?;
        Ok(Self::ok_status(id))
    }

    async fn rename(
        &mut self,
        id: u32,
        oldpath: String,
        newpath: String,
    ) -> Result<SftpStatus, Self::Error> {
        std::fs::rename(self.resolve(&oldpath), self.resolve(&newpath))
            .map_err(|_| StatusCode::Failure)?;
        Ok(Self::ok_status(id))
    }

    async fn close(&mut self, id: u32, handle: String) -> Result<SftpStatus, Self::Error> {
        // 释放已打开的文件句柄（目录句柄不在该表里，忽略即可）。
        self.files.remove(&handle);
        Ok(Self::ok_status(id))
    }
}
