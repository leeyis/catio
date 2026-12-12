//! Unified data-job `OperationRegistry`, frozen `TaskProgressEvent` contract,
//! persistent per-user/app task history (zero secrets), and owner-bound Web
//! export download tokens (`WU-13`, consumed by `WU-12` / `WU-14` / `WU-15`).

use std::collections::HashMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use parking_lot::Mutex;
use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use crate::db::DbError;
use crate::events::EventSink;

/// Frozen cross-WU topic for unified data job progress updates (`§0.3B`).
pub const DB_EVENT_TASK_PROGRESS: &str = "db://task-progress";

/// Maximum persisted history items retained per data directory.
pub const MAX_TASK_HISTORY_ENTRIES: usize = 200;

/// Default TTL for Web streaming-export download tokens (10 minutes).
pub const DEFAULT_EXPORT_DOWNLOAD_TTL: Duration = Duration::from_secs(10 * 60);

/// Maximum retention window for recently finished operation ownership metadata.
const FINISHED_OWNER_RETENTION: Duration = Duration::from_secs(15 * 60);

/// Minimum interval between intermediate `running` progress events on the same phase.
const PROGRESS_EMIT_MIN_INTERVAL: Duration = Duration::from_millis(80);

const TASK_HISTORY_FILE_NAME: &str = "task_history.json";

/// Frozen cross-WU task category (`export | import | sql_file | compare | transfer`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskKind {
    Export,
    Import,
    SqlFile,
    Compare,
    Transfer,
}

/// Frozen cross-WU task lifecycle state (`running | done | cancelled | failed`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TaskStatus {
    Running,
    Done,
    Cancelled,
    Failed,
}

/// Frozen cross-WU event payload pushed on `db://task-progress` via
/// `OwnedWsEventSink` (Web) or `TauriSink` (Desktop).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskProgressEvent {
    pub operation_id: String,
    pub kind: TaskKind,
    pub status: TaskStatus,
    pub title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub conn_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub phase: Option<String>,
    pub processed_rows: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_rows: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub download_token: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub download_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bytes_written: Option<u64>,
    pub updated_at: u64,
}

/// Persisted non-secret task history record (`<data_dir>/task_history.json`).
///
/// **Zero-Secret Invariant**: NEVER stores passwords, connection strings,
/// auth tokens, or `downloadToken` values on disk.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskHistoryEntry {
    pub operation_id: String,
    pub kind: TaskKind,
    pub status: TaskStatus,
    pub title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub conn_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub phase: Option<String>,
    pub processed_rows: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_rows: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bytes_written: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub started_at: u64,
    pub updated_at: u64,
    pub duration_ms: u64,
}

/// Access failure distinguishing missing/expired operations or download tokens (404)
/// from cross-owner access attempts (403).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OperationAccessError {
    NotFound(String),
    Forbidden(String),
    Invalid(String),
}

impl OperationAccessError {
    pub fn message(&self) -> &str {
        match self {
            Self::NotFound(m) | Self::Forbidden(m) | Self::Invalid(m) => m,
        }
    }
}

impl From<OperationAccessError> for DbError {
    fn from(err: OperationAccessError) -> Self {
        match err {
            OperationAccessError::NotFound(m) | OperationAccessError::Forbidden(m) => {
                DbError::NotFound(m)
            }
            OperationAccessError::Invalid(m) => DbError::QueryFailed(m),
        }
    }
}

/// Parameters for registering a new cancellable data job in `OperationRegistry`.
pub struct RegisterOperation {
    pub operation_id: Option<String>,
    pub kind: TaskKind,
    pub title: String,
    pub conn_id: Option<String>,
    pub owner_id: Option<i64>,
    pub history_dir: Option<PathBuf>,
    pub sink: Option<Arc<dyn EventSink>>,
}

/// Active operation record stored inside `OperationRegistry`.
struct ActiveOperation {
    operation_id: String,
    kind: TaskKind,
    title: String,
    conn_id: Option<String>,
    owner_id: Option<i64>,
    cancel: CancellationToken,
    phase: Option<String>,
    processed_rows: u64,
    total_rows: Option<u64>,
    bytes_written: Option<u64>,
    started_at_ms: u64,
    updated_at_ms: u64,
    started_instant: Instant,
    last_emit: Instant,
    history_dir: Option<PathBuf>,
    sink: Option<Arc<dyn EventSink>>,
}

/// Short-lived metadata for recently finished operations so cross-owner cancel
/// attempts remain auditable/denied cleanly rather than silently succeeding.
struct FinishedOperationMeta {
    owner_id: Option<i64>,
    expires_at: Instant,
}

/// Server-controlled temporary export file bound to an owner and TTL.
struct ExportDownloadEntry {
    owner_id: Option<i64>,
    conn_id: String,
    temp_path: PathBuf,
    file_name: String,
    content_type: String,
    bytes_written: u64,
    expires_at: Instant,
}

