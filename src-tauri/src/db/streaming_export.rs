//! Streaming database/table exporter with exclusive `fork_query_session()` consistent
//! snapshots, bounded memory buffering (`<= 4 MiB`), Deflate `zip_by_table` / split ZIP,
//! XLSX `1,048,576`-row guard + `bigint_as_text`, and `OperationRegistry` cancellation (`WU-13`).

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{self, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::db::dialect::{
    is_internal_row_identity_column, paginate, qualified_table_for_profile, quote_ident_for_profile,
};
use crate::db::driver::Driver;
use crate::db::export::{build_insert_statements_typed, DEFAULT_INSERT_BATCH_SIZE};
use crate::db::manager::ConnManager;
use crate::db::pagination::validate_read_where_clause;
use crate::db::query_session::TransactionAction;
use crate::db::task_history::{
    generate_csprng_hex_128, RegisterOperation, TaskKind, TaskStatus,
};
use crate::db::xlsx_export::{StreamingXlsxWorkbook, XLSX_MAX_ROWS};
use crate::db::{DatabaseType, DbError};
use crate::events::EventSink;

/// Hard upper bound for a single streaming write buffer (4 MiB).
pub const STREAM_BUFFER_LIMIT_BYTES: usize = 4 * 1024 * 1024;
/// Internal `BufWriter` chunk capacity (64 KiB — strictly `<= 4 MiB`).
pub const STREAM_BUF_CAPACITY: usize = 64 * 1024;
/// Default page size for streaming table reads.
pub const DEFAULT_STREAM_PAGE_SIZE: u32 = 2000;

fn default_true() -> bool {
    true
}

/// Supported streaming export formats.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ExportFormat {
    Csv,
    Tsv,
    Json,
    Ndjson,
    #[default]
    Sql,
    Xlsx,
}

impl ExportFormat {
    pub fn extension(self) -> &'static str {
        match self {
            Self::Csv => "csv",
            Self::Tsv => "tsv",
            Self::Json => "json",
            Self::Ndjson => "jsonl",
            Self::Sql => "sql",
            Self::Xlsx => "xlsx",
        }
    }

    pub fn content_type(self) -> &'static str {
        match self {
            Self::Csv => "text/csv; charset=utf-8",
            Self::Tsv => "text/tab-separated-values; charset=utf-8",
            Self::Json => "application/json; charset=utf-8",
            Self::Ndjson => "application/x-ndjson; charset=utf-8",
            Self::Sql => "application/sql; charset=utf-8",
            Self::Xlsx => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        }
    }
}

/// Request payload for `db_start_export(req, operation_id)`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StreamingExportRequest {
    pub conn_id: String,
    #[serde(default)]
    pub database: String,
    #[serde(default)]
    pub schema: String,
    #[serde(default)]
    pub selected_tables: Vec<String>,
    #[serde(default)]
    pub format: ExportFormat,
    /// Desktop target path. Strictly IGNORED in Web Server mode.
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default = "default_true")]
    pub include_structure: bool,
    #[serde(default = "default_true")]
    pub include_data: bool,
    /// Prefer WU-09 `driver.table_ddl()` native DDL when exporting SQL structure.
    #[serde(default = "default_true")]
    pub use_native_ddl: bool,
    #[serde(default)]
    pub include_storage: bool,
    /// Optional fallback DDL map if native DDL is disabled or unavailable.
    #[serde(default)]
    pub table_ddls: HashMap<String, String>,
    #[serde(default)]
    pub batch_size: Option<usize>,
    #[serde(default)]
    pub row_limit: Option<u64>,
    /// Optional single-table SQL `WHERE` filter (validated via `validate_read_where_clause`).
    #[serde(default)]
    pub where_clause: Option<String>,
    /// Use an exclusive `fork_query_session()` read-only snapshot transaction.
    #[serde(default)]
    pub consistent_snapshot: bool,
    /// Package one entry per table into a Deflate ZIP archive.
    #[serde(default)]
    pub zip_by_table: bool,
    /// Split Deflate ZIP archives at roughly `split_max_mb` MiB per volume.
    #[serde(default)]
    pub split_max_mb: Option<f64>,
    /// Exact byte split threshold (optional override; primarily for precise control/testing).
    #[serde(default)]
    pub split_max_bytes: Option<u64>,
    /// Encode 16+ digit integers (e.g. 19-digit BigInt) as text cells in XLSX.
    #[serde(default = "default_true")]
    pub bigint_as_text: bool,
    /// Emit a second row containing column comments (CSV/TSV/XLSX).
    #[serde(default)]
    pub include_column_comments: bool,
    /// `"utf-8"` (default) or `"utf-8-bom"`.
    #[serde(default)]
    pub encoding: Option<String>,
    /// Optional user-facing job title for the Data Jobs popover.
    #[serde(default)]
    pub title: Option<String>,
}

impl StreamingExportRequest {
    pub fn effective_split_bytes(&self) -> Option<u64> {
        if let Some(bytes) = self.split_max_bytes.filter(|&b| b > 0) {
            return Some(bytes);
        }
        self.split_max_mb
            .filter(|mb| mb.is_finite() && *mb > 0.0)
            .map(|mb| ((mb * 1024.0 * 1024.0).round() as u64).max(1024))
    }

    pub fn wants_zip(&self) -> bool {
        self.zip_by_table || self.effective_split_bytes().is_some()
    }

    pub fn wants_utf8_bom(&self) -> bool {
        self.encoding
            .as_deref()
            .is_some_and(|e| e.eq_ignore_ascii_case("utf-8-bom"))
    }
}

/// Structured result returned by `db_start_export`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StreamingExportResult {
    pub operation_id: String,
    pub status: TaskStatus,
    pub format: ExportFormat,
    pub tables_exported: usize,
    pub exported_rows: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_rows: Option<u64>,
    pub bytes_written: u64,
    pub file_name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(default)]
    pub files: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub download_token: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub download_url: Option<String>,
    pub duration_ms: u64,
    pub consistent_snapshot: bool,
}

/// Destination mode separating Desktop local files from Web server-controlled temp downloads.
#[derive(Debug, Clone)]
pub enum ExportDestination {
    Desktop {
        path: PathBuf,
    },
    Web {
        temp_dir: PathBuf,
        owner_id: i64,
    },
}

/// Counting & buffer-bound-auditing wrapper around any `Write` (and optional `Seek`).
/// Used both for ZIP volume size accounting and L1 streaming memory assertions (`<= 4 MiB`).
pub struct CountingWriter<W> {
    inner: W,
    bytes_written: u64,
    write_count: u64,
    max_single_write: usize,
}

impl<W> CountingWriter<W> {
    pub fn new(inner: W) -> Self {
        Self {
            inner,
            bytes_written: 0,
            write_count: 0,
            max_single_write: 0,
        }
    }

    pub fn bytes_written(&self) -> u64 {
        self.bytes_written
    }

    pub fn write_count(&self) -> u64 {
        self.write_count
    }

    pub fn max_single_write(&self) -> usize {
        self.max_single_write
    }

    pub fn into_inner(self) -> W {
        self.inner
    }
}

impl<W: Write> Write for CountingWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.bytes_written = self.bytes_written.saturating_add(n as u64);
        if n > 0 {
            self.write_count = self.write_count.saturating_add(1);
            if n > self.max_single_write {
                self.max_single_write = n;
            }
        }
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

impl<W: Seek> Seek for CountingWriter<W> {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.inner.seek(pos)
    }
}

/// RAII cleanup guard for all temporary files created during an export.
/// Guarantees zero leftover temp files on cancel, error, or panic.
struct ExportTempGuard {
    paths: Vec<PathBuf>,
    armed: bool,
}

impl ExportTempGuard {
    fn new() -> Self {
        Self {
            paths: Vec::new(),
            armed: true,
        }
    }

    fn track(&mut self, path: PathBuf) {
        self.paths.push(path);
    }

    fn cleanup_now(&mut self) {
        for p in self.paths.drain(..) {
            let _ = std::fs::remove_file(&p);
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
        self.paths.clear();
    }
}

impl Drop for ExportTempGuard {
    fn drop(&mut self) {
        if self.armed {
            for p in &self.paths {
                let _ = std::fs::remove_file(p);
            }
        }
    }
}

/// Exclusive forked physical query session guard for `consistent_snapshot = true`.
/// Deterministically issues `ROLLBACK` + `close_query_session()` on completion, error, cancel, or Drop.
struct SnapshotSessionGuard {
    session: Option<Arc<dyn Driver>>,
    in_tx: bool,
}

impl SnapshotSessionGuard {
    async fn open(driver: &Arc<dyn Driver>, cancel: CancellationToken) -> Result<Self, DbError> {
        if cancel.is_cancelled() {
            return Err(DbError::Cancelled);
        }
        let session = tokio::select! {
            _ = cancel.cancelled() => return Err(DbError::Cancelled),
            res = driver.fork_query_session() => res?,
        };
        let mut guard = Self {
            session: Some(session),
            in_tx: false,
        };
        if let Some(ref s) = guard.session {
            if let Err(err) = s.begin_read_only_snapshot(cancel).await {
                guard.close().await;
                return Err(err);
            }
            guard.in_tx = true;
        }
        Ok(guard)
    }

    fn driver(&self) -> Arc<dyn Driver> {
        self.session
            .as_ref()
            .expect("snapshot session active")
            .clone()
    }

    async fn close(&mut self) {
        if let Some(session) = self.session.take() {
            if self.in_tx {
                let _ = session
                    .transaction_command(TransactionAction::Rollback, CancellationToken::new())
                    .await;
                self.in_tx = false;
            }
            let _ = session.close_query_session().await;
        }
    }
}

impl Drop for SnapshotSessionGuard {
    fn drop(&mut self) {
        if let Some(session) = self.session.take() {
            let in_tx = self.in_tx;
            self.in_tx = false;
            session.close();
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(async move {
                    if in_tx {
                        let _ = session
                            .transaction_command(
                                TransactionAction::Rollback,
                                CancellationToken::new(),
                            )
                            .await;
                    }
                    let _ = session.close_query_session().await;
                });
            }
        }
    }
}

// ── Pure Streaming Format Encoders ──────────────────────────────────────────

