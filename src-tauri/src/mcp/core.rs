//! Shared MCP core — transport- and identity-agnostic.
//!
//! The tools, [`tools_list`] and [`call_tool`] live here ONCE; both heads call in:
//!   * desktop (Tauri) — `super` (`mcp/mod.rs`) hand-rolled HTTP+SSE,
//!   * server (axum)   — `crate::server_mcp` (P3a-3).
//!
//! The JSON-RPC envelope (initialize/ping/tools/list/tools/call) and ALL logging stay
//! per-head (transport-specific); only the tool bodies are shared — same split as
//! `tunnel_open_core`. Identity is injected via [`McpTargets`]: it resolves a name|id to
//! a live id ONLY within the caller's visible set, so a crafted id can't reach outside it.
//! Desktop's visible set = the frontend-synced registry (single user); server's = the
//! calling user's OWNED resources.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use serde::Serialize;
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

use crate::db::{DatabaseType, DbError};
use crate::db::driver::Driver;
use crate::db::manager::ConnManager;
use crate::db::table_import::{ImportColumnMapping, ImportSqlBatch, ParsedImportFile};
use crate::events::EventSink;
use crate::ssh::exec::{
    build_shell_command, DEFAULT_MAX_OUTPUT_BYTES, HARD_MAX_OUTPUT_BYTES, MIN_MAX_OUTPUT_BYTES,
    STDIN_MAX_BYTES,
};
use crate::ssh::jobs::{
    parse_cursor, CancelSignal, McpJobManager, StartAttachedRequest, DEFAULT_EXEC_WAIT_MS,
    DEFAULT_POLL_WAIT_MS, MAX_WAIT_MS,
};
use crate::ssh::manager::{SessionHealth, SessionManager};

const INSERT_ROWS_MAX_ROWS: usize = 50_000;
const INSERT_ROWS_MAX_BATCH_SIZE: usize = 5_000;

// ---- identity / visible-set abstraction ----

/// Calling principal identity for job ownership and tenant isolation.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum McpOwner {
    Desktop,
    User(i64),
}

/// Whether MCP tools are permitted to access local host filesystem paths (`upload_file` / `download_file`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocalFsPolicy {
    /// Desktop mode: allow local filesystem paths (single-user desktop).
    Unrestricted,
    /// Server mode: completely disable MCP access to the server host filesystem.
    Disabled,
}

/// A DB connection visible to the calling identity.
pub struct ConnEntry {
    pub conn_id: String,
    pub name: String,
    pub db_type: String,
}

/// An SSH host visible to the calling identity.
pub struct HostEntry {
    pub session_id: String,
    pub name: String,
    pub host: String,
}

/// Identity / visible-set abstraction. Resolves a name|id to its live id, but ONLY within
/// the caller's visible set, so a crafted id can't reach outside it. Desktop impl = the
/// frontend-synced registry (single user); server impl = the calling user's OWNED resources.
pub trait McpTargets: Send + Sync {
    fn list_connections(&self) -> Vec<ConnEntry>;
    /// name|connId -> connId, ONLY if inside the visible set (else None).
    fn resolve_db(&self, key: &str) -> Option<String>;
    fn list_hosts(&self) -> Vec<HostEntry>;
    /// name|sessionId -> sessionId. key=None|""|"default" -> sole visible host, else
    /// Err("no active SSH host connections") / Err("multiple hosts active; specify connectionName").
    fn resolve_host(&self, key: Option<&str>) -> Result<String, String>;

    fn owner(&self) -> McpOwner {
        McpOwner::Desktop
    }

    fn local_fs_policy(&self) -> LocalFsPolicy {
        LocalFsPolicy::Unrestricted
    }

    fn host_visible(&self, session_id: &str) -> bool {
        self.list_hosts().iter().any(|h| h.session_id == session_id)
    }
}

/// Per-call context passed by both Desktop and Server transport heads into [`call_tool_with_ctx`].
pub struct McpCallContext<'a> {
    pub targets: &'a dyn McpTargets,
    pub conns: &'a ConnManager,
    pub sessions: &'a SessionManager,
    pub jobs: &'a McpJobManager,
    pub progress: &'a Arc<dyn EventSink>,
    pub progress_detail: Option<Arc<StdMutex<Option<String>>>>,
    /// Derived from `explicit_cancelled.child_token()`: fires on HTTP/SSE disconnect OR explicit cancel.
    /// Aborts non-job tools and pre-registration opens; NEVER kills an already-registered background job.
    pub request_aborted: CancellationToken,
    /// Fires ONLY on JSON-RPC `notifications/cancelled`, server shutdown, or token revocation.
    /// Terminates an `execute_command` job only if `jobId` has not yet been returned and `waitMs > 0`.
    pub explicit_cancelled: CancellationToken,
}

// ---- tool catalog ----

/// The full tool catalog (Desktop defaults: includes `upload_file`/`download_file`).
pub fn tools_list() -> Value {
    tools_list_for(LocalFsPolicy::Unrestricted)
}

