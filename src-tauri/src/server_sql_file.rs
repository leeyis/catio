//! Browser SQL files accept bounded uploaded bytes, NEVER client-provided server paths.
//! Temporary input and parsed statement spools are private, request-owned and auto-deleted.
//! Progress events are strictly owner-scoped via `OwnedWsEventSink` (never bare `WsHub`).
//!
//! WU-14 Web security red line:
//! - `allow_includes: false` is HARD-ENFORCED across every Web path (`preview`, `inspect_tables`,
//!   `run`, `run_files`) so `\i` / `SOURCE` directives can NEVER read `/tmp` or any host file.
//! - Failure logs are persisted to per-user temp storage and served via one-time owner-scoped
//!   `downloadToken` (`/api/db/export-download/:token`).
use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;

use base64::{engine::general_purpose::STANDARD, Engine};
use serde::Deserialize;
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::db::sql_file::{SqlFileBatchItem, SqlFileRequest, SqlFileStatus, SqlFilesRequest};
use crate::db::sql_file_io::{
    execute_sql_file_with_options, execute_sql_files_with_options, inspect_sql_file_tables,
    prepare_sql_file_with_options, SqlFilePrepareOptions,
};
use crate::db::task_history::{generate_csprng_hex_128, RegisterOperation, TaskKind};
use crate::events::EventSink;
use crate::server::{AppState, InvokeError};
use crate::server_ws::OwnedWsEventSink;

const MAX_WEB_SQL_BYTES: usize = 8 * 1024 * 1024;
const MAX_WEB_SQL_BATCH_FILES: usize = 50;

fn web_prepare_options(selected_tables: Option<Vec<String>>) -> SqlFilePrepareOptions {
    SqlFilePrepareOptions {
        // Web security iron law: NEVER allow `\i` / `SOURCE` in Web Server mode.
        allow_includes: false,
        max_include_depth: 0,
        selected_tables,
    }
}

fn sanitize_file_name(raw: &str) -> String {
    raw.rsplit(['/', '\\'])
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or("query.sql")
        .to_owned()
}

fn is_valid_sha256_hex(s: Option<&str>) -> bool {
    s.is_some_and(|v| v.len() == 64 && v.bytes().all(|b| b.is_ascii_hexdigit()))
}

fn issue_text_download_token(
    st: &AppState,
    owner_id: i64,
    conn_id: &str,
    user_dir: &PathBuf,
    file_name: &str,
    content_type: &str,
    content: &str,
) -> Option<(String, String)> {
    let temp_dir = user_dir.join("export_tmp");
    std::fs::create_dir_all(&temp_dir).ok()?;
    let tmp_path = temp_dir.join(format!("sql-log-{}.csv", generate_csprng_hex_128()));
    std::fs::write(&tmp_path, content.as_bytes()).ok()?;
    let token = st.conns.operations().issue_export_download_token(
        Some(owner_id),
        conn_id.to_string(),
        tmp_path,
        file_name.to_string(),
        content_type.to_string(),
        content.len() as u64,
    );
    let url = format!("/api/db/export-download/{token}");
    Some((token, url))
}