fn value_to_plain_text(val: &Value) -> String {
    match val {
        Value::Null => String::new(),
        Value::Bool(b) => if *b { "true".into() } else { "false".into() },
        Value::Number(n) => n.to_string(),
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// Write one RFC 4180 CSV record with CRLF line ending.
pub fn write_csv_record<W: Write>(w: &mut W, fields: &[String]) -> io::Result<()> {
    for (idx, field) in fields.iter().enumerate() {
        if idx > 0 {
            w.write_all(b",")?;
        }
        let needs_quote = field.contains(',')
            || field.contains('"')
            || field.contains('\n')
            || field.contains('\r');
        if needs_quote {
            w.write_all(b"\"")?;
            for part in field.split('"') {
                // Handled below via char loop to avoid trailing extra quote
                let _ = part;
            }
            // Write directly with doubled quotes
            let bytes = field.as_bytes();
            let mut last = 0;
            for (i, &b) in bytes.iter().enumerate() {
                if b == b'"' {
                    w.write_all(&bytes[last..i])?;
                    w.write_all(b"\"\"")?;
                    last = i + 1;
                }
            }
            w.write_all(&bytes[last..])?;
            w.write_all(b"\"")?;
        } else {
            w.write_all(field.as_bytes())?;
        }
    }
    w.write_all(b"\r\n")
}

/// Write one TSV record (escaping tabs/CR/LF).
pub fn write_tsv_record<W: Write>(w: &mut W, fields: &[String]) -> io::Result<()> {
    for (idx, field) in fields.iter().enumerate() {
        if idx > 0 {
            w.write_all(b"\t")?;
        }
        for ch in field.chars() {
            match ch {
                '\t' => w.write_all(b"\\t")?,
                '\r' => w.write_all(b"\\r")?,
                '\n' => w.write_all(b"\\n")?,
                '\\' => w.write_all(b"\\\\")?,
                _ => {
                    let mut buf = [0u8; 4];
                    w.write_all(ch.encode_utf8(&mut buf).as_bytes())?;
                }
            }
        }
    }
    w.write_all(b"\n")
}

/// Streaming text/row encoder for CSV, TSV, JSON array, NDJSON, and SQL.
/// Maintains O(1) memory per row/batch and flushes directly into the underlying `Write`.
pub struct StreamingTableEncoder<W: Write> {
    writer: BufWriter<W>,
    format: ExportFormat,
    db: DatabaseType,
    driver_profile: Option<String>,
    has_schemas: bool,
    schema: Option<String>,
    table: String,
    columns: Vec<String>,
    batch_size: usize,
    wrote_json_item: bool,
    finished: bool,
}

impl<W: Write> StreamingTableEncoder<W> {
    #[allow(clippy::too_many_arguments)]
    pub fn start(
        inner: W,
        format: ExportFormat,
        db: DatabaseType,
        has_schemas: bool,
        schema: Option<String>,
        table: String,
        columns: Vec<String>,
        column_comments: Option<&[String]>,
        ddl: Option<&str>,
        include_structure: bool,
        include_data: bool,
        batch_size: usize,
        utf8_bom: bool,
        database_name: &str,
        exported_at: &str,
        write_sql_preamble: bool,
    ) -> Result<Self, DbError> {
        let mut writer = BufWriter::with_capacity(STREAM_BUF_CAPACITY, inner);
        if utf8_bom && matches!(format, ExportFormat::Csv | ExportFormat::Tsv | ExportFormat::Sql) {
            writer
                .write_all(&[0xEF, 0xBB, 0xBF])
                .map_err(|e| DbError::Io(e.to_string()))?;
        }
        match format {
            ExportFormat::Csv => {
                if !columns.is_empty() {
                    write_csv_record(&mut writer, &columns)
                        .map_err(|e| DbError::Io(e.to_string()))?;
                    if let Some(comments) = column_comments {
                        let aligned: Vec<String> = (0..columns.len())
                            .map(|i| comments.get(i).cloned().unwrap_or_default())
                            .collect();
                        write_csv_record(&mut writer, &aligned)
                            .map_err(|e| DbError::Io(e.to_string()))?;
                    }
                }
            }
            ExportFormat::Tsv => {
                if !columns.is_empty() {
                    write_tsv_record(&mut writer, &columns)
                        .map_err(|e| DbError::Io(e.to_string()))?;
                    if let Some(comments) = column_comments {
                        let aligned: Vec<String> = (0..columns.len())
                            .map(|i| comments.get(i).cloned().unwrap_or_default())
                            .collect();
                        write_tsv_record(&mut writer, &aligned)
                            .map_err(|e| DbError::Io(e.to_string()))?;
                    }
                }
            }
            ExportFormat::Json => {
                writer
                    .write_all(b"[\n")
                    .map_err(|e| DbError::Io(e.to_string()))?;
            }
            ExportFormat::Ndjson => {}
            ExportFormat::Sql => {
                if write_sql_preamble {
                    writeln!(writer, "-- Catio streaming export: {database_name}")
                        .map_err(|e| DbError::Io(e.to_string()))?;
                    writeln!(writer, "-- Exported at: {exported_at}")
                        .map_err(|e| DbError::Io(e.to_string()))?;
                    writeln!(writer).map_err(|e| DbError::Io(e.to_string()))?;
                    if db == DatabaseType::Mysql {
                        writeln!(writer, "SET FOREIGN_KEY_CHECKS = 0;")
                            .map_err(|e| DbError::Io(e.to_string()))?;
                        writeln!(writer).map_err(|e| DbError::Io(e.to_string()))?;
                    }
                }
                if include_structure {
                    if let Some(d) = ddl.map(str::trim).filter(|s| !s.is_empty()) {
                        writeln!(writer, "-- Structure for {table}")
                            .map_err(|e| DbError::Io(e.to_string()))?;
                        writeln!(writer, "{};", d.trim_end_matches(';'))
                            .map_err(|e| DbError::Io(e.to_string()))?;
                        writeln!(writer).map_err(|e| DbError::Io(e.to_string()))?;
                    }
                }
                if include_data {
                    writeln!(writer, "-- Data for {table}")
                        .map_err(|e| DbError::Io(e.to_string()))?;
                }
            }
            ExportFormat::Xlsx => {
                return Err(DbError::QueryFailed(
                    "XLSX uses StreamingXlsxWorkbook".into(),
                ));
            }
        }
        writer.flush().map_err(|e| DbError::Io(e.to_string()))?;
        Ok(Self {
            writer,
            format,
            db,
            driver_profile: None,
            has_schemas,
            schema,
            table,
            columns,
            batch_size: batch_size.max(1),
            wrote_json_item: false,
            finished: false,
        })
    }

    pub fn with_driver_profile(mut self, driver_profile: Option<String>) -> Self {
        self.driver_profile = driver_profile;
        self
    }

    pub fn write_batch(
        &mut self,
        rows: &[Vec<Value>],
        binary_cells: &[[usize; 2]],
    ) -> Result<(), DbError> {
        if rows.is_empty() {
            return Ok(());
        }
        match self.format {
            ExportFormat::Csv => {
                let mut fields = Vec::with_capacity(self.columns.len());
                for row in rows {
                    fields.clear();
                    for i in 0..self.columns.len().max(row.len()) {
                        fields.push(row.get(i).map(value_to_plain_text).unwrap_or_default());
                    }
                    write_csv_record(&mut self.writer, &fields)
                        .map_err(|e| DbError::Io(e.to_string()))?;
                }
            }
            ExportFormat::Tsv => {
                let mut fields = Vec::with_capacity(self.columns.len());
                for row in rows {
                    fields.clear();
                    for i in 0..self.columns.len().max(row.len()) {
                        fields.push(row.get(i).map(value_to_plain_text).unwrap_or_default());
                    }
                    write_tsv_record(&mut self.writer, &fields)
                        .map_err(|e| DbError::Io(e.to_string()))?;
                }
            }
            ExportFormat::Json => {
                for row in rows {
                    if self.wrote_json_item {
                        self.writer
                            .write_all(b",\n")
                            .map_err(|e| DbError::Io(e.to_string()))?;
                    }
                    let mut obj = serde_json::Map::with_capacity(self.columns.len());
                    for (i, col) in self.columns.iter().enumerate() {
                        obj.insert(col.clone(), row.get(i).cloned().unwrap_or(Value::Null));
                    }
                    self.writer
                        .write_all(b"  ")
                        .map_err(|e| DbError::Io(e.to_string()))?;
                    serde_json::to_writer(&mut self.writer, &Value::Object(obj))
                        .map_err(|e| DbError::Io(e.to_string()))?;
                    self.wrote_json_item = true;
                }
            }
            ExportFormat::Ndjson => {
                for row in rows {
                    let mut obj = serde_json::Map::with_capacity(self.columns.len());
                    for (i, col) in self.columns.iter().enumerate() {
                        obj.insert(col.clone(), row.get(i).cloned().unwrap_or(Value::Null));
                    }
                    serde_json::to_writer(&mut self.writer, &Value::Object(obj))
                        .map_err(|e| DbError::Io(e.to_string()))?;
                    self.writer
                        .write_all(b"\n")
                        .map_err(|e| DbError::Io(e.to_string()))?;
                }
            }
            ExportFormat::Sql => {
                let stmts = build_export_insert_statements(
                    self.db,
                    self.driver_profile.as_deref(),
                    self.has_schemas,
                    self.schema.as_deref(),
                    &self.table,
                    &self.columns,
                    rows,
                    self.batch_size,
                    binary_cells,
                )?;
                for stmt in stmts {
                    writeln!(self.writer, "{stmt}").map_err(|e| DbError::Io(e.to_string()))?;
                }
            }
            ExportFormat::Xlsx => unreachable!(),
        }
        self.writer.flush().map_err(|e| DbError::Io(e.to_string()))?;
        Ok(())
    }

    pub fn finish(mut self, write_sql_epilogue: bool) -> Result<W, DbError> {
        if !self.finished {
            match self.format {
                ExportFormat::Json => {
                    if self.wrote_json_item {
                        self.writer
                            .write_all(b"\n]\n")
                            .map_err(|e| DbError::Io(e.to_string()))?;
                    } else {
                        self.writer
                            .write_all(b"]\n")
                            .map_err(|e| DbError::Io(e.to_string()))?;
                    }
                }
                ExportFormat::Sql => {
                    writeln!(self.writer).map_err(|e| DbError::Io(e.to_string()))?;
                    if write_sql_epilogue && self.db == DatabaseType::Mysql {
                        writeln!(self.writer, "SET FOREIGN_KEY_CHECKS = 1;")
                            .map_err(|e| DbError::Io(e.to_string()))?;
                    }
                }
                _ => {}
            }
            self.writer.flush().map_err(|e| DbError::Io(e.to_string()))?;
            self.finished = true;
        }
        self.writer
            .into_inner()
            .map_err(|e| DbError::Io(e.into_error().to_string()))
    }
}

// ── Deflate Split-Volume ZIP Sink ───────────────────────────────────────────

/// Manages one or more Deflate-compressed `.zip` volumes, rolling over cleanly whenever
/// `split_max_bytes` is reached while keeping every volume an independently valid archive.
struct SharedCountWriter<W> {
    inner: W,
    counter: Arc<std::sync::atomic::AtomicU64>,
}

impl<W: Write> Write for SharedCountWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.inner.write(buf)?;
        if n > 0 {
            self.counter
                .fetch_add(n as u64, std::sync::atomic::Ordering::Relaxed);
        }
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

impl<W: Seek> Seek for SharedCountWriter<W> {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.inner.seek(pos)
    }
}

pub struct SplitZipArchiveWriter {
    dir: PathBuf,
    temp_prefix: String,
    split_max_bytes: Option<u64>,
    volume_index: usize,
    completed_temp_paths: Vec<PathBuf>,
    current_temp_path: Option<PathBuf>,
    current_counter: Arc<std::sync::atomic::AtomicU64>,
    zip: Option<zip::ZipWriter<SharedCountWriter<BufWriter<File>>>>,
    total_bytes_written: u64,
}

impl SplitZipArchiveWriter {
    pub fn new(dir: PathBuf, temp_prefix: String, split_max_bytes: Option<u64>) -> Self {
        Self {
            dir,
            temp_prefix,
            split_max_bytes,
            volume_index: 0,
            completed_temp_paths: Vec::new(),
            current_temp_path: None,
            current_counter: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            zip: None,
            total_bytes_written: 0,
        }
    }

    fn deflate_options() -> zip::write::SimpleFileOptions {
        zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated)
    }

    fn ensure_open(&mut self, temp_guard: &mut ExportTempGuard) -> Result<(), DbError> {
        if self.zip.is_some() {
            return Ok(());
        }
        std::fs::create_dir_all(&self.dir).map_err(|e| DbError::Io(e.to_string()))?;
        self.volume_index += 1;
        let temp_path = self.dir.join(format!(
            ".{}.part{:03}.zip.tmp",
            self.temp_prefix, self.volume_index
        ));
        let file = File::create(&temp_path).map_err(|e| DbError::Io(e.to_string()))?;
        temp_guard.track(temp_path.clone());
        let counter = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let writer = SharedCountWriter {
            inner: BufWriter::with_capacity(STREAM_BUF_CAPACITY, file),
            counter: counter.clone(),
        };
        self.current_counter = counter;
        self.current_temp_path = Some(temp_path);
        self.zip = Some(zip::ZipWriter::new(writer));
        Ok(())
    }

    pub fn current_volume_bytes(&self) -> u64 {
        self.current_counter
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    pub fn should_rollover(&self) -> bool {
        let Some(limit) = self.split_max_bytes else {
            return false;
        };
        self.current_volume_bytes() >= limit
    }

    /// Close the current ZIP volume so the next entry starts in a fresh `.partNNN.zip` file.
    pub fn rollover(&mut self) -> Result<(), DbError> {
        if let Some(zip) = self.zip.take() {
            let mut cw = zip.finish().map_err(|e| DbError::Io(e.to_string()))?;
            cw.flush().map_err(|e| DbError::Io(e.to_string()))?;
            let vol_bytes = cw.counter.load(std::sync::atomic::Ordering::Relaxed);
            self.total_bytes_written = self.total_bytes_written.saturating_add(vol_bytes);
            if let Some(p) = self.current_temp_path.take() {
                self.completed_temp_paths.push(p);
            }
        }
        Ok(())
    }

    /// Stream an existing file into the active Deflate ZIP volume in 64 KiB chunks.
    fn add_file_streamed(
        &mut self,
        entry_name: &str,
        src_path: &Path,
        temp_guard: &mut ExportTempGuard,
    ) -> Result<(), DbError> {
        if self.should_rollover() {
            self.rollover()?;
        }
        self.ensure_open(temp_guard)?;
        let zip = self.zip.as_mut().expect("zip open");
        zip.start_file(entry_name, Self::deflate_options())
            .map_err(|e| DbError::Io(e.to_string()))?;
        let mut reader = BufReader::with_capacity(
            STREAM_BUF_CAPACITY,
            File::open(src_path).map_err(|e| DbError::Io(e.to_string()))?,
        );
        let mut buf = vec![0u8; STREAM_BUF_CAPACITY];
        loop {
            let n = reader.read(&mut buf).map_err(|e| DbError::Io(e.to_string()))?;
            if n == 0 {
                break;
            }
            zip.write_all(&buf[..n])
                .map_err(|e| DbError::Io(e.to_string()))?;
        }
        zip.flush().map_err(|e| DbError::Io(e.to_string()))?;
        Ok(())
    }

    fn start_entry(
        &mut self,
        entry_name: &str,
        temp_guard: &mut ExportTempGuard,
    ) -> Result<&mut zip::ZipWriter<SharedCountWriter<BufWriter<File>>>, DbError> {
        self.ensure_open(temp_guard)?;
        let zip = self.zip.as_mut().expect("zip open");
        zip.start_file(entry_name, Self::deflate_options())
            .map_err(|e| DbError::Io(e.to_string()))?;
        Ok(zip)
    }

    fn writer_mut(&mut self) -> Option<&mut zip::ZipWriter<SharedCountWriter<BufWriter<File>>>> {
        self.zip.as_mut()
    }

    pub fn finish(mut self) -> Result<(Vec<PathBuf>, u64), DbError> {
        self.rollover()?;
        Ok((self.completed_temp_paths, self.total_bytes_written))
    }
}

// ── SQL Helpers & Table Metadata ────────────────────────────────────────────

fn sanitize_filename_part(raw: &str) -> String {
    let cleaned: String = raw
        .trim()
        .chars()
        .map(|c| {
            if matches!(c, '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|') || c.is_control() {
                '_'
            } else {
                c
            }
        })
        .collect();
    let trimmed = cleaned.trim_matches('.').trim();
    if trimmed.is_empty() {
        "export".to_string()
    } else {
        trimmed.to_string()
    }
}

fn resolve_schema_opt(schema: &str) -> Option<&str> {
    let s = schema.trim();
    if s.is_empty() { None } else { Some(s) }
}

#[allow(clippy::too_many_arguments)]
fn build_export_insert_statements(
    db: DatabaseType,
    driver_profile: Option<&str>,
    has_schemas: bool,
    schema: Option<&str>,
    table: &str,
    columns: &[String],
    rows: &[Vec<Value>],
    batch_size: usize,
    binary_cells: &[[usize; 2]],
) -> Result<Vec<String>, DbError> {
    if db != DatabaseType::Jdbc || driver_profile.is_none() {
        return build_insert_statements_typed(
            db,
            has_schemas,
            schema,
            table,
            columns,
            rows,
            batch_size,
            binary_cells,
        );
    }
    if columns.is_empty() || rows.is_empty() {
        return Ok(Vec::new());
    }
    if rows.iter().any(|row| row.len() != columns.len())
        || binary_cells
            .iter()
            .any(|[r, c]| *r >= rows.len() || *c >= columns.len())
    {
        return Err(DbError::QueryFailed("Invalid export row/column metadata".into()));
    }
    let binary: HashSet<[usize; 2]> = binary_cells.iter().copied().collect();
    let target = qualified_table_for_profile(db, driver_profile, has_schemas, schema, table);
    let names = columns
        .iter()
        .map(|c| quote_ident_for_profile(db, driver_profile, c))
        .collect::<Vec<_>>()
        .join(", ");
    let batch = batch_size.max(1);
    rows.chunks(batch)
        .enumerate()
        .map(|(chunk_index, chunk)| {
            let values = chunk
                .iter()
                .enumerate()
                .map(|(r, row)| {
                    let cells = row
                        .iter()
                        .enumerate()
                        .map(|(c, value)| {
                            crate::db::typed_value::sql_value(
                                db,
                                value,
                                binary.contains(&[chunk_index * batch + r, c]),
                            )
                        })
                        .collect::<Result<Vec<_>, _>>()?;
                    Ok(format!("({})", cells.join(", ")))
                })
                .collect::<Result<Vec<_>, DbError>>()?;
            Ok(format!("INSERT INTO {target} ({names}) VALUES {};", values.join(", ")))
        })
        .collect()
}

fn build_count_sql(
    db: DatabaseType,
    driver_profile: Option<&str>,
    has_schemas: bool,
    schema: Option<&str>,
    table: &str,
    where_clause: Option<&str>,
) -> String {
    let tbl = qualified_table_for_profile(db, driver_profile, has_schemas, schema, table);
    match where_clause {
        Some(w) => format!("SELECT COUNT(*) AS cnt FROM {tbl} WHERE {w}"),
        None => format!("SELECT COUNT(*) AS cnt FROM {tbl}"),
    }
}

fn skips_default_export_order_by(driver_profile: Option<&str>) -> bool {
    driver_profile
        .map(str::trim)
        .is_some_and(|p| p.eq_ignore_ascii_case("cassandra"))
}

fn resolve_export_columns_and_comments(
    structure_columns: &[String],
    structure_comments: &[String],
    batch_columns: &[crate::db::result::ColumnInfo],
) -> (Vec<String>, Vec<String>) {
    if batch_columns.is_empty() {
        return (structure_columns.to_vec(), structure_comments.to_vec());
    }
    let actual_cols: Vec<String> = batch_columns.iter().map(|c| c.name.clone()).collect();
    let same_columns = !structure_columns.is_empty()
        && actual_cols.len() == structure_columns.len()
        && actual_cols
            .iter()
            .zip(structure_columns.iter())
            .all(|(a, s)| a.eq_ignore_ascii_case(s));
    if same_columns {
        return (structure_columns.to_vec(), structure_comments.to_vec());
    }
    let aligned_comments: Vec<String> = actual_cols
        .iter()
        .map(|col| {
            if let Some(idx) = structure_columns.iter().position(|s| s == col) {
                return structure_comments.get(idx).cloned().unwrap_or_default();
            }
            if let Some(idx) = structure_columns
                .iter()
                .position(|s| s.eq_ignore_ascii_case(col))
            {
                return structure_comments.get(idx).cloned().unwrap_or_default();
            }
            if let Some((_, leaf)) = col.rsplit_once('.') {
                if let Some(idx) = structure_columns
                    .iter()
                    .position(|s| s.eq_ignore_ascii_case(leaf))
                {
                    return structure_comments.get(idx).cloned().unwrap_or_default();
                }
            }
            String::new()
        })
        .collect();
    (actual_cols, aligned_comments)
}

fn build_select_base_sql(
    db: DatabaseType,
    driver_profile: Option<&str>,
    has_schemas: bool,
    schema: Option<&str>,
    table: &str,
    where_clause: Option<&str>,
    order_col: Option<&str>,
) -> String {
    let tbl = qualified_table_for_profile(db, driver_profile, has_schemas, schema, table);
    let mut base = format!("SELECT * FROM {tbl}");
    if let Some(w) = where_clause {
        base.push_str(" WHERE ");
        base.push_str(w);
    }
    if db == DatabaseType::Sqlserver {
        match order_col {
            Some(c) => base.push_str(&format!(
                " ORDER BY {}",
                quote_ident_for_profile(db, driver_profile, c)
            )),
            None => base.push_str(" ORDER BY (SELECT NULL)"),
        }
    } else if !skips_default_export_order_by(driver_profile) {
        if let Some(c) = order_col {
            base.push_str(&format!(
                " ORDER BY {}",
                quote_ident_for_profile(db, driver_profile, c)
            ));
        }
    }
    base
}

/// Fetch one page of table rows for streaming export.
/// For `DatabaseType::Jdbc`, delegates to `read_drv.paginated_query_cancellable` so the
/// Java sidecar handles cursor-window paging (`maxRows`/`offsetRows`) without emitting
/// engine-incompatible `LIMIT n OFFSET m` syntax (Oracle, Informix, Firebird, Trino, Exasol).
#[allow(clippy::too_many_arguments)]
async fn fetch_export_page(
    read_drv: &Arc<dyn Driver>,
    db: DatabaseType,
    driver_profile: Option<&str>,
    has_schemas: bool,
    schema: Option<&str>,
    table: &str,
    where_clause: Option<&str>,
    order_col: Option<&str>,
    page_limit: u32,
    offset: u32,
    cancel: CancellationToken,
) -> Result<crate::db::result::QueryResult, DbError> {
    let base = build_select_base_sql(
        db,
        driver_profile,
        has_schemas,
        schema,
        table,
        where_clause,
        order_col,
    );
    if db == DatabaseType::Jdbc {
        return read_drv
            .paginated_query_cancellable(&base, page_limit, offset, None, cancel)
            .await;
    }
    let sql = paginate(db, &base, page_limit, offset);
    read_drv
        .query_cancellable(&sql, page_limit, None, cancel)
        .await
}

fn parse_count_value(val: Option<&Value>) -> Option<u64> {
    match val? {
        Value::Number(n) => n.as_u64().or_else(|| n.as_i64().and_then(|i| u64::try_from(i).ok())),
        Value::String(s) => s.trim().parse::<u64>().ok(),
        _ => None,
    }
}

fn strip_hidden_identity_columns(
    res: &mut crate::db::result::QueryResult,
    known_columns: &[String],
) {
    let known_set: HashSet<&str> = known_columns.iter().map(String::as_str).collect();
    let hidden_indices: Vec<usize> = res
        .columns
        .iter()
        .enumerate()
        .filter(|(_, c)| is_internal_row_identity_column(&c.name) && !known_set.contains(c.name.as_str()))
        .map(|(idx, _)| idx)
        .collect();
    if hidden_indices.is_empty() {
        return;
    }
    let hidden_set: HashSet<usize> = hidden_indices.iter().copied().collect();
    res.columns = res
        .columns
        .iter()
        .enumerate()
        .filter(|(i, _)| !hidden_set.contains(i))
        .map(|(_, c)| c.clone())
        .collect();
    for row in &mut res.rows {
        let filtered: Vec<Value> = row
            .drain(..)
            .enumerate()
            .filter(|(i, _)| !hidden_set.contains(i))
            .map(|(_, v)| v)
            .collect();
        *row = filtered;
    }
    res.binary_cells = res
        .binary_cells
        .iter()
        .filter_map(|&[r, c]| {
            if hidden_set.contains(&c) {
                None
            } else {
                let shift = hidden_indices.iter().filter(|&&h| h < c).count();
                Some([r, c - shift])
            }
        })
        .collect();
}

struct TablePlan {
    name: String,
    columns: Vec<String>,
    comments: Vec<String>,
    pk_order_col: Option<String>,
    ddl: Option<String>,
    estimated_rows: Option<u64>,
}

fn make_part_desktop_paths(base_path: &Path, count: usize) -> Vec<PathBuf> {
    if count <= 1 {
        return vec![base_path.to_path_buf()];
    }
    let parent = base_path.parent().unwrap_or_else(|| Path::new("."));
    let stem = base_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("export");
    let ext = base_path
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("zip");
    (1..=count)
        .map(|i| parent.join(format!("{stem}.part{i:03}.{ext}")))
        .collect()
}

fn bundle_split_parts_into_single_zip(
    parts: &[PathBuf],
    base_stem: &str,
    dest_dir: &Path,
    temp_prefix: &str,
    temp_guard: &mut ExportTempGuard,
) -> Result<(PathBuf, u64), DbError> {
    let bundle_path = dest_dir.join(format!(".{temp_prefix}.bundle.zip.tmp"));
    let file = File::create(&bundle_path).map_err(|e| DbError::Io(e.to_string()))?;
    temp_guard.track(bundle_path.clone());
    let mut zip = zip::ZipWriter::new(CountingWriter::new(BufWriter::with_capacity(
        STREAM_BUF_CAPACITY,
        file,
    )));
    // Individual parts are already Deflate-compressed; store them cleanly inside the bundle.
    let opts = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Stored);
    let mut buf = vec![0u8; STREAM_BUF_CAPACITY];
    for (idx, part) in parts.iter().enumerate() {
        let name = format!("{base_stem}.part{:03}.zip", idx + 1);
        zip.start_file(name, opts)
            .map_err(|e| DbError::Io(e.to_string()))?;
        let mut r = BufReader::with_capacity(
            STREAM_BUF_CAPACITY,
            File::open(part).map_err(|e| DbError::Io(e.to_string()))?,
        );
        loop {
            let n = r.read(&mut buf).map_err(|e| DbError::Io(e.to_string()))?;
            if n == 0 {
                break;
            }
            zip.write_all(&buf[..n])
                .map_err(|e| DbError::Io(e.to_string()))?;
        }
    }
    let mut cw = zip.finish().map_err(|e| DbError::Io(e.to_string()))?;
    cw.flush().map_err(|e| DbError::Io(e.to_string()))?;
    let total = cw.bytes_written();
    // Clean intermediate part files immediately
    for p in parts {
        let _ = std::fs::remove_file(p);
    }
    Ok((bundle_path, total))
}

