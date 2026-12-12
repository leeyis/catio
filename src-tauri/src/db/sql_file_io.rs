//! Bounded SQL-file preparation and execution shared by transport adapters.
//! Inspired by DBX's chunked file reader; unlike direct streaming writes, validate the
//! complete source into a private, auto-deleted spool BEFORE executing any statement.
//!
//! WU-14 additions:
//! - Desktop `\i` / `\ir` / `\.` / `SOURCE` include expansion sandboxed inside the main
//!   file's canonical parent directory (`canonicalize()`, anti-traversal, anti-UNC/drive,
//!   anti-symlink escape, cycle & depth <= 8 guard).
//! - Web Server mode enforces `allow_includes = false`, immediately rejecting any include
//!   directive so no user can probe server files or `/tmp`.
//! - SQL Dump table inspection & selective single/multi-table restore (`selected_tables`).
//! - Sequential multi-file batch execution (`execute_sql_files_with_options`) & failure log export.
use std::{
    collections::VecDeque,
    path::{Path, PathBuf},
    sync::Arc,
    time::Instant,
};

use ring::digest::{Context, SHA256};
use serde::Serialize;
#[cfg(test)]
use tokio::io::AsyncRead;
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
use tokio_util::sync::CancellationToken;

use super::{
    driver::Driver,
    query_session::TransactionState,
    sql_file::{
        self as sf, SqlFileFailureEntry, SqlFileItemReceipt, SqlFileProgress, SqlFileRequest,
        SqlFileStatus, SqlFileTablesInspection, SqlFilesReceipt, SqlFilesRequest,
        SqlParsingOptions, SqlStatementSplitter,
    },
    DatabaseType, DbError,
};

pub const READ_CHUNK_BYTES: usize = 64 * 1024;
pub const MAX_STATEMENT_BYTES: usize = 8 * 1024 * 1024;

#[derive(Debug, Clone, Copy)]
enum Encoding {
    Utf8,
    Utf16Le,
    Utf16Be,
}
impl Encoding {
    fn name(self) -> &'static str {
        match self {
            Self::Utf8 => "UTF-8",
            Self::Utf16Le => "UTF-16LE",
            Self::Utf16Be => "UTF-16BE",
        }
    }
}

/// Strict incremental decoder. Never replaces invalid bytes with U+FFFD: that can
/// silently change identifiers or SQL values. UTF-16 requires a BOM; UTF-32 is rejected.
#[derive(Default)]
struct Decoder {
    pending: Vec<u8>,
    encoding: Option<Encoding>,
    high: Option<u16>,
}
impl Decoder {
    fn push(&mut self, bytes: &[u8], last: bool) -> Result<String, DbError> {
        self.pending.extend_from_slice(bytes);
        if self.encoding.is_none() {
            if self.pending.len() < 4 && !last {
                return Ok(String::new());
            }
            let p = &self.pending;
            if p.starts_with(&[0, 0, 0xfe, 0xff]) || p.starts_with(&[0xff, 0xfe, 0, 0]) {
                return Err(DbError::Io(
                    "UTF-32 SQL files are unsupported; save as UTF-8 or BOM-marked UTF-16".into(),
                ));
            }
            let (encoding, bom) = if p.starts_with(&[0xef, 0xbb, 0xbf]) {
                (Encoding::Utf8, 3)
            } else if p.starts_with(&[0xff, 0xfe]) {
                (Encoding::Utf16Le, 2)
            } else if p.starts_with(&[0xfe, 0xff]) {
                (Encoding::Utf16Be, 2)
            } else {
                (Encoding::Utf8, 0)
            };
            self.encoding = Some(encoding);
            self.pending.drain(..bom);
        }
        let error = || {
            DbError::Io(
                "Invalid or incomplete SQL file encoding; save as UTF-8 or BOM-marked UTF-16"
                    .into(),
            )
        };
        match self.encoding.unwrap() {
            Encoding::Utf8 => {
                let valid = match std::str::from_utf8(&self.pending) {
                    Ok(_) => self.pending.len(),
                    Err(e) if e.error_len().is_none() && !last => e.valid_up_to(),
                    Err(_) => return Err(error()),
                };
                let text = std::str::from_utf8(&self.pending[..valid])
                    .map_err(|_| error())?
                    .to_owned();
                self.pending.drain(..valid);
                // A decoded NUL often means BOM-less UTF-16. Do not send truncated SQL to drivers.
                if text.contains('\0') {
                    return Err(error());
                }
                Ok(text)
            }
            encoding => {
                let count = self.pending.len() / 2 * 2;
                let mut text = String::with_capacity(count);
                for pair in self.pending[..count].chunks_exact(2) {
                    let unit = if matches!(encoding, Encoding::Utf16Le) {
                        u16::from_le_bytes([pair[0], pair[1]])
                    } else {
                        u16::from_be_bytes([pair[0], pair[1]])
                    };
                    if let Some(high) = self.high.take() {
                        if !(0xdc00..=0xdfff).contains(&unit) {
                            return Err(error());
                        }
                        let scalar =
                            0x10000 + (((high as u32 - 0xd800) << 10) | (unit as u32 - 0xdc00));
                        text.push(char::from_u32(scalar).ok_or_else(error)?);
                    } else if (0xd800..=0xdbff).contains(&unit) {
                        self.high = Some(unit);
                    } else {
                        if unit == 0 {
                            return Err(error());
                        }
                        text.push(char::from_u32(unit as u32).ok_or_else(error)?);
                    }
                }
                self.pending.drain(..count);
                if last && (!self.pending.is_empty() || self.high.is_some()) {
                    return Err(error());
                }
                Ok(text)
            }
        }
    }
}