/// The tool catalog advertised over `tools/list`, filtered by [`LocalFsPolicy`].
/// Server mode passes [`LocalFsPolicy::Disabled`] so local-path host tools are neither
/// advertised nor callable.
pub fn tools_list_for(policy: LocalFsPolicy) -> Value {
    let mut tools = vec![
        json!({
            "name": "list_connections",
            "description": "List only the database connections currently active in Catio (name, engine, id). For SSH hosts, call list_hosts instead.",
            "annotations": { "readOnlyHint": true, "destructiveHint": false },
            "inputSchema": { "type": "object", "properties": {} }
        }),
        json!({
            "name": "list_schemas",
            "description": "List databases/schemas available on a connected database. Use the `connection` arg (call list_connections first to get a valid name/id).",
            "annotations": { "readOnlyHint": true, "destructiveHint": false },
            "inputSchema": {
                "type": "object",
                "properties": { "connection": { "type": "string", "description": "Connection name or id" } },
                "required": ["connection"]
            }
        }),
        json!({
            "name": "list_tables",
            "description": "List tables and views in a connected database. Use the `connection` arg (call list_connections first); optionally pass a `schema` (defaults to the first).",
            "annotations": { "readOnlyHint": true, "destructiveHint": false },
            "inputSchema": {
                "type": "object",
                "properties": {
                    "connection": { "type": "string", "description": "Connection name or id" },
                    "schema": { "type": "string", "description": "Schema name (optional)" }
                },
                "required": ["connection"]
            }
        }),
        json!({
            "name": "get_ddl",
            "description": "Get the DDL / structure of a table or view (columns, types, keys, indexes, foreign keys; or the view source). Use the `connection` arg (call list_connections first). SQL engines only; not supported on MongoDB / Redis / Elasticsearch.",
            "annotations": { "readOnlyHint": true, "destructiveHint": false },
            "inputSchema": {
                "type": "object",
                "properties": {
                    "connection": { "type": "string", "description": "Connection name or id" },
                    "table": { "type": "string", "description": "Table or view name" },
                    "schema": { "type": "string", "description": "Schema name (optional)" }
                },
                "required": ["connection", "table"]
            }
        }),
        json!({
            "name": "query_sql",
            "description": "Execute a read query (SELECT/SHOW/…) and return rows. Use the `connection` arg (call list_connections first). `maxRows` defaults to 200. SQL engines only; not supported on MongoDB / Redis / Elasticsearch.",
            "annotations": { "readOnlyHint": true, "destructiveHint": false },
            "inputSchema": {
                "type": "object",
                "properties": {
                    "connection": { "type": "string", "description": "Connection name or id" },
                    "sql": { "type": "string", "description": "Read SQL to execute" },
                    "maxRows": { "type": "number", "description": "Row cap (default 200)" }
                },
                "required": ["connection", "sql"]
            }
        }),
        json!({
            "name": "insert_sql",
            "description": "Execute an INSERT statement. Returns rows affected. Use the `connection` arg (call list_connections first). SQL engines only; not supported on MongoDB / Redis / Elasticsearch.",
            "annotations": { "readOnlyHint": false, "destructiveHint": true },
            "inputSchema": {
                "type": "object",
                "properties": {
                    "connection": { "type": "string", "description": "Connection name or id" },
                    "sql": { "type": "string", "description": "INSERT statement" }
                },
                "required": ["connection", "sql"]
            }
        }),
        json!({
            "name": "insert_rows",
            "description": "Bulk insert structured rows into one table. Catio generates dialect-correct multi-value INSERT statements and executes them in batches. Use this instead of many single-row insert_sql calls. SQL engines only; not supported on MongoDB / Redis / Elasticsearch.",
            "annotations": { "readOnlyHint": false, "destructiveHint": true },
            "inputSchema": {
                "type": "object",
                "properties": {
                    "connection": { "type": "string", "description": "Connection name or id" },
                    "schema": { "type": "string", "description": "Schema name (optional; ignored by engines without schema namespaces)" },
                    "table": { "type": "string", "description": "Target table name" },
                    "columns": {
                        "type": "array",
                        "description": "Target columns in insert order",
                        "items": { "type": "string" }
                    },
                    "rows": {
                        "type": "array",
                        "description": "Rows to insert. Each row may be an array aligned to columns, or an object keyed by column name.",
                        "items": { "type": ["array", "object"] }
                    },
                    "batchSize": {
                        "type": "number",
                        "description": "Rows per generated INSERT statement (default 500, max 5000)"
                    }
                },
                "required": ["connection", "table", "columns", "rows"]
            }
        }),
        json!({
            "name": "update_sql",
            "description": "Execute an UPDATE statement. Returns rows affected. Use the `connection` arg (call list_connections first). SQL engines only; not supported on MongoDB / Redis / Elasticsearch.",
            "annotations": { "readOnlyHint": false, "destructiveHint": true },
            "inputSchema": {
                "type": "object",
                "properties": {
                    "connection": { "type": "string", "description": "Connection name or id" },
                    "sql": { "type": "string", "description": "UPDATE statement" }
                },
                "required": ["connection", "sql"]
            }
        }),
        json!({
            "name": "delete_sql",
            "description": "Execute a DELETE statement. Returns rows affected. Use the `connection` arg (call list_connections first). SQL engines only; not supported on MongoDB / Redis / Elasticsearch.",
            "annotations": { "readOnlyHint": false, "destructiveHint": true },
            "inputSchema": {
                "type": "object",
                "properties": {
                    "connection": { "type": "string", "description": "Connection name or id" },
                    "sql": { "type": "string", "description": "DELETE statement" }
                },
                "required": ["connection", "sql"]
            }
        }),
        json!({
            "name": "list_hosts",
            "description": "List the SSH host connections currently active in Catio (name, host, session id, status, activeJobs). Call again before a host operation to see connections opened or closed since the previous call.",
            "annotations": { "readOnlyHint": true, "destructiveHint": false },
            "inputSchema": { "type": "object", "properties": {} }
        }),
        json!({
            "name": "execute_command",
            "description": "Execute a command on a connected SSH host and return structured JSON output. Short commands complete synchronously within waitMs (default 20000ms); longer commands return status=\"running\" with a jobId so you can call poll_command for incremental output or cancel_command to stop them without hitting client/proxy timeouts.",
            "annotations": { "readOnlyHint": false, "destructiveHint": true },
            "inputSchema": {
                "type": "object",
                "properties": {
                    "cmdString": { "type": "string", "description": "Command to execute" },
                    "directory": { "type": "string", "description": "Working directory for command execution (optional; supports ~ expansion on POSIX)" },
                    "connectionName": { "type": "string", "description": "SSH connection name (optional; defaults to the only active host)" },
                    "timeout": { "type": "number", "description": "Positive command timeout in milliseconds (optional; no timeout by default)" },
                    "waitMs": { "type": "number", "description": "Max sync wait in milliseconds before returning status=\"running\" with a jobId (default 20000, range 0..=50000; 0 starts in background immediately)" },
                    "stdin": { "type": "string", "description": "Optional UTF-8 input piped to command stdin (max 1 MiB)" },
                    "env": {
                        "type": "object",
                        "description": "Optional POSIX environment variables (max 64 entries, 64 KiB total)",
                        "additionalProperties": { "type": "string" }
                    },
                    "maxBytes": { "type": "number", "description": "Maximum bytes returned in this call (default 65536, range 512..=262144)" },
                    "detach": { "type": "boolean", "description": "Run in detached remote POSIX session that survives SSH disconnects (default false; cannot be combined with stdin)" }
                },
                "required": ["cmdString"]
            }
        }),
        json!({
            "name": "poll_command",
            "description": "Fetch incremental stdout/stderr and current status for a running or recently completed execute_command job. Omit cursor to automatically continue from the server-tracked cursor. Pass connectionName to resume a detached job after SSH reconnect.",
            "annotations": { "readOnlyHint": true, "destructiveHint": false },
            "inputSchema": {
                "type": "object",
                "properties": {
                    "jobId": { "type": "string", "description": "Job ID returned by execute_command" },
                    "waitMs": { "type": "number", "description": "Long-poll wait in milliseconds for new output or completion (default 15000, range 0..=50000)" },
                    "cursor": { "type": "string", "description": "Optional opaque cursor from a previous response (omit to auto-advance; pass \"0:0\" to replay from buffered start)" },
                    "maxBytes": { "type": "number", "description": "Maximum bytes returned across stdout+stderr (default 65536, range 512..=262144)" },
                    "connectionName": { "type": "string", "description": "Optional SSH connection name/id override to resume polling a detached job on a reconnected session to the same host and user" }
                },
                "required": ["jobId"]
            }
        }),
        json!({
            "name": "cancel_command",
            "description": "Send a termination signal (TERM/INT/KILL/HUP) to a running execute_command job and report whether exit was confirmed by the remote host.",
            "annotations": { "readOnlyHint": false, "destructiveHint": true },
            "inputSchema": {
                "type": "object",
                "properties": {
                    "jobId": { "type": "string", "description": "Job ID returned by execute_command" },
                    "signal": { "type": "string", "description": "Signal name: TERM (default), INT, KILL, or HUP" },
                    "force": { "type": "boolean", "description": "Escalate to SIGKILL if process does not exit after initial signal (default true)" },
                    "connectionName": { "type": "string", "description": "Optional SSH connection name/id override to cancel a detached job after reconnect" }
                },
                "required": ["jobId"]
            }
        }),
        json!({
            "name": "list_commands",
            "description": "List running and recently completed execute_command jobs owned by the current caller.",
            "annotations": { "readOnlyHint": true, "destructiveHint": false },
            "inputSchema": {
                "type": "object",
                "properties": {
                    "connectionName": { "type": "string", "description": "Optional SSH connection name/id filter" },
                    "includeCompleted": { "type": "boolean", "description": "Include recently completed jobs (default true)" }
                }
            }
        }),
        json!({
            "name": "read_remote_file",
            "description": "Read a UTF-8 text file on a connected SSH host with optional line range (1-based startLine/endLine) and byte cap. Rejects directories, special files, and binary files.",
            "annotations": { "readOnlyHint": true, "destructiveHint": false },
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Remote file path" },
                    "connectionName": { "type": "string", "description": "SSH connection name (optional; defaults to the only active host)" },
                    "startLine": { "type": "number", "description": "Optional 1-based starting line number" },
                    "endLine": { "type": "number", "description": "Optional 1-based inclusive ending line number (>= startLine)" },
                    "maxBytes": { "type": "number", "description": "Maximum bytes to return (default 65536, range 512..=524288)" }
                },
                "required": ["path"]
            }
        }),
        json!({
            "name": "edit_remote_file",
            "description": "Atomically find-and-replace exact UTF-8 text in a remote file (<=2 MiB) with automatic (mtime, size) optimistic locking, symlink preservation, and mode inheritance.",
            "annotations": { "readOnlyHint": false, "destructiveHint": true },
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Remote file path" },
                    "oldText": { "type": "string", "description": "Exact non-empty text to find" },
                    "newText": { "type": "string", "description": "Replacement text" },
                    "expectedMtime": { "type": "number", "description": "Optional expected Unix mtime seconds for optimistic concurrency check" },
                    "replaceAll": { "type": "boolean", "description": "Replace all occurrences instead of requiring a unique match (default false)" },
                    "connectionName": { "type": "string", "description": "SSH connection name (optional)" }
                },
                "required": ["path", "oldText", "newText"]
            }
        }),
        json!({
            "name": "write_remote_file",
            "description": "Atomically create or overwrite a UTF-8 text file (<=512 KiB) on a connected SSH host with 0600 staging, optional mode/expectedMtime/createParents, and symlink preservation.",
            "annotations": { "readOnlyHint": false, "destructiveHint": true },
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Remote file path" },
                    "content": { "type": "string", "description": "UTF-8 text content (max 512 KiB)" },
                    "connectionName": { "type": "string", "description": "SSH connection name (optional)" },
                    "expectedMtime": { "type": "number", "description": "Optional expected Unix mtime seconds (fails with conflict if file changed or vanished)" },
                    "mode": { "type": ["string", "number"], "description": "Optional Unix permissions, e.g. '0644' or 420 (defaults to existing mode or 0600)" },
                    "createParents": { "type": "boolean", "description": "Create missing parent directories via mkdir -p (default false)" }
                },
                "required": ["path", "content"]
            }
        }),
        json!({
            "name": "list_directory",
            "description": "List files and subdirectories in a remote directory on a connected SSH host (sorted dirs-first, bounded by limit).",
            "annotations": { "readOnlyHint": true, "destructiveHint": false },
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Remote directory path" },
                    "connectionName": { "type": "string", "description": "SSH connection name (optional)" },
                    "limit": { "type": "number", "description": "Maximum entries to return (default 200, range 1..=1000)" }
                },
                "required": ["path"]
            }
        }),
    ];

    if policy == LocalFsPolicy::Unrestricted {
        tools.push(json!({
            "name": "upload_file",
            "description": "Upload a local file to a connected SSH host (atomic temp+rename when supported). Use the `connectionName` arg (call list_hosts first).",
            "annotations": { "readOnlyHint": false, "destructiveHint": true },
            "inputSchema": {
                "type": "object",
                "properties": {
                    "localPath": { "type": "string", "description": "Local path" },
                    "remotePath": { "type": "string", "description": "Remote path" },
                    "connectionName": { "type": "string", "description": "SSH connection name (optional)" }
                },
                "required": ["localPath", "remotePath"]
            }
        }));
        tools.push(json!({
            "name": "download_file",
            "description": "Download a file from a connected SSH host safely to a local path. Use the `connectionName` arg (call list_hosts first).",
            "annotations": { "readOnlyHint": true, "destructiveHint": false },
            "inputSchema": {
                "type": "object",
                "properties": {
                    "remotePath": { "type": "string", "description": "Remote path" },
                    "localPath": { "type": "string", "description": "Local path" },
                    "connectionName": { "type": "string", "description": "SSH connection name (optional)" }
                },
                "required": ["remotePath", "localPath"]
            }
        }));
    }

    Value::Array(tools)
}