/// RAII wrapper over a consumed Web export download file.
/// Removes the backing temp file from disk deterministically as soon as the
/// HTTP response stream completes or is dropped early.
pub struct ExportDownloadTicket {
    pub temp_path: PathBuf,
    pub file_name: String,
    pub content_type: String,
    pub bytes_written: u64,
    cleanup_on_drop: bool,
}

impl ExportDownloadTicket {
    pub fn path(&self) -> &Path {
        &self.temp_path
    }
}

impl Drop for ExportDownloadTicket {
    fn drop(&mut self) {
        if self.cleanup_on_drop {
            let _ = std::fs::remove_file(&self.temp_path);
        }
    }
}

struct RegistryInner {
    active: HashMap<String, ActiveOperation>,
    finished: HashMap<String, FinishedOperationMeta>,
    downloads: HashMap<String, ExportDownloadEntry>,
}

/// Shared registry for active cancellable data operations (`WU-12`..`WU-15`)
/// and Web streaming-export temporary download tokens.
pub struct OperationRegistry {
    download_ttl: Duration,
    inner: Mutex<RegistryInner>,
}

impl Default for OperationRegistry {
    fn default() -> Self {
        Self::with_download_ttl(DEFAULT_EXPORT_DOWNLOAD_TTL)
    }
}

impl Drop for OperationRegistry {
    fn drop(&mut self) {
        let mut inner = self.inner.lock();
        for (_, op) in inner.active.drain() {
            op.cancel.cancel();
        }
        for (_, entry) in inner.downloads.drain() {
            let _ = std::fs::remove_file(&entry.temp_path);
        }
    }
}