/// Lightweight lexical state tracker so `\i` / `SOURCE` directives are ONLY recognized
/// at top-level line starts (never inside multi-line string literals, block comments, or dollar quotes).
#[derive(Default)]
struct IncludeLexTracker {
    in_single: bool,
    in_double: bool,
    in_backtick: bool,
    block_comment_depth: usize,
    dollar_tag: Option<String>,
    backslash_escapes: bool,
    hash_comments: bool,
}

impl IncludeLexTracker {
    fn for_db(db: DatabaseType) -> Self {
        Self {
            backslash_escapes: matches!(db, DatabaseType::Mysql),
            hash_comments: matches!(db, DatabaseType::Mysql),
            ..Default::default()
        }
    }

    fn is_top_level(&self) -> bool {
        !self.in_single
            && !self.in_double
            && !self.in_backtick
            && self.block_comment_depth == 0
            && self.dollar_tag.is_none()
    }

    fn advance_line(&mut self, line: &str) {
        let bytes = line.as_bytes();
        let len = bytes.len();
        let mut i = 0;
        while i < len {
            let b = bytes[i];
            if self.block_comment_depth > 0 {
                if b == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
                    self.block_comment_depth += 1;
                    i += 2;
                    continue;
                }
                if b == b'*' && i + 1 < len && bytes[i + 1] == b'/' {
                    self.block_comment_depth -= 1;
                    i += 2;
                    continue;
                }
                i += 1;
                continue;
            }
            if let Some(ref tag) = self.dollar_tag {
                if b == b'$' && line[i..].starts_with(tag.as_str()) {
                    let step = tag.len();
                    self.dollar_tag = None;
                    i += step;
                    continue;
                }
                i += 1;
                continue;
            }
            if self.in_single {
                if self.backslash_escapes && b == b'\\' && i + 1 < len {
                    i += 2;
                    continue;
                }
                if b == b'\'' {
                    if i + 1 < len && bytes[i + 1] == b'\'' {
                        i += 2;
                        continue;
                    }
                    self.in_single = false;
                }
                i += 1;
                continue;
            }
            if self.in_double {
                if b == b'"' {
                    if i + 1 < len && bytes[i + 1] == b'"' {
                        i += 2;
                        continue;
                    }
                    self.in_double = false;
                }
                i += 1;
                continue;
            }
            if self.in_backtick {
                if b == b'`' {
                    if i + 1 < len && bytes[i + 1] == b'`' {
                        i += 2;
                        continue;
                    }
                    self.in_backtick = false;
                }
                i += 1;
                continue;
            }

            // Normal state
            if b == b'-' && i + 1 < len && bytes[i + 1] == b'-' {
                break; // rest of line is comment
            }
            if self.hash_comments && b == b'#' {
                break;
            }
            if b == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
                self.block_comment_depth = 1;
                i += 2;
                continue;
            }
            if b == b'\'' {
                self.in_single = true;
                i += 1;
                continue;
            }
            if b == b'"' {
                self.in_double = true;
                i += 1;
                continue;
            }
            if b == b'`' {
                self.in_backtick = true;
                i += 1;
                continue;
            }
            if b == b'$' {
                if let Some(tag) = parse_dollar_tag(&line[i..]) {
                    let step = tag.len();
                    self.dollar_tag = Some(tag);
                    i += step;
                    continue;
                }
            }
            i += 1;
        }
    }
}

fn parse_dollar_tag(s: &str) -> Option<String> {
    let bytes = s.as_bytes();
    if bytes.first() != Some(&b'$') {
        return None;
    }
    let mut i = 1;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'$' {
            return Some(s[..=i].to_string());
        }
        if i == 1 {
            if !(b.is_ascii_alphabetic() || b == b'_') {
                return None;
            }
        } else if !(b.is_ascii_alphanumeric() || b == b'_') {
            return None;
        }
        i += 1;
    }
    None
}

/// Options governing SQL file preparation (sandboxed include resolution & table filter).
#[derive(Debug, Clone)]
pub struct SqlFilePrepareOptions {
    /// Desktop = `true` (strictly sandboxed inside main file's canonical parent dir);
    /// Web Server = `false` (hard-disabled to prevent reading `/tmp` or server files).
    pub allow_includes: bool,
    pub max_include_depth: usize,
    pub selected_tables: Option<Vec<String>>,
}

