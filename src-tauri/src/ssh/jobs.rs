//! MCP 长程 SSH 异步作业引擎（`McpJobManager`）。
//!
//! - Milestone 2：跨全平台（Linux/macOS/Windows/ESXi）零远端侵入的 Attached 作业引擎：
//!   * 两层锁严格单向（`inner` 表锁不跨 `.await` → 单作业 `entry.state` 锁）；
//!   * RAII 单会话 Attached 槽位预留（每会话上限 2，保护 OpenSSH `MaxSessions=10`）；
//!   * 注册后无锁 `session_snapshot` 二次验活（封死 `ssh_disconnect` TOCTOU）；
//!   * `VecDeque<u8>` 2 MiB `RingLogBuffer`（O(1) 驱逐 + 头部跳 ≤3 续字节 + 尾部逆向 UTF-8 对齐）；
//!   * 服务端默认推进游标 + 不透明 `cursor`/`nextCursor` + 公平双流配额；
//!   * `watch<u64>` 标准等待协议（`borrow_and_update` + 醒来循环重检）；
//!   * `Terminating` 态合流 + 两段式诚实终止（`TERM(2s) → KILL(2s) → 仅发 close 前判 killedConfirmed → close + 2s drain`）。

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use russh::{ChannelMsg, Sig};
use serde::Serialize;
use tokio::sync::{mpsc, watch};
use tokio_util::sync::CancellationToken;

use crate::mcp::core::McpOwner;
use crate::mcp::redact::redact_text;
use crate::ssh::detached::{
    align_detached_bytes, build_detached_cancel_script, build_detached_cleanup_cmd,
    build_detached_launcher_script, build_detached_probe_script, parse_detached_cancel_outcome,
    parse_detached_launch_output, parse_detached_probe_output, sftp_read_range_bounded,
    DetachedCancelOutcome, DetachedMeta,
};
use crate::ssh::exec::{
    open_exec_on_manager, run_raw_bytes_on_manager, run_structured_on_manager, split_dual_budget,
    strip_ansi_simple, utf8_safe_prefix_len, ExecOptions, ExecReadHalf, ExecTermStatus,
    ExecWriteHalf, DEFAULT_MAX_OUTPUT_BYTES, HARD_MAX_OUTPUT_BYTES, MIN_MAX_OUTPUT_BYTES,
    STDIN_MAX_BYTES,
};
use crate::ssh::manager::{SessionHealth, SessionManager};
use crate::ssh::SshError;

pub const DEFAULT_EXEC_WAIT_MS: u64 = 20_000;
pub const DEFAULT_POLL_WAIT_MS: u64 = 15_000;
pub const MAX_WAIT_MS: u64 = 50_000;
pub const RING_LOG_CAP: usize = 2 * 1024 * 1024;
pub const MAX_ATTACHED_PER_SESSION: usize = 2;
pub const MAX_ACTIVE_PER_OWNER: usize = 16;
pub const MAX_COMPLETED_PER_OWNER: usize = 32;
pub const COMPLETED_TTL: Duration = Duration::from_secs(30 * 60);

const STDIN_CHUNK_BYTES: usize = 32 * 1024;
const EOF_CLOSE_GRACE: Duration = Duration::from_millis(500);
const SIGNAL_GRACE: Duration = Duration::from_secs(2);
const CLOSE_DRAIN: Duration = Duration::from_secs(2);
const TERMINATE_WAIT_CAP: Duration = Duration::from_millis(6_500);
const SESSION_REMOVE_CLEANUP_CAP: Duration = Duration::from_millis(500);

// ─── 环形字节缓冲（O(1) 驱逐 + 头部跳续字节 + 尾部逆向 UTF-8 对齐）────────────

#[derive(Debug)]
pub struct RingLogBuffer {
    buf: VecDeque<u8>,
    base_offset: u64,
    cap: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RingReadSlice {
    pub text: String,
    pub next_offset: u64,
    pub dropped_bytes: u64,
    pub more_available: bool,
}

impl RingLogBuffer {
    pub fn new(cap: usize) -> Self {
        Self {
            buf: VecDeque::new(),
            base_offset: 0,
            cap: cap.max(64),
        }
    }

    pub fn end_offset(&self) -> u64 {
        self.base_offset.saturating_add(self.buf.len() as u64)
    }

    pub fn total_bytes(&self) -> u64 {
        self.end_offset()
    }

    pub fn push(&mut self, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        let mut evicted = false;
        if data.len() >= self.cap {
            let drop_old = self.buf.len() as u64;
            let drop_new = (data.len() - self.cap) as u64;
            self.buf.clear();
            self.base_offset = self
                .base_offset
                .saturating_add(drop_old)
                .saturating_add(drop_new);
            self.buf.extend(&data[data.len() - self.cap..]);
            evicted = true;
        } else {
            let excess = self
                .buf
                .len()
                .saturating_add(data.len())
                .saturating_sub(self.cap);
            if excess > 0 {
                self.buf.drain(..excess);
                self.base_offset = self.base_offset.saturating_add(excess as u64);
                evicted = true;
            }
            self.buf.extend(data);
        }
        if evicted {
            // 驱逐后跳过最多 3 个孤立 UTF-8 续字节（10xxxxxx），避免开头出现替换符。
            let mut skipped = 0usize;
            while skipped < 3 {
                match self.buf.front().copied() {
                    Some(b) if (b & 0xC0) == 0x80 => {
                        self.buf.pop_front();
                        self.base_offset = self.base_offset.saturating_add(1);
                        skipped += 1;
                    }
                    _ => break,
                }
            }
        }
    }

    /// 计算从 `cursor` 起还有多少未读字节（含已被驱逐前移后的可用字节）。
    pub fn available_from(&self, cursor: u64) -> usize {
        let eff = cursor.max(self.base_offset);
        self.end_offset().saturating_sub(eff) as usize
    }

    /// 从逻辑偏移 `cursor` 读取至多 `limit` 字节。未达终态末尾时尾部逆向扫描 ≤3 字节
    /// 避免切半合法多字节 UTF-8 字符（绝不因前文非法字节早停，且 `limit >= 256` 保证零死循环）。
    pub fn read_slice(&self, cursor: u64, limit: usize, is_terminal: bool) -> RingReadSlice {
        let end = self.end_offset();
        let dropped_bytes = self.base_offset.saturating_sub(cursor);
        let eff_start = cursor.max(self.base_offset).min(end);
        let avail = end.saturating_sub(eff_start) as usize;
        let take = avail.min(limit);
        if take == 0 {
            return RingReadSlice {
                text: String::new(),
                next_offset: eff_start,
                dropped_bytes,
                more_available: avail > 0,
            };
        }

        let start_idx = (eff_start - self.base_offset) as usize;
        let mut chunk = Vec::with_capacity(take);
        let (s1, s2) = self.buf.as_slices();
        if start_idx < s1.len() {
            let take1 = take.min(s1.len() - start_idx);
            chunk.extend_from_slice(&s1[start_idx..start_idx + take1]);
            if take1 < take {
                chunk.extend_from_slice(&s2[..take - take1]);
            }
        } else {
            let idx2 = start_idx - s1.len();
            chunk.extend_from_slice(&s2[idx2..idx2 + take]);
        }

        let reached_end = eff_start + take as u64 >= end;
        let aligned_len = if is_terminal && reached_end {
            chunk.len()
        } else {
            let safe = utf8_safe_prefix_len(&chunk);
            if safe == 0 && !chunk.is_empty() {
                if reached_end && chunk.len() < 4 {
                    // 未终态且当前末尾仅到达不完整多字节 UTF-8 前导字节（<4B）：暂不吐 U+FFFD、
                    // 不推进游标，等后续字节到达后完整解码。
                    return RingReadSlice {
                        text: String::new(),
                        next_offset: eff_start,
                        dropped_bytes,
                        more_available: false,
                    };
                }
                chunk.len()
            } else {
                safe
            }
        };

        let next_offset = eff_start + aligned_len as u64;
        RingReadSlice {
            text: String::from_utf8_lossy(&chunk[..aligned_len]).into_owned(),
            next_offset,
            dropped_bytes,
            more_available: next_offset < end,
        }
    }

    /// 取末尾最近一行去 ANSI + 脱敏后的单行摘要（扩大至 16 KiB 扫描窗口，防长 PEM 私钥跨窗泄露）。
    pub fn latest_line_preview(&self, max_chars: usize) -> Option<String> {
        if self.buf.is_empty() {
            return None;
        }
        const PREVIEW_SCAN_BYTES: usize = 16 * 1024;
        let take = self.buf.len().min(PREVIEW_SCAN_BYTES);
        let skip = self.buf.len() - take;
        let bytes: Vec<u8> = self.buf.iter().skip(skip).copied().collect();
        let raw = String::from_utf8_lossy(&bytes);
        let cleaned = strip_ansi_simple(&raw);
        let redacted = redact_text(&cleaned);
        let line = redacted
            .lines()
            .rev()
            .map(str::trim)
            .find(|l| !l.is_empty())?;
        let mut out = String::new();
        for ch in line.chars().take(max_chars) {
            out.push(ch);
        }
        if out.is_empty() {
            None
        } else {
            Some(out)
        }
    }
}

pub fn format_cursor(stdout_off: u64, stderr_off: u64) -> String {
    format!("{stdout_off}:{stderr_off}")
}

pub fn parse_cursor(raw: &str) -> Result<(u64, u64), String> {
    let Some((a, b)) = raw.trim().split_once(':') else {
        return Err(format!("invalid cursor '{raw}': expected '<stdoutOffset>:<stderrOffset>'"));
    };
    let out_off = a
        .parse::<u64>()
        .map_err(|_| format!("invalid cursor stdout offset in '{raw}'"))?;
    let err_off = b
        .parse::<u64>()
        .map_err(|_| format!("invalid cursor stderr offset in '{raw}'"))?;
    Ok((out_off, err_off))
}

fn gen_job_id() -> String {
    // 96-bit CSPRNG hex（job-[0-9a-f]{24}）
    let mut bytes = [0u8; 12];
    rand::fill(&mut bytes);
    let mut s = String::with_capacity(4 + 24);
    s.push_str("job-");
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(&mut s, "{b:02x}");
    }
    s
}

fn make_cmd_preview(cmd: &str) -> String {
    let single_line = cmd
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join(" ; ");
    let redacted = redact_text(&single_line);
    let mut out = String::new();
    for (i, ch) in redacted.chars().enumerate() {
        if i >= 160 {
            out.push('…');
            break;
        }
        out.push(ch);
    }
    out
}

// ─── 作业状态、信号与响应信封 ────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobMode {
    Attached,
    Detached,
}