/// Run one tool by name. Parameterized over the visible set ([`McpTargets`]), the live
/// managers, and a byte-progress sink (SFTP only) — so the SAME 12 implementations serve
/// both heads. `progress` is the existing transport-agnostic [`EventSink`]: desktop passes
/// a `TauriSink`, server (P3a) passes a no-op.
pub async fn call_tool(
    targets: &dyn McpTargets,
    conns: &ConnManager,
    sessions: &SessionManager,
    progress: &Arc<dyn EventSink>,
    name: &str,
    args: &Value,
) -> Result<String, String> {
    call_tool_cancellable(targets, conns, sessions, progress, name, args, None).await
}

pub async fn call_tool_cancellable(
    targets: &dyn McpTargets,
    conns: &ConnManager,
    sessions: &SessionManager,
    progress: &Arc<dyn EventSink>,
    name: &str,
    args: &Value,
    cancel: Option<Arc<AtomicBool>>,
) -> Result<String, String> {
    let explicit_cancelled = CancellationToken::new();
    let request_aborted = explicit_cancelled.child_token();
    let bridge = cancel.map(|flag| {
        let tok = explicit_cancelled.clone();
        let done = Arc::new(AtomicBool::new(false));
        let done_bg = done.clone();
        tokio::spawn(async move {
            while !done_bg.load(Ordering::Relaxed) {
                if flag.load(Ordering::Relaxed) {
                    tok.cancel();
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        });
        done
    });
    let jobs = McpJobManager::default();
    let ctx = McpCallContext {
        targets,
        conns,
        sessions,
        jobs: &jobs,
        progress,
        progress_detail: None,
        request_aborted,
        explicit_cancelled,
    };
    let res = call_tool_with_ctx(&ctx, name, args).await;
    if let Some(done) = bridge {
        done.store(true, Ordering::Relaxed);
    }
    res
}

/// Primary MCP tool dispatcher shared by Desktop and Server heads.
pub async fn call_tool_with_ctx(
    ctx: &McpCallContext<'_>,
    name: &str,
    args: &Value,
) -> Result<String, String> {
    match name {
        // ---- database ----
        "list_connections" => Ok(tool_list_connections(ctx.targets)),
        "list_schemas" => tool_list_schemas(ctx.targets, ctx.conns, args).await,
        "list_tables" => tool_list_tables(ctx.targets, ctx.conns, args).await,
        "get_ddl" => tool_get_ddl(ctx.targets, ctx.conns, args).await,
        "query_sql" => tool_query_sql(ctx.targets, ctx.conns, args).await,
        "insert_sql" => tool_write_sql(ctx.targets, ctx.conns, args, "INSERT").await,
        "insert_rows" => tool_insert_rows(ctx.targets, ctx.conns, args).await,
        "update_sql" => tool_write_sql(ctx.targets, ctx.conns, args, "UPDATE").await,
        "delete_sql" => tool_write_sql(ctx.targets, ctx.conns, args, "DELETE").await,
        // ---- host ----
        "list_hosts" => Ok(tool_list_hosts(ctx.targets, ctx.sessions, ctx.jobs)),
        "execute_command" => tool_execute_command(ctx, args).await,
        "poll_command" => tool_poll_command(ctx, args).await,
        "cancel_command" => tool_cancel_command(ctx, args).await,
        "list_commands" => tool_list_commands(ctx, args),
        "read_remote_file" => tool_read_remote_file(ctx, args).await,
        "edit_remote_file" => tool_edit_remote_file(ctx, args).await,
        "write_remote_file" => tool_write_remote_file(ctx, args).await,
        "list_directory" => tool_list_directory(ctx, args).await,
        "upload_file" => tool_upload_file(ctx, args).await,
        "download_file" => tool_download_file(ctx, args).await,
        other => Err(format!("unknown tool: {other}")),
    }
}

// ---- database tools ----

// Renders from targets.list_connections() (the caller's visible set). No driver call.
fn tool_list_connections(targets: &dyn McpTargets) -> String {
    let arr: Vec<Value> = targets
        .list_connections()
        .iter()
        .map(|c| json!({ "name": c.name, "connId": c.conn_id, "dbType": c.db_type }))
        .collect();
    serde_json::to_string_pretty(&json!({ "connections": arr })).unwrap_or_default()
}

async fn driver_with_id_for(
    targets: &dyn McpTargets,
    conns: &ConnManager,
    conn: &str,
) -> Result<(String, Arc<dyn Driver>), String> {
    let conn_id = targets
        .resolve_db(conn)
        .ok_or_else(|| format!("connection not found: {conn}"))?;
    let drv = conns
        .get(&conn_id)
        .await
        .ok_or_else(|| format!("no active connection: {conn}"))?;
    Ok((conn_id, drv))
}

async fn driver_for(
    targets: &dyn McpTargets,
    conns: &ConnManager,
    conn: &str,
) -> Result<Arc<dyn Driver>, String> {
    Ok(driver_with_id_for(targets, conns, conn).await?.1)
}

fn conn_arg(args: &Value) -> Result<&str, String> {
    args.get("connection").and_then(Value::as_str).ok_or_else(|| "missing 'connection'".to_string())
}

async fn first_schema(driver: &Arc<dyn Driver>, args: &Value) -> Result<String, String> {
    match args.get("schema").and_then(Value::as_str) {
        Some(s) => Ok(s.to_string()),
        None => Ok(driver
            .list_schemas()
            .await
            .map_err(|e| e.to_string())?
            .into_iter()
            .next()
            .unwrap_or_default()),
    }
}

// → driver.list_schemas(). All engines (non-SQL return their database/keyspace list).
async fn tool_list_schemas(targets: &dyn McpTargets, conns: &ConnManager, args: &Value) -> Result<String, String> {
    let driver = driver_for(targets, conns, conn_arg(args)?).await?;
    let schemas = driver.list_schemas().await.map_err(|e| e.to_string())?;
    Ok(serde_json::to_string_pretty(&json!({ "schemas": schemas })).unwrap_or_default())
}

// → driver.list_tables(schema); schema defaults to the first via first_schema().
//   All engines (non-SQL return collections/indices/keyspaces).
async fn tool_list_tables(targets: &dyn McpTargets, conns: &ConnManager, args: &Value) -> Result<String, String> {
    let driver = driver_for(targets, conns, conn_arg(args)?).await?;
    let schema = first_schema(&driver, args).await?;
    let tables = driver.list_tables(&schema).await.map_err(|e| e.to_string())?;
    let arr: Vec<Value> = tables
        .iter()
        .map(|t| json!({ "name": t.name, "kind": t.kind, "rowsEstimate": t.rows_estimate }))
        .collect();
    Ok(serde_json::to_string_pretty(&json!({ "schema": schema, "tables": arr })).unwrap_or_default())
}

// → heuristic: driver.object_source(schema, table, "view") (empty string when the
//   engine has no DDL introspection, never errors), else driver.table_structure().
//   SQL engines only — MongoDB/Redis/Elasticsearch have no DDL/view concept.
async fn tool_get_ddl(targets: &dyn McpTargets, conns: &ConnManager, args: &Value) -> Result<String, String> {
    let driver = driver_for(targets, conns, conn_arg(args)?).await?;
    if is_non_sql_dml_engine(driver.db_type()) {
        return Err("get_ddl 仅支持 SQL 引擎".into());
    }
    let table = args.get("table").and_then(Value::as_str).ok_or("missing 'table'")?;
    let schema = first_schema(&driver, args).await?;
    // View-detection heuristic: a non-empty object_source(…, "view") means it's a view;
    // object_source returns "" for engines/objects without source, so stored procedures
    // and functions fall through to the table-structure branch below (known limitation).
    if let Ok(src) = driver.object_source(&schema, table, "view").await {
        if !src.trim().is_empty() {
            return Ok(serde_json::to_string_pretty(&json!({ "schema": schema, "name": table, "kind": "view", "ddl": src })).unwrap_or_default());
        }
    }
    let st = driver.table_structure(&schema, table).await.map_err(|e| e.to_string())?;
    Ok(serde_json::to_string_pretty(&json!({
        "schema": schema, "name": table, "kind": "table",
        "columns": st.columns, "indexes": st.indexes, "foreignKeys": st.fks
    })).unwrap_or_default())
}

// → driver.query(sql, maxRows) (maxRows default 200). SQL engines only —
//   guarded against MongoDB/Redis/Elasticsearch (no raw-SQL query path).
//   UNCONDITIONALLY read-only single statement (fail-closed): rejects writes, DDL,
//   writable CTEs (`WITH ... AS (DELETE/UPDATE/INSERT ...) SELECT ...`), multi-statement
//   smuggling, executable comments, and unclosed quotes regardless of connection read_only flag.
async fn tool_query_sql(targets: &dyn McpTargets, conns: &ConnManager, args: &Value) -> Result<String, String> {
    let sql = args.get("sql").and_then(Value::as_str).ok_or("missing 'sql'")?;
    let max_rows = args.get("maxRows").and_then(Value::as_u64).unwrap_or(200) as u32;
    let driver = driver_for(targets, conns, conn_arg(args)?).await?;
    if is_non_sql_dml_engine(driver.db_type()) {
        return Err("query_sql 仅支持 SQL 引擎".into());
    }
    let risk = crate::db::sql::risk::classify_sql_risk(driver.db_type(), sql);
    if risk.statement_count == 0 {
        return Err("query_sql requires a non-empty read-only SQL statement".into());
    }
    if risk.statement_count > 1 {
        return Err("query_sql only allows a single read-only SQL statement (multi-statement scripts are blocked)".into());
    }
    if !risk.is_read_only {
        return Err(format!(
            "query_sql is strictly read-only and rejected mutating or unsafe SQL: {}",
            risk.reason
        ));
    }
    let res = driver.query(sql, max_rows).await.map_err(|e| e.to_string())?;
    let cols: Vec<&str> = res.columns.iter().map(|c| c.name.as_str()).collect();
    Ok(serde_json::to_string_pretty(&json!({
        "columns": cols, "rows": res.rows, "rowsAffected": res.rows_affected, "truncated": res.truncated
    })).unwrap_or_default())
}

fn leading_sql_keyword(sql: &str) -> String {
    let bytes = sql.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i + 1 < bytes.len() && bytes[i] == b'-' && bytes[i + 1] == b'-' {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(bytes.len());
            continue;
        }
        break;
    }
    let start = i;
    while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
        i += 1;
    }
    sql[start..i].to_ascii_uppercase()
}