impl Default for SqlFilePrepareOptions {
    fn default() -> Self {
        Self {
            allow_includes: true,
            max_include_depth: sf::MAX_INCLUDE_DEPTH,
            selected_tables: None,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SqlFilePreview {
    pub file_name: String,
    pub size_bytes: u64,
    pub statement_count: usize,
    pub fingerprint: String,
    pub encoding: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub included_files: Vec<String>,
}

pub struct PreparedSqlFile {
    pub preview: SqlFilePreview,
    spool: tokio::fs::File,
    remaining: usize,
}
impl PreparedSqlFile {
    pub async fn next_statement(&mut self) -> Result<Option<String>, DbError> {
        if self.remaining == 0 {
            return Ok(None);
        }
        let len = self.spool.read_u32_le().await.map_err(io_error)? as usize;
        if len > MAX_STATEMENT_BYTES {
            return Err(DbError::Io("Invalid SQL statement spool".into()));
        }
        let mut bytes = vec![0; len];
        self.spool.read_exact(&mut bytes).await.map_err(io_error)?;
        self.remaining -= 1;
        String::from_utf8(bytes)
            .map(Some)
            .map_err(|_| DbError::Io("Invalid SQL statement spool encoding".into()))
    }
}

fn io_error(error: std::io::Error) -> DbError {
    DbError::Io(error.to_string())
}

fn check_statement_budget(bytes: usize) -> Result<(), DbError> {
    if bytes > MAX_STATEMENT_BYTES {
        Err(DbError::Io(
            "SQL statement exceeds the 8 MiB limit; split extended INSERT statements".into(),
        ))
    } else {
        Ok(())
    }
}

pub async fn prepare_sql_file(
    path: &Path,
    db: DatabaseType,
    cancel: &CancellationToken,
    progress: impl FnMut(u64),
) -> Result<PreparedSqlFile, DbError> {
    prepare_sql_file_with_options(path, db, &SqlFilePrepareOptions::default(), cancel, progress)
        .await
}

struct OpenFileFrame {
    reader: tokio::fs::File,
    dir: PathBuf,
    decoder: Decoder,
    pending_line: String,
    eof: bool,
    is_root: bool,
}

fn take_next_line(buf: &mut String, eof: bool) -> Option<String> {
    if let Some(pos) = buf.find('\n') {
        let line = buf[..=pos].to_string();
        buf.drain(..=pos);
        Some(line)
    } else if eof && !buf.is_empty() {
        Some(std::mem::take(buf))
    } else {
        None
    }
}

/// Prepare a SQL file with optional sandboxed `\i` / `SOURCE` expansion and table filtering.
pub async fn prepare_sql_file_with_options(
    path: &Path,
    db: DatabaseType,
    options: &SqlFilePrepareOptions,
    cancel: &CancellationToken,
    mut progress: impl FnMut(u64),
) -> Result<PreparedSqlFile, DbError> {
    if cancel.is_cancelled() {
        return Err(DbError::Cancelled);
    }
    let file = tokio::fs::File::open(path).await.map_err(io_error)?;
    let metadata = file.metadata().await.map_err(io_error)?;
    if !metadata.is_file() {
        return Err(DbError::Io("SQL input must be a regular file".into()));
    }
    sf::check_sql_file_size(usize::try_from(metadata.len()).unwrap_or(usize::MAX))
        .map_err(DbError::Io)?;

    let canonical_main = std::fs::canonicalize(path).map_err(io_error)?;
    let canonical_base_dir = canonical_main
        .parent()
        .ok_or_else(|| DbError::Io("Cannot determine parent directory of SQL file".into()))?
        .to_path_buf();
    let name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("query.sql")
        .to_owned();

    let mut spool = tokio::fs::File::from_std(tempfile::tempfile().map_err(io_error)?);
    let mut splitter = SqlStatementSplitter::with_options(SqlParsingOptions::for_database_type(db));
    let mut lex = IncludeLexTracker::for_db(db);
    let mut digest = Context::new(&SHA256);
    let mut chunk = vec![0u8; READ_CHUNK_BYTES];
    let mut size = 0u64;
    let mut total = 0usize;
    let mut root_encoding: Option<Encoding> = None;
    let mut included_files: Vec<String> = Vec::new();
    let selected_tables = options.selected_tables.as_deref().unwrap_or(&[]);

    let mut frames = vec![OpenFileFrame {
        reader: file,
        dir: canonical_base_dir.clone(),
        decoder: Decoder::default(),
        pending_line: String::new(),
        eof: false,
        is_root: true,
    }];
    let mut canonical_stack = vec![canonical_main];

    while let Some(frame) = frames.last_mut() {
        if cancel.is_cancelled() {
            return Err(DbError::Cancelled);
        }

        // First drain any buffered complete lines (or remainder at EOF) on the current frame.
        let mut pushed_child: Option<(OpenFileFrame, PathBuf)> = None;
        while let Some(line) = take_next_line(&mut frame.pending_line, frame.eof) {
            if cancel.is_cancelled() {
                return Err(DbError::Cancelled);
            }
            if lex.is_top_level() {
                if let Some(raw_target) = sf::parse_include_directive(&line) {
                    if !options.allow_includes {
                        return Err(DbError::Unsupported(
                            "SQL include directives (\\i / SOURCE) are disabled in Web mode for security"
                                .into(),
                        ));
                    }
                    if canonical_stack.len() > options.max_include_depth {
                        return Err(DbError::Io(format!(
                            "SQL include depth exceeds maximum allowed depth ({})",
                            options.max_include_depth
                        )));
                    }
                    let target_canon = sf::resolve_sandboxed_include_path(
                        &canonical_base_dir,
                        &frame.dir,
                        &raw_target,
                        &canonical_stack,
                        options.allow_includes,
                    )
                    .map_err(DbError::Io)?;
                    let child_file = tokio::fs::File::open(&target_canon)
                        .await
                        .map_err(io_error)?;
                    let child_meta = child_file.metadata().await.map_err(io_error)?;
                    if !child_meta.is_file() {
                        return Err(DbError::Io("SQL include target must be a regular file".into()));
                    }
                    sf::check_sql_file_size(
                        usize::try_from(size.saturating_add(child_meta.len()))
                            .unwrap_or(usize::MAX),
                    )
                    .map_err(DbError::Io)?;
                    digest.update(b"\0include\0");
                    digest.update(raw_target.as_bytes());
                    digest.update(&[0]);
                    included_files.push(raw_target);
                    let child_dir = target_canon
                        .parent()
                        .unwrap_or(&canonical_base_dir)
                        .to_path_buf();
                    pushed_child = Some((
                        OpenFileFrame {
                            reader: child_file,
                            dir: child_dir,
                            decoder: Decoder::default(),
                            pending_line: String::new(),
                            eof: false,
                            is_root: false,
                        },
                        target_canon,
                    ));
                    break;
                }
            }

            lex.advance_line(&line);
            let mut statements = VecDeque::from(splitter.push_chunk(&line));
            check_statement_budget(splitter.buffered_bytes())?;
            while let Some(statement) = statements.pop_front() {
                if cancel.is_cancelled() {
                    return Err(DbError::Cancelled);
                }
                check_statement_budget(statement.len())?;
                if sf::statement_matches_selected_tables(&statement, selected_tables) {
                    spool
                        .write_u32_le(statement.len() as u32)
                        .await
                        .map_err(io_error)?;
                    spool.write_all(statement.as_bytes()).await.map_err(io_error)?;
                    total += 1;
                }
            }
        }

        if let Some((child_frame, child_canon)) = pushed_child {
            frames.push(child_frame);
            canonical_stack.push(child_canon);
            continue;
        }

        if frame.eof {
            if frame.is_root && root_encoding.is_none() {
                root_encoding = frame.decoder.encoding;
            }
            frames.pop();
            canonical_stack.pop();
            continue;
        }

        let count = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(DbError::Cancelled),
            read = frame.reader.read(&mut chunk) => read.map_err(io_error)?,
        };
        size += count as u64;
        sf::check_sql_file_size(usize::try_from(size).unwrap_or(usize::MAX))
            .map_err(DbError::Io)?;
        digest.update(&chunk[..count]);
        let text = frame.decoder.push(&chunk[..count], count == 0)?;
        if frame.is_root && root_encoding.is_none() {
            root_encoding = frame.decoder.encoding;
        }
        frame.pending_line.push_str(&text);
        check_statement_budget(frame.pending_line.len())?;
        if count == 0 {
            frame.eof = true;
        }
        progress(size);
    }

    if cancel.is_cancelled() {
        return Err(DbError::Cancelled);
    }
    for statement in std::mem::take(&mut splitter).finish() {
        if cancel.is_cancelled() {
            return Err(DbError::Cancelled);
        }
        check_statement_budget(statement.len())?;
        if sf::statement_matches_selected_tables(&statement, selected_tables) {
            spool
                .write_u32_le(statement.len() as u32)
                .await
                .map_err(io_error)?;
            spool.write_all(statement.as_bytes()).await.map_err(io_error)?;
            total += 1;
        }
    }

    spool.flush().await.map_err(io_error)?;
    spool.rewind().await.map_err(io_error)?;
    let fingerprint = digest
        .finish()
        .as_ref()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    Ok(PreparedSqlFile {
        preview: SqlFilePreview {
            file_name: name,
            size_bytes: size,
            statement_count: total,
            fingerprint,
            encoding: root_encoding.unwrap_or(Encoding::Utf8).name().into(),
            included_files,
        },
        spool,
        remaining: total,
    })
}

/// Inspect a SQL file / dump to extract referenced tables for selective single-table restore.
pub async fn inspect_sql_file_tables(
    path: &Path,
    display_name: Option<&str>,
    db: DatabaseType,
    options: &SqlFilePrepareOptions,
    cancel: &CancellationToken,
) -> Result<SqlFileTablesInspection, DbError> {
    let mut inspect_opts = options.clone();
    inspect_opts.selected_tables = None;
    let mut prepared =
        prepare_sql_file_with_options(path, db, &inspect_opts, cancel, |_| {}).await?;
    let mut statements = Vec::with_capacity(prepared.preview.statement_count);
    while let Some(stmt) = prepared.next_statement().await? {
        if cancel.is_cancelled() {
            return Err(DbError::Cancelled);
        }
        statements.push(stmt);
    }
    let name = display_name.unwrap_or(&prepared.preview.file_name);
    Ok(sf::inspect_dump_statements(name, &statements))
}

/// Reads bounded chunks from any `AsyncRead` (used by unit tests without filesystem includes).
#[cfg(test)]
async fn prepare_reader(
    mut reader: impl AsyncRead + Unpin,
    name: String,
    db: DatabaseType,
    cancel: &CancellationToken,
    mut progress: impl FnMut(u64),
) -> Result<PreparedSqlFile, DbError> {
    let mut spool = tokio::fs::File::from_std(tempfile::tempfile().map_err(io_error)?);
    let mut splitter = SqlStatementSplitter::with_options(SqlParsingOptions::for_database_type(db));
    let mut decoder = Decoder::default();
    let mut digest = Context::new(&SHA256);
    let mut chunk = vec![0; READ_CHUNK_BYTES];
    let mut size = 0u64;
    let mut total = 0usize;
    loop {
        let count = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(DbError::Cancelled),
            read = reader.read(&mut chunk) => read.map_err(io_error)?,
        };
        size += count as u64;
        sf::check_sql_file_size(usize::try_from(size).unwrap_or(usize::MAX))
            .map_err(DbError::Io)?;
        digest.update(&chunk[..count]);
        let text = decoder.push(&chunk[..count], count == 0)?;
        let mut statements = VecDeque::from(splitter.push_chunk(&text));
        check_statement_budget(splitter.buffered_bytes())?;
        if count == 0 {
            statements.extend(std::mem::take(&mut splitter).finish());
        }
        while let Some(statement) = statements.pop_front() {
            if cancel.is_cancelled() {
                return Err(DbError::Cancelled);
            }
            check_statement_budget(statement.len())?;
            spool
                .write_u32_le(statement.len() as u32)
                .await
                .map_err(io_error)?;
            spool
                .write_all(statement.as_bytes())
                .await
                .map_err(io_error)?;
            total += 1;
        }
        progress(size);
        if count == 0 {
            break;
        }
    }
    if cancel.is_cancelled() {
        return Err(DbError::Cancelled);
    }
    spool.flush().await.map_err(io_error)?;
    spool.rewind().await.map_err(io_error)?;
    let fingerprint = digest
        .finish()
        .as_ref()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    Ok(PreparedSqlFile {
        preview: SqlFilePreview {
            file_name: name,
            size_bytes: size,
            statement_count: total,
            fingerprint,
            encoding: decoder.encoding.unwrap_or(Encoding::Utf8).name().into(),
            included_files: Vec::new(),
        },
        spool,
        remaining: total,
    })
}

/// Caller registers the scoped execution guard BEFORE any preparation await.
/// Driver futures are awaited to a real receipt even when cancel is requested.
/// Never cancel by dropping a write future and pretending it rolled back.
pub async fn execute_sql_file(
    driver: Arc<dyn Driver>,
    req: &SqlFileRequest,
    cancel: CancellationToken,
    emit: impl FnMut(SqlFileProgress),
) -> SqlFileProgress {
    execute_sql_file_with_options(
        driver,
        req,
        &SqlFilePrepareOptions {
            allow_includes: true,
            max_include_depth: sf::MAX_INCLUDE_DEPTH,
            selected_tables: req.selected_tables.clone(),
        },
        None,
        cancel,
        emit,
    )
    .await
}

/// Execute a single SQL file with explicit `SqlFilePrepareOptions` (Desktop `allow_includes=true`,
/// Web `allow_includes=false`) and optional `display_file_name` override.
pub async fn execute_sql_file_with_options(
    driver: Arc<dyn Driver>,
    req: &SqlFileRequest,
    options: &SqlFilePrepareOptions,
    display_file_name: Option<&str>,
    cancel: CancellationToken,
    mut emit: impl FnMut(SqlFileProgress),
) -> SqlFileProgress {
    let started = Instant::now();
    let display_name = display_file_name
        .map(str::to_string)
        .unwrap_or_else(|| {
            Path::new(&req.file_path)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("query.sql")
                .to_string()
        });
    let mut receipt = SqlFileProgress {
        execution_id: req.execution_id.clone(),
        status: SqlFileStatus::Started,
        statement_index: 0,
        total: 0,
        success_count: 0,
        failure_count: 0,
        affected_rows: 0,
        elapsed_ms: 0,
        statement_summary: String::new(),
        error: None,
        phase: Some("preparing".into()),
        bytes_read: Some(0),
        current_file: Some(display_name.clone()),
        file_index: Some(1),
        total_files: Some(1),
        failure_log: None,
        failure_log_download_token: None,
        failure_log_download_url: None,
    };
    let mut failures: Vec<SqlFileFailureEntry> = Vec::new();
    let mut failures_truncated = false;
    emit(receipt.clone());
    let result = async {
        if matches!(
            driver.db_type(),
            DatabaseType::Redis | DatabaseType::Mongodb | DatabaseType::Elasticsearch
        ) {
            return Err(DbError::Unsupported(
                "SQL files require a SQL database driver".into(),
            ));
        }
        let mut last_emit = Instant::now();
        let mut prep_opts = options.clone();
        if prep_opts.selected_tables.is_none() {
            prep_opts.selected_tables = req.selected_tables.clone();
        }
        let mut prepared = prepare_sql_file_with_options(
            Path::new(&req.file_path),
            driver.db_type(),
            &prep_opts,
            &cancel,
            |read| {
                receipt.bytes_read = Some(read);
                if last_emit.elapsed().as_millis() >= 100 {
                    receipt.elapsed_ms = started.elapsed().as_millis();
                    emit(receipt.clone());
                    last_emit = Instant::now();
                }
            },
        )
        .await?;
        receipt.total = prepared.preview.statement_count;
        receipt.bytes_read = Some(prepared.preview.size_bytes);
        if req
            .expected_fingerprint
            .as_deref()
            .is_some_and(|expected| expected != prepared.preview.fingerprint)
        {
            return Err(DbError::Io(
                "SQL file changed after preview; preview it again before executing".into(),
            ));
        }
        if cancel.is_cancelled() {
            return Err(DbError::Cancelled);
        }
        // Dedicated physical sessions preserve TEMP tables/explicit transactions without
        // leaking transaction state into other tabs or executing BEGIN on a pooled client.
        let isolated = driver.capabilities().query_sessions;
        let runner = if isolated {
            driver.fork_query_session().await?
        } else {
            driver.clone()
        };
        let execution = async {
            receipt.phase = Some("executing".into());
            while let Some(statement) = prepared.next_statement().await? {
                if cancel.is_cancelled() {
                    return Err(DbError::Cancelled);
                }
                receipt.statement_index += 1;
                receipt.statement_summary = sf::statement_summary(&statement);
                receipt.status = SqlFileStatus::Running;
                receipt.elapsed_ms = started.elapsed().as_millis();
                emit(receipt.clone());
                match runner
                    .query_cancellable(&statement, 0, None, cancel.clone())
                    .await
                {
                    Ok(result) => {
                        receipt.success_count += 1;
                        receipt.affected_rows = receipt
                            .affected_rows
                            .saturating_add(result.rows_affected.unwrap_or(0));
                        receipt.status = SqlFileStatus::StatementDone;
                        receipt.error = None;
                    }
                    Err(error) => {
                        if cancel.is_cancelled() || matches!(error, DbError::Cancelled) {
                            return Err(error);
                        }
                        let err_msg = error.to_string();
                        receipt.failure_count += 1;
                        if failures.len() < sf::MAX_SQL_FAILURE_LOG_ENTRIES {
                            failures.push(SqlFileFailureEntry {
                                file_name: display_name.clone(),
                                statement_index: receipt.statement_index,
                                statement_summary: receipt.statement_summary.clone(),
                                error: err_msg.clone(),
                            });
                        } else {
                            failures_truncated = true;
                        }
                        receipt.status = SqlFileStatus::StatementFailed;
                        receipt.error = Some(err_msg);
                        receipt.elapsed_ms = started.elapsed().as_millis();
                        emit(receipt.clone());
                        if !req.continue_on_error {
                            return Err(error);
                        }
                        continue;
                    }
                }
                receipt.elapsed_ms = started.elapsed().as_millis();
                emit(receipt.clone());
            }
            if cancel.is_cancelled() {
                return Err(DbError::Cancelled);
            }
            Ok(())
        }
        .await;
        if isolated {
            let state = runner.transaction_state().await;
            let close = runner.close_query_session().await;
            if let Err(error) = close {
                return Err(DbError::QueryFailed(format!(
                    "SQL file session cleanup failed; verify the database before retrying: {error}"
                )));
            }
            if execution.is_ok() && !matches!(state, Ok(TransactionState::Idle)) {
                return Err(DbError::QueryFailed("SQL file did not finish with a confirmed idle transaction; session closed, verify committed changes before retrying".into()));
            }
        }
        execution
    }
    .await;
    receipt.status = match &result {
        Ok(()) => SqlFileStatus::Done,
        Err(DbError::Cancelled) => SqlFileStatus::Cancelled,
        Err(_) => SqlFileStatus::Error,
    };
    receipt.error = result.err().map(|e| e.to_string());
    receipt.phase = None;
    receipt.elapsed_ms = started.elapsed().as_millis();
    if !failures.is_empty() {
        receipt.failure_log = Some(sf::format_failure_log(&failures, failures_truncated));
    }
    emit(receipt.clone());
    receipt
}

/// Execute multiple SQL files sequentially inside ONE isolated session (when supported),
/// preflighting ALL files before dispatching the first statement.
pub async fn execute_sql_files_with_options(
    driver: Arc<dyn Driver>,
    req: &SqlFilesRequest,
    display_names: Option<&[String]>,
    options: &SqlFilePrepareOptions,
    cancel: CancellationToken,
    mut emit: impl FnMut(SqlFileProgress),
) -> SqlFilesReceipt {
    let started = Instant::now();
    let total_files = req.files.len();
    let mut file_receipts: Vec<SqlFileItemReceipt> = Vec::with_capacity(total_files);
    let mut failures: Vec<SqlFileFailureEntry> = Vec::new();
    let mut failures_truncated = false;
    let mut total_statements = 0usize;
    let mut success_count = 0usize;
    let mut failure_count = 0usize;
    let mut affected_rows = 0u64;
    let mut completed_files = 0usize;

    let mut progress = SqlFileProgress {
        execution_id: req.execution_id.clone(),
        status: SqlFileStatus::Started,
        statement_index: 0,
        total: 0,
        success_count: 0,
        failure_count: 0,
        affected_rows: 0,
        elapsed_ms: 0,
        statement_summary: String::new(),
        error: None,
        phase: Some("preparing".into()),
        bytes_read: Some(0),
        current_file: None,
        file_index: Some(0),
        total_files: Some(total_files),
        failure_log: None,
        failure_log_download_token: None,
        failure_log_download_url: None,
    };
    emit(progress.clone());

    let result = async {
        if req.files.is_empty() {
            return Err(DbError::QueryFailed("At least one SQL file is required".into()));
        }
        if matches!(
            driver.db_type(),
            DatabaseType::Redis | DatabaseType::Mongodb | DatabaseType::Elasticsearch
        ) {
            return Err(DbError::Unsupported(
                "SQL files require a SQL database driver".into(),
            ));
        }

        // Preflight ALL files before executing any SQL statement.
        let mut prep_opts = options.clone();
        if prep_opts.selected_tables.is_none() {
            prep_opts.selected_tables = req.selected_tables.clone();
        }
        let mut prepared_files: Vec<(String, PreparedSqlFile)> = Vec::with_capacity(total_files);
        let mut total_bytes_read = 0u64;
        for (idx, item) in req.files.iter().enumerate() {
            if cancel.is_cancelled() {
                return Err(DbError::Cancelled);
            }
            let name = display_names
                .and_then(|arr| arr.get(idx).cloned())
                .unwrap_or_else(|| {
                    Path::new(&item.file_path)
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or("query.sql")
                        .to_string()
                });
            progress.current_file = Some(name.clone());
            progress.file_index = Some(idx + 1);
            let prepared = prepare_sql_file_with_options(
                Path::new(&item.file_path),
                driver.db_type(),
                &prep_opts,
                &cancel,
                |_| {},
            )
            .await?;
            if item
                .expected_fingerprint
                .as_deref()
                .is_some_and(|expected| expected != prepared.preview.fingerprint)
            {
                return Err(DbError::Io(format!(
                    "SQL file '{name}' changed after preview; preview it again before executing"
                )));
            }
            total_bytes_read = total_bytes_read.saturating_add(prepared.preview.size_bytes);
            total_statements = total_statements.saturating_add(prepared.preview.statement_count);
            prepared_files.push((name, prepared));
        }
        progress.total = total_statements;
        progress.bytes_read = Some(total_bytes_read);

        let isolated = driver.capabilities().query_sessions;
        let runner = if isolated {
            driver.fork_query_session().await?
        } else {
            driver.clone()
        };

        let execution = async {
            progress.phase = Some("executing".into());
            let mut global_stmt_index = 0usize;
            for (file_idx, (file_name, mut prepared)) in prepared_files.into_iter().enumerate() {
                let file_started = Instant::now();
                let file_total = prepared.preview.statement_count;
                let mut file_ok = 0usize;
                let mut file_fail = 0usize;
                let mut file_affected = 0u64;
                let mut file_stmt_idx = 0usize;
                let mut file_err: Option<String> = None;

                progress.current_file = Some(file_name.clone());
                progress.file_index = Some(file_idx + 1);

                while let Some(statement) = prepared.next_statement().await? {
                    if cancel.is_cancelled() {
                        file_receipts.push(SqlFileItemReceipt {
                            file_name,
                            status: SqlFileStatus::Cancelled,
                            total: file_total,
                            success_count: file_ok,
                            failure_count: file_fail,
                            affected_rows: file_affected,
                            elapsed_ms: file_started.elapsed().as_millis(),
                            error: Some("cancelled".into()),
                        });
                        return Err(DbError::Cancelled);
                    }
                    file_stmt_idx += 1;
                    global_stmt_index += 1;
                    let summary = sf::statement_summary(&statement);
                    progress.statement_index = global_stmt_index;
                    progress.statement_summary = summary.clone();
                    progress.status = SqlFileStatus::Running;
                    progress.elapsed_ms = started.elapsed().as_millis();
                    emit(progress.clone());

                    match runner
                        .query_cancellable(&statement, 0, None, cancel.clone())
                        .await
                    {
                        Ok(res) => {
                            let rows = res.rows_affected.unwrap_or(0);
                            file_ok += 1;
                            success_count += 1;
                            file_affected = file_affected.saturating_add(rows);
                            affected_rows = affected_rows.saturating_add(rows);
                            progress.success_count = success_count;
                            progress.affected_rows = affected_rows;
                            progress.status = SqlFileStatus::StatementDone;
                            progress.error = None;
                            progress.elapsed_ms = started.elapsed().as_millis();
                            emit(progress.clone());
                        }
                        Err(err) => {
                            if cancel.is_cancelled() || matches!(err, DbError::Cancelled) {
                                file_receipts.push(SqlFileItemReceipt {
                                    file_name,
                                    status: SqlFileStatus::Cancelled,
                                    total: file_total,
                                    success_count: file_ok,
                                    failure_count: file_fail,
                                    affected_rows: file_affected,
                                    elapsed_ms: file_started.elapsed().as_millis(),
                                    error: Some(err.to_string()),
                                });
                                return Err(err);
                            }
                            let err_msg = err.to_string();
                            file_fail += 1;
                            failure_count += 1;
                            file_err = Some(err_msg.clone());
                            if failures.len() < sf::MAX_SQL_FAILURE_LOG_ENTRIES {
                                failures.push(SqlFileFailureEntry {
                                    file_name: file_name.clone(),
                                    statement_index: file_stmt_idx,
                                    statement_summary: summary,
                                    error: err_msg.clone(),
                                });
                            } else {
                                failures_truncated = true;
                            }
                            progress.failure_count = failure_count;
                            progress.status = SqlFileStatus::StatementFailed;
                            progress.error = Some(err_msg.clone());
                            progress.elapsed_ms = started.elapsed().as_millis();
                            emit(progress.clone());

                            if !req.continue_on_error {
                                file_receipts.push(SqlFileItemReceipt {
                                    file_name,
                                    status: SqlFileStatus::Error,
                                    total: file_total,
                                    success_count: file_ok,
                                    failure_count: file_fail,
                                    affected_rows: file_affected,
                                    elapsed_ms: file_started.elapsed().as_millis(),
                                    error: Some(err_msg),
                                });
                                return Err(err);
                            }
                        }
                    }
                }

                completed_files += 1;
                file_receipts.push(SqlFileItemReceipt {
                    file_name,
                    status: SqlFileStatus::Done,
                    total: file_total,
                    success_count: file_ok,
                    failure_count: file_fail,
                    affected_rows: file_affected,
                    elapsed_ms: file_started.elapsed().as_millis(),
                    error: file_err,
                });
            }
            if cancel.is_cancelled() {
                return Err(DbError::Cancelled);
            }
            Ok(())
        }
        .await;

        if isolated {
            let state = runner.transaction_state().await;
            let close = runner.close_query_session().await;
            if let Err(error) = close {
                return Err(DbError::QueryFailed(format!(
                    "SQL file session cleanup failed; verify the database before retrying: {error}"
                )));
            }
            if execution.is_ok() && !matches!(state, Ok(TransactionState::Idle)) {
                return Err(DbError::QueryFailed(
                    "SQL file batch did not finish with a confirmed idle transaction; session closed, verify committed changes before retrying"
                        .into(),
                ));
            }
        }
        execution
    }
    .await;

    let status = match &result {
        Ok(()) => SqlFileStatus::Done,
        Err(DbError::Cancelled) => SqlFileStatus::Cancelled,
        Err(_) => SqlFileStatus::Error,
    };
    let final_error = result.err().map(|e| e.to_string());
    let failure_log = if failures.is_empty() {
        None
    } else {
        Some(sf::format_failure_log(&failures, failures_truncated))
    };

    progress.status = status;
    progress.error = final_error.clone();
    progress.phase = None;
    progress.elapsed_ms = started.elapsed().as_millis();
    progress.failure_log = failure_log.clone();
    emit(progress);

    SqlFilesReceipt {
        execution_id: req.execution_id.clone(),
        operation_id: req.operation_id.clone(),
        status,
        total_files,
        completed_files,
        total_statements,
        success_count,
        failure_count,
        affected_rows,
        elapsed_ms: started.elapsed().as_millis(),
        file_receipts,
        failures,
        failures_truncated,
        failure_log,
        failure_log_download_token: None,
        failure_log_download_url: None,
        error: final_error,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn decoding_every_byte_preserves_utf8_and_bom_marked_utf16() {
        let text = "SELECT '中文😀';\nSELECT 'a';";
        let mut cases = vec![
            text.as_bytes().to_vec(),
            [vec![0xef, 0xbb, 0xbf], text.as_bytes().to_vec()].concat(),
        ];
        for be in [false, true] {
            let mut bytes = if be { vec![0xfe, 0xff] } else { vec![0xff, 0xfe] };
            for u in text.encode_utf16() {
                bytes.extend(if be { u.to_be_bytes() } else { u.to_le_bytes() });
            }
            cases.push(bytes);
        }
        for bytes in cases {
            for width in 1..=7 {
                let mut decoder = Decoder::default();
                let mut actual = String::new();
                for chunk in bytes.chunks(width) {
                    actual += &decoder.push(chunk, false).unwrap();
                }
                actual += &decoder.push(&[], true).unwrap();
                assert_eq!(actual, text);
            }
        }
    }
    #[test]
    fn invalid_encoding_is_never_lossily_replaced() {
        for bytes in [
            vec![0xef, 0xbb],
            vec![0xff],
            vec![0xff, 0xfe, 0x00, 0xd8],
            vec![0xfe, 0xff, 0xdc, 0x00],
            vec![0xff, 0xfe, 0x41],
            vec![b'S', 0, b'E', 0],
            vec![0xff, 0xfe, 0, 0, 0x41, 0, 0, 0],
        ] {
            let mut decoder = Decoder::default();
            assert!(decoder.push(&bytes, true).is_err(), "{bytes:?}");
        }
    }
    #[tokio::test]
    async fn stream_spools_without_executing_and_cancellation_during_read_stops() {
        let source = format!(
            "{}\nSELECT '中文'; SELECT 2;",
            "-- comment; not SQL\n".repeat(5000)
        );
        let cancel = CancellationToken::new();
        let mut prepared = prepare_reader(
            source.as_bytes(),
            "qa.sql".into(),
            DatabaseType::Sqlite,
            &cancel,
            |_| {},
        )
        .await
        .unwrap();
        assert_eq!(prepared.preview.statement_count, 2);
        assert_eq!(prepared.preview.size_bytes, source.len() as u64);
        assert!(prepared
            .next_statement()
            .await
            .unwrap()
            .unwrap()
            .ends_with("SELECT '中文'"));
        assert_eq!(prepared.next_statement().await.unwrap().unwrap(), "SELECT 2");
        assert!(prepared.next_statement().await.unwrap().is_none());
        assert!(matches!(
            prepare_reader(
                source.as_bytes(),
                "qa.sql".into(),
                DatabaseType::Sqlite,
                &cancel,
                |_| cancel.cancel()
            )
            .await,
            Err(DbError::Cancelled)
        ));
    }
    #[tokio::test]
    async fn statement_budget_is_enforced_and_truncated_utf8_is_rejected_before_use() {
        let source = format!("SELECT '{}';", "a".repeat(MAX_STATEMENT_BYTES));
        assert!(prepare_reader(
            source.as_bytes(),
            "qa.sql".into(),
            DatabaseType::Sqlite,
            &CancellationToken::new(),
            |_| {}
        )
        .await
        .is_err());
        assert!(prepare_reader(
            &b"SELECT 1; SELECT '\xe4\xb8"[..],
            "qa.sql".into(),
            DatabaseType::Sqlite,
            &CancellationToken::new(),
            |_| {}
        )
        .await
        .is_err());
    }
}