/// Generate a 128-bit cryptographically random hex identifier (32 lowercase hex chars).
pub fn generate_csprng_hex_128() -> String {
    let rng = SystemRandom::new();
    let mut bytes = [0u8; 16];
    rng.fill(&mut bytes).expect("OS CSPRNG unavailable");
    let mut out = String::with_capacity(32);
    for b in bytes {
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

/// Generate a prefixed 128-bit CSPRNG operation identifier (`op_<32 hex>`).
pub fn generate_operation_id() -> String {
    format!("op_{}", generate_csprng_hex_128())
}

pub(crate) fn unix_ms_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Redact credential patterns (passwords, DSNs with embedded secrets, bearer/download tokens)
/// so no sensitive string can ever be persisted to `task_history.json` or emitted in errors.
pub fn redact_secrets(input: &str) -> String {
    let mut out = input.to_string();

    // 1. Strip credentials in URI/DSN syntax: `scheme://user:password@host` -> `scheme://user:***@host`
    let mut uri_redacted = String::with_capacity(out.len());
    let mut rest = out.as_str();
    while let Some(scheme_pos) = rest.find("://") {
        let head_end = scheme_pos + 3;
        uri_redacted.push_str(&rest[..head_end]);
        let after = &rest[head_end..];
        let delim = after
            .find(|c: char| c.is_whitespace() || matches!(c, '/' | '?' | '#' | '"' | '\''))
            .unwrap_or(after.len());
        let authority = &after[..delim];
        if let Some(at_pos) = authority.rfind('@') {
            let userinfo = &authority[..at_pos];
            let hostpart = &authority[at_pos + 1..];
            if let Some(colon) = userinfo.find(':') {
                uri_redacted.push_str(&userinfo[..colon]);
                uri_redacted.push_str(":***@");
            } else {
                uri_redacted.push_str("***@");
            }
            uri_redacted.push_str(hostpart);
        } else {
            uri_redacted.push_str(authority);
        }
        rest = &after[delim..];
    }
    uri_redacted.push_str(rest);
    out = uri_redacted;

    // 2. Redact key=value / key:value secret pairs (case-insensitive)
    static SECRET_KV_RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let kv_re = SECRET_KV_RE.get_or_init(|| {
        regex::Regex::new(
            r"(?i)\b(password|passwd|pwd|secret|passphrase|token|download_?token|api_?key|access_?key|authorization)\s*([=:])\s*([^\s;,&\x22'\}\]]+)",
        )
        .expect("valid secret kv regex")
    });
    out = kv_re.replace_all(&out, "$1$2***").into_owned();

    // 3. Redact Bearer tokens
    static BEARER_RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let bearer_re = BEARER_RE.get_or_init(|| {
        regex::Regex::new(r"(?i)\bBearer\s+[A-Za-z0-9\-._~+/]+=*")
            .expect("valid bearer regex")
    });
    out = bearer_re.replace_all(&out, "Bearer ***").into_owned();

    out
}

fn emit_event(sink: Option<&Arc<dyn EventSink>>, event: &TaskProgressEvent) {
    if let Some(s) = sink {
        if let Ok(payload) = serde_json::to_value(event) {
            s.emit(DB_EVENT_TASK_PROGRESS, payload);
        }
    }
}

fn validate_custom_operation_id(raw: &str) -> Result<String, DbError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 128 {
        return Err(DbError::QueryFailed(
            "Invalid operationId: must be 1..=128 characters".into(),
        ));
    }
    if !trimmed
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    {
        return Err(DbError::QueryFailed(
            "Invalid operationId: only ASCII letters, digits, '-', '_', '.' are allowed".into(),
        ));
    }
    Ok(trimmed.to_string())
}

/// Load persisted task history entries from `<dir>/task_history.json` (newest first).
pub fn load_task_history(dir: &Path) -> Vec<TaskHistoryEntry> {
    let path = dir.join(TASK_HISTORY_FILE_NAME);
    let Ok(raw) = std::fs::read_to_string(&path) else {
        return Vec::new();
    };
    serde_json::from_str::<Vec<TaskHistoryEntry>>(&raw).unwrap_or_default()
}

/// Append one sanitized entry to `<dir>/task_history.json` (atomic temp+rename, capped at `MAX_TASK_HISTORY_ENTRIES`).
pub fn append_task_history(dir: &Path, mut entry: TaskHistoryEntry) -> Result<(), DbError> {
    // Defense-in-depth secret redaction before writing to disk.
    entry.title = redact_secrets(&entry.title);
    entry.phase = entry.phase.as_deref().map(redact_secrets);
    entry.error = entry.error.as_deref().map(redact_secrets);
    entry.file_name = entry.file_name.as_deref().map(|f| {
        Path::new(f)
            .file_name()
            .and_then(|n| n.to_str())
            .map(redact_secrets)
            .unwrap_or_else(|| redact_secrets(f))
    });

    std::fs::create_dir_all(dir).map_err(|e| DbError::Io(e.to_string()))?;
    let mut entries = load_task_history(dir);
    entries.retain(|existing| existing.operation_id != entry.operation_id);
    entries.insert(0, entry);
    entries.truncate(MAX_TASK_HISTORY_ENTRIES);

    let json = serde_json::to_vec_pretty(&entries).map_err(|e| DbError::Io(e.to_string()))?;
    let target = dir.join(TASK_HISTORY_FILE_NAME);
    let tmp = dir.join(format!(
        "{TASK_HISTORY_FILE_NAME}.{}.tmp",
        generate_csprng_hex_128()
    ));
    std::fs::write(&tmp, json).map_err(|e| DbError::Io(e.to_string()))?;
    if let Err(err) = std::fs::rename(&tmp, &target) {
        let _ = std::fs::remove_file(&tmp);
        return Err(DbError::Io(err.to_string()));
    }
    Ok(())
}

/// RAII handle returned by `OperationRegistry::register`.
/// Guarantees that even on early return or panic, the operation transitions to a
/// terminal state (`done` / `cancelled` / `failed`), persists history, and emits
/// a final `db://task-progress` event.
pub struct OperationHandle {
    registry: Arc<OperationRegistry>,
    operation_id: String,
    token: CancellationToken,
    finished: bool,
}

impl OperationHandle {
    pub fn operation_id(&self) -> &str {
        &self.operation_id
    }

    pub fn token(&self) -> CancellationToken {
        self.token.clone()
    }

    pub fn is_cancelled(&self) -> bool {
        self.token.is_cancelled()
    }

    /// Update active progress and emit `db://task-progress` (`status: "running"`).
    /// Always emits when `phase` changes; throttles same-phase high-frequency updates.
    pub fn report_progress(
        &self,
        phase: impl Into<String>,
        processed_rows: u64,
        total_rows: Option<u64>,
        bytes_written: Option<u64>,
    ) {
        if self.finished {
            return;
        }
        self.registry.update_progress(
            &self.operation_id,
            phase.into(),
            processed_rows,
            total_rows,
            bytes_written,
            false,
        );
    }

    /// Force-emit an immediate progress event (used at phase transitions).
    pub fn report_phase(
        &self,
        phase: impl Into<String>,
        processed_rows: u64,
        total_rows: Option<u64>,
        bytes_written: Option<u64>,
    ) {
        if self.finished {
            return;
        }
        self.registry.update_progress(
            &self.operation_id,
            phase.into(),
            processed_rows,
            total_rows,
            bytes_written,
            true,
        );
    }

    /// Mark operation completed, persist sanitized history (NO `downloadToken` on disk),
    /// and emit terminal `done` event (with optional `downloadToken` / `downloadUrl` in memory).
    pub fn complete(
        mut self,
        processed_rows: u64,
        total_rows: Option<u64>,
        bytes_written: Option<u64>,
        file_name: Option<String>,
        download_token: Option<String>,
        download_url: Option<String>,
    ) -> TaskProgressEvent {
        self.finished = true;
        self.registry.finish_operation(
            &self.operation_id,
            TaskStatus::Done,
            Some("done".to_string()),
            processed_rows,
            total_rows,
            bytes_written,
            file_name,
            None,
            download_token,
            download_url,
        )
    }

    /// Mark operation cancelled, persist `status: "cancelled"` history trace,
    /// and emit terminal `cancelled` event.
    pub fn cancel_and_finish(
        mut self,
        phase: Option<String>,
        processed_rows: u64,
        total_rows: Option<u64>,
    ) -> TaskProgressEvent {
        self.finished = true;
        self.token.cancel();
        self.registry.finish_operation(
            &self.operation_id,
            TaskStatus::Cancelled,
            phase.or_else(|| Some("cancelled".to_string())),
            processed_rows,
            total_rows,
            None,
            None,
            None,
            None,
            None,
        )
    }

    /// Mark operation failed, persist sanitized error history, and emit terminal `failed` event.
    pub fn fail(
        mut self,
        phase: Option<String>,
        processed_rows: u64,
        total_rows: Option<u64>,
        error: impl Into<String>,
    ) -> TaskProgressEvent {
        self.finished = true;
        let sanitized_err = redact_secrets(&error.into());
        self.registry.finish_operation(
            &self.operation_id,
            TaskStatus::Failed,
            phase.or_else(|| Some("failed".to_string())),
            processed_rows,
            total_rows,
            None,
            None,
            Some(sanitized_err),
            None,
            None,
        )
    }
}

impl Drop for OperationHandle {
    fn drop(&mut self) {
        if !self.finished {
            let status = if self.token.is_cancelled() {
                TaskStatus::Cancelled
            } else {
                TaskStatus::Failed
            };
            let err = if status == TaskStatus::Failed {
                Some("operation ended unexpectedly".to_string())
            } else {
                None
            };
            self.registry.finish_operation(
                &self.operation_id,
                status,
                None,
                0,
                None,
                None,
                None,
                err,
                None,
                None,
            );
        }
    }
}

impl OperationRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_download_ttl(download_ttl: Duration) -> Self {
        Self {
            download_ttl,
            inner: Mutex::new(RegistryInner {
                active: HashMap::new(),
                finished: HashMap::new(),
                downloads: HashMap::new(),
            }),
        }
    }

    fn prune_expired_locked(inner: &mut RegistryInner, now: Instant) {
        inner.finished.retain(|_, m| m.expires_at > now);
        let expired_tokens: Vec<String> = inner
            .downloads
            .iter()
            .filter(|(_, e)| e.expires_at <= now)
            .map(|(k, _)| k.clone())
            .collect();
        for tok in expired_tokens {
            if let Some(removed) = inner.downloads.remove(&tok) {
                let _ = std::fs::remove_file(&removed.temp_path);
            }
        }
    }

    /// Register a new active operation and immediately emit its initial `running` event.
    pub fn register(
        self: &Arc<Self>,
        req: RegisterOperation,
    ) -> Result<OperationHandle, DbError> {
        let now = Instant::now();
        let now_ms = unix_ms_now();
        let op_id = match req.operation_id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            Some(custom) => validate_custom_operation_id(custom)?,
            None => generate_operation_id(),
        };

        let token = CancellationToken::new();
        let clean_title = redact_secrets(&req.title);
        let initial_event = TaskProgressEvent {
            operation_id: op_id.clone(),
            kind: req.kind,
            status: TaskStatus::Running,
            title: clean_title.clone(),
            conn_id: req.conn_id.clone(),
            phase: Some("preparing".to_string()),
            processed_rows: 0,
            total_rows: None,
            error: None,
            download_token: None,
            download_url: None,
            file_name: None,
            bytes_written: None,
            updated_at: now_ms,
        };

        let sink_for_emit = req.sink.clone();
        {
            let mut inner = self.inner.lock();
            Self::prune_expired_locked(&mut inner, now);
            if inner.active.contains_key(&op_id) {
                return Err(DbError::QueryFailed(format!(
                    "Operation already running: {op_id}"
                )));
            }
            inner.active.insert(
                op_id.clone(),
                ActiveOperation {
                    operation_id: op_id.clone(),
                    kind: req.kind,
                    title: clean_title,
                    conn_id: req.conn_id,
                    owner_id: req.owner_id,
                    cancel: token.clone(),
                    phase: Some("preparing".to_string()),
                    processed_rows: 0,
                    total_rows: None,
                    bytes_written: None,
                    started_at_ms: now_ms,
                    updated_at_ms: now_ms,
                    started_instant: now,
                    last_emit: now,
                    history_dir: req.history_dir,
                    sink: req.sink,
                },
            );
        }

        emit_event(sink_for_emit.as_ref(), &initial_event);

        Ok(OperationHandle {
            registry: self.clone(),
            operation_id: op_id,
            token,
            finished: false,
        })
    }

    fn update_progress(
        &self,
        operation_id: &str,
        phase: String,
        processed_rows: u64,
        total_rows: Option<u64>,
        bytes_written: Option<u64>,
        force_emit: bool,
    ) {
        let now = Instant::now();
        let now_ms = unix_ms_now();
        let to_emit = {
            let mut inner = self.inner.lock();
            let Some(op) = inner.active.get_mut(operation_id) else {
                return;
            };
            let phase_changed = op.phase.as_deref() != Some(phase.as_str());
            op.phase = Some(phase);
            op.processed_rows = processed_rows;
            if total_rows.is_some() {
                op.total_rows = total_rows;
            }
            if bytes_written.is_some() {
                op.bytes_written = bytes_written;
            }
            op.updated_at_ms = now_ms;

            if force_emit
                || phase_changed
                || now.duration_since(op.last_emit) >= PROGRESS_EMIT_MIN_INTERVAL
            {
                op.last_emit = now;
                Some((
                    op.sink.clone(),
                    TaskProgressEvent {
                        operation_id: op.operation_id.clone(),
                        kind: op.kind,
                        status: TaskStatus::Running,
                        title: op.title.clone(),
                        conn_id: op.conn_id.clone(),
                        phase: op.phase.clone(),
                        processed_rows: op.processed_rows,
                        total_rows: op.total_rows,
                        error: None,
                        download_token: None,
                        download_url: None,
                        file_name: None,
                        bytes_written: op.bytes_written,
                        updated_at: now_ms,
                    },
                ))
            } else {
                None
            }
        };

        if let Some((sink, event)) = to_emit {
            emit_event(sink.as_ref(), &event);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn finish_operation(
        &self,
        operation_id: &str,
        status: TaskStatus,
        phase: Option<String>,
        processed_rows: u64,
        total_rows: Option<u64>,
        bytes_written: Option<u64>,
        file_name: Option<String>,
        error: Option<String>,
        download_token: Option<String>,
        download_url: Option<String>,
    ) -> TaskProgressEvent {
        let now = Instant::now();
        let now_ms = unix_ms_now();
        let removed = {
            let mut inner = self.inner.lock();
            Self::prune_expired_locked(&mut inner, now);
            let op = inner.active.remove(operation_id);
            if let Some(ref existing) = op {
                inner.finished.insert(
                    operation_id.to_string(),
                    FinishedOperationMeta {
                        owner_id: existing.owner_id,
                        expires_at: now + FINISHED_OWNER_RETENTION,
                    },
                );
            }
            op
        };

        let Some(op) = removed else {
            return TaskProgressEvent {
                operation_id: operation_id.to_string(),
                kind: TaskKind::Export,
                status,
                title: String::new(),
                conn_id: None,
                phase,
                processed_rows,
                total_rows,
                error,
                download_token,
                download_url,
                file_name,
                bytes_written,
                updated_at: now_ms,
            };
        };

        let final_processed = processed_rows.max(op.processed_rows);
        let final_total = total_rows.or(op.total_rows);
        let final_bytes = bytes_written.or(op.bytes_written);
        let final_phase = phase.or(op.phase);
        let duration_ms = op.started_instant.elapsed().as_millis() as u64;

        let history_entry = TaskHistoryEntry {
            operation_id: op.operation_id.clone(),
            kind: op.kind,
            status,
            title: op.title.clone(),
            conn_id: op.conn_id.clone(),
            phase: final_phase.clone(),
            processed_rows: final_processed,
            total_rows: final_total,
            bytes_written: final_bytes,
            file_name: file_name.clone(),
            error: error.clone(),
            started_at: op.started_at_ms,
            updated_at: now_ms,
            duration_ms,
        };

        if let Some(dir) = op.history_dir.as_deref() {
            let _ = append_task_history(dir, history_entry);
        }

        let event = TaskProgressEvent {
            operation_id: op.operation_id,
            kind: op.kind,
            status,
            title: op.title,
            conn_id: op.conn_id,
            phase: final_phase,
            processed_rows: final_processed,
            total_rows: final_total,
            error,
            download_token,
            download_url,
            file_name,
            bytes_written: final_bytes,
            updated_at: now_ms,
        };

        emit_event(op.sink.as_ref(), &event);
        event
    }

    /// Cancel an active operation by `operation_id`, strictly verifying `owner_id`.
    /// Returns `Ok(true)` if an active operation was cancelled, `Ok(false)` if already
    /// finished by the same owner, `Err(Forbidden)` if owned by another user, or
    /// `Err(NotFound)` if unknown.
    pub fn cancel(
        &self,
        operation_id: &str,
        requester_owner_id: Option<i64>,
    ) -> Result<bool, OperationAccessError> {
        let now = Instant::now();
        let mut inner = self.inner.lock();
        Self::prune_expired_locked(&mut inner, now);
        if let Some(op) = inner.active.get(operation_id) {
            if op.owner_id != requester_owner_id {
                return Err(OperationAccessError::Forbidden(
                    "access to another user's operation is denied".to_string(),
                ));
            }
            op.cancel.cancel();
            return Ok(true);
        }
        if let Some(done) = inner.finished.get(operation_id) {
            if done.owner_id != requester_owner_id {
                return Err(OperationAccessError::Forbidden(
                    "access to another user's operation is denied".to_string(),
                ));
            }
            return Ok(false);
        }
        Err(OperationAccessError::NotFound(format!(
            "operation not found: {operation_id}"
        )))
    }

    /// Cancel all active operations bound to `conn_id` (called by `ConnManager::remove`).
    pub fn cancel_for_connection(&self, conn_id: &str) -> usize {
        let inner = self.inner.lock();
        let mut count = 0usize;
        for op in inner.active.values() {
            if op.conn_id.as_deref() == Some(conn_id) {
                op.cancel.cancel();
                count += 1;
            }
        }
        count
    }

    /// True if `conn_id` currently has at least one active operation (keeps idle watchdog away).
    pub fn has_active_for_connection(&self, conn_id: &str) -> bool {
        let inner = self.inner.lock();
        inner
            .active
            .values()
            .any(|op| op.conn_id.as_deref() == Some(conn_id))
    }

    /// Cancel all active operations and remove/delete all pending download files for `owner_id`
    /// (called by `server.rs::user_delete`).
    pub fn remove_for_owner(&self, owner_id: i64) -> usize {
        let mut inner = self.inner.lock();
        let mut affected = 0usize;
        for op in inner.active.values() {
            if op.owner_id == Some(owner_id) {
                op.cancel.cancel();
                affected += 1;
            }
        }
        let owned_tokens: Vec<String> = inner
            .downloads
            .iter()
            .filter(|(_, e)| e.owner_id == Some(owner_id))
            .map(|(k, _)| k.clone())
            .collect();
        for tok in owned_tokens {
            if let Some(entry) = inner.downloads.remove(&tok) {
                let _ = std::fs::remove_file(&entry.temp_path);
                affected += 1;
            }
        }
        inner.finished.retain(|_, m| m.owner_id != Some(owner_id));
        affected
    }

    /// Snapshot active operations belonging to `owner_id` as `TaskHistoryEntry` items
    /// (prepended to persisted history in `db_task_history_list`).
    pub fn list_active_for_owner(&self, owner_id: Option<i64>) -> Vec<TaskHistoryEntry> {
        let inner = self.inner.lock();
        let mut rows: Vec<TaskHistoryEntry> = inner
            .active
            .values()
            .filter(|op| op.owner_id == owner_id)
            .map(|op| TaskHistoryEntry {
                operation_id: op.operation_id.clone(),
                kind: op.kind,
                status: TaskStatus::Running,
                title: op.title.clone(),
                conn_id: op.conn_id.clone(),
                phase: op.phase.clone(),
                processed_rows: op.processed_rows,
                total_rows: op.total_rows,
                bytes_written: op.bytes_written,
                file_name: None,
                error: None,
                started_at: op.started_at_ms,
                updated_at: op.updated_at_ms,
                duration_ms: op.started_instant.elapsed().as_millis() as u64,
            })
            .collect();
        rows.sort_by(|a, b| b.started_at.cmp(&a.started_at));
        rows
    }

    /// Combine active operations for `owner_id` with persisted history from `dir` (newest first).
    pub fn list_history(&self, dir: &Path, owner_id: Option<i64>, limit: Option<usize>) -> Vec<TaskHistoryEntry> {
        let mut out = self.list_active_for_owner(owner_id);
        let active_ids: std::collections::HashSet<String> =
            out.iter().map(|e| e.operation_id.clone()).collect();
        for entry in load_task_history(dir) {
            if !active_ids.contains(&entry.operation_id) {
                out.push(entry);
            }
        }
        let cap = limit.unwrap_or(MAX_TASK_HISTORY_ENTRIES).min(MAX_TASK_HISTORY_ENTRIES);
        out.truncate(cap);
        out
    }

    /// Register a completed server-side temp export file and issue a 128-bit CSPRNG download token.
    pub fn issue_export_download_token(
        &self,
        owner_id: Option<i64>,
        conn_id: String,
        temp_path: PathBuf,
        file_name: String,
        content_type: String,
        bytes_written: u64,
    ) -> String {
        let now = Instant::now();
        let mut inner = self.inner.lock();
        Self::prune_expired_locked(&mut inner, now);
        let mut token = generate_csprng_hex_128();
        while inner.downloads.contains_key(&token) {
            token = generate_csprng_hex_128();
        }
        inner.downloads.insert(
            token.clone(),
            ExportDownloadEntry {
                owner_id,
                conn_id,
                temp_path,
                file_name,
                content_type,
                bytes_written,
                expires_at: now + self.download_ttl,
            },
        );
        token
    }

    /// Validate `token` against `requester_owner_id` and consume it atomically.
    /// Wrong-owner requests return `Err(Forbidden)` WITHOUT consuming the owner's token.
    /// The returned `ExportDownloadTicket` deletes its backing temp file on `Drop`.
    pub fn consume_export_download_token(
        &self,
        token: &str,
        requester_owner_id: Option<i64>,
    ) -> Result<ExportDownloadTicket, OperationAccessError> {
        let now = Instant::now();
        let mut inner = self.inner.lock();
        Self::prune_expired_locked(&mut inner, now);
        let Some(existing) = inner.downloads.get(token) else {
            return Err(OperationAccessError::NotFound(
                "export download token expired or not found".to_string(),
            ));
        };
        if existing.owner_id != requester_owner_id {
            return Err(OperationAccessError::Forbidden(
                "access to another user's export download is denied".to_string(),
            ));
        }
        let entry = inner.downloads.remove(token).expect("checked present");
        let _ = entry.conn_id;
        Ok(ExportDownloadTicket {
            temp_path: entry.temp_path,
            file_name: entry.file_name,
            content_type: entry.content_type,
            bytes_written: entry.bytes_written,
            cleanup_on_drop: true,
        })
    }

    /// Trigger expiration pruning explicitly (also runs lazily on every call).
    pub fn prune_expired_downloads(&self) -> usize {
        let now = Instant::now();
        let mut inner = self.inner.lock();
        let before = inner.downloads.len();
        Self::prune_expired_locked(&mut inner, now);
        before.saturating_sub(inner.downloads.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    struct RecordingSink {
        events: Mutex<Vec<(String, Value)>>,
    }

    impl RecordingSink {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                events: Mutex::new(Vec::new()),
            })
        }

        fn snapshot(&self) -> Vec<(String, Value)> {
            self.events.lock().clone()
        }
    }

    impl EventSink for RecordingSink {
        fn emit(&self, topic: &str, payload: Value) {
            self.events.lock().push((topic.to_string(), payload));
        }
    }

    #[test]
    fn task_progress_event_serializes_frozen_camel_case_contract() {
        let ev = TaskProgressEvent {
            operation_id: "op_0123456789abcdef0123456789abcdef".into(),
            kind: TaskKind::SqlFile,
            status: TaskStatus::Running,
            title: "Run migration.sql".into(),
            conn_id: Some("conn-1".into()),
            phase: Some("writing".into()),
            processed_rows: 1200,
            total_rows: Some(5000),
            error: None,
            download_token: None,
            download_url: None,
            file_name: None,
            bytes_written: Some(65536),
            updated_at: 1700000000000,
        };
        let v = serde_json::to_value(&ev).unwrap();
        assert_eq!(v["operationId"], "op_0123456789abcdef0123456789abcdef");
        assert_eq!(v["kind"], "sql_file");
        assert_eq!(v["status"], "running");
        assert_eq!(v["title"], "Run migration.sql");
        assert_eq!(v["phase"], "writing");
        assert_eq!(v["processedRows"], 1200);
        assert_eq!(v["totalRows"], 5000);
        assert_eq!(v["updatedAt"], 1700000000000u64);
        assert!(v.get("error").is_none());
        assert!(v.get("downloadToken").is_none());
    }

    #[test]
    fn operation_registry_persists_zero_secrets_and_cancelled_trace() {
        let dir = tempfile::tempdir().unwrap();
        let reg = Arc::new(OperationRegistry::new());
        let sink = RecordingSink::new();

        // 1. Completed job whose title/error try to sneak secrets & has a downloadToken in memory.
        let handle = reg
            .register(RegisterOperation {
                operation_id: None,
                kind: TaskKind::Export,
                title: "Export postgres://admin:SuperSecret99@10.0.0.1:5432/prod password=MyRawPassword123".into(),
                conn_id: Some("conn-1".into()),
                owner_id: Some(42),
                history_dir: Some(dir.path().to_path_buf()),
                sink: Some(sink.clone()),
            })
            .unwrap();
        assert!(handle.operation_id().starts_with("op_"));
        assert_eq!(handle.operation_id().len(), 35); // "op_" + 32 hex chars (128-bit CSPRNG)

        let secret_dl_token = "tok_deadbeef00112233445566778899aabb";
        let done_ev = handle.complete(
            500,
            Some(500),
            Some(10240),
            Some("orders.csv".into()),
            Some(secret_dl_token.into()),
            Some(format!("/api/db/export-download/{secret_dl_token}")),
        );
        assert_eq!(done_ev.status, TaskStatus::Done);
        assert_eq!(done_ev.download_token.as_deref(), Some(secret_dl_token));

        // 2. Cancelled job leaves a durable `status: "cancelled"` trace on disk.
        let handle2 = reg
            .register(RegisterOperation {
                operation_id: Some("op-cancel-trace-1".into()),
                kind: TaskKind::Export,
                title: "Export orders.sql".into(),
                conn_id: Some("conn-1".into()),
                owner_id: Some(42),
                history_dir: Some(dir.path().to_path_buf()),
                sink: Some(sink.clone()),
            })
            .unwrap();
        // Cross-owner cancel attempt MUST fail with Forbidden without cancelling the token!
        let err = reg.cancel("op-cancel-trace-1", Some(99)).unwrap_err();
        assert!(matches!(err, OperationAccessError::Forbidden(_)));
        assert!(!handle2.is_cancelled());

        // Legitimate owner cancel succeeds.
        assert_eq!(reg.cancel("op-cancel-trace-1", Some(42)).unwrap(), true);
        assert!(handle2.is_cancelled());
        let cancel_ev = handle2.cancel_and_finish(Some("writing".into()), 123, Some(1000));
        assert_eq!(cancel_ev.status, TaskStatus::Cancelled);

        // Verify persisted JSON file contains ZERO secrets and ZERO download tokens.
        let raw = std::fs::read_to_string(dir.path().join(TASK_HISTORY_FILE_NAME)).unwrap();
        assert!(!raw.contains("SuperSecret99"), "DSN password leaked to task_history: {raw}");
        assert!(!raw.contains("MyRawPassword123"), "KV password leaked to task_history: {raw}");
        assert!(!raw.contains(secret_dl_token), "downloadToken leaked to task_history: {raw}");

        let loaded = load_task_history(dir.path());
        assert_eq!(loaded.len(), 2);
        assert_eq!(loaded[0].operation_id, "op-cancel-trace-1");
        assert_eq!(loaded[0].status, TaskStatus::Cancelled);
        assert_eq!(loaded[0].processed_rows, 123);
        assert_eq!(loaded[1].status, TaskStatus::Done);
        assert_eq!(loaded[1].processed_rows, 500);

        // Verify events emitted on `db://task-progress`.
        let emitted = sink.snapshot();
        assert!(emitted.iter().all(|(topic, _)| topic == DB_EVENT_TASK_PROGRESS));
        assert!(emitted.iter().any(|(_, p)| p["status"] == "cancelled" && p["operationId"] == "op-cancel-trace-1"));
    }

    #[test]
    fn export_download_tokens_enforce_owner_isolation_single_use_and_ttl_cleanup() {
        let dir = tempfile::tempdir().unwrap();
        let file_a = dir.path().join("export-a.csv");
        std::fs::write(&file_a, b"id,name\n1,alice\n").unwrap();

        let reg = OperationRegistry::with_download_ttl(Duration::from_secs(60));
        let token = reg.issue_export_download_token(
            Some(10),
            "conn-a".into(),
            file_a.clone(),
            "orders.csv".into(),
            "text/csv; charset=utf-8".into(),
            16,
        );
        assert_eq!(token.len(), 32);

        // Wrong owner gets Forbidden and MUST NOT consume or delete the owner's file!
        let err = reg.consume_export_download_token(&token, Some(20)).err().unwrap();
        assert!(matches!(err, OperationAccessError::Forbidden(_)));
        assert!(file_a.exists());

        // Legitimate owner consumes once; dropping ticket deletes the temp file!
        {
            let ticket = reg.consume_export_download_token(&token, Some(10)).unwrap();
            assert_eq!(ticket.file_name, "orders.csv");
            assert_eq!(std::fs::read(ticket.path()).unwrap(), b"id,name\n1,alice\n");
        }
        assert!(!file_a.exists(), "temp file must be removed immediately after download ticket drops");

        // Second download attempt returns NotFound (single-use).
        assert!(matches!(
            reg.consume_export_download_token(&token, Some(10)),
            Err(OperationAccessError::NotFound(_))
        ));

        // TTL expiry cleans up unconsumed temp files automatically.
        let file_b = dir.path().join("export-b.csv");
        std::fs::write(&file_b, b"expired").unwrap();
        let short_reg = OperationRegistry::with_download_ttl(Duration::from_millis(10));
        let tok_b = short_reg.issue_export_download_token(
            Some(10),
            "conn-a".into(),
            file_b.clone(),
            "expired.csv".into(),
            "text/csv".into(),
            7,
        );
        std::thread::sleep(Duration::from_millis(25));
        assert!(matches!(
            short_reg.consume_export_download_token(&tok_b, Some(10)),
            Err(OperationAccessError::NotFound(_))
        ));
        assert!(!file_b.exists(), "expired export temp file must be purged on TTL expiry");
    }

    #[test]
    fn remove_for_owner_and_cancel_for_connection_clean_everything() {
        let dir = tempfile::tempdir().unwrap();
        let file_a = dir.path().join("owner1.zip");
        std::fs::write(&file_a, b"PK").unwrap();

        let reg = Arc::new(OperationRegistry::new());
        let h1 = reg
            .register(RegisterOperation {
                operation_id: Some("op-conn-1".into()),
                kind: TaskKind::Export,
                title: "job 1".into(),
                conn_id: Some("conn-1".into()),
                owner_id: Some(1),
                history_dir: None,
                sink: None,
            })
            .unwrap();
        let h2 = reg
            .register(RegisterOperation {
                operation_id: Some("op-conn-2".into()),
                kind: TaskKind::Export,
                title: "job 2".into(),
                conn_id: Some("conn-2".into()),
                owner_id: Some(1),
                history_dir: None,
                sink: None,
            })
            .unwrap();
        let _tok = reg.issue_export_download_token(
            Some(1),
            "conn-2".into(),
            file_a.clone(),
            "out.zip".into(),
            "application/zip".into(),
            2,
        );

        assert!(reg.has_active_for_connection("conn-1"));
        assert_eq!(reg.cancel_for_connection("conn-1"), 1);
        assert!(h1.is_cancelled());
        assert!(!h2.is_cancelled());

        assert_eq!(reg.remove_for_owner(1), 3); // 2 active ops + 1 download token
        assert!(h2.is_cancelled());
        assert!(!file_a.exists(), "user_delete cleanup must delete pending export temp files");
        drop(h1);
        drop(h2);
    }
}