// insert_sql / update_sql / delete_sql → enforces single statement + leading keyword check +
// read-only gate (`assert_write_allowed` + `GuardedDriver`) + writable SQL engine check.
async fn tool_write_sql(targets: &dyn McpTargets, conns: &ConnManager, args: &Value, keyword: &str) -> Result<String, String> {
    let sql = args.get("sql").and_then(Value::as_str).ok_or("missing 'sql'")?;
    let (conn_id, driver) = driver_with_id_for(targets, conns, conn_arg(args)?).await?;
    if !driver.capabilities().writable {
        return Err("read-only engine".into());
    }
    if is_non_sql_dml_engine(driver.db_type()) {
        return Err("editing via SQL DML is not supported for this engine".into());
    }
    let stmts = crate::db::sql_file::split_sql_statements_for_database(sql, driver.db_type());
    if stmts.len() != 1 {
        return Err(format!(
            "this tool only runs a single {keyword} statement (found {} statements)",
            stmts.len()
        ));
    }
    let first = leading_sql_keyword(&stmts[0]);
    if first != keyword {
        return Err(format!("this tool only runs {keyword} statements (got '{first}')"));
    }
    conns
        .assert_write_allowed(&conn_id, &format!("MCP {keyword}"), None)
        .await
        .map_err(|e| e.to_string())?;
    let res = driver.query(&stmts[0], 0).await.map_err(|e| e.to_string())?;
    Ok(serde_json::to_string_pretty(&json!({ "rowsAffected": res.rows_affected })).unwrap_or_default())
}

fn is_non_sql_dml_engine(db: DatabaseType) -> bool {
    matches!(db, DatabaseType::Mongodb | DatabaseType::Redis | DatabaseType::Elasticsearch)
}

#[derive(Debug, Clone)]
struct InsertRowsArgs {
    schema: Option<String>,
    table: String,
    columns: Vec<String>,
    rows: Vec<Vec<Value>>,
    batch_size: usize,
}

fn string_arg<'a>(args: &'a Value, key: &str) -> Result<&'a str, String> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("missing '{key}'"))
}