fn default_export_filename(req: &StreamingExportRequest, tables: &[TablePlan]) -> String {
    let stem = if tables.len() == 1 {
        sanitize_filename_part(&tables[0].name)
    } else if !req.schema.trim().is_empty() {
        sanitize_filename_part(&req.schema)
    } else if !req.database.trim().is_empty() {
        sanitize_filename_part(&req.database)
    } else {
        "export".to_string()
    };
    if req.wants_zip() {
        format!("{stem}.zip")
    } else {
        format!("{stem}.{}", req.format.extension())
    }
}

/// Transport-agnostic core for `db_start_export(req, operation_id)`.
/// Shared by Desktop Tauri commands and Web `/api/invoke` (never drifts).
#[allow(clippy::too_many_arguments)]
pub async fn start_streaming_export(
    mgr: &ConnManager,
    mut req: StreamingExportRequest,
    operation_id: Option<String>,
    owner_id: Option<i64>,
    history_dir: Option<PathBuf>,
    destination: ExportDestination,
    sink: Option<Arc<dyn EventSink>>,
) -> Result<StreamingExportResult, DbError> {
    let started = Instant::now();
    // Web Server security red line: NEVER trust or use any client-supplied local filesystem path!
    if matches!(destination, ExportDestination::Web { .. }) {
        req.path = None;
    }

    let drv = mgr
        .get(&req.conn_id)
        .await
        .ok_or_else(|| DbError::NotFound(req.conn_id.clone()))?;

    let db = drv.db_type();
    let driver_profile = drv.driver_profile().map(str::to_string);
    let schema_opt = if drv.has_schemas() {
        resolve_schema_opt(&req.schema)
    } else {
        None
    };
    let has_schemas = drv.has_schemas() && schema_opt.is_some();

    // Validate WHERE filter if provided (prevent SQL injection).
    let validated_where = match req.where_clause.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(raw) => Some(validate_read_where_clause(db, raw)?),
        None => None,
    };

    let job_title = req.title.clone().unwrap_or_else(|| {
        let scope = if req.selected_tables.len() == 1 {
            req.selected_tables[0].clone()
        } else if !req.schema.trim().is_empty() {
            req.schema.clone()
        } else {
            "database".to_string()
        };
        format!(
            "Export {} ({})",
            scope,
            req.format.extension().to_uppercase()
        )
    });

    // Register operation immediately so `db_task_cancel(operation_id)` can interrupt from step 1.
    let op_handle = mgr.operations().register(RegisterOperation {
        operation_id,
        kind: TaskKind::Export,
        title: job_title,
        conn_id: Some(req.conn_id.clone()),
        owner_id,
        history_dir,
        sink,
    })?;
    let op_id = op_handle.operation_id().to_string();
    let cancel = op_handle.token();

    let mut temp_guard = ExportTempGuard::new();
    let mut snapshot_guard: Option<SnapshotSessionGuard> = None;

    let outcome: Result<(StreamingExportResult, Option<(String, String)>), (DbError, String, u64, Option<u64>)> = async {
        let mut current_phase = "preparing".to_string();
        let mut exported_rows: u64 = 0;
        let mut known_total_rows: Option<u64> = None;

        macro_rules! check_cancel {
            () => {
                if cancel.is_cancelled() {
                    return Err((DbError::Cancelled, current_phase, exported_rows, known_total_rows));
                }
            };
        }

        check_cancel!();

        // 1. Open exclusive physical query session when consistent_snapshot is enabled.
        let read_drv: Arc<dyn Driver> = if req.consistent_snapshot {
            current_phase = "snapshot".to_string();
            op_handle.report_phase(&current_phase, 0, None, None);
            let guard = SnapshotSessionGuard::open(&drv, cancel.clone())
                .await
                .map_err(|e| (e, current_phase.clone(), exported_rows, known_total_rows))?;
            let session_drv = guard.driver();
            snapshot_guard = Some(guard);
            session_drv
        } else {
            drv.clone()
        };

        check_cancel!();

        // 2. Resolve target tables.
        let table_names: Vec<String> = if !req.selected_tables.is_empty() {
            req.selected_tables.clone()
        } else {
            let all = read_drv
                .list_tables(&req.schema)
                .await
                .map_err(|e| (e, current_phase.clone(), exported_rows, known_total_rows))?;
            all.into_iter()
                .filter(|t| t.kind != "view")
                .map(|t| t.name)
                .collect()
        };
        if table_names.is_empty() {
            return Err((
                DbError::QueryFailed("No tables selected for export".into()),
                current_phase,
                0,
                None,
            ));
        }

        // 3. Introspect columns, comments, PK ordering & native DDL.
        let mut plans: Vec<TablePlan> = Vec::with_capacity(table_names.len());
        let need_sql_ddl = req.format == ExportFormat::Sql && req.include_structure;
        let need_data = req.format != ExportFormat::Sql || req.include_data;

        for tbl_name in &table_names {
            check_cancel!();
            let struct_opt = drv.table_structure(&req.schema, tbl_name).await.ok();
            let (columns, comments, pk_order_col) = match struct_opt {
                Some(st) => {
                    let pk = st
                        .columns
                        .iter()
                        .find(|c| c.key.eq_ignore_ascii_case("PK"))
                        .map(|c| c.name.clone());
                    let cols: Vec<String> = st.columns.iter().map(|c| c.name.clone()).collect();
                    let cmts: Vec<String> = st.columns.iter().map(|c| c.comment.clone()).collect();
                    (cols, cmts, pk)
                }
                None => (Vec::new(), Vec::new(), None),
            };
            let ddl = if need_sql_ddl {
                if req.use_native_ddl {
                    match drv.table_ddl(&req.schema, tbl_name, req.include_storage).await {
                        Ok(res) if !res.ddl.trim().is_empty() => Some(res.ddl),
                        _ => req.table_ddls.get(tbl_name).cloned(),
                    }
                } else {
                    req.table_ddls.get(tbl_name).cloned()
                }
            } else {
                None
            };
            plans.push(TablePlan {
                name: tbl_name.clone(),
                columns,
                comments,
                pk_order_col,
                ddl,
                estimated_rows: None,
            });
        }

        // 4. Counting phase (strictly on the exclusive snapshot session if enabled, cancellable!).
        if need_data {
            current_phase = "counting".to_string();
            op_handle.report_phase(&current_phase, 0, None, None);
            let mut sum_rows: u64 = 0;
            let mut all_counted = true;
            for plan in &mut plans {
                check_cancel!();
                let where_for_tbl = if table_names.len() == 1 {
                    validated_where.as_deref()
                } else {
                    None
                };
                let count_sql = build_count_sql(
                    db,
                    driver_profile.as_deref(),
                    has_schemas,
                    schema_opt,
                    &plan.name,
                    where_for_tbl,
                );
                match read_drv
                    .query_cancellable(&count_sql, 1, None, cancel.clone())
                    .await
                {
                    Ok(qr) => {
                        let raw_count = parse_count_value(qr.rows.first().and_then(|r| r.first()));
                        let capped = match (raw_count, req.row_limit) {
                            (Some(c), Some(lim)) => Some(c.min(lim)),
                            (Some(c), None) => Some(c),
                            (None, _) => None,
                        };
                        plan.estimated_rows = capped;
                        if let Some(c) = capped {
                            sum_rows = sum_rows.saturating_add(c);
                        } else {
                            all_counted = false;
                        }
                    }
                    Err(DbError::Cancelled) => {
                        return Err((DbError::Cancelled, current_phase, exported_rows, known_total_rows));
                    }
                    Err(_) => {
                        // Best-effort count; non-SQL or restricted views fall back to unknown total.
                        all_counted = false;
                    }
                }
                check_cancel!();
                if all_counted {
                    known_total_rows = Some(sum_rows);
                    op_handle.report_progress(&current_phase, 0, known_total_rows, None);
                }
            }
            if all_counted {
                known_total_rows = Some(sum_rows);
            }

            // Early XLSX 1,048,576 hard row limit pre-check before spending I/O!
            if req.format == ExportFormat::Xlsx {
                let overhead = if req.include_column_comments { 2u64 } else { 1u64 };
                for plan in &plans {
                    if let Some(cnt) = plan.estimated_rows {
                        if cnt.saturating_add(overhead) > XLSX_MAX_ROWS {
                            return Err((
                                DbError::QueryFailed(format!(
                                    "Table '{}' has {} rows (+ {} header rows), exceeding Excel .xlsx limit of 1,048,576 rows per worksheet. Use CSV, NDJSON, or split export instead.",
                                    plan.name, cnt, overhead
                                )),
                                current_phase,
                                0,
                                known_total_rows,
                            ));
                        }
                    }
                }
            }
        } else {
            known_total_rows = Some(0);
        }

        // 5. Writing phase (strictly streamed with bounded buffer <= 4 MiB).
        current_phase = "writing".to_string();
        op_handle.report_phase(&current_phase, 0, known_total_rows, Some(0));

        let exported_at = crate::db::task_history::unix_ms_now().to_string();
        let db_label = if !req.database.trim().is_empty() {
            req.database.clone()
        } else if !req.schema.trim().is_empty() {
            req.schema.clone()
        } else {
            "database".to_string()
        };
        let batch_size = req.batch_size.unwrap_or(DEFAULT_INSERT_BATCH_SIZE).clamp(1, 5000);
        let page_size = (batch_size as u32).clamp(200, DEFAULT_STREAM_PAGE_SIZE);
        let temp_prefix = format!("catio-export-{}", generate_csprng_hex_128());
        let split_bytes = req.effective_split_bytes();
        let wants_zip = req.wants_zip();

        let (work_dir, base_file_name) = match &destination {
            ExportDestination::Desktop { path } => {
                let dir = path
                    .parent()
                    .filter(|p| !p.as_os_str().is_empty())
                    .unwrap_or_else(|| Path::new("."))
                    .to_path_buf();
                let fname = path
                    .file_name()
                    .and_then(|s| s.to_str())
                    .map(str::to_string)
                    .unwrap_or_else(|| default_export_filename(&req, &plans));
                (dir, fname)
            }
            ExportDestination::Web { temp_dir, .. } => {
                (temp_dir.clone(), default_export_filename(&req, &plans))
            }
        };
        std::fs::create_dir_all(&work_dir)
            .map_err(|e| (DbError::Io(e.to_string()), current_phase.clone(), exported_rows, known_total_rows))?;

        let mut produced_temp_files: Vec<PathBuf> = Vec::new();
        let mut total_bytes_written: u64 = 0;

        if wants_zip {
            // ── Packaged Deflate ZIP (zip_by_table and/or split_max_mb) ──────
            let mut zip_writer = SplitZipArchiveWriter::new(
                work_dir.clone(),
                temp_prefix.clone(),
                split_bytes,
            );
            for (t_idx, plan) in plans.iter().enumerate() {
                check_cancel!();
                let where_for_tbl = if plans.len() == 1 {
                    validated_where.as_deref()
                } else {
                    None
                };
                let entry_base = sanitize_filename_part(&plan.name);
                let ext = req.format.extension();

                if req.format == ExportFormat::Xlsx {
                    // Stream XLSX into a bounded temporary file, then copy into Deflate ZIP in 64 KiB chunks.
                    let xlsx_tmp = work_dir.join(format!(".{temp_prefix}.tbl{t_idx}.xlsx.tmp"));
                    let f = File::create(&xlsx_tmp)
                        .map_err(|e| (DbError::Io(e.to_string()), current_phase.clone(), exported_rows, known_total_rows))?;
                    temp_guard.track(xlsx_tmp.clone());
                    let cw = CountingWriter::new(BufWriter::with_capacity(STREAM_BUF_CAPACITY, f));
                    let mut wb = StreamingXlsxWorkbook::new(cw, req.bigint_as_text);
                    let mut sheet_started = false;
                    let mut table_rows: u64 = 0;
                    let mut offset: u32 = 0;
                    let mut cols = plan.columns.clone();
                    let mut comments = plan.comments.clone();

                    loop {
                        check_cancel!();
                        let page_limit = match req.row_limit {
                            Some(lim) => {
                                let rem = lim.saturating_sub(table_rows);
                                if rem == 0 { break; }
                                rem.min(page_size as u64) as u32
                            }
                            None => page_size,
                        };
                        let mut qr = fetch_export_page(
                            &read_drv,
                            db,
                            driver_profile.as_deref(),
                            has_schemas,
                            schema_opt,
                            &plan.name,
                            where_for_tbl,
                            plan.pk_order_col.as_deref(),
                            page_limit,
                            offset,
                            cancel.clone(),
                        )
                        .await
                        .map_err(|e| (e, current_phase.clone(), exported_rows, known_total_rows))?;
                        strip_hidden_identity_columns(&mut qr, &cols);
                        if !sheet_started {
                            let (resolved_cols, resolved_comments) = resolve_export_columns_and_comments(
                                &plan.columns,
                                &plan.comments,
                                &qr.columns,
                            );
                            cols = resolved_cols;
                            comments = resolved_comments;
                            let comments_slice = req.include_column_comments.then_some(comments.as_slice());
                            wb.start_sheet(Some(&plan.name), &cols, comments_slice)
                                .map_err(|e| (DbError::QueryFailed(e), current_phase.clone(), exported_rows, known_total_rows))?;
                            sheet_started = true;
                        }
                        let got = qr.rows.len();
                        for row in &qr.rows {
                            wb.write_row(row).map_err(|e| {
                                (DbError::QueryFailed(e), current_phase.clone(), exported_rows, known_total_rows)
                            })?;
                            table_rows += 1;
                            exported_rows += 1;
                        }
                        wb.flush().map_err(|e| (DbError::Io(e), current_phase.clone(), exported_rows, known_total_rows))?;
                        op_handle.report_progress(&current_phase, exported_rows, known_total_rows, Some(total_bytes_written));
                        offset = offset.saturating_add(got as u32);
                        if (got as u32) < page_limit {
                            break;
                        }
                    }
                    if !sheet_started && !cols.is_empty() {
                        let comments_slice = req.include_column_comments.then_some(comments.as_slice());
                        wb.start_sheet(Some(&plan.name), &cols, comments_slice)
                            .map_err(|e| (DbError::QueryFailed(e), current_phase.clone(), exported_rows, known_total_rows))?;
                    }
                    let mut cw = wb.finish().map_err(|e| (DbError::Io(e), current_phase.clone(), exported_rows, known_total_rows))?;
                    cw.flush().map_err(|e| (DbError::Io(e.to_string()), current_phase.clone(), exported_rows, known_total_rows))?;
                    drop(cw);

                    zip_writer
                        .add_file_streamed(&format!("{entry_base}.{ext}"), &xlsx_tmp, &mut temp_guard)
                        .map_err(|e| (e, current_phase.clone(), exported_rows, known_total_rows))?;
                    let _ = std::fs::remove_file(&xlsx_tmp);
                    continue;
                }

                // Text formats (CSV / TSV / JSON / NDJSON / SQL) inside Deflate ZIP with optional split rollover!
                let mut part_no: usize = 1;
                let mut table_rows: u64 = 0;
                let mut offset: u32 = 0;
                let mut cols = plan.columns.clone();
                let mut comments = plan.comments.clone();
                let mut entry_open = false;
                let mut wrote_json_item = false;

                let open_text_entry = |zw: &mut SplitZipArchiveWriter,
                                       tg: &mut ExportTempGuard,
                                       pno: usize,
                                       columns: &[String],
                                       col_comments: &[String],
                                       include_ddl_here: bool|
                 -> Result<(), DbError> {
                    if zw.should_rollover() {
                        zw.rollover()?;
                    }
                    let ename = if split_bytes.is_some() && pno > 1 {
                        format!("{entry_base}_part{pno:03}.{ext}")
                    } else {
                        format!("{entry_base}.{ext}")
                    };
                    let z = zw.start_entry(&ename, tg)?;
                    if req.wants_utf8_bom()
                        && matches!(req.format, ExportFormat::Csv | ExportFormat::Tsv | ExportFormat::Sql)
                    {
                        z.write_all(&[0xEF, 0xBB, 0xBF]).map_err(|e| DbError::Io(e.to_string()))?;
                    }
                    match req.format {
                        ExportFormat::Csv => {
                            if !columns.is_empty() {
                                write_csv_record(z, columns).map_err(|e| DbError::Io(e.to_string()))?;
                                if req.include_column_comments {
                                    let aligned: Vec<String> = (0..columns.len())
                                        .map(|i| col_comments.get(i).cloned().unwrap_or_default())
                                        .collect();
                                    write_csv_record(z, &aligned).map_err(|e| DbError::Io(e.to_string()))?;
                                }
                            }
                        }
                        ExportFormat::Tsv => {
                            if !columns.is_empty() {
                                write_tsv_record(z, columns).map_err(|e| DbError::Io(e.to_string()))?;
                                if req.include_column_comments {
                                    let aligned: Vec<String> = (0..columns.len())
                                        .map(|i| col_comments.get(i).cloned().unwrap_or_default())
                                        .collect();
                                    write_tsv_record(z, &aligned).map_err(|e| DbError::Io(e.to_string()))?;
                                }
                            }
                        }
                        ExportFormat::Json => {
                            z.write_all(b"[\n").map_err(|e| DbError::Io(e.to_string()))?;
                        }
                        ExportFormat::Ndjson => {}
                        ExportFormat::Sql => {
                            writeln!(z, "-- Catio streaming export: {db_label}").map_err(|e| DbError::Io(e.to_string()))?;
                            writeln!(z, "-- Exported at: {exported_at}").map_err(|e| DbError::Io(e.to_string()))?;
                            writeln!(z).map_err(|e| DbError::Io(e.to_string()))?;
                            if db == DatabaseType::Mysql {
                                writeln!(z, "SET FOREIGN_KEY_CHECKS = 0;").map_err(|e| DbError::Io(e.to_string()))?;
                                writeln!(z).map_err(|e| DbError::Io(e.to_string()))?;
                            }
                            if include_ddl_here && req.include_structure {
                                if let Some(d) = plan.ddl.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                                    writeln!(z, "-- Structure for {}", plan.name).map_err(|e| DbError::Io(e.to_string()))?;
                                    writeln!(z, "{};", d.trim_end_matches(';')).map_err(|e| DbError::Io(e.to_string()))?;
                                    writeln!(z).map_err(|e| DbError::Io(e.to_string()))?;
                                }
                            }
                            if need_data {
                                writeln!(z, "-- Data for {}", plan.name).map_err(|e| DbError::Io(e.to_string()))?;
                            }
                        }
                        ExportFormat::Xlsx => unreachable!(),
                    }
                    z.flush().map_err(|e| DbError::Io(e.to_string()))?;
                    Ok(())
                };

                let close_text_entry = |zw: &mut SplitZipArchiveWriter, wrote_any_json: bool| -> Result<(), DbError> {
                    if let Some(z) = zw.writer_mut() {
                        match req.format {
                            ExportFormat::Json => {
                                if wrote_any_json {
                                    z.write_all(b"\n]\n").map_err(|e| DbError::Io(e.to_string()))?;
                                } else {
                                    z.write_all(b"]\n").map_err(|e| DbError::Io(e.to_string()))?;
                                }
                            }
                            ExportFormat::Sql => {
                                if db == DatabaseType::Mysql {
                                    writeln!(z, "SET FOREIGN_KEY_CHECKS = 1;").map_err(|e| DbError::Io(e.to_string()))?;
                                }
                            }
                            _ => {}
                        }
                        z.flush().map_err(|e| DbError::Io(e.to_string()))?;
                    }
                    Ok(())
                };

                if !need_data {
                    open_text_entry(&mut zip_writer, &mut temp_guard, 1, &cols, &comments, true)
                        .map_err(|e| (e, current_phase.clone(), exported_rows, known_total_rows))?;
                    close_text_entry(&mut zip_writer, false)
                        .map_err(|e| (e, current_phase.clone(), exported_rows, known_total_rows))?;
                    continue;
                }

                loop {
                    check_cancel!();
                    let page_limit = match req.row_limit {
                        Some(lim) => {
                            let rem = lim.saturating_sub(table_rows);
                            if rem == 0 { break; }
                            rem.min(page_size as u64) as u32
                        }
                        None => page_size,
                    };
                    let mut qr = fetch_export_page(
                        &read_drv,
                        db,
                        driver_profile.as_deref(),
                        has_schemas,
                        schema_opt,
                        &plan.name,
                        where_for_tbl,
                        plan.pk_order_col.as_deref(),
                        page_limit,
                        offset,
                        cancel.clone(),
                    )
                    .await
                    .map_err(|e| (e, current_phase.clone(), exported_rows, known_total_rows))?;
                    strip_hidden_identity_columns(&mut qr, &cols);
                    if !entry_open {
                        let (resolved_cols, resolved_comments) = resolve_export_columns_and_comments(
                            &plan.columns,
                            &plan.comments,
                            &qr.columns,
                        );
                        cols = resolved_cols;
                        comments = resolved_comments;
                        open_text_entry(&mut zip_writer, &mut temp_guard, part_no, &cols, &comments, true)
                            .map_err(|e| (e, current_phase.clone(), exported_rows, known_total_rows))?;
                        entry_open = true;
                    }
                    let got = qr.rows.len();
                    if got > 0 {
                        // Roll over to a new ZIP volume if previous writes hit `split_max_bytes`.
                        if zip_writer.should_rollover() {
                            close_text_entry(&mut zip_writer, wrote_json_item)
                                .map_err(|e| (e, current_phase.clone(), exported_rows, known_total_rows))?;
                            zip_writer.rollover()
                                .map_err(|e| (e, current_phase.clone(), exported_rows, known_total_rows))?;
                            part_no += 1;
                            wrote_json_item = false;
                            open_text_entry(&mut zip_writer, &mut temp_guard, part_no, &cols, &comments, false)
                                .map_err(|e| (e, current_phase.clone(), exported_rows, known_total_rows))?;
                        }
                        let z = zip_writer.writer_mut().expect("zip open");
                        match req.format {
                            ExportFormat::Csv => {
                                let mut fields = Vec::with_capacity(cols.len());
                                for row in &qr.rows {
                                    fields.clear();
                                    for i in 0..cols.len().max(row.len()) {
                                        fields.push(row.get(i).map(value_to_plain_text).unwrap_or_default());
                                    }
                                    write_csv_record(z, &fields)
                                        .map_err(|e| (DbError::Io(e.to_string()), current_phase.clone(), exported_rows, known_total_rows))?;
                                }
                            }
                            ExportFormat::Tsv => {
                                let mut fields = Vec::with_capacity(cols.len());
                                for row in &qr.rows {
                                    fields.clear();
                                    for i in 0..cols.len().max(row.len()) {
                                        fields.push(row.get(i).map(value_to_plain_text).unwrap_or_default());
                                    }
                                    write_tsv_record(z, &fields)
                                        .map_err(|e| (DbError::Io(e.to_string()), current_phase.clone(), exported_rows, known_total_rows))?;
                                }
                            }
                            ExportFormat::Json => {
                                for row in &qr.rows {
                                    if wrote_json_item {
                                        z.write_all(b",\n")
                                            .map_err(|e| (DbError::Io(e.to_string()), current_phase.clone(), exported_rows, known_total_rows))?;
                                    }
                                    let mut obj = serde_json::Map::with_capacity(cols.len());
                                    for (i, col) in cols.iter().enumerate() {
                                        obj.insert(col.clone(), row.get(i).cloned().unwrap_or(Value::Null));
                                    }
                                    z.write_all(b"  ")
                                        .map_err(|e| (DbError::Io(e.to_string()), current_phase.clone(), exported_rows, known_total_rows))?;
                                    serde_json::to_writer(&mut *z, &Value::Object(obj))
                                        .map_err(|e| (DbError::Io(e.to_string()), current_phase.clone(), exported_rows, known_total_rows))?;
                                    wrote_json_item = true;
                                }
                            }
                            ExportFormat::Ndjson => {
                                for row in &qr.rows {
                                    let mut obj = serde_json::Map::with_capacity(cols.len());
                                    for (i, col) in cols.iter().enumerate() {
                                        obj.insert(col.clone(), row.get(i).cloned().unwrap_or(Value::Null));
                                    }
                                    serde_json::to_writer(&mut *z, &Value::Object(obj))
                                        .map_err(|e| (DbError::Io(e.to_string()), current_phase.clone(), exported_rows, known_total_rows))?;
                                    z.write_all(b"\n")
                                        .map_err(|e| (DbError::Io(e.to_string()), current_phase.clone(), exported_rows, known_total_rows))?;
                                }
                            }
                            ExportFormat::Sql => {
                                let stmts = build_export_insert_statements(
                                    db,
                                    driver_profile.as_deref(),
                                    has_schemas,
                                    schema_opt,
                                    &plan.name,
                                    &cols,
                                    &qr.rows,
                                    batch_size,
                                    &qr.binary_cells,
                                )
                                .map_err(|e| (e, current_phase.clone(), exported_rows, known_total_rows))?;
                                for stmt in stmts {
                                    writeln!(z, "{stmt}")
                                        .map_err(|e| (DbError::Io(e.to_string()), current_phase.clone(), exported_rows, known_total_rows))?;
                                }
                            }
                            ExportFormat::Xlsx => unreachable!(),
                        }
                        z.flush().map_err(|e| (DbError::Io(e.to_string()), current_phase.clone(), exported_rows, known_total_rows))?;
                        table_rows += got as u64;
                        exported_rows += got as u64;
                        op_handle.report_progress(
                            &current_phase,
                            exported_rows,
                            known_total_rows,
                            Some(zip_writer.current_volume_bytes()),
                        );
                    }
                    offset = offset.saturating_add(got as u32);
                    if (got as u32) < page_limit {
                        break;
                    }
                }
                if !entry_open {
                    open_text_entry(&mut zip_writer, &mut temp_guard, part_no, &cols, &comments, true)
                        .map_err(|e| (e, current_phase.clone(), exported_rows, known_total_rows))?;
                    entry_open = true;
                }
                if entry_open {
                    close_text_entry(&mut zip_writer, wrote_json_item)
                        .map_err(|e| (e, current_phase.clone(), exported_rows, known_total_rows))?;
                }
            }

            let (parts, bytes) = zip_writer
                .finish()
                .map_err(|e| (e, current_phase.clone(), exported_rows, known_total_rows))?;
            produced_temp_files = parts;
            total_bytes_written = bytes;
        } else if req.format == ExportFormat::Xlsx {
            // ── Single-file multi-sheet streaming XLSX ───────────────────────
            let tmp_path = work_dir.join(format!(".{temp_prefix}.xlsx.tmp"));
            let file = File::create(&tmp_path)
                .map_err(|e| (DbError::Io(e.to_string()), current_phase.clone(), exported_rows, known_total_rows))?;
            temp_guard.track(tmp_path.clone());
            let cw = CountingWriter::new(BufWriter::with_capacity(STREAM_BUF_CAPACITY, file));
            let mut wb = StreamingXlsxWorkbook::new(cw, req.bigint_as_text);

            for plan in &plans {
                check_cancel!();
                let where_for_tbl = if plans.len() == 1 {
                    validated_where.as_deref()
                } else {
                    None
                };
                let mut cols = plan.columns.clone();
                let mut comments = plan.comments.clone();
                let mut sheet_started = false;
                let mut table_rows: u64 = 0;
                let mut offset: u32 = 0;
                loop {
                    check_cancel!();
                    let page_limit = match req.row_limit {
                        Some(lim) => {
                            let rem = lim.saturating_sub(table_rows);
                            if rem == 0 { break; }
                            rem.min(page_size as u64) as u32
                        }
                        None => page_size,
                    };
                    let mut qr = fetch_export_page(
                        &read_drv,
                        db,
                        driver_profile.as_deref(),
                        has_schemas,
                        schema_opt,
                        &plan.name,
                        where_for_tbl,
                        plan.pk_order_col.as_deref(),
                        page_limit,
                        offset,
                        cancel.clone(),
                    )
                    .await
                    .map_err(|e| (e, current_phase.clone(), exported_rows, known_total_rows))?;
                    strip_hidden_identity_columns(&mut qr, &cols);
                    if !sheet_started {
                        let (resolved_cols, resolved_comments) = resolve_export_columns_and_comments(
                            &plan.columns,
                            &plan.comments,
                            &qr.columns,
                        );
                        cols = resolved_cols;
                        comments = resolved_comments;
                        let comments_slice = req.include_column_comments.then_some(comments.as_slice());
                        wb.start_sheet(Some(&plan.name), &cols, comments_slice)
                            .map_err(|e| (DbError::QueryFailed(e), current_phase.clone(), exported_rows, known_total_rows))?;
                        sheet_started = true;
                    }
                    let got = qr.rows.len();
                    for row in &qr.rows {
                        wb.write_row(row).map_err(|e| {
                            (DbError::QueryFailed(e), current_phase.clone(), exported_rows, known_total_rows)
                        })?;
                        table_rows += 1;
                        exported_rows += 1;
                    }
                    wb.flush().map_err(|e| (DbError::Io(e), current_phase.clone(), exported_rows, known_total_rows))?;
                    op_handle.report_progress(&current_phase, exported_rows, known_total_rows, None);
                    offset = offset.saturating_add(got as u32);
                    if (got as u32) < page_limit {
                        break;
                    }
                }
                if !sheet_started && !cols.is_empty() {
                    let comments_slice = req.include_column_comments.then_some(comments.as_slice());
                    wb.start_sheet(Some(&plan.name), &cols, comments_slice)
                        .map_err(|e| (DbError::QueryFailed(e), current_phase.clone(), exported_rows, known_total_rows))?;
                    sheet_started = true;
                }
                if sheet_started {
                    wb.finish_sheet().map_err(|e| (DbError::Io(e), current_phase.clone(), exported_rows, known_total_rows))?;
                }
            }

            let mut cw = wb.finish().map_err(|e| (DbError::Io(e), current_phase.clone(), exported_rows, known_total_rows))?;
            cw.flush().map_err(|e| (DbError::Io(e.to_string()), current_phase.clone(), exported_rows, known_total_rows))?;
            total_bytes_written = cw.bytes_written();
            produced_temp_files.push(tmp_path);
        } else {
            // ── Single-file streaming CSV / TSV / JSON / NDJSON / SQL ────────
            let tmp_path = work_dir.join(format!(".{temp_prefix}.{}.tmp", req.format.extension()));
            let file = File::create(&tmp_path)
                .map_err(|e| (DbError::Io(e.to_string()), current_phase.clone(), exported_rows, known_total_rows))?;
            temp_guard.track(tmp_path.clone());
            let mut cw = CountingWriter::new(file);

            for (t_idx, plan) in plans.iter().enumerate() {
                check_cancel!();
                let is_first = t_idx == 0;
                let is_last = t_idx + 1 == plans.len();
                let where_for_tbl = if plans.len() == 1 {
                    validated_where.as_deref()
                } else {
                    None
                };

                let mut cols = plan.columns.clone();
                let mut comments = plan.comments.clone();
                let mut first_page: Option<crate::db::result::QueryResult> = None;
                let mut offset: u32 = 0;

                if need_data {
                    let page_limit = match req.row_limit {
                        Some(0) => 0,
                        Some(lim) => lim.min(page_size as u64) as u32,
                        None => page_size,
                    };
                    if page_limit > 0 {
                        let mut qr = fetch_export_page(
                            &read_drv,
                            db,
                            driver_profile.as_deref(),
                            has_schemas,
                            schema_opt,
                            &plan.name,
                            where_for_tbl,
                            plan.pk_order_col.as_deref(),
                            page_limit,
                            0,
                            cancel.clone(),
                        )
                        .await
                        .map_err(|e| (e, current_phase.clone(), exported_rows, known_total_rows))?;
                        strip_hidden_identity_columns(&mut qr, &cols);
                        let (resolved_cols, resolved_comments) = resolve_export_columns_and_comments(
                            &plan.columns,
                            &plan.comments,
                            &qr.columns,
                        );
                        cols = resolved_cols;
                        comments = resolved_comments;
                        first_page = Some(qr);
                    }
                }

                let comments_slice = req.include_column_comments.then_some(comments.as_slice());
                let mut encoder = StreamingTableEncoder::start(
                    cw,
                    req.format,
                    db,
                    has_schemas,
                    schema_opt.map(str::to_string),
                    plan.name.clone(),
                    cols.clone(),
                    comments_slice,
                    plan.ddl.as_deref(),
                    req.include_structure,
                    need_data,
                    batch_size,
                    is_first && req.wants_utf8_bom(),
                    &db_label,
                    &exported_at,
                    is_first,
                )
                .map_err(|e| (e, current_phase.clone(), exported_rows, known_total_rows))?
                .with_driver_profile(driver_profile.clone());

                if need_data {
                    let mut table_rows: u64 = 0;
                    if let Some(qr) = first_page.take() {
                        let got = qr.rows.len();
                        if got > 0 {
                            encoder
                                .write_batch(&qr.rows, &qr.binary_cells)
                                .map_err(|e| (e, current_phase.clone(), exported_rows, known_total_rows))?;
                            table_rows += got as u64;
                            exported_rows += got as u64;
                            op_handle.report_progress(
                                &current_phase,
                                exported_rows,
                                known_total_rows,
                                None,
                            );
                        }
                        offset = got as u32;
                        let first_limit = req
                            .row_limit
                            .map(|lim| lim.min(page_size as u64) as u32)
                            .unwrap_or(page_size);
                        if (got as u32) < first_limit {
                            // Table already exhausted in first page
                            cw = encoder
                                .finish(is_last)
                                .map_err(|e| (e, current_phase.clone(), exported_rows, known_total_rows))?;
                            op_handle.report_progress(
                                &current_phase,
                                exported_rows,
                                known_total_rows,
                                Some(cw.bytes_written()),
                            );
                            continue;
                        }
                    }

                    loop {
                        check_cancel!();
                        let page_limit = match req.row_limit {
                            Some(lim) => {
                                let rem = lim.saturating_sub(table_rows);
                                if rem == 0 { break; }
                                rem.min(page_size as u64) as u32
                            }
                            None => page_size,
                        };
                        let mut qr = fetch_export_page(
                            &read_drv,
                            db,
                            driver_profile.as_deref(),
                            has_schemas,
                            schema_opt,
                            &plan.name,
                            where_for_tbl,
                            plan.pk_order_col.as_deref(),
                            page_limit,
                            offset,
                            cancel.clone(),
                        )
                        .await
                        .map_err(|e| (e, current_phase.clone(), exported_rows, known_total_rows))?;
                        strip_hidden_identity_columns(&mut qr, &cols);
                        let got = qr.rows.len();
                        if got > 0 {
                            encoder
                                .write_batch(&qr.rows, &qr.binary_cells)
                                .map_err(|e| (e, current_phase.clone(), exported_rows, known_total_rows))?;
                            table_rows += got as u64;
                            exported_rows += got as u64;
                            op_handle.report_progress(
                                &current_phase,
                                exported_rows,
                                known_total_rows,
                                None,
                            );
                        }
                        offset = offset.saturating_add(got as u32);
                        if (got as u32) < page_limit {
                            break;
                        }
                    }
                }

                cw = encoder
                    .finish(is_last)
                    .map_err(|e| (e, current_phase.clone(), exported_rows, known_total_rows))?;
                op_handle.report_progress(
                    &current_phase,
                    exported_rows,
                    known_total_rows,
                    Some(cw.bytes_written()),
                );
            }
            cw.flush()
                .map_err(|e| (DbError::Io(e.to_string()), current_phase.clone(), exported_rows, known_total_rows))?;
            total_bytes_written = cw.bytes_written();
            produced_temp_files.push(tmp_path);
        }

        check_cancel!();

        // 6. Finalize destination (atomic rename on Desktop; CSPRNG downloadToken on Web).
        current_phase = "finalizing".to_string();
        op_handle.report_phase(&current_phase, exported_rows, known_total_rows, Some(total_bytes_written));

        match destination {
            ExportDestination::Desktop { path } => {
                let final_paths = make_part_desktop_paths(&path, produced_temp_files.len());
                let mut renamed: Vec<String> = Vec::with_capacity(final_paths.len());
                for (tmp, dest) in produced_temp_files.iter().zip(final_paths.iter()) {
                    if dest.exists() {
                        let _ = std::fs::remove_file(dest);
                    }
                    std::fs::rename(tmp, dest).map_err(|e| {
                        (DbError::Io(e.to_string()), current_phase.clone(), exported_rows, known_total_rows)
                    })?;
                    renamed.push(dest.to_string_lossy().into_owned());
                }
                temp_guard.disarm();
                let primary_path = renamed.first().cloned().unwrap_or_else(|| path.to_string_lossy().into_owned());
                let result = StreamingExportResult {
                    operation_id: op_id.clone(),
                    status: TaskStatus::Done,
                    format: req.format,
                    tables_exported: plans.len(),
                    exported_rows,
                    total_rows: known_total_rows,
                    bytes_written: total_bytes_written,
                    file_name: base_file_name,
                    path: Some(primary_path),
                    files: renamed,
                    download_token: None,
                    download_url: None,
                    duration_ms: started.elapsed().as_millis() as u64,
                    consistent_snapshot: req.consistent_snapshot,
                };
                Ok((result, None))
            }
            ExportDestination::Web { temp_dir, owner_id: web_owner } => {
                let (final_tmp, final_bytes) = if produced_temp_files.len() == 1 {
                    (produced_temp_files.remove(0), total_bytes_written)
                } else {
                    let stem = Path::new(&base_file_name)
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .unwrap_or("export");
                    bundle_split_parts_into_single_zip(
                        &produced_temp_files,
                        stem,
                        &temp_dir,
                        &temp_prefix,
                        &mut temp_guard,
                    )
                    .map_err(|e| (e, current_phase.clone(), exported_rows, known_total_rows))?
                };
                let content_type = if wants_zip {
                    "application/zip".to_string()
                } else {
                    req.format.content_type().to_string()
                };
                let token = mgr.operations().issue_export_download_token(
                    Some(web_owner),
                    req.conn_id.clone(),
                    final_tmp,
                    base_file_name.clone(),
                    content_type,
                    final_bytes,
                );
                // Transfer temp file ownership to OperationRegistry's download store!
                temp_guard.disarm();
                let download_url = format!("/api/db/export-download/{token}");
                let result = StreamingExportResult {
                    operation_id: op_id.clone(),
                    status: TaskStatus::Done,
                    format: req.format,
                    tables_exported: plans.len(),
                    exported_rows,
                    total_rows: known_total_rows,
                    bytes_written: final_bytes,
                    file_name: base_file_name.clone(),
                    path: None,
                    files: vec![base_file_name],
                    download_token: Some(token.clone()),
                    download_url: Some(download_url.clone()),
                    duration_ms: started.elapsed().as_millis() as u64,
                    consistent_snapshot: req.consistent_snapshot,
                };
                Ok((result, Some((token, download_url))))
            }
        }
    }
    .await;

    // Deterministically unwind exclusive snapshot session BEFORE returning!
    if let Some(mut guard) = snapshot_guard {
        guard.close().await;
    }

    match outcome {
        Ok((res, dl)) => {
            let (dl_tok, dl_url) = dl.map(|(t, u)| (Some(t), Some(u))).unwrap_or((None, None));
            op_handle.complete(
                res.exported_rows,
                res.total_rows,
                Some(res.bytes_written),
                Some(res.file_name.clone()),
                dl_tok,
                dl_url,
            );
            Ok(res)
        }
        Err((DbError::Cancelled, phase, processed, total)) => {
            temp_guard.cleanup_now();
            op_handle.cancel_and_finish(Some(phase), processed, total);
            Err(DbError::Cancelled)
        }
        Err((err, phase, processed, total)) => {
            temp_guard.cleanup_now();
            op_handle.fail(Some(phase), processed, total, err.to_string());
            Err(err)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::io::Cursor;

    #[test]
    fn counting_writer_verifies_streaming_buffer_under_4_mib() {
        let sink = CountingWriter::new(io::sink());
        let cols = vec!["id".into(), "name".into(), "payload".into()];
        let mut enc = StreamingTableEncoder::start(
            sink,
            ExportFormat::Csv,
            DatabaseType::Postgres,
            true,
            Some("public".into()),
            "orders".into(),
            cols,
            None,
            None,
            false,
            true,
            500,
            false,
            "prod",
            "2026-12-12T00:00:00Z",
            true,
        )
        .unwrap();

        // Stream 20,000 rows in 500-row chunks (~6 MiB total output), verifying incremental writes.
        let payload = "x".repeat(256);
        for batch_idx in 0..40 {
            let rows: Vec<Vec<Value>> = (0..500)
                .map(|i| vec![json!(batch_idx * 500 + i), json!("alice"), json!(payload)])
                .collect();
            enc.write_batch(&rows, &[]).unwrap();
        }
        let cw = enc.finish(true).unwrap();

        assert!(cw.bytes_written() > 5 * 1024 * 1024, "expected > 5 MiB streamed output");
        assert!(
            cw.write_count() > 20,
            "expected incremental streaming writes, got {}",
            cw.write_count()
        );
        assert!(
            cw.max_single_write() <= STREAM_BUFFER_LIMIT_BYTES,
            "single write {} exceeded 4 MiB streaming buffer limit",
            cw.max_single_write()
        );
        assert!(
            cw.max_single_write() <= STREAM_BUF_CAPACITY * 2,
            "single write {} unexpectedly large",
            cw.max_single_write()
        );
    }

    #[test]
    fn csv_rfc4180_and_second_row_comments() {
        let mut buf = Vec::new();
        let cols = vec!["id".into(), "note".into(), "quote".into()];
        let comments = vec!["Order ID".into(), "Note, with comma".into(), "".into()];
        let mut enc = StreamingTableEncoder::start(
            &mut buf,
            ExportFormat::Csv,
            DatabaseType::Sqlite,
            false,
            None,
            "orders".into(),
            cols,
            Some(&comments),
            None,
            false,
            true,
            100,
            true, // UTF-8 BOM
            "main",
            "now",
            true,
        )
        .unwrap();
        enc.write_batch(
            &[
                vec![json!(1), json!("hello, world"), json!("say \"hi\"")],
                vec![json!(2), json!("line1\nline2"), Value::Null],
            ],
            &[],
        )
        .unwrap();
        enc.finish(true).unwrap();

        assert!(buf.starts_with(&[0xEF, 0xBB, 0xBF]), "expected UTF-8 BOM");
        let text = std::str::from_utf8(&buf[3..]).unwrap();
        assert_eq!(
            text,
            "id,note,quote\r\nOrder ID,\"Note, with comma\",\r\n1,\"hello, world\",\"say \"\"hi\"\"\"\r\n2,\"line1\nline2\",\r\n"
        );
    }

    #[test]
    fn tsv_json_and_ndjson_streaming_roundtrip() {
        // JSON array
        let mut json_buf = Vec::new();
        let mut jenc = StreamingTableEncoder::start(
            &mut json_buf,
            ExportFormat::Json,
            DatabaseType::Postgres,
            false,
            None,
            "items".into(),
            vec!["id".into(), "tag".into()],
            None,
            None,
            false,
            true,
            10,
            false,
            "db",
            "now",
            true,
        )
        .unwrap();
        jenc.write_batch(&[vec![json!(1), json!("a")]], &[]).unwrap();
        jenc.write_batch(&[vec![json!(2), Value::Null]], &[]).unwrap();
        jenc.finish(true).unwrap();
        let parsed: Value = serde_json::from_slice(&json_buf).unwrap();
        assert_eq!(parsed, json!([{"id": 1, "tag": "a"}, {"id": 2, "tag": null}]));

        // NDJSON
        let mut nd_buf = Vec::new();
        let mut nenc = StreamingTableEncoder::start(
            &mut nd_buf,
            ExportFormat::Ndjson,
            DatabaseType::Postgres,
            false,
            None,
            "items".into(),
            vec!["id".into(), "tag".into()],
            None,
            None,
            false,
            true,
            10,
            false,
            "db",
            "now",
            true,
        )
        .unwrap();
        nenc.write_batch(&[vec![json!(10), json!("x")], vec![json!(20), json!("y")]], &[])
            .unwrap();
        nenc.finish(true).unwrap();
        let lines: Vec<Value> = std::str::from_utf8(&nd_buf)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines, vec![json!({"id": 10, "tag": "x"}), json!({"id": 20, "tag": "y"})]);
    }

    #[test]
    fn xlsx_bigint_as_text_and_row2_comments() {
        let cursor = Cursor::new(Vec::<u8>::new());
        let mut wb = StreamingXlsxWorkbook::new(cursor, true);
        wb.start_sheet(
            Some("orders"),
            &["id".into(), "snowflake_id".into(), "small_num".into()],
            Some(&["Primary Key".into(), "19-digit ID".into(), "Count".into()]),
        )
        .unwrap();
        wb.write_row(&[
            json!(1),
            json!(9_223_372_036_854_775_807i64), // 19-digit i64::MAX
            json!(42),
        ])
        .unwrap();
        let bytes = wb.finish().unwrap().into_inner();

        let mut archive = zip::ZipArchive::new(Cursor::new(bytes)).unwrap();
        let mut sheet = archive.by_name("xl/worksheets/sheet1.xml").unwrap();
        assert_eq!(
            sheet.compression(),
            zip::CompressionMethod::Deflated,
            "streaming XLSX must use Deflate compression"
        );
        let mut xml = String::new();
        sheet.read_to_string(&mut xml).unwrap();

        // Row 2 has column comments & frozen pane at ySplit="2"
        assert!(xml.contains("ySplit=\"2\""));
        assert!(xml.contains("Primary Key"));
        assert!(xml.contains("19-digit ID"));
        // 19-digit BigInt written as inlineStr text cell to avoid IEEE-754 precision loss!
        assert!(
            xml.contains("<c r=\"B3\" t=\"inlineStr\"><is><t>9223372036854775807</t></is></c>"),
            "19-digit BigInt must be written as text cell: {xml}"
        );
        // Small integer still written as numeric <v> cell
        assert!(xml.contains("<c r=\"C3\"><v>42</v></c>"));
    }

    #[test]
    fn xlsx_rejects_over_1_048_576_rows() {
        // Test dynamic StreamingXlsxWorkbook hard guard by feeding rows past XLSX_MAX_ROWS?
        // Instead of writing 1M XML strings in a debug unit test, verify exact boundary logic via
        // both pre-count check AND row-cap guard in StreamingXlsxWorkbook!
        let overhead = 1u64;
        assert!(XLSX_MAX_ROWS == 1_048_576);
        assert!(1_048_576u64 + overhead > XLSX_MAX_ROWS);

        // Also exercise StreamingXlsxWorkbook directly on a fast minimal 1-column worksheet to prove
        // `write_row` explicitly rejects row 1,048,577!
        let tmp = tempfile::tempfile().unwrap();
        let mut wb = StreamingXlsxWorkbook::new(BufWriter::with_capacity(STREAM_BUF_CAPACITY, tmp), true);
        wb.start_sheet(Some("huge"), &["a".into()], None).unwrap();
        let empty: Vec<Value> = Vec::new();
        for _ in 0..(XLSX_MAX_ROWS - 1) {
            wb.write_row(&empty).unwrap();
        }
        let err = wb.write_row(&empty).unwrap_err();
        assert!(
            err.contains("1048576") || err.contains("1,048,576"),
            "expected explicit 1,048,576 row limit error, got: {err}"
        );
    }

    #[test]
    fn deflate_split_zip_roundtrip_reconstructs_all_rows() {
        let dir = tempfile::tempdir().unwrap();
        let mut temp_guard = ExportTempGuard::new();
        let mut zw = SplitZipArchiveWriter::new(
            dir.path().to_path_buf(),
            "test-split".into(),
            Some(2048), // 2 KiB per Deflate volume
        );

        let cols = vec!["id".into(), "payload".into()];
        let total_rows = 400usize;
        let mut part_no = 1usize;

        let open_csv = |zw: &mut SplitZipArchiveWriter, tg: &mut ExportTempGuard, p: usize| {
            let z = zw.start_entry(&format!("orders_part{p:03}.csv"), tg).unwrap();
            write_csv_record(z, &cols).unwrap();
        };
        open_csv(&mut zw, &mut temp_guard, part_no);

        for i in 0..total_rows {
            if i > 0 && i % 40 == 0 && zw.should_rollover() {
                zw.rollover().unwrap();
                part_no += 1;
                open_csv(&mut zw, &mut temp_guard, part_no);
            }
            let z = zw.writer_mut().unwrap();
            // High-entropy unique content so Deflate output exceeds 2 KiB across volumes.
            let row = vec![
                i.to_string(),
                format!("row_{i:05}_{:016x}_{:016x}", i.wrapping_mul(0x9e3779b97f4a7c15), i.wrapping_mul(0xbf58476d1ce4e5b9)),
            ];
            write_csv_record(z, &row).unwrap();
            if i % 20 == 19 {
                z.flush().unwrap();
            }
        }

        let (parts, total_bytes) = zw.finish().unwrap();
        temp_guard.disarm();
        assert!(parts.len() >= 2, "expected multi-volume split ZIP, got {} part(s)", parts.len());
        assert!(total_bytes > 2048);

        // Decompress every volume, verify Deflate method, and verify 100% lossless row recovery!
        let mut recovered_ids = Vec::new();
        for part_path in &parts {
            let f = File::open(part_path).unwrap();
            let mut archive = zip::ZipArchive::new(f).unwrap();
            assert!(archive.len() >= 1);
            for idx in 0..archive.len() {
                let mut entry = archive.by_index(idx).unwrap();
                assert_eq!(entry.compression(), zip::CompressionMethod::Deflated);
                let mut content = String::new();
                entry.read_to_string(&mut content).unwrap();
                let mut lines = content.lines();
                assert_eq!(lines.next(), Some("id,payload"));
                for line in lines {
                    let id_str = line.split(',').next().unwrap();
                    recovered_ids.push(id_str.parse::<usize>().unwrap());
                }
            }
        }
        assert_eq!(recovered_ids, (0..total_rows).collect::<Vec<_>>());
    }

    #[test]
    fn sql_streaming_writes_native_ddl_and_typed_inserts() {
        let mut buf = Vec::new();
        let mut enc = StreamingTableEncoder::start(
            &mut buf,
            ExportFormat::Sql,
            DatabaseType::Mysql,
            false,
            None,
            "users".into(),
            vec!["id".into(), "raw".into()],
            None,
            Some("CREATE TABLE `users` (`id` BIGINT PRIMARY KEY, `raw` BLOB)"),
            true,
            true,
            2,
            false,
            "app",
            "2026-12-12",
            true,
        )
        .unwrap();
        enc.write_batch(
            &[vec![json!(1), json!("0xdeadbeef")]],
            &[[0, 1]],
        )
        .unwrap();
        enc.finish(true).unwrap();

        let sql = String::from_utf8(buf).unwrap();
        assert!(sql.contains("SET FOREIGN_KEY_CHECKS = 0;"));
        assert!(sql.contains("CREATE TABLE `users` (`id` BIGINT PRIMARY KEY, `raw` BLOB);"));
        assert!(sql.contains("INSERT INTO `users` (`id`, `raw`) VALUES (1, X'deadbeef');"));
        assert!(sql.trim_end().ends_with("SET FOREIGN_KEY_CHECKS = 1;"));
    }

    #[tokio::test]
    async fn jdbc_streaming_export_uses_paginated_query_without_limit_or_offset() {
        use crate::db::driver::{ColumnDef, ErRelation, TableInfo, TableStructure};
        use crate::db::result::{ColumnInfo, QueryResult};
        use std::sync::Mutex;

        struct RecordingJdbcDriver {
            profile: String,
            executed_sqls: Arc<Mutex<Vec<String>>>,
            paginated_calls: Arc<Mutex<Vec<(String, u32, u32)>>>,
        }

        #[async_trait::async_trait]
        impl Driver for RecordingJdbcDriver {
            fn db_type(&self) -> DatabaseType {
                DatabaseType::Jdbc
            }
            fn driver_profile(&self) -> Option<&str> {
                Some(&self.profile)
            }
            async fn test(&self) -> Result<String, DbError> {
                Ok("mock-jdbc".into())
            }
            async fn query(&self, sql: &str, _max_rows: u32) -> Result<QueryResult, DbError> {
                self.executed_sqls.lock().unwrap().push(sql.to_string());
                let upper = sql.to_ascii_uppercase();
                if upper.contains(" LIMIT ") || upper.contains(" OFFSET ") {
                    return Err(DbError::QueryFailed(format!(
                        "ORA-03049: invalid LIMIT/OFFSET in JDBC SQL: {sql}"
                    )));
                }
                if upper.starts_with("SELECT COUNT(*)") {
                    return Ok(QueryResult {
                        columns: vec![ColumnInfo { name: "cnt".into(), type_name: "INT".into(), pk: false }],
                        rows: vec![vec![json!(2)]],
                        ..Default::default()
                    });
                }
                Ok(QueryResult::default())
            }
            async fn paginated_query_cancellable(
                &self,
                sql: &str,
                limit: u32,
                offset: u32,
                _namespace: Option<&str>,
                _cancel: CancellationToken,
            ) -> Result<QueryResult, DbError> {
                self.paginated_calls
                    .lock()
                    .unwrap()
                    .push((sql.to_string(), limit, offset));
                let upper = sql.to_ascii_uppercase();
                if upper.contains(" LIMIT ") || upper.contains(" OFFSET ") {
                    return Err(DbError::QueryFailed(format!(
                        "paginated_query base SQL must not contain LIMIT/OFFSET: {sql}"
                    )));
                }
                let all_rows = vec![
                    vec![json!(1), json!("alpha")],
                    vec![json!(2), json!("beta")],
                ];
                let slice: Vec<Vec<Value>> = all_rows
                    .into_iter()
                    .skip(offset as usize)
                    .take(limit as usize)
                    .collect();
                Ok(QueryResult {
                    columns: vec![
                        ColumnInfo { name: "ID".into(), type_name: "INT".into(), pk: true },
                        ColumnInfo { name: "NAME".into(), type_name: "VARCHAR".into(), pk: false },
                    ],
                    rows: slice,
                    ..Default::default()
                })
            }
            async fn list_schemas(&self) -> Result<Vec<String>, DbError> {
                Ok(vec!["HR".into()])
            }
            async fn list_tables(&self, _schema: &str) -> Result<Vec<TableInfo>, DbError> {
                Ok(vec![TableInfo { name: "ITEMS".into(), kind: "table".into(), rows_estimate: None }])
            }
            async fn table_structure(&self, _schema: &str, _table: &str) -> Result<TableStructure, DbError> {
                Ok(TableStructure {
                    columns: vec![
                        ColumnDef { name: "ID".into(), type_name: "INT".into(), nullable: false, default: None, key: "PK".into(), comment: String::new() },
                        ColumnDef { name: "NAME".into(), type_name: "VARCHAR".into(), nullable: true, default: None, key: String::new(), comment: String::new() },
                    ],
                    ..Default::default()
                })
            }
            async fn er_relations(&self, _schema: &str) -> Result<Vec<ErRelation>, DbError> {
                Ok(vec![])
            }
        }

        let executed = Arc::new(Mutex::new(Vec::new()));
        let paginated = Arc::new(Mutex::new(Vec::new()));
        let drv: Arc<dyn Driver> = Arc::new(RecordingJdbcDriver {
            profile: "oracle".into(),
            executed_sqls: executed.clone(),
            paginated_calls: paginated.clone(),
        });
        let mgr = ConnManager::default();
        mgr.insert("ora-1".into(), drv).await;

        let dir = tempfile::tempdir().unwrap();
        let out_path = dir.path().join("items.csv");
        let req = StreamingExportRequest {
            conn_id: "ora-1".into(),
            database: "FREEPDB1".into(),
            schema: "HR".into(),
            selected_tables: vec!["ITEMS".into()],
            format: ExportFormat::Csv,
            path: Some(out_path.to_string_lossy().into_owned()),
            include_structure: false,
            include_data: true,
            ..Default::default()
        };
        let res = start_streaming_export(
            &mgr,
            req,
            None,
            None,
            None,
            ExportDestination::Desktop { path: out_path.clone() },
            None,
        )
        .await
        .expect("JDBC streaming export must succeed without LIMIT/OFFSET");
        assert_eq!(res.exported_rows, 2);
        let calls = paginated.lock().unwrap();
        assert!(!calls.is_empty(), "JDBC streaming export must call paginated_query_cancellable");
        assert_eq!(calls[0].0, r#"SELECT * FROM "HR"."ITEMS" ORDER BY "ID""#);
        let csv = std::fs::read_to_string(&out_path).unwrap();
        assert!(csv.contains("1,alpha") && csv.contains("2,beta"), "{csv}");

        // Firebird (schemaless) must omit schema prefix from count & select SQL
        let fb_exec = Arc::new(Mutex::new(Vec::new()));
        let fb_paged = Arc::new(Mutex::new(Vec::new()));
        let fb_drv: Arc<dyn Driver> = Arc::new(RecordingJdbcDriver {
            profile: "firebird".into(),
            executed_sqls: fb_exec.clone(),
            paginated_calls: fb_paged.clone(),
        });
        assert!(!fb_drv.has_schemas());
        mgr.insert("fb-1".into(), fb_drv).await;
        let fb_out = dir.path().join("fb_items.csv");
        start_streaming_export(
            &mgr,
            StreamingExportRequest {
                conn_id: "fb-1".into(),
                database: "/var/lib/firebird/data/catio.fdb".into(),
                schema: "/var/lib/firebird/data/catio.fdb".into(),
                selected_tables: vec!["ITEMS".into()],
                format: ExportFormat::Csv,
                path: Some(fb_out.to_string_lossy().into_owned()),
                include_structure: false,
                include_data: true,
                ..Default::default()
            },
            None,
            None,
            None,
            ExportDestination::Desktop { path: fb_out },
            None,
        )
        .await
        .expect("Firebird streaming export must omit schema prefix and LIMIT");
        assert_eq!(fb_exec.lock().unwrap()[0], r#"SELECT COUNT(*) AS cnt FROM "ITEMS""#);
        assert_eq!(fb_paged.lock().unwrap()[0].0, r#"SELECT * FROM "ITEMS" ORDER BY "ID""#);

        // Hive SQL export must use backticks in count, select, AND emitted INSERT statements
        let hive_exec = Arc::new(Mutex::new(Vec::new()));
        let hive_paged = Arc::new(Mutex::new(Vec::new()));
        let hive_drv: Arc<dyn Driver> = Arc::new(RecordingJdbcDriver {
            profile: "hive".into(),
            executed_sqls: hive_exec.clone(),
            paginated_calls: hive_paged.clone(),
        });
        mgr.insert("hive-1".into(), hive_drv).await;
        let hive_out = dir.path().join("hive_items.sql");
        start_streaming_export(
            &mgr,
            StreamingExportRequest {
                conn_id: "hive-1".into(),
                database: "default".into(),
                schema: "default".into(),
                selected_tables: vec!["ITEMS".into()],
                format: ExportFormat::Sql,
                path: Some(hive_out.to_string_lossy().into_owned()),
                include_structure: false,
                include_data: true,
                ..Default::default()
            },
            None,
            None,
            None,
            ExportDestination::Desktop { path: hive_out.clone() },
            None,
        )
        .await
        .expect("Hive SQL streaming export must use backticks and paginated_query");
        assert_eq!(hive_exec.lock().unwrap()[0], "SELECT COUNT(*) AS cnt FROM `default`.`ITEMS`");
        assert_eq!(hive_paged.lock().unwrap()[0].0, "SELECT * FROM `default`.`ITEMS` ORDER BY `ID`");
        let hive_sql = std::fs::read_to_string(&hive_out).unwrap();
        assert!(
            hive_sql.contains("INSERT INTO `default`.`ITEMS` (`ID`, `NAME`) VALUES (1, 'alpha'), (2, 'beta');"),
            "{hive_sql}"
        );
    }

    #[tokio::test]
    async fn guarded_custom_jdbc_firebird_streaming_export_omits_default_schema_prefix() {
        use crate::db::driver::{ColumnDef, ErRelation, TableInfo, TableStructure};
        use crate::db::result::{ColumnInfo, QueryResult};
        use crate::db::safety::{ConnectionSafetyConfig, ConnectionSafetyState, GuardedDriver};
        use crate::db::transport::ManagedDriver;
        use std::sync::Mutex;

        struct CustomFirebirdStub {
            executed_sqls: Arc<Mutex<Vec<String>>>,
            paginated_calls: Arc<Mutex<Vec<String>>>,
        }

        #[async_trait::async_trait]
        impl Driver for CustomFirebirdStub {
            fn db_type(&self) -> DatabaseType {
                DatabaseType::Jdbc
            }
            fn driver_profile(&self) -> Option<&str> {
                Some("custom_jdbc")
            }
            fn has_schemas(&self) -> bool {
                false
            }
            async fn test(&self) -> Result<String, DbError> {
                Ok("Firebird 5.0".into())
            }
            async fn query(&self, sql: &str, _max_rows: u32) -> Result<QueryResult, DbError> {
                self.executed_sqls.lock().unwrap().push(sql.to_string());
                if sql.contains(r#""default"."#) {
                    return Err(DbError::QueryFailed(format!(
                        "Procedure unknown; default.TABLE in SQL: {sql}"
                    )));
                }
                Ok(QueryResult {
                    columns: vec![ColumnInfo { name: "cnt".into(), type_name: "INT".into(), pk: false }],
                    rows: vec![vec![json!(1)]],
                    ..Default::default()
                })
            }
            async fn paginated_query_cancellable(
                &self,
                sql: &str,
                _limit: u32,
                offset: u32,
                _namespace: Option<&str>,
                _cancel: CancellationToken,
            ) -> Result<QueryResult, DbError> {
                self.paginated_calls.lock().unwrap().push(sql.to_string());
                if sql.contains(r#""default"."#) {
                    return Err(DbError::QueryFailed(format!(
                        "Procedure unknown; default.TABLE in SQL: {sql}"
                    )));
                }
                Ok(QueryResult {
                    columns: vec![
                        ColumnInfo { name: "ID".into(), type_name: "INT".into(), pk: true },
                        ColumnInfo { name: "NAME".into(), type_name: "VARCHAR".into(), pk: false },
                    ],
                    rows: if offset == 0 { vec![vec![json!(1), json!("fb_ok")]] } else { vec![] },
                    ..Default::default()
                })
            }
            async fn list_schemas(&self) -> Result<Vec<String>, DbError> {
                Ok(vec!["default".into()])
            }
            async fn list_tables(&self, _schema: &str) -> Result<Vec<TableInfo>, DbError> {
                Ok(vec![TableInfo { name: "ITEMS".into(), kind: "table".into(), rows_estimate: None }])
            }
            async fn table_structure(&self, _schema: &str, _table: &str) -> Result<TableStructure, DbError> {
                Ok(TableStructure {
                    columns: vec![
                        ColumnDef { name: "ID".into(), type_name: "INT".into(), nullable: false, default: None, key: "PK".into(), comment: String::new() },
                        ColumnDef { name: "NAME".into(), type_name: "VARCHAR".into(), nullable: true, default: None, key: String::new(), comment: String::new() },
                    ],
                    ..Default::default()
                })
            }
            async fn er_relations(&self, _schema: &str) -> Result<Vec<ErRelation>, DbError> {
                Ok(vec![])
            }
        }

        let executed = Arc::new(Mutex::new(Vec::new()));
        let paginated = Arc::new(Mutex::new(Vec::new()));
        let inner: Arc<dyn Driver> = Arc::new(CustomFirebirdStub {
            executed_sqls: executed.clone(),
            paginated_calls: paginated.clone(),
        });
        let managed: Arc<dyn Driver> = Arc::new(ManagedDriver::new(inner, None));
        let safety = ConnectionSafetyState::new("fb-custom".into(), ConnectionSafetyConfig::default());
        let guarded: Arc<dyn Driver> = Arc::new(GuardedDriver::new(managed, safety));
        assert!(!guarded.has_schemas(), "GuardedDriver(ManagedDriver(custom_jdbc Firebird)) must keep has_schemas=false");

        let mgr = ConnManager::default();
        mgr.insert("fb-custom".into(), guarded).await;
        let dir = tempfile::tempdir().unwrap();
        let out_path = dir.path().join("custom_fb.csv");
        let res = start_streaming_export(
            &mgr,
            StreamingExportRequest {
                conn_id: "fb-custom".into(),
                database: "".into(),
                schema: "default".into(),
                selected_tables: vec!["ITEMS".into()],
                format: ExportFormat::Csv,
                path: Some(out_path.to_string_lossy().into_owned()),
                include_structure: false,
                include_data: true,
                ..Default::default()
            },
            None,
            None,
            None,
            ExportDestination::Desktop { path: out_path.clone() },
            None,
        )
        .await
        .expect("Guarded custom_jdbc Firebird export must omit default schema prefix");
        assert_eq!(res.exported_rows, 1);
        assert_eq!(executed.lock().unwrap()[0], r#"SELECT COUNT(*) AS cnt FROM "ITEMS""#);
        assert_eq!(paginated.lock().unwrap()[0], r#"SELECT * FROM "ITEMS" ORDER BY "ID""#);
    }

    #[tokio::test]
    async fn cassandra_streaming_export_skips_default_order_by_and_iotdb_aligns_implicit_time_header() {
        use crate::db::driver::{ColumnDef, ErRelation, TableInfo, TableStructure};
        use crate::db::result::{ColumnInfo, QueryResult};
        use std::sync::Mutex;

        struct ProfileExportStub {
            profile: String,
            structure_cols: Vec<ColumnDef>,
            batch_cols: Vec<ColumnInfo>,
            batch_rows: Vec<Vec<Value>>,
            paginated_calls: Arc<Mutex<Vec<String>>>,
        }

        #[async_trait::async_trait]
        impl Driver for ProfileExportStub {
            fn db_type(&self) -> DatabaseType {
                DatabaseType::Jdbc
            }
            fn driver_profile(&self) -> Option<&str> {
                Some(&self.profile)
            }
            async fn test(&self) -> Result<String, DbError> {
                Ok("mock".into())
            }
            async fn query(&self, sql: &str, _max_rows: u32) -> Result<QueryResult, DbError> {
                if sql.to_ascii_uppercase().starts_with("SELECT COUNT(*)") {
                    return Ok(QueryResult {
                        columns: vec![ColumnInfo { name: "cnt".into(), type_name: "BIGINT".into(), pk: false }],
                        rows: vec![vec![json!(self.batch_rows.len())]],
                        ..Default::default()
                    });
                }
                Ok(QueryResult::default())
            }
            async fn paginated_query_cancellable(
                &self,
                sql: &str,
                limit: u32,
                offset: u32,
                _namespace: Option<&str>,
                _cancel: CancellationToken,
            ) -> Result<QueryResult, DbError> {
                self.paginated_calls.lock().unwrap().push(sql.to_string());
                if self.profile.eq_ignore_ascii_case("cassandra")
                    && sql.to_ascii_uppercase().contains("ORDER BY")
                {
                    return Err(DbError::QueryFailed(format!(
                        "ORDER BY is only supported when the partition key is restricted by an EQ or an IN: {sql}"
                    )));
                }
                let slice: Vec<Vec<Value>> = self
                    .batch_rows
                    .iter()
                    .skip(offset as usize)
                    .take(limit as usize)
                    .cloned()
                    .collect();
                Ok(QueryResult {
                    columns: self.batch_cols.clone(),
                    rows: slice,
                    ..Default::default()
                })
            }
            async fn list_schemas(&self) -> Result<Vec<String>, DbError> {
                Ok(vec!["catio_e2e".into()])
            }
            async fn list_tables(&self, _schema: &str) -> Result<Vec<TableInfo>, DbError> {
                Ok(vec![TableInfo { name: "items".into(), kind: "table".into(), rows_estimate: None }])
            }
            async fn table_structure(&self, _schema: &str, _table: &str) -> Result<TableStructure, DbError> {
                Ok(TableStructure {
                    columns: self.structure_cols.clone(),
                    ..Default::default()
                })
            }
            async fn er_relations(&self, _schema: &str) -> Result<Vec<ErRelation>, DbError> {
                Ok(vec![])
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let mgr = ConnManager::default();

        // 1. Cassandra must NOT append ORDER BY <pk> in streaming export
        let cass_calls = Arc::new(Mutex::new(Vec::new()));
        let cass_drv: Arc<dyn Driver> = Arc::new(ProfileExportStub {
            profile: "Cassandra".into(),
            structure_cols: vec![
                ColumnDef { name: "id".into(), type_name: "int".into(), nullable: false, default: None, key: "PK".into(), comment: String::new() },
                ColumnDef { name: "name".into(), type_name: "text".into(), nullable: true, default: None, key: String::new(), comment: String::new() },
            ],
            batch_cols: vec![
                ColumnInfo { name: "id".into(), type_name: "int".into(), pk: true },
                ColumnInfo { name: "name".into(), type_name: "text".into(), pk: false },
            ],
            batch_rows: vec![vec![json!(1), json!("alpha")]],
            paginated_calls: cass_calls.clone(),
        });
        mgr.insert("cass-1".into(), cass_drv).await;
        let cass_out = dir.path().join("cass.csv");
        let cass_res = start_streaming_export(
            &mgr,
            StreamingExportRequest {
                conn_id: "cass-1".into(),
                database: "catio_e2e".into(),
                schema: "catio_e2e".into(),
                selected_tables: vec!["items".into()],
                format: ExportFormat::Csv,
                path: Some(cass_out.to_string_lossy().into_owned()),
                include_structure: false,
                include_data: true,
                ..Default::default()
            },
            None,
            None,
            None,
            ExportDestination::Desktop { path: cass_out.clone() },
            None,
        )
        .await
        .expect("Cassandra streaming export must skip ORDER BY");
        assert_eq!(cass_res.exported_rows, 1);
        assert_eq!(cass_calls.lock().unwrap()[0], r#"SELECT * FROM "catio_e2e"."items""#);

        // 2. IoTDB: table_structure has ["qty", "name"] while SELECT * returns ["Time", "qty", "name"].
        // CSV, TSV, XLSX, and ZIP CSV must align headers & comments to actual batch columns!
        let iot_calls = Arc::new(Mutex::new(Vec::new()));
        let iot_drv: Arc<dyn Driver> = Arc::new(ProfileExportStub {
            profile: "iotdb".into(),
            structure_cols: vec![
                ColumnDef { name: "qty".into(), type_name: "INT32".into(), nullable: true, default: None, key: String::new(), comment: "Quantity".into() },
                ColumnDef { name: "name".into(), type_name: "TEXT".into(), nullable: true, default: None, key: String::new(), comment: "Item Name".into() },
            ],
            batch_cols: vec![
                ColumnInfo { name: "Time".into(), type_name: "TIMESTAMP".into(), pk: false },
                ColumnInfo { name: "qty".into(), type_name: "INT32".into(), pk: false },
                ColumnInfo { name: "name".into(), type_name: "TEXT".into(), pk: false },
            ],
            batch_rows: vec![
                vec![json!(1700000000000i64), json!(10), json!("apple")],
                vec![json!(1700000001000i64), json!(20), json!("pear")],
            ],
            paginated_calls: iot_calls,
        });
        mgr.insert("iot-1".into(), iot_drv).await;

        // 2a. Single-file CSV with column comments
        let iot_csv = dir.path().join("iot.csv");
        start_streaming_export(
            &mgr,
            StreamingExportRequest {
                conn_id: "iot-1".into(),
                database: "root.catio".into(),
                schema: "root.catio".into(),
                selected_tables: vec!["d1".into()],
                format: ExportFormat::Csv,
                path: Some(iot_csv.to_string_lossy().into_owned()),
                include_structure: false,
                include_data: true,
                include_column_comments: true,
                ..Default::default()
            },
            None,
            None,
            None,
            ExportDestination::Desktop { path: iot_csv.clone() },
            None,
        )
        .await
        .expect("IoTDB CSV export must succeed");
        let csv_text = std::fs::read_to_string(&iot_csv).unwrap();
        assert_eq!(
            csv_text,
            "Time,qty,name\r\n,Quantity,Item Name\r\n1700000000000,10,apple\r\n1700000001000,20,pear\r\n",
            "IoTDB CSV header and comments must align with actual Time,qty,name columns"
        );

        // 2b. Single-file TSV with column comments
        let iot_tsv = dir.path().join("iot.tsv");
        start_streaming_export(
            &mgr,
            StreamingExportRequest {
                conn_id: "iot-1".into(),
                database: "root.catio".into(),
                schema: "root.catio".into(),
                selected_tables: vec!["d1".into()],
                format: ExportFormat::Tsv,
                path: Some(iot_tsv.to_string_lossy().into_owned()),
                include_structure: false,
                include_data: true,
                include_column_comments: true,
                ..Default::default()
            },
            None,
            None,
            None,
            ExportDestination::Desktop { path: iot_tsv.clone() },
            None,
        )
        .await
        .expect("IoTDB TSV export must succeed");
        let tsv_text = std::fs::read_to_string(&iot_tsv).unwrap();
        assert_eq!(
            tsv_text,
            "Time\tqty\tname\n\tQuantity\tItem Name\n1700000000000\t10\tapple\n1700000001000\t20\tpear\n"
        );

        // 2c. Single-file XLSX with column comments
        let iot_xlsx = dir.path().join("iot.xlsx");
        start_streaming_export(
            &mgr,
            StreamingExportRequest {
                conn_id: "iot-1".into(),
                database: "root.catio".into(),
                schema: "root.catio".into(),
                selected_tables: vec!["d1".into()],
                format: ExportFormat::Xlsx,
                path: Some(iot_xlsx.to_string_lossy().into_owned()),
                include_structure: false,
                include_data: true,
                include_column_comments: true,
                ..Default::default()
            },
            None,
            None,
            None,
            ExportDestination::Desktop { path: iot_xlsx.clone() },
            None,
        )
        .await
        .expect("IoTDB XLSX export must succeed");
        let mut archive = zip::ZipArchive::new(File::open(&iot_xlsx).unwrap()).unwrap();
        let mut sheet = archive.by_name("xl/worksheets/sheet1.xml").unwrap();
        let mut xml = String::new();
        sheet.read_to_string(&mut xml).unwrap();
        assert!(xml.contains("<t>Time</t>") && xml.contains("<t>qty</t>") && xml.contains("<t>name</t>"), "{xml}");
        assert!(xml.contains("<c r=\"B2\" t=\"inlineStr\"><is><t>Quantity</t></is></c>"), "Quantity comment must align to col B: {xml}");
        assert!(xml.contains("<c r=\"C2\" t=\"inlineStr\"><is><t>Item Name</t></is></c>"), "Item Name comment must align to col C: {xml}");

        // 2d. ZIP CSV with column comments
        let iot_zip = dir.path().join("iot.zip");
        start_streaming_export(
            &mgr,
            StreamingExportRequest {
                conn_id: "iot-1".into(),
                database: "root.catio".into(),
                schema: "root.catio".into(),
                selected_tables: vec!["d1".into()],
                format: ExportFormat::Csv,
                path: Some(iot_zip.to_string_lossy().into_owned()),
                include_structure: false,
                include_data: true,
                include_column_comments: true,
                zip_by_table: true,
                ..Default::default()
            },
            None,
            None,
            None,
            ExportDestination::Desktop { path: iot_zip.clone() },
            None,
        )
        .await
        .expect("IoTDB ZIP CSV export must succeed");
        let mut zip_arch = zip::ZipArchive::new(File::open(&iot_zip).unwrap()).unwrap();
        let mut entry = zip_arch.by_name("d1.csv").unwrap();
        let mut zip_csv = String::new();
        entry.read_to_string(&mut zip_csv).unwrap();
        assert_eq!(
            zip_csv,
            "Time,qty,name\r\n,Quantity,Item Name\r\n1700000000000,10,apple\r\n1700000001000,20,pear\r\n"
        );
    }
}
