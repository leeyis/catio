//! SSH exec channel 的统一入口：**锁内只开 channel，exec/收流在锁外**。
//!
//! 根因背景：此前 `multiexec::run_on` 在整条命令期间持有会话锁
//! （`let s = sess.lock().await; run_cmd(&s.handle, cmd).await`），于是一条
//! `sleep 420` 会把同一会话的 term/sftp/tunnel/其它 exec 全部堵在锁上——
//! MCP `execute_command` 跑长命令后，后续 `echo test` 只能排队到超时。
//!
//! 本模块把开 channel 与跑命令拆开：`channel_open_session()` 必须在锁内
//! （`Handle` 不是 `Clone`，只能借），拿到 `Channel` 后立刻放锁，`exec` 与收流
//! 在锁外进行——`sftp::open_exec_channel` / `sftp_transfer::open_sftp` 已是此模式。
//!
//! 超时语义：超时后**显式 `close()`** 并有界 drain。仅 drop future 不会发
//! CHANNEL_CLOSE，远端进程继续跑、channel 残留在 russh 内部 map 与 sshd 的
//! MaxSessions 配额里（term.rs 已就同一机制留有注释）。
//!
//! [`ExecChannel`] / [`ChannelOpener`] 两个 trait 只为把上述时序做成可单测的：
//! 生产实现是 russh 的 `Channel<Msg>` / [`Session`]，测试注入假实现。

use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use russh::client::{Handle, Msg};
use russh::{Channel, ChannelMsg, ChannelReadHalf, ChannelWriteHalf, Sig};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

use crate::ssh::conn::ClientHandler;
use crate::ssh::manager::{Session, SessionManager};
use crate::ssh::SshError;

/// 超时 close 之后继续 drain 的上限，防个别服务器不回 CHANNEL_CLOSE 时任务泄漏。
const CLOSE_DRAIN: Duration = Duration::from_secs(2);
/// `channel_open_session` 单次建通道超时（防黑洞网络下长持 `Mutex<Session>`）。
/// 注：若极少数黑洞网络在 10s 后迟到 `CHANNEL_OPEN_CONFIRMATION`，其残留槽位将随后续 keepalive 断线回收。
pub const OPEN_CHANNEL_TIMEOUT: Duration = Duration::from_secs(10);
/// `execute_command` 可选 `stdin` 上限（1 MiB）。
pub const STDIN_MAX_BYTES: usize = 1024 * 1024;
const STDIN_CHUNK_BYTES: usize = 32 * 1024;
/// `execute_command` 可选 `env` 数量与总字节上限。
pub const ENV_MAX_ENTRIES: usize = 64;
pub const ENV_MAX_TOTAL_BYTES: usize = 64 * 1024;
/// 结构化输出默认/最小/硬封顶字节上限。
pub const DEFAULT_MAX_OUTPUT_BYTES: usize = 64 * 1024;
pub const MIN_MAX_OUTPUT_BYTES: usize = 512;
pub const HARD_MAX_OUTPUT_BYTES: usize = 256 * 1024;
/// 仅在已收到 `Eof` **且** 已收到 `ExitStatus`/`ExitSignal` 后等待 `Close` 的宽限。
const EOF_CLOSE_GRACE: Duration = Duration::from_millis(500);
/// 优雅终止每阶段（TERM / KILL）观察退出的宽限窗口。
const SIGNAL_GRACE: Duration = Duration::from_secs(2);

// ─── 可注入抽象（只为把「锁内开 channel / 锁外收流」的时序做成可单测）──────────

/// 一条已打开的 exec channel。生产实现是 russh `Channel<Msg>`。
#[async_trait]
pub trait ExecChannel: Send {
    /// 发 `exec` 请求（`want_reply = true`）。
    async fn exec_cmd(&mut self, cmd: &str) -> Result<(), SshError>;
    async fn finish_input(&mut self) -> Result<(), SshError>;
    /// 取下一条 channel 消息；`None` = 流结束。
    async fn next_msg(&mut self) -> Option<ChannelMsg>;
    /// 发 CHANNEL_CLOSE。
    async fn close_channel(&mut self) -> Result<(), SshError>;
}

/// 能开出 exec channel 的东西。**实现体在会话锁内被调用**，故必须只做开 channel
/// 这一件事——任何耗时操作放在返回的 channel 上、由调用方在锁外做。
///
/// 取 `&mut self`：`Session` 内的 `russh` `Handle` 含 `UnboundedReceiver`，非 `Sync`，
/// `&Self: Send` 不成立；而调用方本就持有 `MutexGuard`，可变借用不增加任何约束。
#[async_trait]
pub trait ChannelOpener: Send {
    type Chan: ExecChannel;
    async fn open_exec(&mut self) -> Result<Self::Chan, SshError>;
}

#[async_trait]
impl ExecChannel for Channel<Msg> {
    async fn exec_cmd(&mut self, cmd: &str) -> Result<(), SshError> {
        self.exec(true, cmd).await.map_err(|e| SshError::Io(e.to_string()))
    }
    async fn next_msg(&mut self) -> Option<ChannelMsg> {
        self.wait().await
    }
    async fn finish_input(&mut self) -> Result<(), SshError> {
        self.eof().await.map_err(|error| SshError::Io(error.to_string()))
    }
    async fn close_channel(&mut self) -> Result<(), SshError> {
        self.close().await.map_err(|e| SshError::Io(e.to_string()))
    }
}

#[async_trait]
impl ChannelOpener for Session {
    type Chan = Channel<Msg>;
    async fn open_exec(&mut self) -> Result<Self::Chan, SshError> {
        open_session_channel_bounded(&self.handle).await
    }
}

/// 统一带 10s 超时与 `ChannelOpenFailure` 识别的 `channel_open_session` 封装。
pub async fn open_session_channel_bounded(
    handle: &Handle<ClientHandler>,
) -> Result<Channel<Msg>, SshError> {
    match tokio::time::timeout(OPEN_CHANNEL_TIMEOUT, handle.channel_open_session()).await {
        Ok(Ok(ch)) => Ok(ch),
        Ok(Err(russh::Error::ChannelOpenFailure(reason))) => Err(SshError::ChannelOpenFailed(
            format!("server rejected channel open ({reason:?}); possible sshd MaxSessions limit"),
        )),
        Ok(Err(e)) => Err(SshError::Io(e.to_string())),
        Err(_) => Err(SshError::Io(
            "opening SSH channel timed out after 10s".into(),
        )),
    }
}

/// 全链路按 deadline / cancel 取得会话并短暂持锁开出一条 exec channel。
pub async fn open_exec_on_manager(
    sessions: &SessionManager,
    session_id: &str,
    cancel: &CancellationToken,
    deadline: Option<tokio::time::Instant>,
) -> Result<Channel<Msg>, SshError> {
    let sess = match deadline {
        Some(dl) => tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(SshError::Cancelled),
            _ = tokio::time::sleep_until(dl) => return Err(SshError::TimedOut { partial: String::new() }),
            res = sessions.get_with_cancel(session_id, cancel) => {
                res.ok_or_else(|| {
                    if cancel.is_cancelled() {
                        SshError::Cancelled
                    } else {
                        SshError::NotFound(session_id.to_string())
                    }
                })?
            }
        },
        None => sessions
            .get_with_cancel(session_id, cancel)
            .await
            .ok_or_else(|| {
                if cancel.is_cancelled() {
                    SshError::Cancelled
                } else {
                    SshError::NotFound(session_id.to_string())
                }
            })?,
    };

    let open_fut = async {
        let mut guard = sess.lock().await;
        guard.open_exec().await
    };
    match deadline {
        Some(dl) => tokio::select! {
            biased;
            _ = cancel.cancelled() => Err(SshError::Cancelled),
            _ = tokio::time::sleep_until(dl) => Err(SshError::TimedOut { partial: String::new() }),
            res = open_fut => res,
        },
        None => tokio::select! {
            biased;
            _ = cancel.cancelled() => Err(SshError::Cancelled),
            res = open_fut => res,
        },
    }
}

// ─── 收流 ────────────────────────────────────────────────────────────────────

/// 收流直到 `Eof`/`Close`/流结束，字节**累加进 `out`**。
///
/// 写入调用方的缓冲（而非返回 String）：超时被 `tokio::time::timeout` 切断时，
/// 这个 future 会被丢弃，若字节存在 future 内部就一并丢失——而超时前已产出的
/// stdout 往往正是用户要看的。由调用方持有缓冲即可在超时后取回 partial output。
///
/// 契约（exit-code 处理）：**不**因非零退出码报错，也**不**在 `ExitStatus` 处结束
/// 循环——多数服务器在末批 stdout（乃至 `Eof`）之前就发 `ExitStatus`，在此 break 会
/// 截断仍在途的 stdout（曾导致 OS 探测偶发拿到空输出、回退到 SSH banner）。
async fn drain<C: ExecChannel + ?Sized>(ch: &mut C, out: &mut Vec<u8>) {
    while let Some(msg) = ch.next_msg().await {
        match msg {
            ChannelMsg::Data { ref data } => out.extend_from_slice(&data[..]),
            ChannelMsg::Eof | ChannelMsg::Close => break,
            _ => {}
        }
    }
}