fn parse_insert_rows_args(args: &Value) -> Result<InsertRowsArgs, String> {
    let table = string_arg(args, "table")?.to_string();
    let schema = args
        .get("schema")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);

    let columns_value = args.get("columns").and_then(Value::as_array).ok_or("missing 'columns'")?;
    if columns_value.is_empty() {
        return Err("'columns' must not be empty".into());
    }
    let mut columns = Vec::with_capacity(columns_value.len());
    for (idx, value) in columns_value.iter().enumerate() {
        let column = value
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| format!("columns[{idx}] must be a non-empty string"))?;
        columns.push(column.to_string());
    }

    let rows_value = args.get("rows").and_then(Value::as_array).ok_or("missing 'rows'")?;
    if rows_value.is_empty() {
        return Err("'rows' must not be empty".into());
    }
    if rows_value.len() > INSERT_ROWS_MAX_ROWS {
        return Err(format!(
            "'rows' has {} entries, over the limit {}; split the import into multiple insert_rows calls",
            rows_value.len(),
            INSERT_ROWS_MAX_ROWS
        ));
    }

    let mut rows = Vec::with_capacity(rows_value.len());
    for (row_idx, row) in rows_value.iter().enumerate() {
        match row {
            Value::Array(cells) => {
                if cells.len() != columns.len() {
                    return Err(format!(
                        "rows[{row_idx}] has {} values but columns has {}",
                        cells.len(),
                        columns.len()
                    ));
                }
                rows.push(cells.clone());
            }
            Value::Object(obj) => {
                let mut cells = Vec::with_capacity(columns.len());
                for column in &columns {
                    let value = obj
                        .get(column)
                        .ok_or_else(|| format!("rows[{row_idx}] object is missing column '{column}'"))?;
                    cells.push(value.clone());
                }
                rows.push(cells);
            }
            _ => return Err(format!("rows[{row_idx}] must be an array or object")),
        }
    }

    let batch_size = match args.get("batchSize") {
        Some(v) => {
            let n = v.as_u64().ok_or("'batchSize' must be a positive integer")?;
            if n == 0 {
                return Err("'batchSize' must be a positive integer".into());
            }
            let n = usize::try_from(n).map_err(|_| "'batchSize' is too large")?;
            n.min(INSERT_ROWS_MAX_BATCH_SIZE)
        }
        None => crate::db::table_import::DEFAULT_BATCH_SIZE,
    };

    Ok(InsertRowsArgs { schema, table, columns, rows, batch_size })
}

fn build_insert_row_batches(
    db: DatabaseType,
    has_schemas: bool,
    args: &InsertRowsArgs,
) -> Result<Vec<ImportSqlBatch>, String> {
    let data = ParsedImportFile {
        binary_cells: None,
        columns: args.columns.clone(),
        rows: args.rows.clone(),
        total_rows: args.rows.len(),
    };
    let mappings = args
        .columns
        .iter()
        .map(|column| ImportColumnMapping {
            source_column: column.clone(),
            target_column: column.clone(),
        })
        .collect::<Vec<_>>();

    crate::db::table_import::build_import_insert_batches(
        db,
        has_schemas,
        args.schema.as_deref(),
        &args.table,
        &data,
        &mappings,
        args.batch_size,
    )
}

async fn execute_insert_batches(
    driver: &Arc<dyn Driver>,
    batches: &[ImportSqlBatch],
) -> Result<(Option<u64>, bool), String> {
    if batches.len() == 1 {
        let res = driver.query(&batches[0].sql, 0).await.map_err(|e| e.to_string())?;
        return Ok((res.rows_affected, true));
    }

    let statements = batches.iter().map(|b| b.sql.clone()).collect::<Vec<_>>();
    match driver.exec_batch(&statements).await {
        Ok(n) => return Ok((Some(n), true)),
        Err(DbError::Unsupported(_)) => {
            // Fall through: not all writable SQL engines implement transactional batch
            // execution. We still support bulk insert by executing each generated
            // multi-row INSERT, and report that the fallback was non-transactional.
        }
        Err(e) => return Err(e.to_string()),
    }

    let mut affected = Some(0u64);
    for batch in batches {
        let res = driver.query(&batch.sql, 0).await.map_err(|e| e.to_string())?;
        affected = match (affected, res.rows_affected) {
            (Some(total), Some(n)) => Some(total + n),
            _ => None,
        };
    }
    Ok((affected, false))
}

// insert_rows → validate structured rows, generate dialect-correct multi-value
// INSERT batches (quote_ident + value_to_sql via table_import), then execute all
// batches inside a Driver::exec_batch transaction when the driver supports it.
async fn tool_insert_rows(targets: &dyn McpTargets, conns: &ConnManager, args: &Value) -> Result<String, String> {
    let parsed = parse_insert_rows_args(args)?;
    let (conn_id, driver) = driver_with_id_for(targets, conns, conn_arg(args)?).await?;
    if !driver.capabilities().writable {
        return Err("read-only engine".into());
    }
    if is_non_sql_dml_engine(driver.db_type()) {
        return Err("editing via SQL DML is not supported for this engine".into());
    }
    conns
        .assert_write_allowed(&conn_id, "MCP insert_rows", parsed.schema.as_deref())
        .await
        .map_err(|e| e.to_string())?;

    let db = driver.db_type();
    let has_schemas = driver.capabilities().schemas;
    let batches = build_insert_row_batches(db, has_schemas, &parsed)?;
    let rows_submitted = parsed.rows.len();
    let (rows_affected, transactional) = execute_insert_batches(&driver, &batches).await?;

    Ok(serde_json::to_string_pretty(&json!({
        "rowsSubmitted": rows_submitted,
        "batches": batches.len(),
        "rowsAffected": rows_affected,
        "transactional": transactional
    })).unwrap_or_default())
}