/// Bridge two cancellation tokens (`sql_files` guard + `OperationRegistry` handle) into one.
struct CancelBridge {
    token: CancellationToken,
    task: tokio::task::JoinHandle<()>,
}
impl CancelBridge {
    fn new(a: CancellationToken, b: CancellationToken) -> Self {
        let combined = CancellationToken::new();
        if a.is_cancelled() || b.is_cancelled() {
            combined.cancel();
        }
        let dst = combined.clone();
        let task = tokio::spawn(async move {
            tokio::select! {
                _ = a.cancelled() => dst.cancel(),
                _ = b.cancelled() => dst.cancel(),
                _ = dst.cancelled() => {}
            }
        });
        Self {
            token: combined,
            task,
        }
    }
}
impl Drop for CancelBridge {
    fn drop(&mut self) {
        self.task.abort();
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Upload {
    conn_id: String,
    file_name: String,
    data_base64: String,
    execution_id: Option<String>,
    expected_fingerprint: Option<String>,
    #[serde(default)]
    continue_on_error: bool,
    #[serde(default)]
    selected_tables: Option<Vec<String>>,
    #[serde(default)]
    operation_id: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct InspectUpload {
    conn_id: String,
    file_name: String,
    data_base64: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct MultiUploadItem {
    file_name: String,
    data_base64: String,
    expected_fingerprint: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct MultiUpload {
    conn_id: String,
    execution_id: String,
    files: Vec<MultiUploadItem>,
    #[serde(default)]
    continue_on_error: bool,
    #[serde(default)]
    selected_tables: Option<Vec<String>>,
    #[serde(default)]
    operation_id: Option<String>,
}

pub async fn handle(
    st: &AppState,
    owner_id: i64,
    user_dir: PathBuf,
    execute: bool,
    args: Value,
) -> Result<Value, InvokeError> {
    let upload: Upload = serde_json::from_value(args)
        .map_err(|_| "Invalid SQL file upload request (server paths are not accepted)")?;
    if upload.file_name.len() > 1024 {
        return Err("SQL file name is too long".into());
    }
    if upload.data_base64.len() > (MAX_WEB_SQL_BYTES + 2) / 3 * 4 {
        return Err("Browser SQL files are limited to 8 MiB".into());
    }
    if execute {
        st.conns
            .assert_write_allowed(&upload.conn_id, "run SQL file", None)
            .await?;
    }
    let driver = st
        .conns
        .get(&upload.conn_id)
        .await
        .ok_or_else(InvokeError::not_found)?;
    // Only a successfully registered job may proceed to decoding or I/O.
    let guard = if execute {
        let exec_id = upload.execution_id.as_deref().ok_or("executionId required")?;
        Some(st.sql_files.register(&upload.conn_id, exec_id)?)
    } else {
        None
    };
    if execute && !is_valid_sha256_hex(upload.expected_fingerprint.as_deref()) {
        return Err("Preview the uploaded SQL file before execution".into());
    }
    let bytes = STANDARD
        .decode(&upload.data_base64)
        .map_err(|_| "Invalid SQL upload encoding")?;
    if bytes.len() > MAX_WEB_SQL_BYTES {
        return Err("Browser SQL files are limited to 8 MiB".into());
    }
    let name = sanitize_file_name(&upload.file_name);
    let sink: Arc<dyn EventSink> =
        Arc::new(OwnedWsEventSink::new(st.ws.clone(), owner_id.to_string()));
    let state_clone = st.clone();

    // Dropping the HTTP response must not drop an in-flight write future. The task
    // retains the cancellation guard, input file and physical cleanup until receipt.
    tokio::spawn(async move {
        let file = tokio::task::spawn_blocking(move || {
            let mut file = tempfile::NamedTempFile::new()?;
            file.write_all(&bytes)?;
            file.flush()?;
            Ok::<_, std::io::Error>(file)
        })
        .await
        .map_err(|e| InvokeError::from(e.to_string()))?
        .map_err(|e| InvokeError::from(e.to_string()))?;

        if let Some(guard) = guard {
            let op_handle = state_clone.conns.operations().register(RegisterOperation {
                operation_id: upload.operation_id.clone(),
                kind: TaskKind::SqlFile,
                title: format!("Run SQL file {name}"),
                conn_id: Some(upload.conn_id.clone()),
                owner_id: Some(owner_id),
                history_dir: Some(user_dir.clone()),
                sink: Some(sink.clone()),
            })?;
            let bridge = CancelBridge::new(guard.token.clone(), op_handle.token());
            let req = SqlFileRequest {
                execution_id: upload.execution_id.unwrap(),
                conn_id: upload.conn_id.clone(),
                file_path: file.path().to_string_lossy().into(),
                continue_on_error: upload.continue_on_error,
                expected_fingerprint: upload.expected_fingerprint,
                selected_tables: upload.selected_tables.clone(),
                operation_id: Some(op_handle.operation_id().to_string()),
            };
            let prep_opts = web_prepare_options(upload.selected_tables);
            let mut receipt = execute_sql_file_with_options(
                driver,
                &req,
                &prep_opts,
                Some(&name),
                bridge.token.clone(),
                |progress| {
                    if progress.total > 0 {
                        op_handle.report_progress(
                            progress.phase.as_deref().unwrap_or("executing"),
                            (progress.success_count + progress.failure_count) as u64,
                            Some(progress.total as u64),
                            progress.bytes_read,
                        );
                    }
                    if let Ok(payload) = serde_json::to_value(progress) {
                        sink.emit("db://sql-file-progress", payload);
                    }
                },
            )
            .await;

            if let Some(ref log_csv) = receipt.failure_log {
                if let Some((tok, url)) = issue_text_download_token(
                    &state_clone,
                    owner_id,
                    &upload.conn_id,
                    &user_dir,
                    "sql-file-failures.csv",
                    "text/csv; charset=utf-8",
                    log_csv,
                ) {
                    receipt.failure_log_download_token = Some(tok);
                    receipt.failure_log_download_url = Some(url);
                }
            }

            match receipt.status {
                SqlFileStatus::Done => {
                    op_handle.complete(
                        receipt.success_count as u64,
                        Some(receipt.total as u64),
                        receipt.bytes_read,
                        Some(name),
                        receipt.failure_log_download_token.clone(),
                        receipt.failure_log_download_url.clone(),
                    );
                }
                SqlFileStatus::Cancelled => {
                    op_handle.cancel_and_finish(
                        Some("executing".into()),
                        receipt.success_count as u64,
                        Some(receipt.total as u64),
                    );
                }
                _ => {
                    op_handle.fail(
                        Some("executing".into()),
                        receipt.success_count as u64,
                        Some(receipt.total as u64),
                        receipt
                            .error
                            .clone()
                            .unwrap_or_else(|| "SQL file execution failed".into()),
                    );
                }
            }
            drop(bridge);
            serde_json::to_value(receipt).map_err(|e| InvokeError::from(e.to_string()))
        } else {
            let prep_opts = web_prepare_options(None);
            let mut preview = prepare_sql_file_with_options(
                file.path(),
                driver.db_type(),
                &prep_opts,
                &CancellationToken::new(),
                |_| {},
            )
            .await?
            .preview;
            preview.file_name = name;
            serde_json::to_value(preview).map_err(|e| InvokeError::from(e.to_string()))
        }
    })
    .await
    .map_err(|e| InvokeError::from(e.to_string()))?
}

/// Web handler for `db_inspect_sql_file_tables_bytes` (`allow_includes: false`).
pub async fn handle_inspect_tables(st: &AppState, args: Value) -> Result<Value, InvokeError> {
    let upload: InspectUpload = serde_json::from_value(args)
        .map_err(|_| "Invalid SQL file inspect request (server paths are not accepted)")?;
    if upload.file_name.len() > 1024 {
        return Err("SQL file name is too long".into());
    }
    if upload.data_base64.len() > (MAX_WEB_SQL_BYTES + 2) / 3 * 4 {
        return Err("Browser SQL files are limited to 8 MiB".into());
    }
    let driver = st
        .conns
        .get(&upload.conn_id)
        .await
        .ok_or_else(InvokeError::not_found)?;
    let bytes = STANDARD
        .decode(&upload.data_base64)
        .map_err(|_| "Invalid SQL upload encoding")?;
    if bytes.len() > MAX_WEB_SQL_BYTES {
        return Err("Browser SQL files are limited to 8 MiB".into());
    }
    let name = sanitize_file_name(&upload.file_name);
    let file = tokio::task::spawn_blocking(move || {
        let mut f = tempfile::NamedTempFile::new()?;
        f.write_all(&bytes)?;
        f.flush()?;
        Ok::<_, std::io::Error>(f)
    })
    .await
    .map_err(|e| InvokeError::from(e.to_string()))?
    .map_err(|e| InvokeError::from(e.to_string()))?;

    let inspection = inspect_sql_file_tables(
        file.path(),
        Some(&name),
        driver.db_type(),
        &web_prepare_options(None),
        &CancellationToken::new(),
    )
    .await?;
    serde_json::to_value(inspection).map_err(|e| InvokeError::from(e.to_string()))
}

/// Web handler for `db_run_sql_files_bytes` (sequential multi-file execution with
/// `allow_includes: false`, aggregate 8 MiB plaintext budget, and owner-bound failure log download).
pub async fn handle_multi(
    st: &AppState,
    owner_id: i64,
    user_dir: PathBuf,
    args: Value,
) -> Result<Value, InvokeError> {
    let upload: MultiUpload = serde_json::from_value(args)
        .map_err(|_| "Invalid multi-file SQL upload request (server paths are not accepted)")?;
    if upload.files.is_empty() {
        return Err("At least one SQL file is required".into());
    }
    if upload.files.len() > MAX_WEB_SQL_BATCH_FILES {
        return Err(format!(
            "At most {MAX_WEB_SQL_BATCH_FILES} SQL files are allowed per browser batch"
        )
        .into());
    }
    st.conns
        .assert_write_allowed(&upload.conn_id, "run SQL files", None)
        .await?;
    let driver = st
        .conns
        .get(&upload.conn_id)
        .await
        .ok_or_else(InvokeError::not_found)?;

    let mut total_decoded_bytes = 0usize;
    let mut decoded_files: Vec<(String, Vec<u8>, String)> = Vec::with_capacity(upload.files.len());
    for item in &upload.files {
        if item.file_name.len() > 1024 {
            return Err("SQL file name is too long".into());
        }
        if !is_valid_sha256_hex(Some(item.expected_fingerprint.as_str())) {
            return Err("Preview every uploaded SQL file before execution".into());
        }
        if item.data_base64.len() > (MAX_WEB_SQL_BYTES + 2) / 3 * 4 {
            return Err("Browser SQL files are limited to 8 MiB".into());
        }
        let bytes = STANDARD
            .decode(&item.data_base64)
            .map_err(|_| "Invalid SQL upload encoding")?;
        total_decoded_bytes = total_decoded_bytes.saturating_add(bytes.len());
        if total_decoded_bytes > MAX_WEB_SQL_BYTES {
            return Err("Browser SQL files are limited to 8 MiB total".into());
        }
        decoded_files.push((
            sanitize_file_name(&item.file_name),
            bytes,
            item.expected_fingerprint.clone(),
        ));
    }

    let guard = st.sql_files.register(&upload.conn_id, &upload.execution_id)?;
    let sink: Arc<dyn EventSink> =
        Arc::new(OwnedWsEventSink::new(st.ws.clone(), owner_id.to_string()));
    let state_clone = st.clone();

    tokio::spawn(async move {
        let mut temp_files = Vec::with_capacity(decoded_files.len());
        let mut display_names = Vec::with_capacity(decoded_files.len());
        let mut batch_items = Vec::with_capacity(decoded_files.len());

        let written = tokio::task::spawn_blocking(move || {
            let mut out = Vec::with_capacity(decoded_files.len());
            for (name, bytes, fp) in decoded_files {
                let mut f = tempfile::NamedTempFile::new()?;
                f.write_all(&bytes)?;
                f.flush()?;
                out.push((name, f, fp));
            }
            Ok::<_, std::io::Error>(out)
        })
        .await
        .map_err(|e| InvokeError::from(e.to_string()))?
        .map_err(|e| InvokeError::from(e.to_string()))?;

        for (name, tmp, fp) in written {
            batch_items.push(SqlFileBatchItem {
                file_path: tmp.path().to_string_lossy().into(),
                expected_fingerprint: Some(fp),
            });
            display_names.push(name);
            temp_files.push(tmp);
        }

        let op_handle = state_clone.conns.operations().register(RegisterOperation {
            operation_id: upload.operation_id.clone(),
            kind: TaskKind::SqlFile,
            title: format!("Run {} SQL file(s)", batch_items.len()),
            conn_id: Some(upload.conn_id.clone()),
            owner_id: Some(owner_id),
            history_dir: Some(user_dir.clone()),
            sink: Some(sink.clone()),
        })?;
        let bridge = CancelBridge::new(guard.token.clone(), op_handle.token());
        let req = SqlFilesRequest {
            execution_id: upload.execution_id,
            conn_id: upload.conn_id.clone(),
            files: batch_items,
            continue_on_error: upload.continue_on_error,
            selected_tables: upload.selected_tables.clone(),
            operation_id: Some(op_handle.operation_id().to_string()),
        };
        let prep_opts = web_prepare_options(upload.selected_tables);
        let mut receipt = execute_sql_files_with_options(
            driver,
            &req,
            Some(&display_names),
            &prep_opts,
            bridge.token.clone(),
            |progress| {
                if progress.total > 0 {
                    op_handle.report_progress(
                        progress.phase.as_deref().unwrap_or("executing"),
                        (progress.success_count + progress.failure_count) as u64,
                        Some(progress.total as u64),
                        progress.bytes_read,
                    );
                }
                if let Ok(payload) = serde_json::to_value(progress) {
                    sink.emit("db://sql-file-progress", payload);
                }
            },
        )
        .await;

        if let Some(ref log_csv) = receipt.failure_log {
            if let Some((tok, url)) = issue_text_download_token(
                &state_clone,
                owner_id,
                &upload.conn_id,
                &user_dir,
                "sql-batch-failures.csv",
                "text/csv; charset=utf-8",
                log_csv,
            ) {
                receipt.failure_log_download_token = Some(tok);
                receipt.failure_log_download_url = Some(url);
            }
        }

        match receipt.status {
            SqlFileStatus::Done => {
                op_handle.complete(
                    receipt.success_count as u64,
                    Some(receipt.total_statements as u64),
                    None,
                    Some(format!("{} files", receipt.total_files)),
                    receipt.failure_log_download_token.clone(),
                    receipt.failure_log_download_url.clone(),
                );
            }
            SqlFileStatus::Cancelled => {
                op_handle.cancel_and_finish(
                    Some("executing".into()),
                    receipt.success_count as u64,
                    Some(receipt.total_statements as u64),
                );
            }
            _ => {
                op_handle.fail(
                    Some("executing".into()),
                    receipt.success_count as u64,
                    Some(receipt.total_statements as u64),
                    receipt
                        .error
                        .clone()
                        .unwrap_or_else(|| "SQL file batch execution failed".into()),
                );
            }
        }

        drop(bridge);
        drop(temp_files);
        serde_json::to_value(receipt).map_err(|e| InvokeError::from(e.to_string()))
    })
    .await
    .map_err(|e| InvokeError::from(e.to_string()))?
}