async fn wait_cancel(cancel: &AtomicBool) {
    while !cancel.load(Ordering::Relaxed) {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

#[derive(Clone, Copy)]
enum StopReason {
    Completed,
    TimedOut,
    Cancelled,
}

/// 在**已打开**的 channel 上跑命令并收流；`timeout = None` 表示不限时。
///
/// 超时路径：`close_channel()` + 有界善后 drain（[`CLOSE_DRAIN`]），然后返回
/// [`SshError::TimedOut`]，**其中带上超时前已收到的 stdout**。不依赖 drop future
/// 来收尾——只 drop 不会发 CHANNEL_CLOSE，远端进程会继续跑并占着 sshd 的会话配额。
pub async fn exec_on_channel<C: ExecChannel + ?Sized>(
    ch: &mut C,
    cmd: &str,
    timeout: Option<Duration>,
) -> Result<String, SshError> {
    exec_on_channel_cancellable(ch, cmd, timeout, None).await
}

/// 与 [`exec_on_channel`] 相同，但允许 MCP 客户端断开/取消时显式关闭 channel。
/// `timeout = None` 仍表示没有业务时长上限；取消是调用方主动行为，不是超时。
pub async fn exec_on_channel_cancellable<C: ExecChannel + ?Sized>(
    ch: &mut C,
    cmd: &str,
    timeout: Option<Duration>,
    cancel: Option<&AtomicBool>,
) -> Result<String, SshError> {
    ch.exec_cmd(cmd).await?;
    let mut out: Vec<u8> = Vec::new();
    let stopped = match (timeout, cancel) {
        (None, None) => {
            drain(ch, &mut out).await;
            StopReason::Completed
        }
        (Some(d), None) => tokio::select! {
            _ = drain(ch, &mut out) => StopReason::Completed,
            _ = tokio::time::sleep(d) => StopReason::TimedOut,
        },
        (None, Some(cancel)) => tokio::select! {
            _ = drain(ch, &mut out) => StopReason::Completed,
            _ = wait_cancel(cancel) => StopReason::Cancelled,
        },
        (Some(d), Some(cancel)) => tokio::select! {
            _ = drain(ch, &mut out) => StopReason::Completed,
            _ = tokio::time::sleep(d) => StopReason::TimedOut,
            _ = wait_cancel(cancel) => StopReason::Cancelled,
        },
    };

    match stopped {
        StopReason::Completed => Ok(lossy(out)),
        StopReason::TimedOut | StopReason::Cancelled => {
            let _ = ch.close_channel().await;
            // 善后 drain 仍写入同一缓冲：close 与远端结束之间到达的尾巴也一并消费，
            // 防止遗留 channel 占用 sshd MaxSessions 或反压整条 SSH 连接。
            let _ = tokio::time::timeout(CLOSE_DRAIN, drain(ch, &mut out)).await;
            match stopped {
                StopReason::TimedOut => Err(SshError::TimedOut { partial: lossy(out) }),
                StopReason::Cancelled => Err(SshError::Cancelled),
                StopReason::Completed => unreachable!(),
            }
        }
    }
}

fn lossy(out: Vec<u8>) -> String {
    String::from_utf8_lossy(&out).into_owned()
}

#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CommandReceipt {
    pub exit_code: Option<u32>,
    pub stdout: String,
    pub stderr: String,
    pub truncated: bool,
    pub timed_out: bool,
}

pub(crate) async fn command_receipt<C: ExecChannel>(channel: &mut C, command: &str, limit: Duration, cancel: &CancellationToken) -> Result<CommandReceipt, SshError> {
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let mut exit_code = None;
    let mut truncated = false;
    let read = async {
        channel.exec_cmd(command).await?;
        channel.finish_input().await?;
        while let Some(message) = channel.next_msg().await {
            let (buffer, bytes) = match message {
                ChannelMsg::Data { data } => (&mut stdout, data),
                ChannelMsg::ExtendedData { ext: 1, data } => (&mut stderr, data),
                ChannelMsg::ExitStatus { exit_status } => { exit_code = Some(exit_status); continue; }
                ChannelMsg::Failure => return Err(SshError::Io("exec rejected".into())),
                ChannelMsg::Close => break,
                _ => continue,
            };
            let count = bytes.len().min(16_000 - buffer.len());
            truncated |= count < bytes.len();
            buffer.extend_from_slice(&bytes[..count]);
        }
        Ok(())
    };
    let result = tokio::select! {
        biased;
        _ = cancel.cancelled() => Ok(Err(SshError::Cancelled)),
        result = tokio::time::timeout(limit, read) => result,
    };
    let timed_out = result.is_err();
    let _ = tokio::time::timeout(CLOSE_DRAIN, channel.close_channel()).await;
    if let Ok(result) = result { result?; }
    Ok(CommandReceipt { exit_code, stdout: lossy(stdout), stderr: lossy(stderr), truncated, timed_out })
}

pub async fn run_with_receipt<O: ChannelOpener>(session: &Mutex<O>, command: &str, limit: Duration) -> Result<CommandReceipt, SshError> {
    let mut channel = tokio::time::timeout(Duration::from_secs(5), async { session.lock().await.open_exec().await })
        .await.map_err(|_| SshError::Io("opening exec channel timed out".into()))??;
    command_receipt(&mut channel, command, limit, &CancellationToken::new()).await
}

pub(crate) async fn open_agent_channel(
    manager: &crate::ssh::manager::SessionManager, session_id: &str, target_pty: &str,
) -> Result<Channel<Msg>, SshError> {
    tokio::time::timeout(Duration::from_secs(5), async {
        let session = manager.get(session_id).await.ok_or(SshError::ChannelClosed)?;
        let mut session = session.lock().await;
        if session.get_term(target_pty).is_none_or(|sender| sender.is_closed()) {
            return Err(SshError::ChannelClosed);
        }
        session.open_exec().await
    }).await.map_err(|_| SshError::Io("opening exec channel timed out".into()))?
}

#[tauri::command]
pub async fn ssh_agent_probe(session_id: String, command: String, mgr: tauri::State<'_, std::sync::Arc<crate::ssh::manager::SessionManager>>) -> Result<CommandReceipt, SshError> {
    if !matches!(command.as_str(), "uptime" | "uname -a" | "df -h" | "free -h") {
        return Err(SshError::Io("not a supported independent probe".into()));
    }
    let session = mgr.get(&session_id).await.ok_or(SshError::NotFound(session_id))?;
    run_with_receipt(&session, &command, Duration::from_secs(6)).await
}

// ─── 对外入口 ────────────────────────────────────────────────────────────────

/// 会话锁内**只**开 channel，随即放锁，`exec` 与收流在锁外。
///
/// 这是修掉「长命令占着会话锁」的关键：同会话的 term/sftp/tunnel/其它 exec 在本
/// 命令运行期间可自由拿锁。
pub async fn run_on_session<O: ChannelOpener>(
    session: &Mutex<O>,
    cmd: &str,
    timeout: Option<Duration>,
) -> Result<String, SshError> {
    run_on_session_cancellable(session, cmd, timeout, None).await
}

pub async fn run_on_session_cancellable<O: ChannelOpener>(
    session: &Mutex<O>,
    cmd: &str,
    timeout: Option<Duration>,
    cancel: Option<&AtomicBool>,
) -> Result<String, SshError> {
    let mut ch = {
        let mut guard = session.lock().await;
        guard.open_exec().await?
    }; // ← 锁在此释放，下面全在锁外
    exec_on_channel_cancellable(&mut ch, cmd, timeout, cancel).await
}

/// 已持有 `Handle`（无会话锁）时的入口：扫描期的临时连接、以及 `monitor::sample`。
pub async fn run_cmd(handle: &Handle<ClientHandler>, cmd: &str) -> Result<String, SshError> {
    let mut ch = open_session_channel_bounded(handle).await?;
    exec_on_channel(&mut ch, cmd, None).await
}

// ─── UTF-8 尾部逆向对齐、Head+Tail 有界缓冲与双流公平配额 ─────────────────────

/// 从切片尾部逆向扫描最后 ≤3 字节，剥离末尾被截断的合法多字节 UTF-8 前缀。
/// 逆向扫描避免前文存在非法字节（如 `0xFF`）时 `std::str::from_utf8` 早停而漏检末尾半字符；
/// 最多回退 3 字节，对纯非法字节或 ASCII 返回原长度（零死循环）。
pub fn utf8_safe_prefix_len(bytes: &[u8]) -> usize {
    let len = bytes.len();
    if len == 0 {
        return 0;
    }
    let min_start = len.saturating_sub(3);
    let mut start = len - 1;
    while start > min_start && (bytes[start] & 0xC0) == 0x80 {
        start -= 1;
    }
    let lead = bytes[start];
    if lead < 0x80 {
        return len;
    }
    let expected = if (0xC2..=0xDF).contains(&lead) {
        2
    } else if (0xE0..=0xEF).contains(&lead) {
        3
    } else if (0xF0..=0xF4).contains(&lead) {
        4
    } else {
        // 非法领头字节或连续 >3 个续字节：直接保留交由 from_utf8_lossy 处理。
        return len;
    };
    let tail_len = len - start;
    if tail_len < expected {
        // 后续字节必须全是续字节才是真正被截断的合法前缀。
        if bytes[start + 1..].iter().all(|b| (b & 0xC0) == 0x80) {
            return start;
        }
    }
    len
}

/// 从头部跳过最多 3 个孤立 UTF-8 续字节（`0x80..0xC0`），返回安全起始索引。
pub fn utf8_safe_suffix_start(bytes: &[u8]) -> usize {
    let max_skip = bytes.len().min(3);
    let mut idx = 0;
    while idx < max_skip && (bytes[idx] & 0xC0) == 0x80 {
        idx += 1;
    }
    idx
}

/// 公平双流字节配额：单路有数据时独占 `max_bytes`；双路均有数据时各保底 `max_bytes / 2`，
/// 任一路未用完的余量自动让渡给另一路，杜绝某路饿死。
pub fn split_dual_budget(
    max_bytes: usize,
    stdout_avail: usize,
    stderr_avail: usize,
) -> (usize, usize) {
    if stdout_avail.saturating_add(stderr_avail) <= max_bytes {
        return (stdout_avail, stderr_avail);
    }
    if stdout_avail == 0 {
        return (0, max_bytes.min(stderr_avail));
    }
    if stderr_avail == 0 {
        return (max_bytes.min(stdout_avail), 0);
    }
    let half = max_bytes / 2;
    let other_half = max_bytes - half;
    if stdout_avail < half {
        (stdout_avail, (max_bytes - stdout_avail).min(stderr_avail))
    } else if stderr_avail < other_half {
        ((max_bytes - stderr_avail).min(stdout_avail), stderr_avail)
    } else {
        (half, other_half)
    }
}

/// 有界 Head + Tail 输出缓冲（40% Head + 60% Tail）。未超限时零额外开销完整保留。
#[derive(Debug, Clone)]
pub struct HeadTailBuffer {
    max_bytes: usize,
    head_cap: usize,
    tail_cap: usize,
    head: Vec<u8>,
    tail: VecDeque<u8>,
    total_bytes: u64,
    truncated: bool,
}

impl HeadTailBuffer {
    pub fn new(max_bytes: usize) -> Self {
        let head_cap = (max_bytes * 2) / 5;
        let tail_cap = max_bytes.saturating_sub(head_cap);
        Self {
            max_bytes,
            head_cap,
            tail_cap,
            head: Vec::new(),
            tail: VecDeque::new(),
            total_bytes: 0,
            truncated: false,
        }
    }

    pub fn push(&mut self, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        self.total_bytes = self.total_bytes.saturating_add(data.len() as u64);
        if self.max_bytes == 0 {
            self.truncated = true;
            return;
        }
        if !self.truncated {
            if self.head.len().saturating_add(data.len()) <= self.max_bytes {
                self.head.extend_from_slice(data);
                return;
            }
            // 首次超限：切分 head 到 head_cap，溢出部分迁入 tail。
            self.truncated = true;
            let overflow: Vec<u8> = if self.head.len() > self.head_cap {
                self.head.split_off(self.head_cap)
            } else {
                let take = (self.head_cap - self.head.len()).min(data.len());
                self.head.extend_from_slice(&data[..take]);
                self.push_tail(&data[take..]);
                return;
            };
            self.push_tail(&overflow);
            self.push_tail(data);
        } else {
            self.push_tail(data);
        }
    }

    fn push_tail(&mut self, data: &[u8]) {
        if self.tail_cap == 0 || data.is_empty() {
            return;
        }
        if data.len() >= self.tail_cap {
            self.tail.clear();
            self.tail
                .extend(&data[data.len() - self.tail_cap..]);
            return;
        }
        let excess = self.tail.len().saturating_add(data.len()).saturating_sub(self.tail_cap);
        if excess > 0 {
            self.tail.drain(..excess);
        }
        self.tail.extend(data);
    }

    pub fn total_bytes(&self) -> u64 {
        self.total_bytes
    }

    pub fn is_truncated(&self) -> bool {
        self.truncated
    }

    /// 取末尾最近一行可读文本（扩大至 16 KiB 扫描窗口，先剥离 ANSI 再经统一脱敏器遮罩长 PEM 私钥/凭据，
    /// 限制单行字符数，供 SSE 实时进度展示）。
    pub fn latest_line_preview(&self, max_chars: usize) -> Option<String> {
        const PREVIEW_SCAN_BYTES: usize = 16 * 1024;
        let bytes: Vec<u8> = if self.truncated && !self.tail.is_empty() {
            let take = self.tail.len().min(PREVIEW_SCAN_BYTES);
            self.tail.iter().skip(self.tail.len() - take).copied().collect()
        } else {
            let take = self.head.len().min(PREVIEW_SCAN_BYTES);
            self.head[self.head.len() - take..].to_vec()
        };
        let raw = String::from_utf8_lossy(&bytes);
        let cleaned = strip_ansi_simple(&raw);
        let redacted = crate::mcp::redact::redact_text(&cleaned);
        let line = redacted
            .lines()
            .rev()
            .map(str::trim)
            .find(|l| !l.is_empty())?;
        let mut out = String::new();
        for ch in line.chars().take(max_chars) {
            out.push(ch);
        }
        if out.is_empty() { None } else { Some(out) }
    }

    pub fn render_lossy(&self) -> String {
        if !self.truncated {
            return String::from_utf8_lossy(&self.head).into_owned();
        }
        let head_end = utf8_safe_prefix_len(&self.head);
        let head_str = String::from_utf8_lossy(&self.head[..head_end]);
        let tail_vec: Vec<u8> = self.tail.iter().copied().collect();
        let tail_start = utf8_safe_suffix_start(&tail_vec);
        let tail_slice = &tail_vec[tail_start..];
        let tail_str = String::from_utf8_lossy(tail_slice);
        let kept = (head_end + tail_slice.len()) as u64;
        let omitted = self.total_bytes.saturating_sub(kept);
        format!(
            "{head_str}\n... [truncated: omitted {omitted} bytes out of {} bytes; use read_remote_file or redirect output to a file for full content] ...\n{tail_str}",
            self.total_bytes
        )
    }
}

/// 轻量 ANSI CSI / OSC 控制序列剥离（仅用于 SSE 单行进度摘要）。
pub fn strip_ansi_simple(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            match chars.peek().copied() {
                Some('[') => {
                    chars.next();
                    for ch in chars.by_ref() {
                        if ('@'..='~').contains(&ch) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    chars.next();
                    let mut prev_esc = false;
                    for ch in chars.by_ref() {
                        if ch == '\x07' || (prev_esc && ch == '\\') {
                            break;
                        }
                        prev_esc = ch == '\x1b';
                    }
                }
                _ => {}
            }
        } else if c == '\r' {
            out.push('\n');
        } else if !c.is_control() || c == '\n' || c == '\t' {
            out.push(c);
        }
    }
    out
}