// ---- host tools ----

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct HostListItem {
    name: String,
    host: String,
    session_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    user: Option<String>,
    status: &'static str,
    active_jobs: usize,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct UploadToolResult {
    remote_path: String,
    bytes: u64,
    atomic: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct DownloadToolResult {
    remote_path: String,
    local_path: String,
    bytes: u64,
}

/// Renders from targets.list_hosts() enriched with lock-free O(1) health snapshots and live active job count.
/// Never calls `sessions.get()` and never locks `Mutex<Session>`.
fn tool_list_hosts(
    targets: &dyn McpTargets,
    sessions: &SessionManager,
    jobs: &McpJobManager,
) -> String {
    let owner = targets.owner();
    let arr: Vec<HostListItem> = targets
        .list_hosts()
        .into_iter()
        .map(|h| {
            let snap = sessions.session_snapshot(&h.session_id);
            let (user, status) = match snap {
                Some(s) => {
                    let st = match s.health {
                        SessionHealth::Connected => "connected",
                        SessionHealth::Reconnecting => "reconnecting",
                        SessionHealth::Disconnected => "disconnected",
                    };
                    let u = if s.user.is_empty() { None } else { Some(s.user) };
                    (u, st)
                }
                None => (None, "disconnected"),
            };
            let active_jobs = jobs.active_jobs_for_session(&owner, &h.session_id);
            HostListItem {
                name: h.name,
                host: h.host,
                session_id: h.session_id,
                user,
                status,
                active_jobs,
            }
        })
        .collect();
    serde_json::to_string_pretty(&json!({ "hosts": arr })).unwrap_or_default()
}

pub(crate) fn parse_env_arg(args: &Value) -> Result<Option<BTreeMap<String, String>>, String> {
    let Some(val) = args.get("env") else {
        return Ok(None);
    };
    if val.is_null() {
        return Ok(None);
    }
    let obj = val
        .as_object()
        .ok_or_else(|| "'env' must be an object mapping strings to strings".to_string())?;
    let mut map = BTreeMap::new();
    for (k, v) in obj {
        let s = v
            .as_str()
            .ok_or_else(|| format!("'env.{k}' must be a string"))?;
        map.insert(k.clone(), s.to_string());
    }
    Ok(Some(map))
}

pub(crate) fn parse_max_bytes_arg(args: &Value) -> Result<usize, String> {
    let Some(val) = args.get("maxBytes") else {
        return Ok(DEFAULT_MAX_OUTPUT_BYTES);
    };
    if val.is_null() {
        return Ok(DEFAULT_MAX_OUTPUT_BYTES);
    }
    let n = val
        .as_u64()
        .ok_or_else(|| "'maxBytes' must be a positive integer".to_string())?;
    let n = usize::try_from(n).map_err(|_| "'maxBytes' is out of range".to_string())?;
    if !(MIN_MAX_OUTPUT_BYTES..=HARD_MAX_OUTPUT_BYTES).contains(&n) {
        return Err(format!(
            "'maxBytes' must be between {MIN_MAX_OUTPUT_BYTES} and {HARD_MAX_OUTPUT_BYTES}"
        ));
    }
    Ok(n)
}

pub(crate) fn parse_stdin_arg(args: &Value) -> Result<Option<Vec<u8>>, String> {
    let Some(val) = args.get("stdin") else {
        return Ok(None);
    };
    if val.is_null() {
        return Ok(None);
    }
    let s = val
        .as_str()
        .ok_or_else(|| "'stdin' must be a string".to_string())?;
    if s.len() > STDIN_MAX_BYTES {
        return Err(format!("'stdin' exceeds maximum {STDIN_MAX_BYTES} bytes"));
    }
    Ok(Some(s.as_bytes().to_vec()))
}

pub(crate) fn parse_wait_ms_arg(args: &Value, default_ms: u64) -> Result<u64, String> {
    let Some(val) = args.get("waitMs") else {
        return Ok(default_ms);
    };
    if val.is_null() {
        return Ok(default_ms);
    }
    let n = val
        .as_u64()
        .ok_or_else(|| "'waitMs' must be a non-negative integer".to_string())?;
    if n > MAX_WAIT_MS {
        return Err(format!("'waitMs' must be between 0 and {MAX_WAIT_MS}"));
    }
    Ok(n)
}

/// Bridge a `CancellationToken` to the legacy `Arc<AtomicBool>` consumed by SFTP transfer functions
/// with zero polling overhead.
fn spawn_cancel_flag_bridge(token: &CancellationToken) -> (Arc<AtomicBool>, tokio::task::JoinHandle<()>) {
    let flag = Arc::new(AtomicBool::new(token.is_cancelled()));
    let f = flag.clone();
    let tok = token.clone();
    let handle = tokio::spawn(async move {
        tok.cancelled().await;
        f.store(true, Ordering::Relaxed);
    });
    (flag, handle)
}

// → ssh::jobs::McpJobManager (Attached mode): sync within waitMs, otherwise returns status="running" + jobId.
async fn tool_execute_command(ctx: &McpCallContext<'_>, args: &Value) -> Result<String, String> {
    let cmd = args
        .get("cmdString")
        .and_then(Value::as_str)
        .ok_or("missing 'cmdString'")?;
    let conn = args.get("connectionName").and_then(Value::as_str);
    let directory = args.get("directory").and_then(Value::as_str);
    let timeout_ms = args.get("timeout").and_then(Value::as_u64).filter(|ms| *ms > 0);
    let wait_ms = parse_wait_ms_arg(args, DEFAULT_EXEC_WAIT_MS)?;
    let env = parse_env_arg(args)?;
    let stdin = parse_stdin_arg(args)?;
    let max_bytes = parse_max_bytes_arg(args)?;
    let detach = args.get("detach").and_then(Value::as_bool).unwrap_or(false);

    let full = build_shell_command(cmd, directory, env.as_ref())?;
    let sid = ctx.targets.resolve_host(conn)?;

    let req = StartAttachedRequest {
        owner: ctx.targets.owner(),
        session_id: sid,
        cmd: full,
        cmd_preview_source: cmd.to_string(),
        stdin,
        timeout: timeout_ms.map(Duration::from_millis),
        wait_ms,
        max_bytes,
        progress_detail: ctx.progress_detail.clone(),
    };
    let outcome = if detach {
        ctx.jobs
            .start_detached_on_manager(ctx.sessions, req, &ctx.request_aborted)
            .await?
    } else {
        ctx.jobs
            .start_attached_on_manager(
                ctx.sessions,
                req,
                &ctx.request_aborted,
                &ctx.explicit_cancelled,
            )
            .await?
    };

    if outcome.is_error {
        Err(outcome.json)
    } else {
        Ok(outcome.json)
    }
}

async fn tool_poll_command(ctx: &McpCallContext<'_>, args: &Value) -> Result<String, String> {
    let job_id = string_arg(args, "jobId")?;
    let wait_ms = parse_wait_ms_arg(args, DEFAULT_POLL_WAIT_MS)?;
    let max_bytes = parse_max_bytes_arg(args)?;
    let cursor = match args.get("cursor").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
        Some(raw) => Some(parse_cursor(raw)?),
        None => None,
    };
    let override_sid = match args
        .get("connectionName")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(conn) => {
            let sid = ctx.targets.resolve_host(Some(conn))?;
            if !ctx.targets.host_visible(&sid) {
                return Err(format!("host not found: {conn}"));
            }
            Some(sid)
        }
        None => None,
    };
    let host_visible = |sid: &str| ctx.targets.host_visible(sid);
    ctx.jobs
        .poll_job_with_session(
            &ctx.targets.owner(),
            job_id,
            Some(ctx.sessions),
            override_sid.as_deref(),
            Some(&host_visible),
            wait_ms,
            cursor,
            max_bytes,
            ctx.progress_detail.clone(),
            &ctx.request_aborted,
        )
        .await
}

async fn tool_cancel_command(ctx: &McpCallContext<'_>, args: &Value) -> Result<String, String> {
    let job_id = string_arg(args, "jobId")?;
    let signal = CancelSignal::parse(args.get("signal").and_then(Value::as_str))?;
    let force = args.get("force").and_then(Value::as_bool).unwrap_or(true);
    let override_sid = match args
        .get("connectionName")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(conn) => {
            let sid = ctx.targets.resolve_host(Some(conn))?;
            if !ctx.targets.host_visible(&sid) {
                return Err(format!("host not found: {conn}"));
            }
            Some(sid)
        }
        None => None,
    };
    let host_visible = |sid: &str| ctx.targets.host_visible(sid);
    ctx.jobs
        .cancel_job_with_session(
            &ctx.targets.owner(),
            job_id,
            Some(ctx.sessions),
            override_sid.as_deref(),
            Some(&host_visible),
            signal,
            force,
            &ctx.request_aborted,
        )
        .await
}

fn tool_list_commands(ctx: &McpCallContext<'_>, args: &Value) -> Result<String, String> {
    let include_completed = args
        .get("includeCompleted")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let session_filter = match args
        .get("connectionName")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(name) => Some(ctx.targets.resolve_host(Some(name))?),
        None => None,
    };
    let jobs = ctx
        .jobs
        .list_jobs(&ctx.targets.owner(), session_filter.as_deref(), include_completed);
    Ok(serde_json::to_string_pretty(&json!({ "jobs": jobs })).unwrap_or_default())
}