impl JobMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            JobMode::Attached => "attached",
            JobMode::Detached => "detached",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TerminateReason {
    TimedOut,
    Cancelled,
    SessionRemoved,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobStatus {
    Running,
    Terminating(TerminateReason),
    Completed,
    TimedOut,
    Cancelled,
    ExecFailed,
    ConnectionLost,
}

impl JobStatus {
    pub fn is_terminal(&self) -> bool {
        matches!(
            self,
            JobStatus::Completed
                | JobStatus::TimedOut
                | JobStatus::Cancelled
                | JobStatus::ExecFailed
                | JobStatus::ConnectionLost
        )
    }

    pub fn as_wire_str(&self) -> &'static str {
        match self {
            JobStatus::Running | JobStatus::Terminating(_) => "running",
            JobStatus::Completed => "completed",
            JobStatus::TimedOut => "timed_out",
            JobStatus::Cancelled => "cancelled",
            JobStatus::ExecFailed => "exec_failed",
            JobStatus::ConnectionLost => "connection_lost",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CancelSignal {
    Int,
    Term,
    Kill,
    Hup,
}

impl CancelSignal {
    pub fn parse(raw: Option<&str>) -> Result<Self, String> {
        match raw.map(str::trim).filter(|s| !s.is_empty()) {
            None => Ok(CancelSignal::Term),
            Some(s) if s.eq_ignore_ascii_case("TERM") || s.eq_ignore_ascii_case("SIGTERM") => {
                Ok(CancelSignal::Term)
            }
            Some(s) if s.eq_ignore_ascii_case("INT") || s.eq_ignore_ascii_case("SIGINT") => {
                Ok(CancelSignal::Int)
            }
            Some(s) if s.eq_ignore_ascii_case("KILL") || s.eq_ignore_ascii_case("SIGKILL") => {
                Ok(CancelSignal::Kill)
            }
            Some(s) if s.eq_ignore_ascii_case("HUP") || s.eq_ignore_ascii_case("SIGHUP") => {
                Ok(CancelSignal::Hup)
            }
            Some(other) => Err(format!(
                "unsupported signal '{other}': expected INT, TERM, KILL, or HUP"
            )),
        }
    }

    fn to_russh_sig(self) -> Sig {
        match self {
            CancelSignal::Int => Sig::INT,
            CancelSignal::Term => Sig::TERM,
            CancelSignal::Kill => Sig::KILL,
            CancelSignal::Hup => Sig::HUP,
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct TerminateRequest {
    signal: CancelSignal,
    force: bool,
    reason: TerminateReason,
}

fn is_zero_u64(v: &u64) -> bool {
    *v == 0
}

fn is_false(b: &bool) -> bool {
    !*b
}

/// 统一命令/轮询/取消结构化 JSON 信封（定型 struct 保证 `status`/`jobId`/`actionRequired` 居首）。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct JobResponseEnvelope {
    pub status: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub job_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub action_required: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mode: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub process_group_isolated: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_signal: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub killed_confirmed: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub elapsed_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub stdout: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub stderr: String,
    #[serde(skip_serializing_if = "is_zero_u64")]
    pub stdout_dropped_bytes: u64,
    #[serde(skip_serializing_if = "is_zero_u64")]
    pub stderr_dropped_bytes: u64,
    #[serde(skip_serializing_if = "is_false")]
    pub has_more: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct JobSummaryItem {
    pub job_id: String,
    pub session_id: String,
    pub host: String,
    pub status: &'static str,
    pub mode: &'static str,
    pub cmd_preview: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_signal: Option<String>,
    pub elapsed_ms: u64,
    pub stdout_bytes: u64,
    pub stderr_bytes: u64,
}

pub struct StartAttachedRequest {
    pub owner: McpOwner,
    pub session_id: String,
    pub cmd: String,
    pub cmd_preview_source: String,
    pub stdin: Option<Vec<u8>>,
    pub timeout: Option<Duration>,
    pub wait_ms: u64,
    pub max_bytes: usize,
    pub progress_detail: Option<Arc<StdMutex<Option<String>>>>,
}

/// 启动后返回给 `execute_command` 的结果：`(json_text, is_error)`。
pub struct StartJobOutcome {
    pub json: String,
    pub is_error: bool,
    pub job_id: Option<String>,
    pub status: JobStatus,
}

// ─── 内部作业表与 RAII 槽位守护 ──────────────────────────────────────────────

struct JobState {
    status: JobStatus,
    stdout: RingLogBuffer,
    stderr: RingLogBuffer,
    delivered: (u64, u64),
    exit_code: Option<u32>,
    exit_signal: Option<String>,
    killed_confirmed: Option<bool>,
    error: Option<String>,
    hint: Option<String>,
    started_at: Instant,
    finished_at: Option<Instant>,
    duration_ms: Option<u64>,
    seq: u64,
}

struct DetachedRuntime {
    meta: DetachedMeta,
    active_session_id: String,
    last_stdout_size: u64,
    last_stderr_size: u64,
    slot_released: bool,
}

struct JobEntry {
    job_id: String,
    owner: McpOwner,
    session_id: String,
    host: String,
    port: Option<u16>,
    user: String,
    cmd_preview: String,
    mode: JobMode,
    state: StdMutex<JobState>,
    detached: Option<StdMutex<DetachedRuntime>>,
    watch_tx: watch::Sender<u64>,
    watch_rx: watch::Receiver<u64>,
    term_tx: mpsc::UnboundedSender<TerminateRequest>,
    force_cancel: CancellationToken,
}

#[derive(Default)]
struct JobTable {
    jobs: HashMap<String, Arc<JobEntry>>,
    attached_slots: HashMap<String, usize>,
    owner_active: HashMap<McpOwner, usize>,
    /// 由 `gc_locked` 排队的待删远端 Detached 目录，在任意带 `SessionManager` 的异步入口非阻塞异步派发清理。
    pending_cleanups: Vec<(String, String)>,
}

/// RAII 槽位守护（Detached）：无论启动期校验失败、取消还是 panic，drop 时必归还 `owner_active`；
/// 成功插入 `tbl.jobs` 后调用 `disarm()` 由 `JobEntry` 接管生命周期。
struct DetachedSlotGuard {
    inner: Arc<StdMutex<JobTable>>,
    owner: McpOwner,
    armed: bool,
}

impl DetachedSlotGuard {
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for DetachedSlotGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let mut tbl = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(c) = tbl.owner_active.get_mut(&self.owner) {
            *c = c.saturating_sub(1);
            if *c == 0 {
                tbl.owner_active.remove(&self.owner);
            }
        }
    }
}

/// RAII 槽位守护：无论 `open_exec` 失败、二次验活失败还是后台 pump 结束，drop 时必归还槽位。
struct AttachedSlotGuard {
    inner: Arc<StdMutex<JobTable>>,
    owner: McpOwner,
    session_id: String,
    armed: bool,
}

impl Drop for AttachedSlotGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let mut tbl = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(c) = tbl.attached_slots.get_mut(&self.session_id) {
            *c = c.saturating_sub(1);
            if *c == 0 {
                tbl.attached_slots.remove(&self.session_id);
            }
        }
        if let Some(c) = tbl.owner_active.get_mut(&self.owner) {
            *c = c.saturating_sub(1);
            if *c == 0 {
                tbl.owner_active.remove(&self.owner);
            }
        }
    }
}

pub struct McpJobManager {
    inner: Arc<StdMutex<JobTable>>,
    /// 单次信号等待宽限（生产 2s，单元测试可调至毫秒级加速）。
    signal_grace: Duration,
    close_drain: Duration,
    eof_close_grace: Duration,
}

impl Default for McpJobManager {
    fn default() -> Self {
        Self {
            inner: Arc::new(StdMutex::new(JobTable::default())),
            signal_grace: SIGNAL_GRACE,
            close_drain: CLOSE_DRAIN,
            eof_close_grace: EOF_CLOSE_GRACE,
        }
    }
}

impl McpJobManager {
    #[cfg(test)]
    pub(crate) fn with_test_timings(
        signal_grace: Duration,
        close_drain: Duration,
        eof_close_grace: Duration,
    ) -> Self {
        Self {
            inner: Arc::new(StdMutex::new(JobTable::default())),
            signal_grace,
            close_drain,
            eof_close_grace,
        }
    }

    /// 清理超过 30m TTL 或超出每 owner 32 条上限的已完结历史作业（持 `inner` 锁内单向读 `entry.state`），
    /// 将被回收的 Detached `(session_id, remote_dir)` 追加进 `tbl.pending_cleanups`，由后续异步入口非阻塞派发删除。
    fn gc_locked(tbl: &mut JobTable) {
        let now = Instant::now();
        let mut completed_by_owner: HashMap<McpOwner, Vec<(Instant, String)>> = HashMap::new();
        let mut to_remove = Vec::new();

        for (id, entry) in &tbl.jobs {
            let st = entry.state.lock().unwrap_or_else(|e| e.into_inner());
            if !st.status.is_terminal() {
                continue;
            }
            let fin = st.finished_at.unwrap_or(st.started_at);
            if now.duration_since(fin) >= COMPLETED_TTL {
                to_remove.push(id.clone());
            } else {
                completed_by_owner
                    .entry(entry.owner.clone())
                    .or_default()
                    .push((fin, id.clone()));
            }
        }

        for (_owner, mut list) in completed_by_owner {
            if list.len() > MAX_COMPLETED_PER_OWNER {
                list.sort_by_key(|(fin, _)| *fin);
                let excess = list.len() - MAX_COMPLETED_PER_OWNER;
                for (_, id) in list.into_iter().take(excess) {
                    to_remove.push(id);
                }
            }
        }

        for id in to_remove {
            if let Some(entry) = tbl.jobs.remove(&id) {
                if let Some(ref d_lock) = entry.detached {
                    let rt = d_lock.lock().unwrap_or_else(|e| e.into_inner());
                    if tbl.pending_cleanups.len() < 128 {
                        tbl.pending_cleanups
                            .push((rt.active_session_id.clone(), rt.meta.remote_dir.clone()));
                    }
                }
            }
        }
    }

    /// 同步非阻塞取出并异步派发所有待删远端 Detached 目录（仅对当前立即可用的 `Connected` 会话
    /// 在后台 `tokio::spawn` 短超时 3s 执行，绝不等待重连会话、绝不阻塞请求路径）。
    fn drain_and_spawn_detached_cleanups(&self, sessions: &SessionManager) {
        let dirs: Vec<(String, String)> = {
            let mut tbl = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            std::mem::take(&mut tbl.pending_cleanups)
        };
        for (sid, dir) in dirs {
            let Some(cmd) = build_detached_cleanup_cmd(&dir) else {
                continue;
            };
            if let Some(sess) = sessions.try_get_connected(&sid) {
                tokio::spawn(async move {
                    let _ = crate::ssh::exec::run_on_session(
                        &sess,
                        &cmd,
                        Some(Duration::from_secs(3)),
                    )
                    .await;
                });
            }
        }
    }

    fn reserve_detached_owner_slot(&self, owner: &McpOwner) -> Result<DetachedSlotGuard, String> {
        let mut tbl = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        Self::gc_locked(&mut tbl);
        let cur_owner = tbl.owner_active.get(owner).copied().unwrap_or(0);
        if cur_owner >= MAX_ACTIVE_PER_OWNER {
            return Err(format!(
                "active command limit reached ({MAX_ACTIVE_PER_OWNER} per user); wait for or cancel running jobs via list_commands / cancel_command"
            ));
        }
        *tbl.owner_active.entry(owner.clone()).or_insert(0) += 1;
        Ok(DetachedSlotGuard {
            inner: self.inner.clone(),
            owner: owner.clone(),
            armed: true,
        })
    }

    /// 删除用户时清除该用户全部 Detached 作业记录并归还其 `owner_active` 槽位，
    /// 返回活跃作业的 `(active_session_id, DetachedMeta)` 供调用方在断开 SSH 前 best-effort 远端终止。
    ///
    /// 锁序不变量：绝不同时持有 `entry.state` 与 `entry.detached`（两者永远在各自独立短作用域内顺序加锁），
    /// 彻底杜绝与 `list_jobs` 并发时的 AB-BA 死锁。
    pub fn purge_owner_detached_jobs(&self, owner: &McpOwner) -> Vec<(String, DetachedMeta)> {
        let mut tbl = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let ids: Vec<String> = tbl
            .jobs
            .iter()
            .filter(|(_, e)| &e.owner == owner && e.mode == JobMode::Detached)
            .map(|(id, _)| id.clone())
            .collect();
        let mut active_to_cancel = Vec::new();
        let mut released_slots = 0usize;
        for id in ids {
            if let Some(entry) = tbl.jobs.remove(&id) {
                let is_term = {
                    entry
                        .state
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .status
                        .is_terminal()
                };
                if let Some(ref d_lock) = entry.detached {
                    let mut rt = d_lock.lock().unwrap_or_else(|e| e.into_inner());
                    if !rt.slot_released {
                        rt.slot_released = true;
                        released_slots += 1;
                    }
                    if !is_term {
                        active_to_cancel.push((rt.active_session_id.clone(), rt.meta.clone()));
                    }
                }
            }
        }
        if released_slots > 0 {
            if let Some(c) = tbl.owner_active.get_mut(owner) {
                *c = c.saturating_sub(released_slots);
                if *c == 0 {
                    tbl.owner_active.remove(owner);
                }
            }
        }
        active_to_cancel
    }

    fn release_owner_slot_raw(&self, owner: &McpOwner) {
        let mut tbl = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(c) = tbl.owner_active.get_mut(owner) {
            *c = c.saturating_sub(1);
            if *c == 0 {
                tbl.owner_active.remove(owner);
            }
        }
    }

    fn release_detached_slot_once(&self, entry: &JobEntry) {
        let should_release = if let Some(ref d_lock) = entry.detached {
            let mut rt = d_lock.lock().unwrap_or_else(|e| e.into_inner());
            if !rt.slot_released {
                rt.slot_released = true;
                true
            } else {
                false
            }
        } else {
            false
        };
        if should_release {
            self.release_owner_slot_raw(&entry.owner);
        }
    }

    fn reserve_attached_slot(
        &self,
        owner: &McpOwner,
        session_id: &str,
    ) -> Result<AttachedSlotGuard, String> {
        let mut tbl = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        Self::gc_locked(&mut tbl);

        let cur_owner = tbl.owner_active.get(owner).copied().unwrap_or(0);
        if cur_owner >= MAX_ACTIVE_PER_OWNER {
            return Err(format!(
                "active command limit reached ({MAX_ACTIVE_PER_OWNER} per user); wait for or cancel running jobs via list_commands / cancel_command"
            ));
        }

        let cur_sess = tbl.attached_slots.get(session_id).copied().unwrap_or(0);
        if cur_sess >= MAX_ATTACHED_PER_SESSION {
            return Err(format!(
                "concurrent attached command limit reached for this SSH session ({MAX_ATTACHED_PER_SESSION} max to protect sshd MaxSessions); poll or cancel an existing job first"
            ));
        }

        *tbl.owner_active.entry(owner.clone()).or_insert(0) += 1;
        *tbl.attached_slots
            .entry(session_id.to_string())
            .or_insert(0) += 1;

        Ok(AttachedSlotGuard {
            inner: self.inner.clone(),
            owner: owner.clone(),
            session_id: session_id.to_string(),
            armed: true,
        })
    }

    /// 供 `list_hosts` 展示该会话下当前属于 `owner` 的活跃作业数量（Detached 作业按当前 `active_session_id` 归属）。
    pub fn active_jobs_for_session(&self, owner: &McpOwner, session_id: &str) -> usize {
        let tbl = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        tbl.jobs
            .values()
            .filter(|e| {
                if &e.owner != owner {
                    return false;
                }
                let matches_sid = if let Some(ref d_lock) = e.detached {
                    d_lock
                        .lock()
                        .unwrap_or_else(|err| err.into_inner())
                        .active_session_id
                        == session_id
                } else {
                    e.session_id == session_id
                };
                matches_sid
                    && !e
                        .state
                        .lock()
                        .unwrap_or_else(|err| err.into_inner())
                        .status
                        .is_terminal()
            })
            .count()
    }

    /// 同步非阻塞触发指定 `owner` 的全部活跃 Attached 作业取消（供 `user_delete` /
    /// `mcp_token_regenerate` / `mcp_token_set_enabled(false)` / `mcp_stop` 联动清理）。
    pub fn cancel_owner_attached_jobs(&self, owner: &McpOwner) {
        let entries: Vec<Arc<JobEntry>> = {
            let tbl = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            tbl.jobs
                .values()
                .filter(|e| &e.owner == owner && e.mode == JobMode::Attached)
                .cloned()
                .collect()
        };
        for entry in entries {
            let _ = entry.term_tx.send(TerminateRequest {
                signal: CancelSignal::Term,
                force: true,
                reason: TerminateReason::Cancelled,
            });
            entry.force_cancel.cancel();
        }
    }

    /// 供 `SessionManager::set_remove_hook` 绑定：在会话锁释放后、物理断开前，取消该会话
    /// 全部 Attached 作业并并发等待最多 500ms 完成 `SIGKILL`/`CHANNEL_CLOSE` 收尾。
    pub async fn on_session_removed(&self, session_id: &str) {
        let entries: Vec<Arc<JobEntry>> = {
            let tbl = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            tbl.jobs
                .values()
                .filter(|e| e.session_id == session_id && e.mode == JobMode::Attached)
                .cloned()
                .collect()
        };
        if entries.is_empty() {
            return;
        }
        let mut waiters = Vec::with_capacity(entries.len());
        for entry in entries {
            let _ = entry.term_tx.send(TerminateRequest {
                signal: CancelSignal::Kill,
                force: true,
                reason: TerminateReason::SessionRemoved,
            });
            entry.force_cancel.cancel();
            waiters.push(async move {
                let mut rx = entry.watch_rx.clone();
                loop {
                    {
                        let st = entry.state.lock().unwrap_or_else(|e| e.into_inner());
                        if st.status.is_terminal() {
                            return;
                        }
                    }
                    if rx.changed().await.is_err() {
                        return;
                    }
                }
            });
        }
        let _ = tokio::time::timeout(
            SESSION_REMOVE_CLEANUP_CAP,
            futures_util::future::join_all(waiters),
        )
        .await;
    }

    /// 等待指定 `owner` 的所有活跃 Attached 作业在 `cap` 时长内尽量收尾（供 `mcp_stop` 调用）。
    pub async fn wait_owner_attached_cleanup(&self, owner: &McpOwner, cap: Duration) {
        let entries: Vec<Arc<JobEntry>> = {
            let tbl = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            tbl.jobs
                .values()
                .filter(|e| &e.owner == owner && e.mode == JobMode::Attached)
                .cloned()
                .collect()
        };
        if entries.is_empty() {
            return;
        }
        let waiters = entries.into_iter().map(|entry| async move {
            let mut rx = entry.watch_rx.clone();
            loop {
                {
                    let st = entry.state.lock().unwrap_or_else(|e| e.into_inner());
                    if st.status.is_terminal() {
                        return;
                    }
                }
                if rx.changed().await.is_err() {
                    return;
                }
            }
        });
        let _ = tokio::time::timeout(cap, futures_util::future::join_all(waiters)).await;
    }

    /// 启动一条生产 Attached 作业（在 `SessionManager` 上打开真实 russh channel）。
    pub async fn start_attached_on_manager(
        &self,
        sessions: &SessionManager,
        req: StartAttachedRequest,
        request_aborted: &CancellationToken,
        explicit_cancelled: &CancellationToken,
    ) -> Result<StartJobOutcome, String> {
        if let Some(ref input) = req.stdin {
            if input.len() > STDIN_MAX_BYTES {
                return Err(format!("'stdin' exceeds maximum {STDIN_MAX_BYTES} bytes"));
            }
        }
        let wait_ms = req.wait_ms.min(MAX_WAIT_MS);
        let max_bytes = req
            .max_bytes
            .clamp(MIN_MAX_OUTPUT_BYTES, HARD_MAX_OUTPUT_BYTES);

        // 先做无锁快照检查：若 `waitMs == 0` 且主机正处于自动重连，立即 fast-fail 而不是挂起。
        let snap = sessions
            .session_snapshot(&req.session_id)
            .ok_or_else(|| format!("session not found: {}", req.session_id))?;
        if wait_ms == 0 && snap.health == SessionHealth::Reconnecting {
            return Err("host is reconnecting; retry later".into());
        }

        // 1. 先在表锁内预占单会话 Attached 槽位（RAII guard 保护失败自动归还），顺带非阻塞派发 GC 清理。
        let slot_guard = self.reserve_attached_slot(&req.owner, &req.session_id)?;
        self.drain_and_spawn_detached_cleanups(sessions);

        // 2. 锁外开 exec channel：
        //    - `waitMs == 0` 时给 `open_exec_on_manager` 默认 10s（由 `OPEN_CHANNEL_TIMEOUT` 兜底）；
        //    - `waitMs > 0` 时全链路受 `waitMs` 与 `timeout` 较小值约束（含自动重连等待！）。
        let started = Instant::now();
        let open_deadline = if wait_ms == 0 {
            req.timeout.map(|t| tokio::time::Instant::now() + t)
        } else {
            let wait_dur = Duration::from_millis(wait_ms);
            let effective = match req.timeout {
                Some(t) => t.min(wait_dur),
                None => wait_dur,
            };
            Some(tokio::time::Instant::now() + effective)
        };

        let channel = match open_exec_on_manager(
            sessions,
            &req.session_id,
            request_aborted,
            open_deadline,
        )
        .await
        {
            Ok(ch) => ch,
            Err(SshError::TimedOut { .. }) => {
                // 区分是重连中超时还是业务 timeout 超时。
                let reconnecting = sessions
                    .session_snapshot(&req.session_id)
                    .is_some_and(|s| s.health == SessionHealth::Reconnecting);
                if reconnecting {
                    return Err("host is reconnecting; retry later".into());
                }
                let env = JobResponseEnvelope {
                    status: "timed_out",
                    job_id: None,
                    action_required: None,
                    mode: Some("attached"),
                    process_group_isolated: None,
                    exit_code: None,
                    exit_signal: None,
                    killed_confirmed: Some(false),
                    elapsed_ms: None,
                    duration_ms: Some(started.elapsed().as_millis() as u64),
                    stdout: String::new(),
                    stderr: String::new(),
                    stdout_dropped_bytes: 0,
                    stderr_dropped_bytes: 0,
                    has_more: false,
                    cursor: None,
                    next_cursor: None,
                    error: Some("timed out before SSH exec channel could open".into()),
                    hint: None,
                };
                return Ok(StartJobOutcome {
                    json: serde_json::to_string(&env).unwrap_or_default(),
                    is_error: true,
                    job_id: None,
                    status: JobStatus::TimedOut,
                });
            }
            Err(SshError::Cancelled) => return Err("operation cancelled".into()),
            Err(e) => return Err(e.to_string()),
        };

        let (read_half, write_half) = channel.split();
        let remaining_timeout = req.timeout.map(|t| t.saturating_sub(started.elapsed()));
        let remaining_wait_ms = if wait_ms == 0 {
            0
        } else {
            wait_ms.saturating_sub(started.elapsed().as_millis() as u64)
        };

        self.start_attached_with_halves(
            read_half,
            write_half,
            slot_guard,
            snap.host,
            snap.port,
            snap.user,
            Some(sessions),
            req.owner,
            req.session_id,
            req.cmd,
            req.cmd_preview_source,
            req.stdin,
            remaining_timeout,
            remaining_wait_ms,
            max_bytes,
            started,
            req.progress_detail,
            request_aborted,
            explicit_cancelled,
        )
        .await
    }

    /// 通用 Attached 启动入口（可注入模拟 `ExecReadHalf`/`ExecWriteHalf` 供确定性单元测试）。
    #[allow(clippy::too_many_arguments)]
    async fn start_attached_with_halves<R, W>(
        &self,
        read_half: R,
        mut write_half: W,
        slot_guard: AttachedSlotGuard,
        host: String,
        port: Option<u16>,
        user: String,
        verify_sessions: Option<&SessionManager>,
        owner: McpOwner,
        session_id: String,
        cmd: String,
        cmd_preview_source: String,
        stdin: Option<Vec<u8>>,
        timeout: Option<Duration>,
        wait_ms: u64,
        max_bytes: usize,
        started_at: Instant,
        progress_detail: Option<Arc<StdMutex<Option<String>>>>,
        request_aborted: &CancellationToken,
        explicit_cancelled: &CancellationToken,
    ) -> Result<StartJobOutcome, String>
    where
        R: ExecReadHalf + 'static,
        W: ExecWriteHalf + 'static,
    {
        // 在发 exec 前先校验取消，避免白发指令。
        if request_aborted.is_cancelled() {
            let _ = write_half.close_channel().await;
            return Err("operation cancelled".into());
        }

        // 先向远端提交 exec 请求（失败时 slot_guard 自动归还）。
        if let Err(e) = write_half.exec_cmd(&cmd).await {
            let _ = write_half.close_channel().await;
            return Err(e.to_string());
        }

        let job_id = gen_job_id();
        let (watch_tx, watch_rx) = watch::channel(0u64);
        let (term_tx, term_rx) = mpsc::unbounded_channel();
        let force_cancel = CancellationToken::new();

        let entry = Arc::new(JobEntry {
            job_id: job_id.clone(),
            owner,
            session_id: session_id.clone(),
            host,
            port,
            user,
            cmd_preview: make_cmd_preview(&cmd_preview_source),
            mode: JobMode::Attached,
            state: StdMutex::new(JobState {
                status: JobStatus::Running,
                stdout: RingLogBuffer::new(RING_LOG_CAP),
                stderr: RingLogBuffer::new(RING_LOG_CAP),
                delivered: (0, 0),
                exit_code: None,
                exit_signal: None,
                killed_confirmed: None,
                error: None,
                hint: None,
                started_at,
                finished_at: None,
                duration_ms: None,
                seq: 0,
            }),
            detached: None,
            watch_tx,
            watch_rx,
            term_tx,
            force_cancel,
        });

        // 并发不变量 #3：先在表锁内插入作业，再无锁调用 `session_snapshot` 二次验活，
        // 封死 `ssh_disconnect` 刚摘除会话与新作业注册之间的 TOCTOU 窗口！
        let session_closed = {
            let mut tbl = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            tbl.jobs.insert(job_id.clone(), entry.clone());
            if let Some(sessions) = verify_sessions {
                if sessions.session_snapshot(&session_id).is_none() {
                    tbl.jobs.remove(&job_id);
                    true
                } else {
                    false
                }
            } else {
                false
            }
        };
        if session_closed {
            let _ = write_half.close_channel().await;
            return Err(format!("session closed: {session_id}"));
        }

        // 启动独立后台 pump 任务（持有 slot_guard，结束时自动释放槽位）。
        let pump_entry = entry.clone();
        let signal_grace = self.signal_grace;
        let close_drain = self.close_drain;
        let eof_close_grace = self.eof_close_grace;
        tokio::spawn(async move {
            let _slot_guard = slot_guard;
            run_attached_pump(
                pump_entry,
                read_half,
                write_half,
                stdin,
                timeout,
                term_rx,
                signal_grace,
                close_drain,
                eof_close_grace,
            )
            .await;
        });

        // 若 `waitMs == 0`：立即返回 `status: "running"` + `jobId`（绝不阻塞）。
        if wait_ms == 0 {
            let env = build_envelope_and_advance(&entry, None, max_bytes, false)?;
            return Ok(StartJobOutcome {
                json: serde_json::to_string(&env).unwrap_or_default(),
                is_error: false,
                job_id: Some(job_id),
                status: JobStatus::Running,
            });
        }

        // 在 `waitMs` 窗口内等待命令完成：
        // - 只有 `explicit_cancelled`（`notifications/cancelled` 或停机）才终止尚未返回 jobId 的作业；
        // - 仅 `request_aborted`（HTTP/SSE 断连）绝不杀死已托管后台作业！
        let deadline = tokio::time::Instant::now() + Duration::from_millis(wait_ms);
        let mut rx = entry.watch_rx.clone();
        let mut last_progress_push = Instant::now() - Duration::from_secs(1);

        loop {
            let cur_status = {
                let st = entry.state.lock().unwrap_or_else(|e| e.into_inner());
                rx.borrow_and_update();
                if let Some(ref slot) = progress_detail {
                    if last_progress_push.elapsed() >= Duration::from_millis(500) {
                        if let Some(line) = st
                            .stdout
                            .latest_line_preview(120)
                            .or_else(|| st.stderr.latest_line_preview(120))
                        {
                            last_progress_push = Instant::now();
                            if let Ok(mut g) = slot.lock() {
                                *g = Some(line);
                            }
                        }
                    }
                }
                st.status
            };

            if cur_status.is_terminal() {
                if request_aborted.is_cancelled() && !explicit_cancelled.is_cancelled() {
                    // 客户端已离开且非显式取消：不推进 delivered，直接返回错误。
                    return Err("client disconnected while waiting for command".into());
                }
                let env = build_envelope_and_advance(&entry, None, max_bytes, true)?;
                let is_error = !matches!(cur_status, JobStatus::Completed);
                return Ok(StartJobOutcome {
                    json: serde_json::to_string(&env).unwrap_or_default(),
                    is_error,
                    job_id: Some(job_id),
                    status: cur_status,
                });
            }

            // 若在 `waitMs` 内因 `timeout` 进入 `Terminating`，延展等待其终止收尾（≤6.5s）以直接返回终态 `timed_out`！
            // 若期间 `explicit_cancelled` 触发，不得被 `request_aborted` 提前中断，应继续等终止收尾返回终态。
            if matches!(cur_status, JobStatus::Terminating(_)) {
                let term_deadline = tokio::time::Instant::now() + TERMINATE_WAIT_CAP;
                let _ = wait_until_terminal(&entry, term_deadline, request_aborted).await;
                if explicit_cancelled.is_cancelled()
                    && !entry
                        .state
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .status
                        .is_terminal()
                {
                    let dummy_never = CancellationToken::new();
                    let _ = wait_until_terminal(&entry, term_deadline, &dummy_never).await;
                }
                let final_st = entry.state.lock().unwrap_or_else(|e| e.into_inner()).status;
                if request_aborted.is_cancelled() && !explicit_cancelled.is_cancelled() {
                    return Err("client disconnected while waiting for command".into());
                }
                let env = build_envelope_and_advance(&entry, None, max_bytes, final_st.is_terminal())?;
                let is_error = !matches!(final_st, JobStatus::Completed | JobStatus::Running | JobStatus::Terminating(_));
                return Ok(StartJobOutcome {
                    json: serde_json::to_string(&env).unwrap_or_default(),
                    is_error,
                    job_id: Some(job_id),
                    status: final_st,
                });
            }

            if tokio::time::Instant::now() >= deadline {
                if request_aborted.is_cancelled() && !explicit_cancelled.is_cancelled() {
                    return Err("client disconnected while waiting for command".into());
                }
                let env = build_envelope_and_advance(&entry, None, max_bytes, false)?;
                return Ok(StartJobOutcome {
                    json: serde_json::to_string(&env).unwrap_or_default(),
                    is_error: false,
                    job_id: Some(job_id),
                    status: JobStatus::Running,
                });
            }

            tokio::select! {
                biased;
                _ = explicit_cancelled.cancelled() => {
                    // 显式取消且尚未向调用方返回 jobId：终止作业并等待收尾返回 cancelled。
                    let _ = entry.term_tx.send(TerminateRequest {
                        signal: CancelSignal::Term,
                        force: true,
                        reason: TerminateReason::Cancelled,
                    });
                    let term_deadline = tokio::time::Instant::now() + TERMINATE_WAIT_CAP;
                    let dummy_never = CancellationToken::new();
                    let _ = wait_until_terminal(&entry, term_deadline, &dummy_never).await;
                    let final_st = entry.state.lock().unwrap_or_else(|e| e.into_inner()).status;
                    let env = build_envelope_and_advance(&entry, None, max_bytes, final_st.is_terminal())?;
                    return Ok(StartJobOutcome {
                        json: serde_json::to_string(&env).unwrap_or_default(),
                        is_error: true,
                        job_id: Some(job_id),
                        status: final_st,
                    });
                }
                _ = request_aborted.cancelled() => {
                    // HTTP 断连（非 explicit_cancelled）：绝不杀死已托管作业，也不推进 delivered 游标！
                    return Err("client disconnected; command continues running in background".into());
                }
                _ = tokio::time::sleep_until(deadline) => {}
                changed = rx.changed() => {
                    if changed.is_err() {
                        break;
                    }
                }
            }
        }

        let final_st = entry.state.lock().unwrap_or_else(|e| e.into_inner()).status;
        let env = build_envelope_and_advance(&entry, None, max_bytes, final_st.is_terminal())?;
        Ok(StartJobOutcome {
            json: serde_json::to_string(&env).unwrap_or_default(),
            is_error: !matches!(final_st, JobStatus::Completed | JobStatus::Running | JobStatus::Terminating(_)),
            job_id: Some(job_id),
            status: final_st,
        })
    }

    /// 启动一条 Detached 远端脱离作业（POSIX 主机，断开 SSH / 重启后仍继续运行，支持跨重连续查）。
    pub async fn start_detached_on_manager(
        &self,
        sessions: &SessionManager,
        req: StartAttachedRequest,
        request_aborted: &CancellationToken,
    ) -> Result<StartJobOutcome, String> {
        if req.stdin.as_ref().is_some_and(|b| !b.is_empty()) {
            return Err(
                "detach=true cannot be combined with non-empty stdin; write input via write_remote_file and redirect it in cmdString instead"
                    .into(),
            );
        }
        let wait_ms = req.wait_ms.min(MAX_WAIT_MS);
        let max_bytes = req
            .max_bytes
            .clamp(MIN_MAX_OUTPUT_BYTES, HARD_MAX_OUTPUT_BYTES);

        let snap = sessions
            .session_snapshot(&req.session_id)
            .ok_or_else(|| format!("session not found: {}", req.session_id))?;
        if wait_ms == 0 && snap.health == SessionHealth::Reconnecting {
            return Err("host is reconnecting; retry later".into());
        }

        let mut slot_guard = self.reserve_detached_owner_slot(&req.owner)?;
        self.drain_and_spawn_detached_cleanups(sessions);

        let started = Instant::now();
        let timeout_secs = req.timeout.map(|d| d.as_secs().max(1));
        let launcher_script = build_detached_launcher_script(timeout_secs);
        let mut user_script = req.cmd.into_bytes();
        if !user_script.ends_with(b"\n") {
            user_script.push(b'\n');
        }
        if user_script.len() > STDIN_MAX_BYTES {
            return Err(format!(
                "detached command script exceeds maximum {STDIN_MAX_BYTES} bytes"
            ));
        }

        let launch_timeout = Duration::from_secs(15);
        let launch_res = run_structured_on_manager(
            sessions,
            &req.session_id,
            &launcher_script,
            ExecOptions {
                stdin: Some(user_script),
                timeout: Some(launch_timeout),
                max_bytes: 16 * 1024,
                on_progress: None,
            },
            request_aborted,
        )
        .await;

        let meta = match launch_res {
            Ok(r) if r.status == ExecTermStatus::Completed && r.exit_code == Some(0) => {
                parse_detached_launch_output(&r.stdout)?
            }
            Ok(r) => {
                let detail = r.stderr.trim();
                let msg = if !detail.is_empty() {
                    format!("failed to launch detached job: {detail}")
                } else if let Some(err) = r.error {
                    format!("failed to launch detached job: {err}")
                } else {
                    format!(
                        "failed to launch detached job (status={:?}, exit={:?})",
                        r.status, r.exit_code
                    )
                };
                return Err(msg);
            }
            Err(e) => {
                return Err(format!("failed to launch detached job: {e}"));
            }
        };

        let job_id = gen_job_id();
        let (watch_tx, watch_rx) = watch::channel(0u64);
        let (term_tx, _term_rx) = mpsc::unbounded_channel();
        let isolated = meta.process_group_isolated;

        let entry = Arc::new(JobEntry {
            job_id: job_id.clone(),
            owner: req.owner.clone(),
            session_id: req.session_id.clone(),
            host: snap.host,
            port: snap.port,
            user: snap.user,
            cmd_preview: make_cmd_preview(&req.cmd_preview_source),
            mode: JobMode::Detached,
            state: StdMutex::new(JobState {
                status: JobStatus::Running,
                stdout: RingLogBuffer::new(64),
                stderr: RingLogBuffer::new(64),
                delivered: (0, 0),
                exit_code: None,
                exit_signal: None,
                killed_confirmed: None,
                error: None,
                hint: None,
                started_at: started,
                finished_at: None,
                duration_ms: None,
                seq: 0,
            }),
            detached: Some(StdMutex::new(DetachedRuntime {
                meta,
                active_session_id: req.session_id,
                last_stdout_size: 0,
                last_stderr_size: 0,
                slot_released: false,
            })),
            watch_tx,
            watch_rx,
            term_tx,
            force_cancel: CancellationToken::new(),
        });

        {
            let mut tbl = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            tbl.jobs.insert(job_id.clone(), entry.clone());
            // 注册成功后由 JobEntry 接管槽位生命周期，撤销启动期 RAII Guard。
            slot_guard.disarm();
        }

        if wait_ms == 0 {
            let env = JobResponseEnvelope {
                status: "running",
                job_id: Some(job_id.clone()),
                action_required: Some("poll_or_cancel"),
                mode: Some("detached"),
                process_group_isolated: Some(isolated),
                exit_code: None,
                exit_signal: None,
                killed_confirmed: None,
                elapsed_ms: Some(started.elapsed().as_millis() as u64),
                duration_ms: None,
                stdout: String::new(),
                stderr: String::new(),
                stdout_dropped_bytes: 0,
                stderr_dropped_bytes: 0,
                has_more: false,
                cursor: Some("0:0".into()),
                next_cursor: Some("0:0".into()),
                error: None,
                hint: Some(if isolated {
                    "Detached job started in its own remote process group. Call poll_command with this jobId (optionally passing connectionName after reconnect) or cancel_command to stop it.".into()
                } else {
                    "Detached job started via nohup without dedicated process group isolation (setsid/python3/perl unavailable). Call poll_command or cancel_command with this jobId.".into()
                }),
            };
            return Ok(StartJobOutcome {
                json: serde_json::to_string(&env).unwrap_or_default(),
                is_error: false,
                job_id: Some(job_id),
                status: JobStatus::Running,
            });
        }

        let remaining_wait = wait_ms.saturating_sub(started.elapsed().as_millis() as u64);
        let json = self
            .poll_detached_entry(
                &entry,
                sessions,
                None,
                None,
                remaining_wait,
                None,
                max_bytes,
                req.progress_detail,
                request_aborted,
            )
            .await?;
        let final_status = entry.state.lock().unwrap_or_else(|e| e.into_inner()).status;
        let is_error = !matches!(final_status, JobStatus::Completed | JobStatus::Running);
        Ok(StartJobOutcome {
            json,
            is_error,
            job_id: Some(job_id),
            status: final_status,
        })
    }

    /// 增量轮询作业（保留供旧单测无 SessionManager 调用 Attached 作业）。
    #[allow(clippy::too_many_arguments)]
    pub async fn poll_job(
        &self,
        owner: &McpOwner,
        job_id: &str,
        wait_ms: u64,
        cursor: Option<(u64, u64)>,
        max_bytes: usize,
        progress_detail: Option<Arc<StdMutex<Option<String>>>>,
        request_aborted: &CancellationToken,
    ) -> Result<String, String> {
        self.poll_job_with_session(
            owner,
            job_id,
            None,
            None,
            None,
            wait_ms,
            cursor,
            max_bytes,
            progress_detail,
            request_aborted,
        )
        .await
    }

    /// 增量轮询作业输出与状态（`poll_command`，同时支持 Attached 与 Detached + 跨重连 `connectionName` 覆盖）：
    /// - 严格校验 `owner` 归属（跨租户报 `job not found`）；
    /// - `cursor == None` 使用服务端默认推进游标 `delivered`；
    /// - `request_aborted` 触发时立刻停止等待、**绝不杀死作业**、**绝不推进 `delivered`**；
    /// - 查询终态一律 `Ok(json)`（即 `isError: false`）。
    #[allow(clippy::too_many_arguments)]
    pub async fn poll_job_with_session(
        &self,
        owner: &McpOwner,
        job_id: &str,
        sessions: Option<&SessionManager>,
        override_session_id: Option<&str>,
        host_visible: Option<&(dyn Fn(&str) -> bool + Sync)>,
        wait_ms: u64,
        cursor: Option<(u64, u64)>,
        max_bytes: usize,
        progress_detail: Option<Arc<StdMutex<Option<String>>>>,
        request_aborted: &CancellationToken,
    ) -> Result<String, String> {
        let entry = self.get_owned_job(owner, job_id)?;
        if let Some(s) = sessions {
            self.drain_and_spawn_detached_cleanups(s);
        }
        if entry.mode == JobMode::Detached {
            let sessions = sessions
                .ok_or_else(|| "session manager unavailable for detached job".to_string())?;
            return self
                .poll_detached_entry(
                    &entry,
                    sessions,
                    override_session_id,
                    host_visible,
                    wait_ms,
                    cursor,
                    max_bytes,
                    progress_detail,
                    request_aborted,
                )
                .await;
        }
        if let Some(ov) = override_session_id {
            if ov != entry.session_id {
                return Err(
                    "connectionName override is only supported for detached jobs; attached jobs are bound to their original SSH session"
                        .into(),
                );
            }
        }
        let wait_ms = wait_ms.min(MAX_WAIT_MS);
        let max_bytes = max_bytes.clamp(MIN_MAX_OUTPUT_BYTES, HARD_MAX_OUTPUT_BYTES);
        let deadline = tokio::time::Instant::now() + Duration::from_millis(wait_ms);
        let mut rx = entry.watch_rx.clone();
        let mut last_progress_push = Instant::now() - Duration::from_secs(1);

        loop {
            let ready = {
                let st = entry.state.lock().unwrap_or_else(|e| e.into_inner());
                // watch<u64> 标准等待协议：锁内 borrow_and_update 后检查条件再放锁等待。
                rx.borrow_and_update();
                let (c_out, c_err) = cursor.unwrap_or(st.delivered);
                let has_data =
                    st.stdout.available_from(c_out) > 0 || st.stderr.available_from(c_err) > 0;
                if let Some(ref slot) = progress_detail {
                    if last_progress_push.elapsed() >= Duration::from_millis(500) {
                        if let Some(line) = st
                            .stdout
                            .latest_line_preview(120)
                            .or_else(|| st.stderr.latest_line_preview(120))
                        {
                            last_progress_push = Instant::now();
                            if let Ok(mut g) = slot.lock() {
                                *g = Some(line);
                            }
                        }
                    }
                }
                st.status.is_terminal() || has_data || wait_ms == 0
            };

            if ready || tokio::time::Instant::now() >= deadline {
                if request_aborted.is_cancelled() {
                    return Err("poll aborted by client".into());
                }
                let env = build_envelope_and_advance(&entry, cursor, max_bytes, false)?;
                return Ok(serde_json::to_string(&env).unwrap_or_default());
            }

            tokio::select! {
                biased;
                _ = request_aborted.cancelled() => {
                    // 仅中止本次 poll RPC，绝不杀死作业、绝不推进 delivered。
                    return Err("poll aborted by client".into());
                }
                _ = tokio::time::sleep_until(deadline) => {}
                changed = rx.changed() => {
                    if changed.is_err() {
                        break;
                    }
                }
            }
        }

        if request_aborted.is_cancelled() {
            return Err("poll aborted by client".into());
        }
        let env = build_envelope_and_advance(&entry, cursor, max_bytes, false)?;
        Ok(serde_json::to_string(&env).unwrap_or_default())
    }

    /// 校验并解析 Detached 作业当前应使用的 SSH 会话（支持跨重连 `connectionName` 覆盖）：
    /// - 严校 `(host, port, user)` 与原作业完全一致，防止端口转发同 `127.0.0.1` 错主机混连；
    /// - 对非覆盖与覆盖路径统一校验 `host_visible`，防止绕过前端主机暴露列表；
    /// - 不提前覆盖 `rt.active_session_id`：必须等远端探测/取消确认目录与 `pgid` 匹配后再提交！
    fn resolve_detached_session(
        entry: &JobEntry,
        sessions: &SessionManager,
        override_session_id: Option<&str>,
        host_visible: Option<&(dyn Fn(&str) -> bool + Sync)>,
    ) -> Result<(String, SessionHealth, bool), String> {
        let d_lock = entry
            .detached
            .as_ref()
            .ok_or_else(|| "internal error: missing detached runtime".to_string())?;

        if let Some(new_sid) = override_session_id {
            if let Some(vis) = host_visible {
                if !vis(new_sid) {
                    return Err(format!("target SSH session is not visible to MCP: {new_sid}"));
                }
            }
            let snap = sessions
                .session_snapshot(new_sid)
                .ok_or_else(|| format!("target SSH session not found: {new_sid}"))?;
            let port_mismatch = matches!((entry.port, snap.port), (Some(p1), Some(p2)) if p1 != p2);
            if snap.host != entry.host || snap.user != entry.user || port_mismatch {
                return Err(format!(
                    "connectionName resolves to {}@{}:{} which does not match detached job target {}@{}:{}",
                    snap.user,
                    snap.host,
                    snap.port.map(|p| p.to_string()).unwrap_or_else(|| "?".into()),
                    entry.user,
                    entry.host,
                    entry.port.map(|p| p.to_string()).unwrap_or_else(|| "?".into()),
                ));
            }
            return Ok((new_sid.to_string(), snap.health, true));
        }

        let cur_sid = d_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .active_session_id
            .clone();
        match sessions.session_snapshot(&cur_sid) {
            Some(snap) => {
                if let Some(vis) = host_visible {
                    if !vis(&cur_sid) {
                        return Err(format!(
                            "SSH session '{cur_sid}' is no longer exposed to MCP; enable it or pass an allowed connectionName"
                        ));
                    }
                }
                Ok((cur_sid, snap.health, false))
            }
            None => Err(format!(
                "original SSH session '{cur_sid}' is closed; reconnect to {}@{} and pass connectionName to resume this detached job",
                entry.user, entry.host
            )),
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn poll_detached_entry(
        &self,
        entry: &JobEntry,
        sessions: &SessionManager,
        override_session_id: Option<&str>,
        host_visible: Option<&(dyn Fn(&str) -> bool + Sync)>,
        wait_ms: u64,
        explicit_cursor: Option<(u64, u64)>,
        max_bytes: usize,
        progress_detail: Option<Arc<StdMutex<Option<String>>>>,
        request_aborted: &CancellationToken,
    ) -> Result<String, String> {
        let (sid, health, is_override) =
            Self::resolve_detached_session(entry, sessions, override_session_id, host_visible)?;
        let (meta, isolated) = {
            let rt = entry
                .detached
                .as_ref()
                .unwrap()
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            (rt.meta.clone(), rt.meta.process_group_isolated)
        };

        if health == SessionHealth::Reconnecting {
            let (delivered, started_at) = {
                let st = entry.state.lock().unwrap_or_else(|e| e.into_inner());
                (st.delivered, st.started_at)
            };
            let cur = explicit_cursor.unwrap_or(delivered);
            let cur_str = format_cursor(cur.0, cur.1);
            let env = JobResponseEnvelope {
                status: "reconnecting",
                job_id: Some(entry.job_id.clone()),
                action_required: Some("retry_poll"),
                mode: Some("detached"),
                process_group_isolated: Some(isolated),
                exit_code: None,
                exit_signal: None,
                killed_confirmed: None,
                elapsed_ms: Some(started_at.elapsed().as_millis() as u64),
                duration_ms: None,
                stdout: String::new(),
                stderr: String::new(),
                stdout_dropped_bytes: 0,
                stderr_dropped_bytes: 0,
                has_more: false,
                cursor: Some(cur_str.clone()),
                next_cursor: Some(cur_str),
                error: None,
                hint: Some(
                    "SSH session is auto-reconnecting; the remote detached job continues running. Call poll_command again shortly."
                        .into(),
                ),
            };
            return Ok(serde_json::to_string(&env).unwrap_or_default());
        }

        let wait_ms = wait_ms.min(MAX_WAIT_MS);
        let max_bytes = max_bytes.clamp(MIN_MAX_OUTPUT_BYTES, HARD_MAX_OUTPUT_BYTES);
        let deadline = tokio::time::Instant::now() + Duration::from_millis(wait_ms);
        let backoffs_ms = [500u64, 1000, 2000, 3000];
        let mut backoff_idx = 0usize;

        loop {
            if request_aborted.is_cancelled() {
                return Err("poll aborted by client".into());
            }

            let (start_out, start_err, already_cancelled) = {
                let st = entry.state.lock().unwrap_or_else(|e| e.into_inner());
                let cur = explicit_cursor.unwrap_or(st.delivered);
                (cur.0, cur.1, st.status == JobStatus::Cancelled)
            };

            // ① 轻量状态 + 大小探测（严格顺序：校验 $DIR/pgid → alive → exit.code/timed_out → wc -c）
            let probe_cmd = build_detached_probe_script(&meta, None);
            let probe_exec = run_structured_on_manager(
                sessions,
                &sid,
                &probe_cmd,
                ExecOptions {
                    stdin: None,
                    timeout: Some(Duration::from_secs(15)),
                    max_bytes: 8 * 1024,
                    on_progress: None,
                },
                request_aborted,
            )
            .await;

            let probe = match probe_exec {
                Ok(r) if r.status == ExecTermStatus::Completed && r.exit_code == Some(0) => {
                    parse_detached_probe_output(&r.stdout, None)?
                }
                Ok(r) => {
                    if sessions
                        .session_snapshot(&sid)
                        .is_some_and(|s| s.health == SessionHealth::Reconnecting)
                    {
                        let cur_str = format_cursor(start_out, start_err);
                        let started_at =
                            entry.state.lock().unwrap_or_else(|e| e.into_inner()).started_at;
                        let env = JobResponseEnvelope {
                            status: "reconnecting",
                            job_id: Some(entry.job_id.clone()),
                            action_required: Some("retry_poll"),
                            mode: Some("detached"),
                            process_group_isolated: Some(isolated),
                            exit_code: None,
                            exit_signal: None,
                            killed_confirmed: None,
                            elapsed_ms: Some(started_at.elapsed().as_millis() as u64),
                            duration_ms: None,
                            stdout: String::new(),
                            stderr: String::new(),
                            stdout_dropped_bytes: 0,
                            stderr_dropped_bytes: 0,
                            has_more: false,
                            cursor: Some(cur_str.clone()),
                            next_cursor: Some(cur_str),
                            error: None,
                            hint: Some("SSH session is reconnecting; retry poll_command shortly.".into()),
                        };
                        return Ok(serde_json::to_string(&env).unwrap_or_default());
                    }
                    let detail = r.stderr.trim();
                    return Err(if detail.is_empty() {
                        format!(
                            "detached probe failed (status={:?}, exit={:?})",
                            r.status, r.exit_code
                        )
                    } else {
                        format!("detached probe failed: {detail}")
                    });
                }
                Err(SshError::Cancelled) => return Err("poll aborted by client".into()),
                Err(e) => return Err(format!("detached probe error: {e}")),
            };

            // 跨重连覆盖仅在远端确认目录与 pgid 匹配后才提交 active_session_id；
            // 若覆写的新会话找不到对应作业目录，明确拒绝而不污染原作业终态或 active_session_id！
            if is_override {
                if probe.exit_signal.as_deref() == Some("DIR_MISSING") {
                    return Err(format!(
                        "detached job directory '{}' was not found or did not match on session '{sid}'; verify connectionName points to the same host",
                        meta.remote_dir
                    ));
                }
                let mut rt = entry
                    .detached
                    .as_ref()
                    .unwrap()
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                rt.active_session_id = sid.clone();
            }

            // 更新最新文件大小记录供 list_commands 使用。
            {
                let mut rt = entry
                    .detached
                    .as_ref()
                    .unwrap()
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                rt.last_stdout_size = probe.stdout_size;
                rt.last_stderr_size = probe.stderr_size;
            }

            let effective_status = if already_cancelled {
                JobStatus::Cancelled
            } else {
                probe.status
            };
            let is_term = effective_status.is_terminal();
            let avail_out = probe.stdout_size.saturating_sub(start_out) as usize;
            let avail_err = probe.stderr_size.saturating_sub(start_err) as usize;
            let has_new_bytes = avail_out > 0 || avail_err > 0;

            if let Some(ref slot) = progress_detail {
                if let Ok(mut g) = slot.lock() {
                    *g = Some(format!(
                        "detached {} (stdout {} B, stderr {} B)",
                        effective_status.as_wire_str(),
                        probe.stdout_size,
                        probe.stderr_size
                    ));
                }
            }

            if is_term || has_new_bytes || wait_ms == 0 || tokio::time::Instant::now() >= deadline {
                let (out_budget, err_budget) =
                    split_dual_budget(max_bytes, avail_out, avail_err);
                let out_to_read = avail_out.min(out_budget);
                let err_to_read = avail_err.min(err_budget);

                let (raw_out, raw_err) = if out_to_read > 0 || err_to_read > 0 {
                    // 优先 SFTP seek+read；失败则自动回退单条原始字节 exec `dd bs=4096 | base64`
                    // （经 `run_raw_bytes_on_manager` 彻底绕过 256 KiB HeadTailBuffer 钳位，支持满额 256 KiB 无损读取）。
                    let out_path = format!("{}/stdout.log", meta.remote_dir);
                    let err_path = format!("{}/stderr.log", meta.remote_dir);
                    let sftp_try = async {
                        let o = if out_to_read > 0 {
                            sftp_read_range_bounded(
                                sessions,
                                &sid,
                                &out_path,
                                start_out,
                                out_to_read,
                                request_aborted,
                            )
                            .await?
                        } else {
                            Vec::new()
                        };
                        let e = if err_to_read > 0 {
                            sftp_read_range_bounded(
                                sessions,
                                &sid,
                                &err_path,
                                start_err,
                                err_to_read,
                                request_aborted,
                            )
                            .await?
                        } else {
                            Vec::new()
                        };
                        Ok::<(Vec<u8>, Vec<u8>), SshError>((o, e))
                    }
                    .await;

                    match sftp_try {
                        Ok(pair) => pair,
                        Err(SshError::Cancelled) => return Err("poll aborted by client".into()),
                        Err(_) => {
                            let dd_cmd = build_detached_probe_script(
                                &meta,
                                Some((start_out, out_to_read, start_err, err_to_read)),
                            );
                            // dd bs=4096 块对齐最多多读 2 个 4 KiB 块 × base64 4/3 膨胀 + 换行与头尾哨兵
                            let dd_byte_cap = (max_bytes * 2).saturating_add(64 * 1024);
                            let dd_exec = run_raw_bytes_on_manager(
                                sessions,
                                &sid,
                                &dd_cmd,
                                Some(Duration::from_secs(20)),
                                dd_byte_cap,
                                request_aborted,
                            )
                            .await
                            .map_err(|e| format!("detached dd fallback failed: {e}"))?;
                            if dd_exec.status != ExecTermStatus::Completed
                                || dd_exec.exit_code != Some(0)
                                || dd_exec.stdout_truncated
                            {
                                return Err(format!(
                                    "detached dd fallback failed (status={:?}, exit={:?}, truncated={})",
                                    dd_exec.status, dd_exec.exit_code, dd_exec.stdout_truncated
                                ));
                            }
                            let dd_text = String::from_utf8_lossy(&dd_exec.stdout);
                            let parsed_dd = parse_detached_probe_output(
                                &dd_text,
                                Some((
                                    (start_out % 4096) as usize,
                                    out_to_read,
                                    (start_err % 4096) as usize,
                                    err_to_read,
                                )),
                            )?;
                            (
                                parsed_dd.stdout_bytes.unwrap_or_default(),
                                parsed_dd.stderr_bytes.unwrap_or_default(),
                            )
                        }
                    }
                } else {
                    (Vec::new(), Vec::new())
                };

                if request_aborted.is_cancelled() {
                    return Err("poll aborted by client".into());
                }

                let (out_text, next_out, more_out) =
                    align_detached_bytes(&raw_out, start_out, probe.stdout_size, is_term);
                let (err_text, next_err, more_err) =
                    align_detached_bytes(&raw_err, start_err, probe.stderr_size, is_term);
                let has_more = more_out || more_err;

                // 更新作业终态与单调推进 delivered 游标：在锁内重检 `st.status.is_terminal()`，
                // 防止探测期间并发 `cancel_command` 已置终态后被旧 `Running` 探测结果回滚！
                let (
                    final_status,
                    final_exit_code,
                    final_exit_signal,
                    final_error,
                    elapsed_ms,
                    duration_ms,
                    killed_confirmed,
                ) = {
                    let mut st = entry.state.lock().unwrap_or_else(|e| e.into_inner());
                    st.delivered = (st.delivered.0.max(next_out), st.delivered.1.max(next_err));
                    if !st.status.is_terminal() && !already_cancelled {
                        st.status = effective_status;
                        if probe.exit_code.is_some() {
                            st.exit_code = probe.exit_code;
                        }
                        if probe.exit_signal.is_some() {
                            st.exit_signal = probe.exit_signal.clone();
                        }
                        if probe.error.is_some() {
                            st.error = probe.error.clone();
                        }
                    }
                    let cur_status = st.status;
                    let cur_term = cur_status.is_terminal();
                    if cur_term && st.finished_at.is_none() {
                        st.finished_at = Some(Instant::now());
                        st.duration_ms = Some(st.started_at.elapsed().as_millis() as u64);
                    }
                    let (el, dur) = if cur_term {
                        (
                            None,
                            st.duration_ms
                                .or_else(|| Some(st.started_at.elapsed().as_millis() as u64)),
                        )
                    } else {
                        (Some(st.started_at.elapsed().as_millis() as u64), None)
                    };
                    (
                        cur_status,
                        st.exit_code.or(probe.exit_code),
                        st.exit_signal.clone().or(probe.exit_signal),
                        st.error.clone().or(probe.error),
                        el,
                        dur,
                        st.killed_confirmed,
                    )
                };
                let is_term = final_status.is_terminal();

                if is_term {
                    self.release_detached_slot_once(entry);
                }

                let cur_str = format_cursor(start_out, start_err);
                let next_str = format_cursor(next_out, next_err);
                let env = JobResponseEnvelope {
                    status: final_status.as_wire_str(),
                    job_id: Some(entry.job_id.clone()),
                    action_required: if is_term { None } else { Some("poll_or_cancel") },
                    mode: Some("detached"),
                    process_group_isolated: Some(isolated),
                    exit_code: final_exit_code,
                    exit_signal: final_exit_signal,
                    killed_confirmed,
                    elapsed_ms,
                    duration_ms,
                    stdout: out_text,
                    stderr: err_text,
                    stdout_dropped_bytes: 0,
                    stderr_dropped_bytes: 0,
                    has_more,
                    cursor: Some(cur_str),
                    next_cursor: Some(next_str),
                    error: final_error,
                    hint: if !is_term {
                        Some(
                            "Detached job is still running. Call poll_command again to stream output or cancel_command to stop it."
                                .into(),
                        )
                    } else if has_more {
                        Some(
                            "Output exceeded maxBytes; call poll_command again to read remaining output."
                                .into(),
                        )
                    } else {
                        None
                    },
                };
                return Ok(serde_json::to_string(&env).unwrap_or_default());
            }

            // 退避等待：500ms → 1s → 2s → 3s（不超过剩余 deadline）
            let step = Duration::from_millis(backoffs_ms[backoff_idx.min(backoffs_ms.len() - 1)]);
            backoff_idx = backoff_idx.saturating_add(1);
            let now = tokio::time::Instant::now();
            let sleep_until = (now + step).min(deadline);
            tokio::select! {
                biased;
                _ = request_aborted.cancelled() => return Err("poll aborted by client".into()),
                _ = tokio::time::sleep_until(sleep_until) => {}
            }
        }
    }

    /// 主动取消作业（保留供旧单测无 SessionManager 调用 Attached 作业）。
    pub async fn cancel_job(
        &self,
        owner: &McpOwner,
        job_id: &str,
        signal: CancelSignal,
        force: bool,
        request_aborted: &CancellationToken,
    ) -> Result<String, String> {
        self.cancel_job_with_session(owner, job_id, None, None, None, signal, force, request_aborted)
            .await
    }

    /// 主动取消作业（`cancel_command`）：严格校验 `owner`，同时支持 Attached 与 Detached（含跨重连 `connectionName`）。
    #[allow(clippy::too_many_arguments)]
    pub async fn cancel_job_with_session(
        &self,
        owner: &McpOwner,
        job_id: &str,
        sessions: Option<&SessionManager>,
        override_session_id: Option<&str>,
        host_visible: Option<&(dyn Fn(&str) -> bool + Sync)>,
        signal: CancelSignal,
        force: bool,
        request_aborted: &CancellationToken,
    ) -> Result<String, String> {
        let entry = self.get_owned_job(owner, job_id)?;
        if let Some(s) = sessions {
            self.drain_and_spawn_detached_cleanups(s);
        }
        if entry.mode == JobMode::Detached {
            let sessions = sessions
                .ok_or_else(|| "session manager unavailable for detached job".to_string())?;
            return self
                .cancel_detached_entry(
                    &entry,
                    sessions,
                    override_session_id,
                    host_visible,
                    signal,
                    force,
                    request_aborted,
                )
                .await;
        }
        if let Some(ov) = override_session_id {
            if ov != entry.session_id {
                return Err(
                    "connectionName override is only supported for detached jobs".into(),
                );
            }
        }
        let already_terminal = entry
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .status
            .is_terminal();

        if !already_terminal {
            let _ = entry.term_tx.send(TerminateRequest {
                signal,
                force,
                reason: TerminateReason::Cancelled,
            });
            let term_deadline = tokio::time::Instant::now() + TERMINATE_WAIT_CAP;
            let _ = wait_until_terminal(&entry, term_deadline, request_aborted).await;
        }

        let env = build_envelope_and_advance(&entry, None, DEFAULT_MAX_OUTPUT_BYTES, false)?;
        Ok(serde_json::to_string(&env).unwrap_or_default())
    }

    #[allow(clippy::too_many_arguments)]
    async fn cancel_detached_entry(
        &self,
        entry: &JobEntry,
        sessions: &SessionManager,
        override_session_id: Option<&str>,
        host_visible: Option<&(dyn Fn(&str) -> bool + Sync)>,
        signal: CancelSignal,
        force: bool,
        request_aborted: &CancellationToken,
    ) -> Result<String, String> {
        let meta = entry
            .detached
            .as_ref()
            .unwrap()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .meta
            .clone();

        // 幂等性：已经处于终态的 Detached 作业直接返回已有终态与退出码，绝不覆盖为 cancelled。
        {
            let st = entry.state.lock().unwrap_or_else(|e| e.into_inner());
            if st.status.is_terminal() {
                let cur_str = format_cursor(st.delivered.0, st.delivered.1);
                let env = JobResponseEnvelope {
                    status: st.status.as_wire_str(),
                    job_id: Some(entry.job_id.clone()),
                    action_required: None,
                    mode: Some("detached"),
                    process_group_isolated: Some(meta.process_group_isolated),
                    exit_code: st.exit_code,
                    exit_signal: st.exit_signal.clone(),
                    killed_confirmed: st.killed_confirmed,
                    elapsed_ms: None,
                    duration_ms: st
                        .duration_ms
                        .or_else(|| Some(st.started_at.elapsed().as_millis() as u64)),
                    stdout: String::new(),
                    stderr: String::new(),
                    stdout_dropped_bytes: 0,
                    stderr_dropped_bytes: 0,
                    has_more: false,
                    cursor: Some(cur_str.clone()),
                    next_cursor: Some(cur_str),
                    error: st.error.clone(),
                    hint: st.hint.clone(),
                };
                drop(st);
                self.release_detached_slot_once(entry);
                return Ok(serde_json::to_string(&env).unwrap_or_default());
            }
        }

        // 若未传 connectionName 且原 SSH 会话已彻底关闭：诚实释放本地槽位并报 killedConfirmed=false，
        // 避免不可重连的主机永久占满 owner_active 锁死账户；若会话仍存在但被 host_visible 隐藏则仍严格拒绝。
        if override_session_id.is_none() {
            let cur_sid = entry
                .detached
                .as_ref()
                .unwrap()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .active_session_id
                .clone();
            if sessions.session_snapshot(&cur_sid).is_none() {
                let (duration_ms, delivered) = {
                    let mut st = entry.state.lock().unwrap_or_else(|e| e.into_inner());
                    st.status = JobStatus::Cancelled;
                    st.killed_confirmed = Some(false);
                    if st.finished_at.is_none() {
                        st.finished_at = Some(Instant::now());
                    }
                    let dur = st
                        .duration_ms
                        .unwrap_or_else(|| st.started_at.elapsed().as_millis() as u64);
                    st.duration_ms = Some(dur);
                    st.hint = Some(format!(
                        "Original SSH session '{cur_sid}' is closed; detached job was released locally without signaling {}@{}. Pass connectionName before cancelling if you reconnect to signal the remote process.",
                        entry.user, entry.host
                    ));
                    (dur, st.delivered)
                };
                self.release_detached_slot_once(entry);
                let cur_str = format_cursor(delivered.0, delivered.1);
                let env = JobResponseEnvelope {
                    status: "cancelled",
                    job_id: Some(entry.job_id.clone()),
                    action_required: None,
                    mode: Some("detached"),
                    process_group_isolated: Some(meta.process_group_isolated),
                    exit_code: None,
                    exit_signal: None,
                    killed_confirmed: Some(false),
                    elapsed_ms: None,
                    duration_ms: Some(duration_ms),
                    stdout: String::new(),
                    stderr: String::new(),
                    stdout_dropped_bytes: 0,
                    stderr_dropped_bytes: 0,
                    has_more: false,
                    cursor: Some(cur_str.clone()),
                    next_cursor: Some(cur_str),
                    error: None,
                    hint: entry
                        .state
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .hint
                        .clone(),
                };
                return Ok(serde_json::to_string(&env).unwrap_or_default());
            }
        }

        let (sid, _health, is_override) =
            Self::resolve_detached_session(entry, sessions, override_session_id, host_visible)?;

        let script = build_detached_cancel_script(&meta, signal, force)?;
        let res = run_structured_on_manager(
            sessions,
            &sid,
            &script,
            ExecOptions {
                stdin: None,
                timeout: Some(Duration::from_secs(10)),
                max_bytes: 4096,
                on_progress: None,
            },
            request_aborted,
        )
        .await
        .map_err(|e| format!("failed to cancel detached job: {e}"))?;

        if res.status != ExecTermStatus::Completed || res.exit_code != Some(0) {
            let detail = res.stderr.trim();
            return Err(if detail.is_empty() {
                format!(
                    "detached cancel script failed (status={:?}, exit={:?})",
                    res.status, res.exit_code
                )
            } else {
                format!("detached cancel script failed: {detail}")
            });
        }

        let outcome = parse_detached_cancel_outcome(&res.stdout);
        if outcome == DetachedCancelOutcome::DirMismatch && is_override {
            return Err(format!(
                "detached job directory '{}' or pgid did not match on session '{sid}'; refused to signal remote process",
                meta.remote_dir
            ));
        }
        if is_override {
            let mut rt = entry
                .detached
                .as_ref()
                .unwrap()
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            rt.active_session_id = sid;
        }

        let (killed_confirmed, hint) = match outcome {
            DetachedCancelOutcome::Confirmed => (true, None),
            DetachedCancelOutcome::StillAlive => (
                false,
                Some("Remote process still appeared alive after signal; verify on host.".into()),
            ),
            DetachedCancelOutcome::DirMismatch => (
                false,
                Some(
                    "Remote detached job directory was missing or pgid did not match (host rebooted or job already cleaned); no signal was sent and job was released locally."
                        .into(),
                ),
            ),
        };
        // 锁内重检终态：若并发 `poll_command` 在取消脚本运行期间已先落了 Completed/TimedOut，保留既有终态！
        let (final_status, exit_code, exit_signal, final_killed, final_hint, final_error, duration_ms, delivered) = {
            let mut st = entry.state.lock().unwrap_or_else(|e| e.into_inner());
            if !st.status.is_terminal() {
                st.status = JobStatus::Cancelled;
                st.killed_confirmed = Some(killed_confirmed);
                st.hint = hint.clone();
            }
            if st.finished_at.is_none() {
                st.finished_at = Some(Instant::now());
            }
            let dur = st
                .duration_ms
                .unwrap_or_else(|| st.started_at.elapsed().as_millis() as u64);
            st.duration_ms = Some(dur);
            (
                st.status,
                st.exit_code,
                st.exit_signal.clone(),
                st.killed_confirmed,
                st.hint.clone(),
                st.error.clone(),
                dur,
                st.delivered,
            )
        };
        self.release_detached_slot_once(entry);

        let cur_str = format_cursor(delivered.0, delivered.1);
        let env = JobResponseEnvelope {
            status: final_status.as_wire_str(),
            job_id: Some(entry.job_id.clone()),
            action_required: None,
            mode: Some("detached"),
            process_group_isolated: Some(meta.process_group_isolated),
            exit_code,
            exit_signal,
            killed_confirmed: final_killed,
            elapsed_ms: None,
            duration_ms: Some(duration_ms),
            stdout: String::new(),
            stderr: String::new(),
            stdout_dropped_bytes: 0,
            stderr_dropped_bytes: 0,
            has_more: false,
            cursor: Some(cur_str.clone()),
            next_cursor: Some(cur_str),
            error: final_error,
            hint: final_hint,
        };
        Ok(serde_json::to_string(&env).unwrap_or_default())
    }

    /// 列出属于 `owner` 的全部作业摘要（支持按 `session_id` 与 `include_completed` 过滤；
    /// Detached 作业按跨重连后的最新 `active_session_id` 匹配过滤）。
    pub fn list_jobs(
        &self,
        owner: &McpOwner,
        session_filter: Option<&str>,
        include_completed: bool,
    ) -> Vec<JobSummaryItem> {
        let entries: Vec<Arc<JobEntry>> = {
            let mut tbl = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            Self::gc_locked(&mut tbl);
            tbl.jobs
                .values()
                .filter(|e| {
                    if &e.owner != owner {
                        return false;
                    }
                    let Some(filter_sid) = session_filter else {
                        return true;
                    };
                    if let Some(ref d_lock) = e.detached {
                        d_lock
                            .lock()
                            .unwrap_or_else(|err| err.into_inner())
                            .active_session_id
                            == filter_sid
                    } else {
                        e.session_id == filter_sid
                    }
                })
                .cloned()
                .collect()
        };

        let mut items = Vec::with_capacity(entries.len());
        for entry in entries {
            // 先在独立词法块内读取 `entry.state` 并立即释锁，再按需锁 `entry.detached`，
            // 严守「永不嵌套持有 state 与 detached」不变量。
            let (status, exit_code, exit_signal, elapsed_ms, attached_out, attached_err) = {
                let st = entry.state.lock().unwrap_or_else(|e| e.into_inner());
                if !include_completed && st.status.is_terminal() {
                    continue;
                }
                let elapsed_ms = st
                    .duration_ms
                    .unwrap_or_else(|| st.started_at.elapsed().as_millis() as u64);
                (
                    st.status,
                    st.exit_code,
                    st.exit_signal.clone(),
                    elapsed_ms,
                    st.stdout.total_bytes(),
                    st.stderr.total_bytes(),
                )
            };
            let (stdout_bytes, stderr_bytes, sid) = if let Some(ref d_lock) = entry.detached {
                let rt = d_lock.lock().unwrap_or_else(|e| e.into_inner());
                (
                    rt.last_stdout_size,
                    rt.last_stderr_size,
                    rt.active_session_id.clone(),
                )
            } else {
                (attached_out, attached_err, entry.session_id.clone())
            };
            items.push(JobSummaryItem {
                job_id: entry.job_id.clone(),
                session_id: sid,
                host: entry.host.clone(),
                status: status.as_wire_str(),
                mode: entry.mode.as_str(),
                cmd_preview: entry.cmd_preview.clone(),
                exit_code,
                exit_signal,
                elapsed_ms,
                stdout_bytes,
                stderr_bytes,
            });
        }
        items.sort_by(|a, b| a.job_id.cmp(&b.job_id));
        items
    }

    fn get_owned_job(&self, owner: &McpOwner, job_id: &str) -> Result<Arc<JobEntry>, String> {
        let mut tbl = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        Self::gc_locked(&mut tbl);
        let Some(entry) = tbl.jobs.get(job_id) else {
            return Err(format!("job not found: {job_id}"));
        };
        if &entry.owner != owner {
            // 跨租户绝不暴露作业存在性
            return Err(format!("job not found: {job_id}"));
        }
        Ok(entry.clone())
    }
}

async fn wait_until_terminal(
    entry: &JobEntry,
    deadline: tokio::time::Instant,
    request_aborted: &CancellationToken,
) -> bool {
    let mut rx = entry.watch_rx.clone();
    loop {
        {
            let st = entry.state.lock().unwrap_or_else(|e| e.into_inner());
            rx.borrow_and_update();
            if st.status.is_terminal() {
                return true;
            }
        }
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        tokio::select! {
            biased;
            _ = request_aborted.cancelled() => return false,
            _ = tokio::time::sleep_until(deadline) => return false,
            changed = rx.changed() => {
                if changed.is_err() {
                    return entry.state.lock().unwrap_or_else(|e| e.into_inner()).status.is_terminal();
                }
            }
        }
    }
}

/// 在 `entry.state` 锁内按公平双流配额读取切片、单调推进 `delivered` 游标并构造定型 JSON 信封。
/// `omit_job_id_on_sync_complete` 为 true 时表示 `execute_command` 同步窗口内一次性完结且无剩余数据，
/// 省略冗余的 `jobId`/`cursor` 保持紧凑输出（若仍有未读数据 `hasMore` 则保留 `jobId` 与 `nextCursor` 供续读！）。
fn build_envelope_and_advance(
    entry: &JobEntry,
    explicit_cursor: Option<(u64, u64)>,
    max_bytes: usize,
    omit_job_id_on_sync_complete: bool,
) -> Result<JobResponseEnvelope, String> {
    let mut st = entry.state.lock().unwrap_or_else(|e| e.into_inner());
    let is_term = st.status.is_terminal();
    let (start_out, start_err) = explicit_cursor.unwrap_or(st.delivered);

    let avail_out = st.stdout.available_from(start_out);
    let avail_err = st.stderr.available_from(start_err);
    let (out_budget, err_budget) = split_dual_budget(max_bytes, avail_out, avail_err);

    let out_slice = st.stdout.read_slice(start_out, out_budget, is_term);
    let err_slice = st.stderr.read_slice(start_err, err_budget, is_term);

    // 单调不回退更新服务端默认游标 `delivered`。
    st.delivered = (
        st.delivered.0.max(out_slice.next_offset),
        st.delivered.1.max(err_slice.next_offset),
    );

    let has_more = out_slice.more_available || err_slice.more_available;
    let cursor_str = format_cursor(start_out, start_err);
    let next_cursor_str = format_cursor(out_slice.next_offset, err_slice.next_offset);

    let compact_sync_done = omit_job_id_on_sync_complete
        && is_term
        && !has_more
        && matches!(st.status, JobStatus::Completed);

    let (job_id, cursor, next_cursor, action_required, mode, elapsed_ms, duration_ms, hint) =
        if is_term {
            let dur = st
                .duration_ms
                .unwrap_or_else(|| st.started_at.elapsed().as_millis() as u64);
            let h = st.hint.clone().or_else(|| {
                if has_more {
                    Some(
                        "Output exceeded maxBytes; call poll_command with this jobId to read remaining buffered output."
                            .into(),
                    )
                } else {
                    None
                }
            });
            (
                if compact_sync_done {
                    None
                } else {
                    Some(entry.job_id.clone())
                },
                if compact_sync_done {
                    None
                } else {
                    Some(cursor_str)
                },
                if compact_sync_done {
                    None
                } else {
                    Some(next_cursor_str)
                },
                None,
                if compact_sync_done {
                    None
                } else {
                    Some(entry.mode.as_str())
                },
                None,
                Some(dur),
                h,
            )
        } else {
            (
                Some(entry.job_id.clone()),
                Some(cursor_str),
                Some(next_cursor_str),
                Some("poll_or_cancel"),
                Some(entry.mode.as_str()),
                Some(st.started_at.elapsed().as_millis() as u64),
                None,
                Some(
                    "Command is still running. Call poll_command with this jobId to fetch incremental output or wait for completion, or cancel_command to stop it."
                        .into(),
                ),
            )
        };

    Ok(JobResponseEnvelope {
        status: st.status.as_wire_str(),
        job_id,
        action_required,
        mode,
        process_group_isolated: None,
        exit_code: st.exit_code,
        exit_signal: st.exit_signal.clone(),
        killed_confirmed: st.killed_confirmed,
        elapsed_ms,
        duration_ms,
        stdout: out_slice.text,
        stderr: err_slice.text,
        stdout_dropped_bytes: out_slice.dropped_bytes,
        stderr_dropped_bytes: err_slice.dropped_bytes,
        has_more,
        cursor,
        next_cursor,
        error: st.error.clone(),
        hint,
    })
}

// ─── 后台 Attached Pump（读写分离 + Terminating 合流 + 两段式诚实终止）────────

fn push_and_notify(entry: &JobEntry, is_stderr: bool, data: &[u8]) {
    let mut st = entry.state.lock().unwrap_or_else(|e| e.into_inner());
    if is_stderr {
        st.stderr.push(data);
    } else {
        st.stdout.push(data);
    }
    st.seq = st.seq.saturating_add(1);
    let seq = st.seq;
    let _ = entry.watch_tx.send_replace(seq);
}

fn mark_terminating(entry: &JobEntry, reason: TerminateReason) {
    let mut st = entry.state.lock().unwrap_or_else(|e| e.into_inner());
    if matches!(st.status, JobStatus::Running) {
        st.status = JobStatus::Terminating(reason);
        st.seq = st.seq.saturating_add(1);
        let seq = st.seq;
        let _ = entry.watch_tx.send_replace(seq);
    }
}

async fn drain_pump_read_half<R: ExecReadHalf>(
    entry: &JobEntry,
    read_half: &mut R,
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
            Some(ChannelMsg::Data { ref data }) => push_and_notify(entry, false, &data[..]),
            Some(ChannelMsg::ExtendedData { ext: 1, ref data }) => {
                push_and_notify(entry, true, &data[..])
            }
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

#[allow(clippy::too_many_arguments)]
async fn run_attached_pump<R: ExecReadHalf, W: ExecWriteHalf>(
    entry: Arc<JobEntry>,
    mut read_half: R,
    mut write_half: W,
    stdin: Option<Vec<u8>>,
    timeout: Option<Duration>,
    mut term_rx: mpsc::UnboundedReceiver<TerminateRequest>,
    signal_grace: Duration,
    close_drain: Duration,
    eof_close_grace: Duration,
) {
    let mut exit_code: Option<u32> = None;
    let mut exit_signal: Option<String> = None;
    let mut got_eof = false;
    let mut got_close = false;
    let mut stream_dropped = false;
    let mut exec_rejected = false;
    let mut term_req: Option<TerminateRequest> = None;

    let timeout_deadline = timeout.map(|d| tokio::time::Instant::now() + d);
    let mut timeout_sleep: Option<std::pin::Pin<Box<tokio::time::Sleep>>> =
        timeout_deadline.map(|dl| Box::pin(tokio::time::sleep_until(dl)));
    let mut eof_grace: Option<std::pin::Pin<Box<tokio::time::Sleep>>> = None;

    {
        let stdin_fut = async {
            if let Some(bytes) = stdin {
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

        loop {
            // 循环顶部先检控制与超时事件，彻底防止高频刷屏输出饿死取消/超时/stdin。
            if let Ok(r) = term_rx.try_recv() {
                term_req = Some(r);
                break;
            }
            if entry.force_cancel.is_cancelled() {
                term_req = Some(TerminateRequest {
                    signal: CancelSignal::Term,
                    force: true,
                    reason: TerminateReason::Cancelled,
                });
                break;
            }
            if let Some(dl) = timeout_deadline {
                if tokio::time::Instant::now() >= dl {
                    term_req = Some(TerminateRequest {
                        signal: CancelSignal::Term,
                        force: true,
                        reason: TerminateReason::TimedOut,
                    });
                    break;
                }
            }

            // 公平 select!（去掉 biased），让高频 stdout 与 stdin、cancel、timeout 公平推进。
            tokio::select! {
                req = term_rx.recv() => {
                    if let Some(r) = req {
                        term_req = Some(r);
                        break;
                    }
                }
                _ = entry.force_cancel.cancelled() => {
                    term_req = Some(TerminateRequest {
                        signal: CancelSignal::Term,
                        force: true,
                        reason: TerminateReason::Cancelled,
                    });
                    break;
                }
                _ = async {
                    if let Some(sleep) = timeout_sleep.as_mut() {
                        sleep.await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                } => {
                    term_req = Some(TerminateRequest {
                        signal: CancelSignal::Term,
                        force: true,
                        reason: TerminateReason::TimedOut,
                    });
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
                    Some(ChannelMsg::Data { ref data }) => push_and_notify(&entry, false, &data[..]),
                    Some(ChannelMsg::ExtendedData { ext: 1, ref data }) => {
                        push_and_notify(&entry, true, &data[..])
                    }
                    Some(ChannelMsg::ExitStatus { exit_status }) => {
                        exit_code = Some(exit_status);
                        if got_eof && eof_grace.is_none() {
                            eof_grace = Some(Box::pin(tokio::time::sleep(eof_close_grace)));
                        }
                    }
                    Some(ChannelMsg::ExitSignal { signal_name, .. }) => {
                        exit_signal = Some(format!("{signal_name:?}"));
                        if got_eof && eof_grace.is_none() {
                            eof_grace = Some(Box::pin(tokio::time::sleep(eof_close_grace)));
                        }
                    }
                    Some(ChannelMsg::Failure) => {
                        exec_rejected = true;
                        break;
                    }
                    Some(ChannelMsg::Eof) => {
                        got_eof = true;
                        if (exit_code.is_some() || exit_signal.is_some()) && eof_grace.is_none() {
                            eof_grace = Some(Box::pin(tokio::time::sleep(eof_close_grace)));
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
    } // drop stdin_fut 立即归还 write_half 借用

    if exec_rejected {
        let _ = write_half.close_channel().await;
        let mut st = entry.state.lock().unwrap_or_else(|e| e.into_inner());
        st.status = JobStatus::ExecFailed;
        st.error = Some(
            "remote server rejected exec request (possible sshd MaxSessions limit or restricted shell)"
                .into(),
        );
        st.finished_at = Some(Instant::now());
        st.duration_ms = Some(st.started_at.elapsed().as_millis() as u64);
        st.seq = st.seq.saturating_add(1);
        let seq = st.seq;
        let _ = entry.watch_tx.send_replace(seq);
        return;
    }

    if let Some(req) = term_req {
        // 首个进入 Terminating 的原因为准，后续并发请求合流等待同一收尾流程。
        mark_terminating(&entry, req.reason);

        // 两段式诚实终止（读半部全程消费永不停止）：
        // 1) 发主信号（若已是 KILL 则直接跳到单段 KILL 观察）
        let _ = write_half.send_signal(req.signal.to_russh_sig()).await;
        if exit_code.is_none() && exit_signal.is_none() {
            let _ = drain_pump_read_half(
                &entry,
                &mut read_half,
                &mut exit_code,
                &mut exit_signal,
                signal_grace,
                true,
            )
            .await;
        }
        // 2) 若未退出且 force == true 且刚才不是 KILL：仅发 SIGKILL（先不发 close）再等 2s。
        if exit_code.is_none()
            && exit_signal.is_none()
            && req.force
            && req.signal != CancelSignal::Kill
        {
            let _ = write_half.send_signal(Sig::KILL).await;
            let _ = drain_pump_read_half(
                &entry,
                &mut read_half,
                &mut exit_code,
                &mut exit_signal,
                signal_grace,
                true,
            )
            .await;
        }
        // 3) 仅在发 close() 前已收到 ExitStatus 或 ExitSignal 时才判 killedConfirmed = true！
        let killed_confirmed = exit_code.is_some() || exit_signal.is_some();

        // 4) 发 CHANNEL_CLOSE + 有界 drain 回收槽位；此处对称 Close 绝不翻转 killed_confirmed。
        let _ = write_half.close_channel().await;
        let _ = drain_pump_read_half(
            &entry,
            &mut read_half,
            &mut exit_code,
            &mut exit_signal,
            close_drain,
            false,
        )
        .await;

        let mut st = entry.state.lock().unwrap_or_else(|e| e.into_inner());
        st.status = match req.reason {
            TerminateReason::TimedOut => JobStatus::TimedOut,
            TerminateReason::Cancelled => JobStatus::Cancelled,
            TerminateReason::SessionRemoved => JobStatus::ConnectionLost,
        };
        st.exit_code = exit_code;
        st.exit_signal = exit_signal;
        st.killed_confirmed = Some(killed_confirmed);
        if !killed_confirmed {
            st.hint = Some(
                "Remote sshd did not confirm process exit; remote process may still be running."
                    .into(),
            );
        }
        if req.reason == TerminateReason::SessionRemoved {
            st.error = Some("SSH session was closed while command was running".into());
        }
        st.finished_at = Some(Instant::now());
        st.duration_ms = Some(st.started_at.elapsed().as_millis() as u64);
        st.seq = st.seq.saturating_add(1);
        let seq = st.seq;
        let _ = entry.watch_tx.send_replace(seq);
        return;
    }

    if !got_close {
        let _ = write_half.close_channel().await;
    }

    let final_status = if exit_code.is_none() && exit_signal.is_none() && (!got_eof || stream_dropped) {
        JobStatus::ConnectionLost
    } else {
        JobStatus::Completed
    };

    let mut st = entry.state.lock().unwrap_or_else(|e| e.into_inner());
    st.status = final_status;
    st.exit_code = exit_code;
    st.exit_signal = exit_signal;
    if final_status == JobStatus::ConnectionLost {
        st.error = Some("SSH connection lost before command finished".into());
    }
    st.finished_at = Some(Instant::now());
    st.duration_ms = Some(st.started_at.elapsed().as_millis() as u64);
    st.seq = st.seq.saturating_add(1);
    let seq = st.seq;
    let _ = entry.watch_tx.send_replace(seq);
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use serde_json::Value;

    struct FakeReadHalf {
        rx: mpsc::UnboundedReceiver<ChannelMsg>,
    }

    #[async_trait]
    impl ExecReadHalf for FakeReadHalf {
        async fn next_msg(&mut self) -> Option<ChannelMsg> {
            self.rx.recv().await
        }
    }

    struct FakeWriteHalf {
        events_tx: mpsc::UnboundedSender<String>,
        reply_tx: mpsc::UnboundedSender<ChannelMsg>,
        echo_close_only: bool,
        confirm_exit_on_kill: bool,
    }

    #[async_trait]
    impl ExecWriteHalf for FakeWriteHalf {
        async fn exec_cmd(&mut self, cmd: &str) -> Result<(), SshError> {
            let _ = self.events_tx.send(format!("exec:{cmd}"));
            Ok(())
        }
        async fn write_data(&mut self, data: Vec<u8>) -> Result<(), SshError> {
            let _ = self
                .events_tx
                .send(format!("stdin:{}", String::from_utf8_lossy(&data)));
            Ok(())
        }
        async fn finish_input(&mut self) -> Result<(), SshError> {
            let _ = self.events_tx.send("eof".into());
            Ok(())
        }
        async fn send_signal(&mut self, sig: Sig) -> Result<(), SshError> {
            let _ = self.events_tx.send(format!("sig:{sig:?}"));
            if self.confirm_exit_on_kill && matches!(sig, Sig::KILL | Sig::TERM) {
                let _ = self.reply_tx.send(ChannelMsg::ExitSignal {
                    signal_name: sig,
                    core_dumped: false,
                    error_message: String::new(),
                    lang_tag: String::new(),
                });
                let _ = self.reply_tx.send(ChannelMsg::Close);
            }
            Ok(())
        }
        async fn close_channel(&mut self) -> Result<(), SshError> {
            let _ = self.events_tx.send("close".into());
            if self.echo_close_only {
                let _ = self.reply_tx.send(ChannelMsg::Close);
            }
            Ok(())
        }
    }

    #[test]
    fn ring_log_buffer_evicts_utf8_safely_and_aligns_tail_with_invalid_prefix() {
        let mut ring = RingLogBuffer::new(64);
        // 写入带中文多字节字符的数据直至触发环形驱逐
        for _ in 0..30 {
            ring.push("你好世界\n".as_bytes());
        }
        assert!(ring.base_offset > 0);
        // 驱逐后首字节绝不是 UTF-8 续字节 (10xxxxxx)
        if let Some(&first) = ring.buf.front() {
            assert_ne!(first & 0xC0, 0x80, "leading byte must not be UTF-8 continuation");
        }

        // 测试：前文含非法字节 0xFF，尾部落在一个 3 字节中文字符中间，尾部逆向扫描必须正确回退！
        let mut ring2 = RingLogBuffer::new(512);
        let mut raw = vec![0xFFu8; 4];
        raw.extend_from_slice(&vec![b'a'; 250]);
        raw.extend_from_slice("中".as_bytes()); // 3 bytes: E4 B8 AD
        ring2.push(&raw);

        // limit = 256 → 会把 "中" 切在 2 字节处（4 + 250 + 2 = 256）
        let s1 = ring2.read_slice(0, 256, false);
        assert_eq!(s1.next_offset, 254, "must back off 2 incomplete bytes of '中'");
        assert!(s1.more_available);
        let s2 = ring2.read_slice(s1.next_offset, 256, true);
        assert_eq!(s2.text, "中");
        assert_eq!(s2.next_offset, 257);
        assert!(!s2.more_available);

        // 红队回归：未终态跨包不足 4 字节不完整 UTF-8 暂不吐 U+FFFD、不推进游标，补齐后完整输出
        let mut ring3 = RingLogBuffer::new(64);
        ring3.push(&"中".as_bytes()[..2]);
        let r_part = ring3.read_slice(0, 64, false);
        assert_eq!(r_part.text, "");
        assert_eq!(r_part.next_offset, 0);
        ring3.push(&"中".as_bytes()[2..]);
        let r_full = ring3.read_slice(r_part.next_offset, 64, false);
        assert_eq!(r_full.text, "中");
        assert_eq!(r_full.next_offset, 3);

        // 红队 SEC-M4 回归：16 KiB 脱敏窗口覆盖长 PEM 私钥
        let mut ring4 = RingLogBuffer::new(32 * 1024);
        let mut pem = String::from("-----BEGIN RSA PRIVATE KEY-----\n");
        for i in 0..40 {
            pem.push_str(&format!("MIIEpAIBAAKCAQEAxYz{:04}secretbody\n", i));
        }
        pem.push_str("-----END RSA PRIVATE KEY-----\n");
        ring4.push(pem.as_bytes());
        let preview = ring4.latest_line_preview(120).unwrap_or_default();
        assert!(!preview.contains("MIIEpAIBAAKCAQEAxYz"), "got: {preview}");
        assert!(preview.contains("[REDACTED PRIVATE KEY]"), "got: {preview}");
    }

    #[tokio::test]
    async fn long_job_transitions_to_running_then_streams_incremental_output_and_completes() {
        let mgr = McpJobManager::with_test_timings(
            Duration::from_millis(40),
            Duration::from_millis(40),
            Duration::from_millis(30),
        );
        let (msg_tx, msg_rx) = mpsc::unbounded_channel();
        let (ev_tx, _ev_rx) = mpsc::unbounded_channel();
        let read_half = FakeReadHalf { rx: msg_rx };
        let write_half = FakeWriteHalf {
            events_tx: ev_tx,
            reply_tx: msg_tx.clone(),
            echo_close_only: true,
            confirm_exit_on_kill: false,
        };
        let slot = mgr
            .reserve_attached_slot(&McpOwner::Desktop, "sess-1")
            .unwrap();

        let req_abort = CancellationToken::new();
        let exp_cancel = CancellationToken::new();

        // 先吐第一批 stdout，然后故意保持运行超过 waitMs=40ms
        msg_tx
            .send(ChannelMsg::Data {
                data: (&b"step 1\n"[..]).into(),
            })
            .unwrap();

        let out = mgr
            .start_attached_with_halves(
                read_half,
                write_half,
                slot,
                "10.0.0.1".into(),
                Some(22),
                "root".into(),
                None,
                McpOwner::Desktop,
                "sess-1".into(),
                "deploy.sh".into(),
                "deploy.sh".into(),
                None,
                None,
                40,
                DEFAULT_MAX_OUTPUT_BYTES,
                Instant::now(),
                None,
                &req_abort,
                &exp_cancel,
            )
            .await
            .unwrap();

        assert!(!out.is_error);
        let v: Value = serde_json::from_str(&out.json).unwrap();
        assert_eq!(v["status"], "running");
        assert_eq!(v["actionRequired"], "poll_or_cancel");
        assert_eq!(v["stdout"], "step 1\n");
        let job_id = v["jobId"].as_str().unwrap().to_string();
        assert!(job_id.starts_with("job-"));
        assert_eq!(mgr.active_jobs_for_session(&McpOwner::Desktop, "sess-1"), 1);

        // 模拟另一用户无法访问该作业（跨租户隔离）
        let err = mgr
            .poll_job(
                &McpOwner::User(99),
                &job_id,
                10,
                None,
                DEFAULT_MAX_OUTPUT_BYTES,
                None,
                &CancellationToken::new(),
            )
            .await
            .unwrap_err();
        assert!(err.contains("not found"));

        // 后台继续产出输出并完成
        let tx2 = msg_tx.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            let _ = tx2.send(ChannelMsg::Data {
                data: (&b"step 2\n"[..]).into(),
            });
            let _ = tx2.send(ChannelMsg::ExtendedData {
                ext: 1,
                data: (&b"warn 1\n"[..]).into(),
            });
            let _ = tx2.send(ChannelMsg::ExitStatus { exit_status: 0 });
            let _ = tx2.send(ChannelMsg::Eof);
            let _ = tx2.send(ChannelMsg::Close);
        });

        // 省略 cursor → 从服务端默认推进游标读取，绝不重复返回 "step 1\n"
        let poll1 = mgr
            .poll_job(
                &McpOwner::Desktop,
                &job_id,
                500,
                None,
                DEFAULT_MAX_OUTPUT_BYTES,
                None,
                &CancellationToken::new(),
            )
            .await
            .unwrap();
        let pv1: Value = serde_json::from_str(&poll1).unwrap();
        assert_eq!(pv1["stdout"], "step 2\n");
        // 若 poll1 在 close 到达前醒来，再 poll 一次拿终态
        let final_v = if pv1["status"] == "running" {
            let poll2 = mgr
                .poll_job(
                    &McpOwner::Desktop,
                    &job_id,
                    500,
                    None,
                    DEFAULT_MAX_OUTPUT_BYTES,
                    None,
                    &CancellationToken::new(),
                )
                .await
                .unwrap();
            serde_json::from_str::<Value>(&poll2).unwrap()
        } else {
            pv1
        };
        assert_eq!(final_v["status"], "completed");
        assert_eq!(final_v["exitCode"], 0);

        // 作业终态后单会话槽位必须立刻归还（不等 30m TTL）
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(mgr.active_jobs_for_session(&McpOwner::Desktop, "sess-1"), 0);
    }

    #[tokio::test]
    async fn request_abort_during_wait_or_poll_never_kills_job_nor_advances_cursor() {
        let mgr = McpJobManager::with_test_timings(
            Duration::from_millis(40),
            Duration::from_millis(40),
            Duration::from_millis(30),
        );
        let (msg_tx, msg_rx) = mpsc::unbounded_channel();
        let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();
        let slot = mgr
            .reserve_attached_slot(&McpOwner::Desktop, "sess-2")
            .unwrap();

        let exp = CancellationToken::new();
        let req_abort = exp.child_token();

        let out = mgr
            .start_attached_with_halves(
                FakeReadHalf { rx: msg_rx },
                FakeWriteHalf {
                    events_tx: ev_tx,
                    reply_tx: msg_tx.clone(),
                    echo_close_only: true,
                    confirm_exit_on_kill: false,
                },
                slot,
                "10.0.0.2".into(),
                Some(22),
                "root".into(),
                None,
                McpOwner::Desktop,
                "sess-2".into(),
                "sleep 300".into(),
                "sleep 300".into(),
                None,
                None,
                0, // 立即转后台拿 jobId
                DEFAULT_MAX_OUTPUT_BYTES,
                Instant::now(),
                None,
                &req_abort,
                &exp,
            )
            .await
            .unwrap();
        let job_id = out.job_id.unwrap();

        // poll 期间客户端断连（仅 trigger request_aborted）
        let poll_abort = CancellationToken::new();
        let abort_trigger = poll_abort.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            abort_trigger.cancel();
        });
        let poll_err = mgr
            .poll_job(
                &McpOwner::Desktop,
                &job_id,
                500,
                None,
                DEFAULT_MAX_OUTPUT_BYTES,
                None,
                &poll_abort,
            )
            .await
            .unwrap_err();
        assert!(poll_err.contains("aborted"));

        // 确认作业依然在跑（未收到任何 sig/close）
        assert_eq!(mgr.active_jobs_for_session(&McpOwner::Desktop, "sess-2"), 1);
        while let Ok(ev) = ev_rx.try_recv() {
            assert!(!ev.starts_with("sig:") && ev != "close", "unexpected kill: {ev}");
        }

        // 随后新数据到来，再用 poll_command(None) 能完整取回（证明之前未错推游标）
        msg_tx
            .send(ChannelMsg::Data {
                data: (&b"still-alive\n"[..]).into(),
            })
            .unwrap();
        let got = mgr
            .poll_job(
                &McpOwner::Desktop,
                &job_id,
                200,
                None,
                DEFAULT_MAX_OUTPUT_BYTES,
                None,
                &CancellationToken::new(),
            )
            .await
            .unwrap();
        let gv: Value = serde_json::from_str(&got).unwrap();
        assert_eq!(gv["stdout"], "still-alive\n");

        // 最后显式 cancel_job：服务端仅回对称 Close 不发 ExitSignal → killedConfirmed 必须为 false！
        let canceled = mgr
            .cancel_job(
                &McpOwner::Desktop,
                &job_id,
                CancelSignal::Term,
                true,
                &CancellationToken::new(),
            )
            .await
            .unwrap();
        let cv: Value = serde_json::from_str(&canceled).unwrap();
        assert_eq!(cv["status"], "cancelled");
        assert_eq!(
            cv["killedConfirmed"], false,
            "symmetric Close after close() must NOT falsely report killedConfirmed=true"
        );
    }

    #[tokio::test]
    async fn attached_slot_cap_enforces_max_two_per_session() {
        let mgr = McpJobManager::default();
        let _g1 = mgr
            .reserve_attached_slot(&McpOwner::Desktop, "sess-cap")
            .unwrap();
        let _g2 = mgr
            .reserve_attached_slot(&McpOwner::Desktop, "sess-cap")
            .unwrap();
        let err = mgr
            .reserve_attached_slot(&McpOwner::Desktop, "sess-cap")
            .err()
            .expect("3rd concurrent attached job on same session must be rejected");
        assert!(err.contains("MaxSessions"), "{err}");
        drop(_g1);
        assert!(mgr
            .reserve_attached_slot(&McpOwner::Desktop, "sess-cap")
            .is_ok());
    }

    #[tokio::test]
    async fn timeout_inside_wait_window_converges_directly_to_timed_out_and_frees_slot() {
        let mgr = McpJobManager::with_test_timings(
            Duration::from_millis(30),
            Duration::from_millis(30),
            Duration::from_millis(20),
        );
        let (msg_tx, msg_rx) = mpsc::unbounded_channel();
        let (ev_tx, _ev_rx) = mpsc::unbounded_channel();
        let slot = mgr
            .reserve_attached_slot(&McpOwner::Desktop, "sess-to")
            .unwrap();

        let out = mgr
            .start_attached_with_halves(
                FakeReadHalf { rx: msg_rx },
                FakeWriteHalf {
                    events_tx: ev_tx,
                    reply_tx: msg_tx,
                    echo_close_only: false,
                    confirm_exit_on_kill: true,
                },
                slot,
                "10.0.0.3".into(),
                Some(22),
                "root".into(),
                None,
                McpOwner::Desktop,
                "sess-to".into(),
                "sleep 99".into(),
                "sleep 99".into(),
                None,
                Some(Duration::from_millis(30)),
                500, // waitMs > timeout → 应直接等终止收尾并返回 timed_out 终态！
                DEFAULT_MAX_OUTPUT_BYTES,
                Instant::now(),
                None,
                &CancellationToken::new(),
                &CancellationToken::new(),
            )
            .await
            .unwrap();

        assert!(out.is_error);
        let v: Value = serde_json::from_str(&out.json).unwrap();
        assert_eq!(v["status"], "timed_out");
        assert_eq!(v["killedConfirmed"], true);
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(mgr.active_jobs_for_session(&McpOwner::Desktop, "sess-to"), 0);
    }

    #[tokio::test]
    async fn on_session_removed_and_cancel_owner_terminate_active_jobs() {
        let mgr = McpJobManager::with_test_timings(
            Duration::from_millis(30),
            Duration::from_millis(30),
            Duration::from_millis(20),
        );
        let (msg_tx, msg_rx) = mpsc::unbounded_channel();
        let (ev_tx, _ev_rx) = mpsc::unbounded_channel();
        let slot = mgr
            .reserve_attached_slot(&McpOwner::User(7), "sess-rm")
            .unwrap();

        let out = mgr
            .start_attached_with_halves(
                FakeReadHalf { rx: msg_rx },
                FakeWriteHalf {
                    events_tx: ev_tx,
                    reply_tx: msg_tx,
                    echo_close_only: false,
                    confirm_exit_on_kill: true,
                },
                slot,
                "10.0.0.4".into(),
                Some(22),
                "ubuntu".into(),
                None,
                McpOwner::User(7),
                "sess-rm".into(),
                "tail -f /var/log/syslog".into(),
                "tail -f /var/log/syslog".into(),
                None,
                None,
                0,
                DEFAULT_MAX_OUTPUT_BYTES,
                Instant::now(),
                None,
                &CancellationToken::new(),
                &CancellationToken::new(),
            )
            .await
            .unwrap();
        let job_id = out.job_id.unwrap();
        assert_eq!(mgr.active_jobs_for_session(&McpOwner::User(7), "sess-rm"), 1);

        mgr.on_session_removed("sess-rm").await;
        assert_eq!(mgr.active_jobs_for_session(&McpOwner::User(7), "sess-rm"), 0);

        let polled = mgr
            .poll_job(
                &McpOwner::User(7),
                &job_id,
                0,
                None,
                DEFAULT_MAX_OUTPUT_BYTES,
                None,
                &CancellationToken::new(),
            )
            .await
            .unwrap();
        let pv: Value = serde_json::from_str(&polled).unwrap();
        assert_eq!(pv["status"], "connection_lost");
    }
}