// ─── 安全 POSIX 命令包装（`directory` + `env`）───────────────────────────────

pub fn shell_quote_posix(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

pub fn is_valid_env_key(key: &str) -> bool {
    let mut chars = key.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// 校验并构造远端执行命令：
/// - 拒绝空/纯空白或含 `\0` 的命令、路径、环境变量；
/// - `directory` 与 `env` 均为空时直透 `cmd`（100% 兼容 Windows OpenSSH / 非 POSIX 设备）；
/// - 否则使用 POSIX `CDPATH= cd -- ... && {\n<exports><cmd>\n\n}` 安全包裹（支持 `~`/`~/` 展开，
///   双换行防末尾注释/续行 `\`/heredoc 吞掉 `}`）。
pub fn build_shell_command(
    cmd: &str,
    directory: Option<&str>,
    env: Option<&BTreeMap<String, String>>,
) -> Result<String, String> {
    if cmd.trim().is_empty() {
        return Err("'cmdString' must not be empty".into());
    }
    if cmd.contains('\0') {
        return Err("'cmdString' must not contain NUL bytes".into());
    }

    let dir = directory.filter(|d| !d.is_empty());
    if let Some(d) = dir {
        if d.contains('\0') {
            return Err("'directory' must not contain NUL bytes".into());
        }
    }

    let has_env = if let Some(map) = env {
        if map.len() > ENV_MAX_ENTRIES {
            return Err(format!("'env' exceeds maximum {ENV_MAX_ENTRIES} entries"));
        }
        let mut total = 0usize;
        for (k, v) in map {
            if !is_valid_env_key(k) {
                return Err(format!("invalid environment variable name: '{k}'"));
            }
            if v.contains('\0') {
                return Err(format!("environment variable '{k}' must not contain NUL bytes"));
            }
            total = total.saturating_add(k.len()).saturating_add(v.len());
            if total > ENV_MAX_TOTAL_BYTES {
                return Err(format!("'env' total size exceeds {ENV_MAX_TOTAL_BYTES} bytes"));
            }
        }
        !map.is_empty()
    } else {
        false
    };

    if dir.is_none() && !has_env {
        return Ok(cmd.to_string());
    }

    let mut body = String::new();
    if let Some(map) = env {
        for (k, v) in map {
            body.push_str(&format!("export {k}={}\n", shell_quote_posix(v)));
        }
    }
    body.push_str(cmd);

    match dir {
        Some(d) => {
            let cd_expr = if d == "~" {
                "CDPATH= cd -- \"$HOME\"".to_string()
            } else if let Some(rest) = d.strip_prefix("~/") {
                format!("CDPATH= cd -- \"$HOME\"/{}", shell_quote_posix(rest))
            } else {
                format!("CDPATH= cd -- {}", shell_quote_posix(d))
            };
            Ok(format!("{cd_expr} && {{\n{body}\n\n}}"))
        }
        None => Ok(format!("{{\n{body}\n\n}}")),
    }
}

// ─── 读写分离并发执行（基于 russh Channel::split()，彻底消除单会话循环死锁）───

#[async_trait]
pub trait ExecReadHalf: Send {
    async fn next_msg(&mut self) -> Option<ChannelMsg>;
}

#[async_trait]
pub trait ExecWriteHalf: Send {
    async fn exec_cmd(&mut self, cmd: &str) -> Result<(), SshError>;
    async fn write_data(&mut self, data: Vec<u8>) -> Result<(), SshError>;
    async fn finish_input(&mut self) -> Result<(), SshError>;
    async fn send_signal(&mut self, sig: Sig) -> Result<(), SshError>;
    async fn close_channel(&mut self) -> Result<(), SshError>;
}

#[async_trait]
impl ExecReadHalf for ChannelReadHalf {
    async fn next_msg(&mut self) -> Option<ChannelMsg> {
        self.wait().await
    }
}

#[async_trait]
impl ExecWriteHalf for ChannelWriteHalf<Msg> {
    async fn exec_cmd(&mut self, cmd: &str) -> Result<(), SshError> {
        self.exec(true, cmd).await.map_err(|e| SshError::Io(e.to_string()))
    }
    async fn write_data(&mut self, data: Vec<u8>) -> Result<(), SshError> {
        self.data_bytes(data).await.map_err(|e| SshError::Io(e.to_string()))
    }
    async fn finish_input(&mut self) -> Result<(), SshError> {
        self.eof().await.map_err(|e| SshError::Io(e.to_string()))
    }
    async fn send_signal(&mut self, sig: Sig) -> Result<(), SshError> {
        self.signal(sig).await.map_err(|e| SshError::Io(e.to_string()))
    }
    async fn close_channel(&mut self) -> Result<(), SshError> {
        self.close().await.map_err(|e| SshError::Io(e.to_string()))
    }
}

#[derive(Debug, Clone)]
pub struct ExecProgressSnapshot {
    pub stdout_bytes: u64,
    pub stderr_bytes: u64,
    pub latest_line: Option<String>,
}

pub struct ExecOptions {
    pub stdin: Option<Vec<u8>>,
    pub timeout: Option<Duration>,
    pub max_bytes: usize,
    pub on_progress: Option<Arc<dyn Fn(ExecProgressSnapshot) + Send + Sync>>,
}

impl Default for ExecOptions {
    fn default() -> Self {
        Self {
            stdin: None,
            timeout: None,
            max_bytes: DEFAULT_MAX_OUTPUT_BYTES,
            on_progress: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExecTermStatus {
    Completed,
    TimedOut,
    Cancelled,
    ExecFailed,
    ConnectionLost,
}

#[derive(Debug, Clone)]
pub struct StructuredExecResult {
    pub status: ExecTermStatus,
    pub exit_code: Option<u32>,
    pub exit_signal: Option<String>,
    pub stdout: String,
    pub stderr: String,
    pub stdout_total_bytes: u64,
    pub stderr_total_bytes: u64,
    pub stdout_truncated: bool,
    pub stderr_truncated: bool,
    pub duration_ms: u64,
    /// 仅在 `TimedOut`/`Cancelled` 时有意义：是否在发 `close()` 前观察到远端 `ExitStatus`/`ExitSignal`。
    pub killed_confirmed: Option<bool>,
    pub error: Option<String>,
}

/// 持续消费读半部至多 `limit` 时长（防 `russh` 100 槽 mpsc 反压），更新退出状态与缓冲。
/// 若 `stop_on_exit_status == true`，观察到 `ExitStatus`/`ExitSignal` 或 `Close`/`None` 即提前返回。
/// 优先检查截止时间，防止高频刷屏输出饿死 2s 信号宽限计时器。
async fn drain_read_half_bounded<R: ExecReadHalf + ?Sized>(
    read_half: &mut R,
    stdout: &mut HeadTailBuffer,
    stderr: &mut HeadTailBuffer,
    exit_code: &mut Option<u32>,
    exit_signal: &mut Option<String>,
    limit: Duration,
    stop_on_exit_status: bool,
) -> bool {
    let deadline = tokio::time::Instant::now() + limit;
    loop {
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        let msg = tokio::select! {
            biased;
            _ = tokio::time::sleep_until(deadline) => return false,
            m = read_half.next_msg() => m,
        };
        match msg {
            Some(ChannelMsg::Data { ref data }) => stdout.push(&data[..]),
            Some(ChannelMsg::ExtendedData { ext: 1, ref data }) => stderr.push(&data[..]),
            Some(ChannelMsg::ExitStatus { exit_status }) => {
                *exit_code = Some(exit_status);
                if stop_on_exit_status {
                    return true;
                }
            }
            Some(ChannelMsg::ExitSignal { signal_name, .. }) => {
                *exit_signal = Some(format!("{signal_name:?}"));
                if stop_on_exit_status {
                    return true;
                }
            }
            Some(ChannelMsg::Close) | None => return true,
            _ => {}
        }
    }
}

/// 在已拆分的读写半部上并发执行命令（读永不阻塞、支持可选 stdin + 强制 eof + 两段式诚实终止）。
pub async fn exec_split_channel<R, W>(
    read_half: &mut R,
    write_half: &mut W,
    cmd: &str,
    opts: ExecOptions,
    cancel: &CancellationToken,
) -> Result<StructuredExecResult, SshError>
where
    R: ExecReadHalf + ?Sized,
    W: ExecWriteHalf + ?Sized,
{
    let started = Instant::now();
    if let Some(ref input) = opts.stdin {
        if input.len() > STDIN_MAX_BYTES {
            return Err(SshError::Io(format!(
                "stdin exceeds maximum {} bytes",
                STDIN_MAX_BYTES
            )));
        }
    }

    write_half.exec_cmd(cmd).await?;

    let per_stream_cap = opts.max_bytes.clamp(MIN_MAX_OUTPUT_BYTES, HARD_MAX_OUTPUT_BYTES);
    let mut stdout = HeadTailBuffer::new(per_stream_cap);
    let mut stderr = HeadTailBuffer::new(per_stream_cap);
    let mut exit_code: Option<u32> = None;
    let mut exit_signal: Option<String> = None;
    let mut got_eof = false;
    let mut got_close = false;
    let mut stream_dropped = false;
    let mut exec_rejected = false;
    let mut last_progress = Instant::now() - Duration::from_secs(1);

    let mut stop_reason = ExecTermStatus::Completed;
    let timeout_deadline = opts.timeout.map(|d| tokio::time::Instant::now() + d);
    let timeout_sleep: Option<std::pin::Pin<Box<tokio::time::Sleep>>> =
        timeout_deadline.map(|dl| Box::pin(tokio::time::sleep_until(dl)));
    let mut eof_grace: Option<std::pin::Pin<Box<tokio::time::Sleep>>> = None;

    {
        let stdin_bytes = opts.stdin;
        let stdin_fut = async {
            if let Some(bytes) = stdin_bytes {
                for chunk in bytes.chunks(STDIN_CHUNK_BYTES) {
                    if write_half.write_data(chunk.to_vec()).await.is_err() {
                        break;
                    }
                }
            }
            let _ = write_half.finish_input().await;
        };
        tokio::pin!(stdin_fut);
        let mut stdin_done = false;
        let mut timeout_sleep = timeout_sleep;

        loop {
            // 顶部先检取消与超时截止时间，防止高吞吐刷屏输出饿死控制信号。
            if cancel.is_cancelled() {
                stop_reason = ExecTermStatus::Cancelled;
                break;
            }
            if let Some(dl) = timeout_deadline {
                if tokio::time::Instant::now() >= dl {
                    stop_reason = ExecTermStatus::TimedOut;
                    break;
                }
            }

            // 公平 select!（非 biased），确保高频 stdout 刷屏不会饿死 stdin、timeout、cancel 或 eof_grace。
            tokio::select! {
                _ = cancel.cancelled() => {
                    stop_reason = ExecTermStatus::Cancelled;
                    break;
                }
                _ = async {
                    if let Some(sleep) = timeout_sleep.as_mut() {
                        sleep.await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                } => {
                    stop_reason = ExecTermStatus::TimedOut;
                    break;
                }
                _ = async {
                    if let Some(sleep) = eof_grace.as_mut() {
                        sleep.await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                } => {
                    break;
                }
                _ = &mut stdin_fut, if !stdin_done => {
                    stdin_done = true;
                }
                msg = read_half.next_msg() => match msg {
                    Some(ChannelMsg::Data { ref data }) => {
                        stdout.push(&data[..]);
                        if let Some(cb) = opts.on_progress.as_ref() {
                            if last_progress.elapsed() >= Duration::from_millis(500) {
                                last_progress = Instant::now();
                                cb(ExecProgressSnapshot {
                                    stdout_bytes: stdout.total_bytes(),
                                    stderr_bytes: stderr.total_bytes(),
                                    latest_line: stdout.latest_line_preview(120),
                                });
                            }
                        }
                    }
                    Some(ChannelMsg::ExtendedData { ext: 1, ref data }) => {
                        stderr.push(&data[..]);
                        if let Some(cb) = opts.on_progress.as_ref() {
                            if last_progress.elapsed() >= Duration::from_millis(500) {
                                last_progress = Instant::now();
                                cb(ExecProgressSnapshot {
                                    stdout_bytes: stdout.total_bytes(),
                                    stderr_bytes: stderr.total_bytes(),
                                    latest_line: stderr
                                        .latest_line_preview(120)
                                        .or_else(|| stdout.latest_line_preview(120)),
                                });
                            }
                        }
                    }
                    Some(ChannelMsg::ExitStatus { exit_status }) => {
                        exit_code = Some(exit_status);
                        if got_eof && eof_grace.is_none() {
                            eof_grace = Some(Box::pin(tokio::time::sleep(EOF_CLOSE_GRACE)));
                        }
                    }
                    Some(ChannelMsg::ExitSignal { signal_name, .. }) => {
                        exit_signal = Some(format!("{signal_name:?}"));
                        if got_eof && eof_grace.is_none() {
                            eof_grace = Some(Box::pin(tokio::time::sleep(EOF_CLOSE_GRACE)));
                        }
                    }
                    Some(ChannelMsg::Failure) => {
                        exec_rejected = true;
                        break;
                    }
                    Some(ChannelMsg::Eof) => {
                        got_eof = true;
                        if (exit_code.is_some() || exit_signal.is_some()) && eof_grace.is_none() {
                            eof_grace = Some(Box::pin(tokio::time::sleep(EOF_CLOSE_GRACE)));
                        }
                    }
                    Some(ChannelMsg::Close) => {
                        got_close = true;
                        break;
                    }
                    None => {
                        got_close = true;
                        stream_dropped = true;
                        break;
                    }
                    _ => {}
                },
            }
        }
    } // ← stdin_fut 在此 drop，立即归还 write_half 借用（不卡在 WINDOW_ADJUST）

    if exec_rejected {
        let _ = write_half.close_channel().await;
        return Ok(StructuredExecResult {
            status: ExecTermStatus::ExecFailed,
            exit_code: None,
            exit_signal: None,
            stdout: stdout.render_lossy(),
            stderr: stderr.render_lossy(),
            stdout_total_bytes: stdout.total_bytes(),
            stderr_total_bytes: stderr.total_bytes(),
            stdout_truncated: stdout.is_truncated(),
            stderr_truncated: stderr.is_truncated(),
            duration_ms: started.elapsed().as_millis() as u64,
            killed_confirmed: None,
            error: Some(
                "remote server rejected exec request (possible sshd MaxSessions limit or restricted shell)"
                    .into(),
            ),
        });
    }

    let mut killed_confirmed: Option<bool> = None;
    if matches!(stop_reason, ExecTermStatus::TimedOut | ExecTermStatus::Cancelled) {
        // 两段式诚实终止（严防发 close() 后对端对称 ChannelMsg::Close 产生假阳性）：
        // 1. 先发 SIGTERM 持续读最多 2s；
        let _ = write_half.send_signal(Sig::TERM).await;
        if exit_code.is_none() && exit_signal.is_none() {
            let _ = drain_read_half_bounded(
                read_half,
                &mut stdout,
                &mut stderr,
                &mut exit_code,
                &mut exit_signal,
                SIGNAL_GRACE,
                true,
            )
            .await;
        }
        // 2. 未见退出状态时，仅发 SIGKILL（先不 close()）持续读最多 2s；
        if exit_code.is_none() && exit_signal.is_none() {
            let _ = write_half.send_signal(Sig::KILL).await;
            let _ = drain_read_half_bounded(
                read_half,
                &mut stdout,
                &mut stderr,
                &mut exit_code,
                &mut exit_signal,
                SIGNAL_GRACE,
                true,
            )
            .await;
        }
        // 3. 仅在发 close() 前已观察到 ExitStatus/ExitSignal 时才置 killed_confirmed = true。
        killed_confirmed = Some(exit_code.is_some() || exit_signal.is_some());
        // 4. 发 CHANNEL_CLOSE + 有界 drain 回收槽位；此处收到的对称 Close 绝不翻转 killed_confirmed。
        let _ = write_half.close_channel().await;
        let _ = drain_read_half_bounded(
            read_half,
            &mut stdout,
            &mut stderr,
            &mut exit_code,
            &mut exit_signal,
            CLOSE_DRAIN,
            false,
        )
        .await;
    } else if !got_close {
        // Eof + ExitStatus 宽限到期但服务端迟迟未发 Close：显式关闭回收槽位。
        let _ = write_half.close_channel().await;
    }

    let final_status = if stop_reason == ExecTermStatus::Completed
        && exit_code.is_none()
        && exit_signal.is_none()
        && (!got_eof || stream_dropped)
    {
        ExecTermStatus::ConnectionLost
    } else {
        stop_reason
    };

    Ok(StructuredExecResult {
        status: final_status,
        exit_code,
        exit_signal,
        stdout: stdout.render_lossy(),
        stderr: stderr.render_lossy(),
        stdout_total_bytes: stdout.total_bytes(),
        stderr_total_bytes: stderr.total_bytes(),
        stdout_truncated: stdout.is_truncated(),
        stderr_truncated: stderr.is_truncated(),
        duration_ms: started.elapsed().as_millis() as u64,
        killed_confirmed,
        error: None,
    })
}

/// 在 `SessionManager` 上执行结构化命令（`timeout` 覆盖重连等待 + 开通道 + 执行全链路）。
pub async fn run_structured_on_manager(
    sessions: &SessionManager,
    session_id: &str,
    cmd: &str,
    mut opts: ExecOptions,
    cancel: &CancellationToken,
) -> Result<StructuredExecResult, SshError> {
    let deadline = opts.timeout.map(|d| tokio::time::Instant::now() + d);
    let channel = open_exec_on_manager(sessions, session_id, cancel, deadline).await?;
    // 扣除重连/开通道已耗时，确保总时长不突破调用方指定的 timeout。
    if let Some(dl) = deadline {
        let now = tokio::time::Instant::now();
        if now >= dl {
            let _ = channel.close().await;
            return Err(SshError::TimedOut {
                partial: String::new(),
            });
        }
        opts.timeout = Some(dl - now);
    }
    let (mut read_half, mut write_half) = channel.split();
    exec_split_channel(&mut read_half, &mut write_half, cmd, opts, cancel).await
}

/// 内部原始字节执行结果：不经 256 KiB `HeadTailBuffer` 截断插提示，也不经 `from_utf8_lossy`
/// 破坏二进制/base64/大文件字节，专供 Detached `dd|base64`、`read_remote_file` 大文件 `awk`
/// 与 `list_directory` `ls -lA` 使用。
#[derive(Debug, Clone)]
pub struct RawExecBytes {
    pub status: ExecTermStatus,
    pub exit_code: Option<u32>,
    pub exit_signal: Option<String>,
    pub stdout: Vec<u8>,
    pub stderr: String,
    pub stdout_truncated: bool,
}

const RAW_EXEC_HARD_CAP: usize = 2 * 1024 * 1024;

/// 在 `SessionManager` 上执行命令并无损收集原始 `stdout` 字节至 `hard_stdout_cap`（硬顶 2 MiB）。
pub async fn run_raw_bytes_on_manager(
    sessions: &SessionManager,
    session_id: &str,
    cmd: &str,
    timeout: Option<Duration>,
    hard_stdout_cap: usize,
    cancel: &CancellationToken,
) -> Result<RawExecBytes, SshError> {
    let deadline = timeout.map(|d| tokio::time::Instant::now() + d);
    let channel = open_exec_on_manager(sessions, session_id, cancel, deadline).await?;
    let remaining_deadline = if let Some(dl) = deadline {
        if tokio::time::Instant::now() >= dl {
            let _ = channel.close().await;
            return Err(SshError::TimedOut {
                partial: String::new(),
            });
        }
        Some(dl)
    } else {
        None
    };

    let (mut read_half, mut write_half) = channel.split();
    write_half.exec_cmd(cmd).await?;
    let _ = write_half.finish_input().await;

    let cap = hard_stdout_cap.clamp(512, RAW_EXEC_HARD_CAP);
    let mut stdout = Vec::with_capacity(cap.min(64 * 1024));
    let mut stdout_truncated = false;
    let mut stderr = HeadTailBuffer::new(16 * 1024);
    let mut exit_code: Option<u32> = None;
    let mut exit_signal: Option<String> = None;
    let mut got_eof = false;
    let mut got_close = false;
    let mut stream_dropped = false;
    let mut exec_rejected = false;
    let mut stop_reason = ExecTermStatus::Completed;

    let mut timeout_sleep: Option<std::pin::Pin<Box<tokio::time::Sleep>>> =
        remaining_deadline.map(|dl| Box::pin(tokio::time::sleep_until(dl)));
    let mut eof_grace: Option<std::pin::Pin<Box<tokio::time::Sleep>>> = None;

    loop {
        if cancel.is_cancelled() {
            stop_reason = ExecTermStatus::Cancelled;
            break;
        }
        if let Some(dl) = remaining_deadline {
            if tokio::time::Instant::now() >= dl {
                stop_reason = ExecTermStatus::TimedOut;
                break;
            }
        }
        tokio::select! {
            _ = cancel.cancelled() => {
                stop_reason = ExecTermStatus::Cancelled;
                break;
            }
            _ = async {
                if let Some(sleep) = timeout_sleep.as_mut() {
                    sleep.await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {
                stop_reason = ExecTermStatus::TimedOut;
                break;
            }
            _ = async {
                if let Some(sleep) = eof_grace.as_mut() {
                    sleep.await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {
                break;
            }
            msg = read_half.next_msg() => match msg {
                Some(ChannelMsg::Data { ref data }) => {
                    if stdout.len() < cap {
                        let rem = cap - stdout.len();
                        let take = rem.min(data.len());
                        stdout.extend_from_slice(&data[..take]);
                        if data.len() > take {
                            stdout_truncated = true;
                        }
                    } else if !data.is_empty() {
                        stdout_truncated = true;
                    }
                }
                Some(ChannelMsg::ExtendedData { ext: 1, ref data }) => stderr.push(&data[..]),
                Some(ChannelMsg::ExitStatus { exit_status }) => {
                    exit_code = Some(exit_status);
                    if got_eof && eof_grace.is_none() {
                        eof_grace = Some(Box::pin(tokio::time::sleep(EOF_CLOSE_GRACE)));
                    }
                }
                Some(ChannelMsg::ExitSignal { signal_name, .. }) => {
                    exit_signal = Some(format!("{signal_name:?}"));
                    if got_eof && eof_grace.is_none() {
                        eof_grace = Some(Box::pin(tokio::time::sleep(EOF_CLOSE_GRACE)));
                    }
                }
                Some(ChannelMsg::Failure) => {
                    exec_rejected = true;
                    break;
                }
                Some(ChannelMsg::Eof) => {
                    got_eof = true;
                    if (exit_code.is_some() || exit_signal.is_some()) && eof_grace.is_none() {
                        eof_grace = Some(Box::pin(tokio::time::sleep(EOF_CLOSE_GRACE)));
                    }
                }
                Some(ChannelMsg::Close) => {
                    got_close = true;
                    break;
                }
                None => {
                    got_close = true;
                    stream_dropped = true;
                    break;
                }
                _ => {}
            }
        }
    }

    if exec_rejected {
        let _ = write_half.close_channel().await;
        return Ok(RawExecBytes {
            status: ExecTermStatus::ExecFailed,
            exit_code: None,
            exit_signal: None,
            stdout,
            stderr: stderr.render_lossy(),
            stdout_truncated,
        });
    }

    if matches!(stop_reason, ExecTermStatus::TimedOut | ExecTermStatus::Cancelled) {
        let _ = write_half.send_signal(Sig::TERM).await;
        let _ = write_half.close_channel().await;
        let mut sink_out = HeadTailBuffer::new(512);
        let _ = drain_read_half_bounded(
            &mut read_half,
            &mut sink_out,
            &mut stderr,
            &mut exit_code,
            &mut exit_signal,
            CLOSE_DRAIN,
            false,
        )
        .await;
    } else if !got_close {
        let _ = write_half.close_channel().await;
    }

    let final_status = if stop_reason == ExecTermStatus::Completed
        && exit_code.is_none()
        && exit_signal.is_none()
        && (!got_eof || stream_dropped)
    {
        ExecTermStatus::ConnectionLost
    } else {
        stop_reason
    };

    Ok(RawExecBytes {
        status: final_status,
        exit_code,
        exit_signal,
        stdout,
        stderr: stderr.render_lossy(),
        stdout_truncated,
    })
}

/// 供 `ssh::sftp` 内部变更与探测命令使用的严格检查入口：
/// 遇 `Failure`、`ConnectionLost` 或非零退出码时返回带 stderr 的 `Err`，绝不静默假成功。
pub async fn run_checked_on_manager(
    sessions: &SessionManager,
    session_id: &str,
    cmd: &str,
    cancel: Option<&CancellationToken>,
) -> Result<StructuredExecResult, SshError> {
    let fallback = CancellationToken::new();
    let token = cancel.unwrap_or(&fallback);
    let res = run_structured_on_manager(
        sessions,
        session_id,
        cmd,
        ExecOptions {
            max_bytes: DEFAULT_MAX_OUTPUT_BYTES,
            ..Default::default()
        },
        token,
    )
    .await?;
    match res.status {
        ExecTermStatus::ExecFailed => Err(SshError::ChannelOpenFailed(
            res.error
                .unwrap_or_else(|| "remote server rejected exec request".into()),
        )),
        ExecTermStatus::Cancelled => Err(SshError::Cancelled),
        ExecTermStatus::TimedOut => Err(SshError::TimedOut {
            partial: res.stdout,
        }),
        ExecTermStatus::ConnectionLost => Err(SshError::ChannelClosed),
        ExecTermStatus::Completed => match res.exit_code {
            Some(0) => Ok(res),
            Some(code) => {
                let detail = res.stderr.trim();
                let msg = if detail.is_empty() {
                    format!("remote command exited with code {code}")
                } else {
                    format!("remote command exited with code {code}: {detail}")
                };
                Err(SshError::Sftp(msg))
            }
            None => {
                if let Some(sig) = res.exit_signal {
                    Err(SshError::Sftp(format!("remote command killed by signal {sig}")))
                } else {
                    // 某些极简 SSH 服务端可能不发 ExitStatus 但正常 EOF/Close。
                    Ok(res)
                }
            }
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use tokio::sync::oneshot;

    /// 假 channel：按脚本逐条吐消息（`ChannelMsg` 非 `Clone`，故用 `VecDeque` 弹出）。
    /// `hang_at_end` 为 true 时脚本吐完后 `next_msg` 永挂（模拟远端命令仍在跑）。
    struct FakeChan {
        script: std::collections::VecDeque<ChannelMsg>,
        hang_at_end: bool,
        /// true = 服务器无视 CHANNEL_CLOSE（善后 drain 只能靠 CLOSE_DRAIN 兜底）。
        ignore_close: bool,
        closed: Arc<AtomicUsize>,
        /// 第一次 next_msg 时发信号 / 等许可，用于并发探锁。
        started: Option<oneshot::Sender<()>>,
        resume: Option<oneshot::Receiver<()>>,
    }

    impl FakeChan {
        fn new(script: Vec<ChannelMsg>) -> Self {
            Self {
                script: script.into(),
                hang_at_end: false,
                ignore_close: false,
                closed: Arc::new(AtomicUsize::new(0)),
                started: None,
                resume: None,
            }
        }
        /// 远端命令一直在跑；收到 close 后正常结束流（善后 drain 立即返回）。
        fn hanging() -> Self {
            Self { hang_at_end: true, ..Self::new(vec![]) }
        }
        /// 远端命令一直在跑，且不回 CHANNEL_CLOSE：善后 drain 走 CLOSE_DRAIN 兜底。
        fn never_closes() -> Self {
            Self { hang_at_end: true, ignore_close: true, ..Self::new(vec![]) }
        }
        fn data(s: &str) -> ChannelMsg {
            ChannelMsg::Data { data: bytes::Bytes::from(s.as_bytes().to_vec()) }
        }
    }

    #[async_trait]
    impl ExecChannel for FakeChan {
        async fn finish_input(&mut self) -> Result<(), SshError> { Ok(()) }
        async fn exec_cmd(&mut self, _cmd: &str) -> Result<(), SshError> {
            Ok(())
        }
        async fn next_msg(&mut self) -> Option<ChannelMsg> {
            if let Some(tx) = self.started.take() {
                let _ = tx.send(());
            }
            if let Some(rx) = self.resume.take() {
                let _ = rx.await;
            }
            if let Some(msg) = self.script.pop_front() {
                return Some(msg);
            }
            if self.hang_at_end {
                std::future::pending::<()>().await;
            }
            None
        }
        async fn close_channel(&mut self) -> Result<(), SshError> {
            self.closed.fetch_add(1, Ordering::SeqCst);
            // 守规矩的服务器收到 close 就结束流；ignore_close 模拟不结束的那种。
            if !self.ignore_close {
                self.hang_at_end = false;
            }
            Ok(())
        }
    }

    #[tokio::test]
    async fn cancelled_background_receipt_closes_without_submitting_or_reporting_success() {
        let cancel = CancellationToken::new();
        cancel.cancel();
        let mut channel = FakeChan::hanging();
        let (started, mut received) = tokio::sync::oneshot::channel();
        channel.started = Some(started);
        let result = command_receipt(&mut channel, "fixture", Duration::from_secs(1), &cancel).await;
        assert!(matches!(result, Err(SshError::Cancelled)));
        assert!(received.try_recv().is_err());
        assert_eq!(channel.closed.load(Ordering::SeqCst), 1);

        let cancel = CancellationToken::new();
        let (started, received) = tokio::sync::oneshot::channel();
        let mut channel = FakeChan::hanging();
        channel.started = Some(started);
        let closed = channel.closed.clone();
        let signal = cancel.clone();
        let run = tokio::spawn(async move { command_receipt(&mut channel, "fixture", Duration::from_secs(60), &signal).await });
        received.await.unwrap();
        cancel.cancel();
        assert!(matches!(tokio::time::timeout(Duration::from_secs(1), run).await.unwrap().unwrap(), Err(SshError::Cancelled)));
        assert_eq!(closed.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn receipt_waits_past_eof_for_exit_and_bounds_both_streams() {
        let mut ch = FakeChan::new(vec![FakeChan::data(&"a".repeat(40_000)), ChannelMsg::ExtendedData { ext: 1, data: bytes::Bytes::from_static(b"oops") }, ChannelMsg::Eof, ChannelMsg::ExitStatus { exit_status: 7 }, ChannelMsg::Close]);
        let receipt = command_receipt(&mut ch, "example", Duration::from_secs(1), &CancellationToken::new()).await.unwrap();
        assert_eq!(receipt.exit_code, Some(7));
        assert!(receipt.truncated && receipt.stdout.len() <= 32_000);
        assert_eq!(receipt.stderr, "oops");
        let mut disconnected = FakeChan::new(vec![ChannelMsg::Eof, ChannelMsg::Close]);
        assert_eq!(command_receipt(&mut disconnected, "example", Duration::from_secs(1), &CancellationToken::new()).await.unwrap().exit_code, None);
    }

    struct FakeOpener {
        chan: Option<FakeChan>,
        opens: AtomicUsize,
    }

    impl FakeOpener {
        fn new(chan: FakeChan) -> Self {
            Self { chan: Some(chan), opens: AtomicUsize::new(0) }
        }
    }

    #[async_trait]
    impl ChannelOpener for FakeOpener {
        type Chan = FakeChan;
        async fn open_exec(&mut self) -> Result<Self::Chan, SshError> {
            self.opens.fetch_add(1, Ordering::SeqCst);
            Ok(self.chan.take().expect("open_exec 只应被调用一次"))
        }
    }

    // ── 收流契约 ──────────────────────────────────────────────────────────

    #[tokio::test]
    async fn collects_data_until_eof() {
        let mut ch = FakeChan::new(vec![
            FakeChan::data("hello "),
            FakeChan::data("world"),
            ChannelMsg::Eof,
        ]);
        let out = exec_on_channel(&mut ch, "echo", None).await.unwrap();
        assert_eq!(out, "hello world");
    }

    #[tokio::test]
    async fn exit_status_does_not_truncate_trailing_stdout() {
        // 回归护栏：ExitStatus 常早于末批 stdout 到达，在此 break 会截断输出。
        let mut ch = FakeChan::new(vec![
            FakeChan::data("part1 "),
            ChannelMsg::ExitStatus { exit_status: 1 },
            FakeChan::data("part2"),
            ChannelMsg::Eof,
        ]);
        let out = exec_on_channel(&mut ch, "false", None).await.unwrap();
        assert_eq!(out, "part1 part2", "非零退出码不报错、ExitStatus 不终止收流");
    }

    #[tokio::test]
    async fn cancellation_closes_and_drains_the_channel() {
        let mut ch = FakeChan::hanging();
        let closed = ch.closed.clone();
        let cancel = AtomicBool::new(true);
        let err = exec_on_channel_cancellable(&mut ch, "sleep 999", None, Some(&cancel))
            .await
            .unwrap_err();
        assert!(matches!(err, SshError::Cancelled));
        assert_eq!(closed.load(Ordering::SeqCst), 1);
    }

    // ── 超时收尾 ──────────────────────────────────────────────────────────

    #[tokio::test]
    async fn timeout_closes_channel_and_reports_timeout() {
        // 用短真实时长（而非 start_paused）以免为测试引入 tokio test-util feature。
        let mut ch = FakeChan::hanging();
        let closed = ch.closed.clone();
        let err = exec_on_channel(&mut ch, "sleep 420", Some(Duration::from_millis(20)))
            .await
            .expect_err("必须超时");
        assert!(matches!(err, SshError::TimedOut { .. }), "得到 {err:?}");
        assert_eq!(closed.load(Ordering::SeqCst), 1, "超时必须显式 close，而非仅 drop future");
    }

    #[tokio::test]
    async fn timeout_preserves_stdout_received_before_deadline() {
        // 回归护栏：长命令跑了一段才超时，那段 stdout 不能随 future 一起丢掉。
        let (started_tx, started_rx) = oneshot::channel();
        let (resume_tx, resume_rx) = oneshot::channel();
        let mut ch = FakeChan::new(vec![FakeChan::data("line1\nline2\n")]);
        ch.hang_at_end = true; // 吐完这批就挂住，模拟命令仍在跑
        ch.started = Some(started_tx);
        ch.resume = Some(resume_rx);
        // 让首批数据先落地，再放行进入挂起。
        tokio::spawn(async move {
            started_rx.await.unwrap();
            resume_tx.send(()).unwrap();
        });

        let err = exec_on_channel(&mut ch, "tail -f log", Some(Duration::from_millis(50)))
            .await
            .expect_err("必须超时");
        match err {
            SshError::TimedOut { partial } => {
                assert_eq!(partial, "line1\nline2\n", "超时前的 stdout 必须随错误带回");
            }
            other => panic!("期望 TimedOut，得到 {other:?}"),
        }
    }

    #[tokio::test]
    async fn timeout_returns_even_if_server_never_closes() {
        // close 后远端不回 CHANNEL_CLOSE：善后 drain 必须**有上界**（在 CLOSE_DRAIN 处
        // 被切断），而不是永久挂住调用方。故耗时应 ≈ CLOSE_DRAIN，且不超过它太多。
        let mut ch = FakeChan::never_closes();
        let t0 = std::time::Instant::now();
        let r = exec_on_channel(&mut ch, "sleep 420", Some(Duration::from_millis(20))).await;
        let elapsed = t0.elapsed();
        assert!(matches!(r, Err(SshError::TimedOut { .. })));
        assert!(
            elapsed < CLOSE_DRAIN + Duration::from_millis(500),
            "善后 drain 必须在 CLOSE_DRAIN 处被切断，实际耗时 {elapsed:?}"
        );
    }

    #[tokio::test]
    async fn wellbehaved_server_close_returns_promptly() {
        // 守规矩的服务器收到 close 即结束流 → 不应白等满 CLOSE_DRAIN。
        let mut ch = FakeChan::hanging();
        let t0 = std::time::Instant::now();
        let r = exec_on_channel(&mut ch, "sleep 420", Some(Duration::from_millis(20))).await;
        assert!(matches!(r, Err(SshError::TimedOut { .. })));
        assert!(t0.elapsed() < CLOSE_DRAIN, "实际耗时 {:?}", t0.elapsed());
    }

    // ── 根因：锁粒度 ──────────────────────────────────────────────────────

    #[tokio::test]
    async fn session_lock_is_released_while_command_runs() {
        // 本测试是这次修复的核心断言：命令仍在收流时，同会话的其它操作必须能拿到锁。
        let (started_tx, started_rx) = oneshot::channel();
        let (resume_tx, resume_rx) = oneshot::channel();
        let mut chan = FakeChan::new(vec![FakeChan::data("done"), ChannelMsg::Eof]);
        chan.started = Some(started_tx);
        chan.resume = Some(resume_rx);

        let sess = Arc::new(Mutex::new(FakeOpener::new(chan)));
        let sess2 = sess.clone();
        let task = tokio::spawn(async move { run_on_session(&sess2, "sleep 420", None).await });

        // 等命令进入收流阶段（channel 已开、exec 已发）。
        started_rx.await.unwrap();
        assert!(
            sess.try_lock().is_ok(),
            "命令收流期间会话锁必须是空闲的——否则同会话 term/sftp/其它 exec 会被堵到超时"
        );

        resume_tx.send(()).unwrap();
        assert_eq!(task.await.unwrap().unwrap(), "done");
        assert_eq!(sess.lock().await.opens.load(Ordering::SeqCst), 1);
    }

    // ── M1 新增：UTF-8 对齐、HeadTailBuffer、双流配额、安全命令包装与读写分离 ──

    #[test]
    fn utf8_safe_prefix_len_handles_multibyte_and_leading_invalid_bytes() {
        let zh = "你好世界".as_bytes(); // 12 bytes, 3 each
        assert_eq!(utf8_safe_prefix_len(zh), 12);
        assert_eq!(utf8_safe_prefix_len(&zh[..4]), 3);
        assert_eq!(utf8_safe_prefix_len(&zh[..5]), 3);
        assert_eq!(utf8_safe_prefix_len(&zh[..6]), 6);

        // 前文含非法 0xFF，末尾为「你」前 2 字节：逆向扫描必须识别并保留合法边界 1。
        let mixed = [0xFFu8, 0xE4, 0xBD];
        assert_eq!(utf8_safe_prefix_len(&mixed), 1);

        // 连续 4 个裸续字节：不回退，交 lossy 推进防死循环。
        let invalid = [0x80u8, 0x80, 0x80, 0x80];
        assert_eq!(utf8_safe_prefix_len(&invalid), 4);
    }

    #[test]
    fn head_tail_buffer_preserves_small_and_truncates_large_utf8_safely() {
        let mut small = HeadTailBuffer::new(64);
        small.push("hello 你好".as_bytes());
        assert!(!small.is_truncated());
        assert_eq!(small.render_lossy(), "hello 你好");

        let mut big = HeadTailBuffer::new(100);
        let payload = "头部内容-".repeat(10) + &"中".repeat(200) + &"-尾部内容".repeat(10);
        big.push(payload.as_bytes());
        assert!(big.is_truncated());
        assert_eq!(big.total_bytes(), payload.len() as u64);
        let rendered = big.render_lossy();
        assert!(rendered.starts_with("头部内容-"));
        assert!(rendered.contains("truncated: omitted"));
        assert!(rendered.ends_with("-尾部内容"));
        assert!(!rendered.contains('\u{FFFD}'), "UTF-8 边界截断不应产生乱码: {rendered}");
    }

    #[test]
    fn split_dual_budget_is_fair_and_transfers_unused_quota() {
        assert_eq!(split_dual_budget(512, 100, 100), (100, 100));
        assert_eq!(split_dual_budget(512, 1000, 0), (512, 0));
        assert_eq!(split_dual_budget(512, 0, 1000), (0, 512));
        assert_eq!(split_dual_budget(512, 1000, 1000), (256, 256));
        assert_eq!(split_dual_budget(512, 50, 1000), (50, 462));
        assert_eq!(split_dual_budget(512, 1000, 60), (452, 60));
    }

    #[test]
    fn build_shell_command_passes_through_plain_and_guards_dir_env() {
        assert_eq!(build_shell_command("dir /b", None, None).unwrap(), "dir /b");
        assert!(build_shell_command("   ", None, None).is_err());
        assert!(build_shell_command("echo a\0b", None, None).is_err());

        let with_dir = build_shell_command("echo a; echo b # c", Some("~/app"), None).unwrap();
        assert!(with_dir.starts_with("CDPATH= cd -- \"$HOME\"/'app' && {\n"));
        assert!(with_dir.ends_with("\n\n}"));

        let mut env = BTreeMap::new();
        env.insert("FOO_1".into(), "a'b".into());
        let with_env = build_shell_command("printenv", Some("/srv/app"), Some(&env)).unwrap();
        assert!(with_env.contains("CDPATH= cd -- '/srv/app' && {"));
        assert!(with_env.contains("export FOO_1='a'\\''b'"));

        let mut bad_env = BTreeMap::new();
        bad_env.insert("1BAD".into(), "x".into());
        assert!(build_shell_command("ok", None, Some(&bad_env)).is_err());
    }

    struct MockSplitRead {
        rx: tokio::sync::mpsc::Receiver<ChannelMsg>,
    }

    struct MockSplitWrite {
        exec_tx: Option<tokio::sync::oneshot::Sender<String>>,
        data_tx: tokio::sync::mpsc::Sender<Vec<u8>>,
        eof_sent: Arc<AtomicBool>,
        signals: Arc<std::sync::Mutex<Vec<String>>>,
        closed: Arc<AtomicBool>,
        /// 若设置，调用 `close_channel()` 时自动向读侧回送一个对称 `ChannelMsg::Close`（模拟 RFC 4254）。
        echo_close_tx: Option<tokio::sync::mpsc::Sender<ChannelMsg>>,
    }

    #[async_trait]
    impl ExecReadHalf for MockSplitRead {
        async fn next_msg(&mut self) -> Option<ChannelMsg> {
            self.rx.recv().await
        }
    }

    #[async_trait]
    impl ExecWriteHalf for MockSplitWrite {
        async fn exec_cmd(&mut self, cmd: &str) -> Result<(), SshError> {
            if let Some(tx) = self.exec_tx.take() {
                let _ = tx.send(cmd.to_string());
            }
            Ok(())
        }
        async fn write_data(&mut self, data: Vec<u8>) -> Result<(), SshError> {
            self.data_tx
                .send(data)
                .await
                .map_err(|_| SshError::ChannelClosed)
        }
        async fn finish_input(&mut self) -> Result<(), SshError> {
            self.eof_sent.store(true, Ordering::SeqCst);
            Ok(())
        }
        async fn send_signal(&mut self, sig: Sig) -> Result<(), SshError> {
            self.signals.lock().unwrap().push(format!("{sig:?}"));
            Ok(())
        }
        async fn close_channel(&mut self) -> Result<(), SshError> {
            self.closed.store(true, Ordering::SeqCst);
            if let Some(tx) = self.echo_close_tx.take() {
                let _ = tx.send(ChannelMsg::Close).await;
            }
            Ok(())
        }
    }

    #[tokio::test]
    async fn split_channel_streams_stdin_concurrently_with_stdout_and_stderr() {
        let (msg_tx, msg_rx) = tokio::sync::mpsc::channel(4);
        let (data_tx, mut data_rx) = tokio::sync::mpsc::channel(2);
        let eof_sent = Arc::new(AtomicBool::new(false));
        let signals = Arc::new(std::sync::Mutex::new(Vec::new()));
        let closed = Arc::new(AtomicBool::new(false));

        let mut reader = MockSplitRead { rx: msg_rx };
        let mut writer = MockSplitWrite {
            exec_tx: None,
            data_tx,
            eof_sent: eof_sent.clone(),
            signals,
            closed,
            echo_close_tx: None,
        };

        // 模拟远端：每收到一块 stdin 就回写 stdout 与 stderr（双向背压若串行必死锁）。
        let stdin_payload = vec![b'x'; 256 * 1024];
        let expected_len = stdin_payload.len();
        let peer = tokio::spawn(async move {
            let mut got = 0usize;
            while let Some(chunk) = data_rx.recv().await {
                got += chunk.len();
                msg_tx
                    .send(ChannelMsg::Data {
                        data: bytes::Bytes::from(chunk),
                    })
                    .await
                    .unwrap();
                if got >= expected_len {
                    break;
                }
            }
            msg_tx
                .send(ChannelMsg::ExtendedData {
                    ext: 1,
                    data: bytes::Bytes::from_static(b"warn-line\n"),
                })
                .await
                .unwrap();
            msg_tx.send(ChannelMsg::Eof).await.unwrap();
            msg_tx
                .send(ChannelMsg::ExitStatus { exit_status: 2 })
                .await
                .unwrap();
            msg_tx.send(ChannelMsg::Close).await.unwrap();
        });

        let res = exec_split_channel(
            &mut reader,
            &mut writer,
            "cat",
            ExecOptions {
                stdin: Some(stdin_payload),
                max_bytes: 1024,
                ..Default::default()
            },
            &CancellationToken::new(),
        )
        .await
        .unwrap();
        peer.await.unwrap();

        assert_eq!(res.status, ExecTermStatus::Completed);
        assert_eq!(res.exit_code, Some(2));
        assert_eq!(res.stdout_total_bytes, expected_len as u64);
        assert!(res.stdout_truncated);
        assert_eq!(res.stderr, "warn-line\n");
        assert!(eof_sent.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn split_channel_aborts_blocked_stdin_on_exec_failure() {
        let (msg_tx, msg_rx) = tokio::sync::mpsc::channel(4);
        // 容量 1 且不消费，模拟远端窗口耗尽阻塞 write_data。
        let (data_tx, _never_read) = tokio::sync::mpsc::channel(1);
        let mut reader = MockSplitRead { rx: msg_rx };
        let mut writer = MockSplitWrite {
            exec_tx: None,
            data_tx,
            eof_sent: Arc::new(AtomicBool::new(false)),
            signals: Arc::new(std::sync::Mutex::new(Vec::new())),
            closed: Arc::new(AtomicBool::new(false)),
            echo_close_tx: None,
        };

        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            let _ = msg_tx.send(ChannelMsg::Failure).await;
        });

        let res = tokio::time::timeout(
            Duration::from_secs(2),
            exec_split_channel(
                &mut reader,
                &mut writer,
                "blocked",
                ExecOptions {
                    stdin: Some(vec![b'a'; 128 * 1024]),
                    ..Default::default()
                },
                &CancellationToken::new(),
            ),
        )
        .await
        .expect("Failure must abort blocked stdin writer immediately")
        .unwrap();

        assert_eq!(res.status, ExecTermStatus::ExecFailed);
        assert!(res.error.unwrap().contains("rejected"));
    }

    #[tokio::test]
    async fn split_channel_waits_past_eof_until_exit_status_arrives() {
        let (msg_tx, msg_rx) = tokio::sync::mpsc::channel(8);
        let (data_tx, _rx) = tokio::sync::mpsc::channel(4);
        let mut reader = MockSplitRead { rx: msg_rx };
        let mut writer = MockSplitWrite {
            exec_tx: None,
            data_tx,
            eof_sent: Arc::new(AtomicBool::new(false)),
            signals: Arc::new(std::sync::Mutex::new(Vec::new())),
            closed: Arc::new(AtomicBool::new(false)),
            echo_close_tx: None,
        };

        // 模拟 `exec >/dev/null 2>&1; sleep 0.7; exit 7`：先发 Eof，超过 500ms 后才发 ExitStatus。
        tokio::spawn(async move {
            msg_tx.send(ChannelMsg::Eof).await.unwrap();
            tokio::time::sleep(Duration::from_millis(650)).await;
            msg_tx
                .send(ChannelMsg::ExitStatus { exit_status: 7 })
                .await
                .unwrap();
            msg_tx.send(ChannelMsg::Close).await.unwrap();
        });

        let res = exec_split_channel(
            &mut reader,
            &mut writer,
            "silent-job",
            ExecOptions::default(),
            &CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(res.status, ExecTermStatus::Completed);
        assert_eq!(res.exit_code, Some(7));
    }

    #[tokio::test]
    async fn split_channel_honest_termination_rejects_false_positive_from_close_echo() {
        let (msg_tx, msg_rx) = tokio::sync::mpsc::channel(8);
        let (data_tx, _rx) = tokio::sync::mpsc::channel(4);
        let signals = Arc::new(std::sync::Mutex::new(Vec::new()));
        let closed = Arc::new(AtomicBool::new(false));
        let mut reader = MockSplitRead { rx: msg_rx };
        let mut writer = MockSplitWrite {
            exec_tx: None,
            data_tx,
            eof_sent: Arc::new(AtomicBool::new(false)),
            signals: signals.clone(),
            closed: closed.clone(),
            // 模拟老旧 sshd：忽略 TERM/KILL，但收到本地 close() 后按 RFC 4254 回对称 Close。
            echo_close_tx: Some(msg_tx),
        };

        let res = exec_split_channel(
            &mut reader,
            &mut writer,
            "sleep 999",
            ExecOptions {
                timeout: Some(Duration::from_millis(20)),
                ..Default::default()
            },
            &CancellationToken::new(),
        )
        .await
        .unwrap();

        assert_eq!(res.status, ExecTermStatus::TimedOut);
        assert_eq!(
            res.killed_confirmed,
            Some(false),
            "发 close() 后收到的对称 Close 绝不能假判为 killed_confirmed = true"
        );
        assert_eq!(*signals.lock().unwrap(), vec!["TERM", "KILL"]);
        assert!(closed.load(Ordering::SeqCst));
    }

    #[test]
    fn head_tail_latest_line_preview_redacts_long_pem_private_key() {
        let mut buf = HeadTailBuffer::new(64 * 1024);
        let mut pem = String::from("-----BEGIN OPENSSH PRIVATE KEY-----\n");
        for i in 0..40 {
            pem.push_str(&format!("b3BlbnNzaC1rZXktdjEAAAAACm5vbmUAAAB{:04}\n", i));
        }
        pem.push_str("-----END OPENSSH PRIVATE KEY-----\n");
        assert!(pem.len() > 1600, "real RSA/OpenSSH private key exceeds 512 bytes");
        buf.push(pem.as_bytes());
        let preview = buf.latest_line_preview(120).unwrap_or_default();
        assert!(
            !preview.contains("b3BlbnNzaC1rZXktdjE"),
            "SSE preview must redact long PEM private key body, got: {preview}"
        );
        assert!(preview.contains("[REDACTED PRIVATE KEY]"), "got: {preview}");
    }

    #[tokio::test]
    async fn split_channel_flood_does_not_starve_timeout_or_cancel_and_detects_eof_drop() {
        // 1) 高频刷屏流下 timeout 必须按期触发，绝不被 biased select 饿死。
        let (msg_tx, msg_rx) = tokio::sync::mpsc::channel(64);
        let (data_tx, _rx) = tokio::sync::mpsc::channel(4);
        let signals = Arc::new(std::sync::Mutex::new(Vec::new()));
        let closed = Arc::new(AtomicBool::new(false));
        let mut reader = MockSplitRead { rx: msg_rx };
        let mut writer = MockSplitWrite {
            exec_tx: None,
            data_tx,
            eof_sent: Arc::new(AtomicBool::new(false)),
            signals: signals.clone(),
            closed: closed.clone(),
            echo_close_tx: None,
        };
        let flood_task = tokio::spawn(async move {
            static CHUNK: [u8; 4096] = [b'X'; 4096];
            for _ in 0..20_000 {
                if msg_tx
                    .send(ChannelMsg::Data {
                        data: CHUNK.as_slice().into(),
                    })
                    .await
                    .is_err()
                {
                    break;
                }
            }
        });
        let res = tokio::time::timeout(
            Duration::from_secs(6),
            exec_split_channel(
                &mut reader,
                &mut writer,
                "yes",
                ExecOptions {
                    timeout: Some(Duration::from_millis(50)),
                    ..Default::default()
                },
                &CancellationToken::new(),
            ),
        )
        .await
        .expect("flooding output must not starve timeout or drain grace")
        .unwrap();
        flood_task.abort();
        assert_eq!(res.status, ExecTermStatus::TimedOut);

        // 2) Eof 后无 ExitStatus 且连接直接掉流（None，非 Close）→ 必须判 ConnectionLost。
        let (msg_tx2, msg_rx2) = tokio::sync::mpsc::channel(8);
        let (data_tx2, _rx2) = tokio::sync::mpsc::channel(4);
        let mut reader2 = MockSplitRead { rx: msg_rx2 };
        let mut writer2 = MockSplitWrite {
            exec_tx: None,
            data_tx: data_tx2,
            eof_sent: Arc::new(AtomicBool::new(false)),
            signals: Arc::new(std::sync::Mutex::new(Vec::new())),
            closed: Arc::new(AtomicBool::new(false)),
            echo_close_tx: None,
        };
        tokio::spawn(async move {
            msg_tx2.send(ChannelMsg::Eof).await.unwrap();
            // 直接 drop msg_tx2 模拟传输层突然中断（不发 ExitStatus 也不发 Close）。
        });
        let res2 = exec_split_channel(
            &mut reader2,
            &mut writer2,
            "drop-after-eof",
            ExecOptions::default(),
            &CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(res2.status, ExecTermStatus::ConnectionLost);
    }
}