async fn tool_read_remote_file(ctx: &McpCallContext<'_>, args: &Value) -> Result<String, String> {
    let path = args
        .get("path")
        .and_then(Value::as_str)
        .ok_or("missing 'path'")?;
    let conn = args.get("connectionName").and_then(Value::as_str);
    let start_line = match args.get("startLine") {
        None | Some(Value::Null) => None,
        Some(v) => Some(
            v.as_u64()
                .ok_or_else(|| "'startLine' must be an integer >= 1".to_string())?,
        ),
    };
    let end_line = match args.get("endLine") {
        None | Some(Value::Null) => None,
        Some(v) => Some(
            v.as_u64()
                .ok_or_else(|| "'endLine' must be an integer >= 1".to_string())?,
        ),
    };
    let max_bytes = match args.get("maxBytes") {
        None | Some(Value::Null) => crate::ssh::sftp::MCP_READ_DEFAULT_MAX_BYTES,
        Some(v) => {
            let n = v
                .as_u64()
                .ok_or_else(|| "'maxBytes' must be a positive integer".to_string())?;
            let n = usize::try_from(n).map_err(|_| "'maxBytes' is out of range".to_string())?;
            if !(crate::ssh::sftp::MCP_READ_MIN_MAX_BYTES..=crate::ssh::sftp::MCP_READ_HARD_MAX_BYTES)
                .contains(&n)
            {
                return Err(format!(
                    "'maxBytes' must be between {} and {}",
                    crate::ssh::sftp::MCP_READ_MIN_MAX_BYTES,
                    crate::ssh::sftp::MCP_READ_HARD_MAX_BYTES
                ));
            }
            n
        }
    };
    let sid = ctx.targets.resolve_host(conn)?;
    let res = crate::ssh::sftp::read_remote_file_mcp(
        ctx.sessions,
        &sid,
        path,
        start_line,
        end_line,
        max_bytes,
        &ctx.request_aborted,
    )
    .await
    .map_err(|e| e.to_string())?;
    Ok(serde_json::to_string(&res).unwrap_or_default())
}

async fn tool_edit_remote_file(ctx: &McpCallContext<'_>, args: &Value) -> Result<String, String> {
    let path = args
        .get("path")
        .and_then(Value::as_str)
        .ok_or("missing 'path'")?;
    let old_text = args
        .get("oldText")
        .and_then(Value::as_str)
        .ok_or("missing 'oldText'")?;
    let new_text = args
        .get("newText")
        .and_then(Value::as_str)
        .ok_or("missing 'newText'")?;
    let expected_mtime = match args.get("expectedMtime") {
        None | Some(Value::Null) => None,
        Some(v) => Some(
            v.as_i64()
                .ok_or_else(|| "'expectedMtime' must be an integer Unix timestamp".to_string())?,
        ),
    };
    let replace_all = args
        .get("replaceAll")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let conn = args.get("connectionName").and_then(Value::as_str);
    let sid = ctx.targets.resolve_host(conn)?;
    let res = crate::ssh::sftp::edit_remote_file_mcp(
        ctx.sessions,
        &sid,
        path,
        old_text,
        new_text,
        expected_mtime,
        replace_all,
        &ctx.request_aborted,
    )
    .await
    .map_err(|e| e.to_string())?;
    Ok(serde_json::to_string(&res).unwrap_or_default())
}

async fn tool_write_remote_file(ctx: &McpCallContext<'_>, args: &Value) -> Result<String, String> {
    let path = args
        .get("path")
        .and_then(Value::as_str)
        .ok_or("missing 'path'")?;
    let content = args
        .get("content")
        .and_then(Value::as_str)
        .ok_or("missing 'content'")?;
    let expected_mtime = match args.get("expectedMtime") {
        None | Some(Value::Null) => None,
        Some(v) => Some(
            v.as_i64()
                .ok_or_else(|| "'expectedMtime' must be an integer Unix timestamp".to_string())?,
        ),
    };
    let mode = match args.get("mode") {
        None | Some(Value::Null) => None,
        Some(v) => Some(crate::ssh::sftp::parse_remote_mode_value(v)?),
    };
    let create_parents = args
        .get("createParents")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let conn = args.get("connectionName").and_then(Value::as_str);
    let sid = ctx.targets.resolve_host(conn)?;
    let res = crate::ssh::sftp::write_remote_file_mcp(
        ctx.sessions,
        &sid,
        path,
        content,
        expected_mtime,
        mode,
        create_parents,
        &ctx.request_aborted,
    )
    .await
    .map_err(|e| e.to_string())?;
    Ok(serde_json::to_string(&res).unwrap_or_default())
}

async fn tool_list_directory(ctx: &McpCallContext<'_>, args: &Value) -> Result<String, String> {
    let path = args
        .get("path")
        .and_then(Value::as_str)
        .ok_or("missing 'path'")?;
    let limit = match args.get("limit") {
        None | Some(Value::Null) => crate::ssh::sftp::MCP_LIST_DEFAULT_LIMIT,
        Some(v) => {
            let n = v
                .as_u64()
                .ok_or_else(|| "'limit' must be a positive integer".to_string())?;
            let n = usize::try_from(n).map_err(|_| "'limit' is out of range".to_string())?;
            if !(1..=crate::ssh::sftp::MCP_LIST_HARD_LIMIT).contains(&n) {
                return Err(format!(
                    "'limit' must be between 1 and {}",
                    crate::ssh::sftp::MCP_LIST_HARD_LIMIT
                ));
            }
            n
        }
    };
    let conn = args.get("connectionName").and_then(Value::as_str);
    let sid = ctx.targets.resolve_host(conn)?;
    let res = crate::ssh::sftp::list_directory_mcp(
        ctx.sessions,
        &sid,
        path,
        limit,
        &ctx.request_aborted,
    )
    .await
    .map_err(|e| e.to_string())?;
    Ok(serde_json::to_string(&res).unwrap_or_default())
}

// → ssh::sftp::upload_blocking_with_outcome. Disabled in Server mode (`LocalFsPolicy::Disabled`).
async fn tool_upload_file(ctx: &McpCallContext<'_>, args: &Value) -> Result<String, String> {
    if ctx.targets.local_fs_policy() == LocalFsPolicy::Disabled {
        return Err(
            "upload_file is disabled in server mode for host filesystem isolation; use write_remote_file/edit_remote_file or the web SFTP UI instead."
                .into(),
        );
    }
    let local = args
        .get("localPath")
        .and_then(Value::as_str)
        .ok_or("missing 'localPath'")?;
    let remote = args
        .get("remotePath")
        .and_then(Value::as_str)
        .ok_or("missing 'remotePath'")?;
    let conn = args.get("connectionName").and_then(Value::as_str);
    let sid = ctx.targets.resolve_host(conn)?;
    let (flag, bridge) = spawn_cancel_flag_bridge(&ctx.request_aborted);
    let res = crate::ssh::sftp::upload_blocking_with_outcome(
        ctx.sessions,
        &sid,
        local,
        remote,
        ctx.progress,
        flag,
    )
    .await;
    bridge.abort();
    let out = res.map_err(|e| e.to_string())?;
    Ok(serde_json::to_string(&UploadToolResult {
        remote_path: remote.to_string(),
        bytes: out.bytes_written,
        atomic: out.atomic,
    })
    .unwrap_or_default())
}

// → ssh::sftp::download_blocking_cancellable. Disabled in Server mode (`LocalFsPolicy::Disabled`).
async fn tool_download_file(ctx: &McpCallContext<'_>, args: &Value) -> Result<String, String> {
    if ctx.targets.local_fs_policy() == LocalFsPolicy::Disabled {
        return Err(
            "download_file is disabled in server mode for host filesystem isolation; use read_remote_file or the web SFTP UI instead."
                .into(),
        );
    }
    let remote = args
        .get("remotePath")
        .and_then(Value::as_str)
        .ok_or("missing 'remotePath'")?;
    let local = args
        .get("localPath")
        .and_then(Value::as_str)
        .ok_or("missing 'localPath'")?;
    let conn = args.get("connectionName").and_then(Value::as_str);
    let sid = ctx.targets.resolve_host(conn)?;
    let (flag, bridge) = spawn_cancel_flag_bridge(&ctx.request_aborted);
    let res = crate::ssh::sftp::download_blocking_cancellable(
        ctx.sessions,
        &sid,
        remote,
        local,
        ctx.progress,
        flag,
    )
    .await;
    bridge.abort();
    let n = res.map_err(|e| e.to_string())?;
    Ok(serde_json::to_string(&DownloadToolResult {
        remote_path: remote.to_string(),
        local_path: local.to_string(),
        bytes: n,
    })
    .unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn tools_list_exposes_insert_rows() {
        let tools = tools_list();
        let names = tools
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|tool| tool.get("name").and_then(Value::as_str))
            .collect::<Vec<_>>();
        assert!(names.contains(&"insert_rows"));
    }

    #[test]
    fn connection_discovery_descriptions_distinguish_databases_from_ssh_hosts() {
        fn description<'a>(tools: &'a Value, name: &str) -> &'a str {
            tools
                .as_array()
                .unwrap()
                .iter()
                .find(|tool| tool.get("name").and_then(Value::as_str) == Some(name))
                .and_then(|tool| tool.get("description"))
                .and_then(Value::as_str)
                .unwrap()
        }
        let tools = tools_list();
        assert!(description(&tools, "list_connections").contains("only the database"));
        assert!(description(&tools, "list_connections").contains("list_hosts"));
        assert!(description(&tools, "list_hosts").contains("opened or closed"));
    }

    #[test]
    fn execute_command_has_no_default_timeout() {
        let tools = tools_list();
        let execute = tools
            .as_array()
            .unwrap()
            .iter()
            .find(|tool| tool.get("name").and_then(Value::as_str) == Some("execute_command"))
            .expect("execute_command tool");
        let description = execute["inputSchema"]["properties"]["timeout"]["description"]
            .as_str()
            .unwrap();
        assert!(description.contains("no timeout by default"), "{description}");
    }

    #[test]
    fn insert_rows_rejects_array_row_width_mismatch() {
        let args = json!({
            "connection": "c",
            "table": "prices",
            "columns": ["day", "price"],
            "rows": [["2026-07-01"]]
        });
        let err = parse_insert_rows_args(&args).unwrap_err();
        assert!(err.contains("rows[0] has 1 values but columns has 2"));
    }

    #[test]
    fn insert_rows_parses_object_rows_in_column_order() {
        let args = json!({
            "connection": "c",
            "table": "prices",
            "columns": ["day", "price"],
            "rows": [
                { "price": 10.5, "day": "2026-07-01" }
            ]
        });
        let parsed = parse_insert_rows_args(&args).unwrap();
        assert_eq!(parsed.rows, vec![vec![json!("2026-07-01"), json!(10.5)]]);
    }

    #[test]
    fn insert_rows_builds_quoted_multi_value_batches() {
        let args = parse_insert_rows_args(&json!({
            "connection": "c",
            "schema": "public",
            "table": "daily prices",
            "columns": ["trade_day", "close\"price"],
            "rows": [
                ["2026-07-01", 10.5],
                ["2026-07-02", null],
                ["2026-07-03", "O'Brien"]
            ],
            "batchSize": 2
        })).unwrap();

        let batches = build_insert_row_batches(DatabaseType::Postgres, true, &args).unwrap();
        assert_eq!(batches.len(), 2);
        assert_eq!(batches[0].row_count, 2);
        assert_eq!(
            batches[0].sql,
            r#"INSERT INTO "public"."daily prices" ("trade_day", "close""price") VALUES ('2026-07-01', 10.5), ('2026-07-02', NULL);"#
        );
        assert_eq!(
            batches[1].sql,
            r#"INSERT INTO "public"."daily prices" ("trade_day", "close""price") VALUES ('2026-07-03', 'O''Brien');"#
        );
    }

    #[test]
    fn tools_list_for_disabled_policy_hides_local_fs_tools_and_includes_annotations() {
        let desktop = tools_list_for(LocalFsPolicy::Unrestricted);
        let server = tools_list_for(LocalFsPolicy::Disabled);
        fn names(v: &Value) -> Vec<&str> {
            v.as_array()
                .unwrap()
                .iter()
                .filter_map(|t| t.get("name").and_then(Value::as_str))
                .collect()
        }
        let d_names = names(&desktop);
        let s_names = names(&server);
        assert!(d_names.contains(&"upload_file"));
        assert!(d_names.contains(&"download_file"));
        assert!(!s_names.contains(&"upload_file"));
        assert!(!s_names.contains(&"download_file"));

        for tool in desktop.as_array().unwrap() {
            assert!(
                tool.get("annotations").and_then(Value::as_object).is_some(),
                "tool {:?} missing MCP annotations",
                tool.get("name")
            );
        }
    }

    #[test]
    fn tools_list_includes_m2_async_job_tools() {
        let tools = tools_list();
        let names: Vec<&str> = tools
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|t| t.get("name").and_then(Value::as_str))
            .collect();
        for expected in [
            "execute_command",
            "poll_command",
            "cancel_command",
            "list_commands",
            "read_remote_file",
            "edit_remote_file",
            "write_remote_file",
            "list_directory",
        ] {
            assert!(names.contains(&expected), "missing tool: {expected}");
        }
    }

    #[test]
    fn job_response_envelope_places_status_first_and_omits_defaults() {
        let env = crate::ssh::jobs::JobResponseEnvelope {
            status: "completed",
            job_id: None,
            action_required: None,
            mode: None,
            process_group_isolated: None,
            exit_code: Some(0),
            exit_signal: None,
            killed_confirmed: None,
            elapsed_ms: None,
            duration_ms: Some(15),
            stdout: "hello\n".into(),
            stderr: String::new(),
            stdout_dropped_bytes: 0,
            stderr_dropped_bytes: 0,
            has_more: false,
            cursor: None,
            next_cursor: None,
            error: None,
            hint: None,
        };
        let s = serde_json::to_string(&env).unwrap();
        assert!(s.starts_with(r#"{"status":"completed""#), "got: {s}");
        assert!(!s.contains("stderr"));
        assert!(!s.contains("hasMore"));
        assert!(!s.contains("jobId"));
    }

    #[test]
    fn parses_and_validates_execute_command_optional_args() {
        assert_eq!(parse_max_bytes_arg(&json!({})).unwrap(), DEFAULT_MAX_OUTPUT_BYTES);
        assert!(parse_max_bytes_arg(&json!({ "maxBytes": 100 })).is_err());
        assert!(parse_max_bytes_arg(&json!({ "maxBytes": 999_999 })).is_err());
        assert_eq!(parse_max_bytes_arg(&json!({ "maxBytes": 4096 })).unwrap(), 4096);

        assert!(parse_env_arg(&json!({ "env": { "A": 123 } })).is_err());
        assert_eq!(
            parse_env_arg(&json!({ "env": { "FOO": "bar" } }))
                .unwrap()
                .unwrap()
                .get("FOO")
                .map(String::as_str),
            Some("bar")
        );

        let oversized = "x".repeat(STDIN_MAX_BYTES + 1);
        assert!(parse_stdin_arg(&json!({ "stdin": oversized })).is_err());
    }

    struct DisabledPolicyTargets;
    impl McpTargets for DisabledPolicyTargets {
        fn list_connections(&self) -> Vec<ConnEntry> { vec![] }
        fn resolve_db(&self, _key: &str) -> Option<String> { None }
        fn list_hosts(&self) -> Vec<HostEntry> { vec![] }
        fn resolve_host(&self, _key: Option<&str>) -> Result<String, String> {
            Ok("ssh-1".into())
        }
        fn local_fs_policy(&self) -> LocalFsPolicy {
            LocalFsPolicy::Disabled
        }
    }

    struct DummySink;
    impl EventSink for DummySink {
        fn emit(&self, _topic: &str, _payload: Value) {}
    }

    #[tokio::test]
    async fn disabled_local_fs_policy_rejects_upload_and_download() {
        let targets = DisabledPolicyTargets;
        let conns = ConnManager::default();
        let sessions = SessionManager::default();
        let sink: Arc<dyn EventSink> = Arc::new(DummySink);

        let up_err = call_tool(
            &targets,
            &conns,
            &sessions,
            &sink,
            "upload_file",
            &json!({ "localPath": "/etc/passwd", "remotePath": "/tmp/x" }),
        )
        .await
        .unwrap_err();
        assert!(up_err.contains("disabled"), "{up_err}");

        let dn_err = call_tool(
            &targets,
            &conns,
            &sessions,
            &sink,
            "download_file",
            &json!({ "remotePath": "/etc/hostname", "localPath": "/tmp/x" }),
        )
        .await
        .unwrap_err();
        assert!(dn_err.contains("disabled"), "{dn_err}");
    }
}
