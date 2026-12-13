use crate::db::{DbError, ids::IdGen};
use crate::db::driver::{self, ConnectArgs, Driver, EditRequest, TableInfo, TableStructure, ErRelation};
use crate::db::manager::ConnManager;
use crate::db::result::QueryResult;
use crate::db::capabilities::Capabilities;

use crate::db::query_explain_sql;
use crate::db::db_admin_sql::{
    self, DatabaseObjectType, DropObjectSqlOptions, DropTableChildObjectSqlOptions,
    DuplicateTableStructureSqlOptions, RenameObjectSqlOptions, TableAdminSqlOptions,
    TableChildObjectType,
};
use crate::db::object_source_sql::{
    self, EditableObjectSourceSqlInput, ObjectSourceKind,
};
use crate::db::history::{self, HistoryEntry, SnippetEntry};
use serde::Serialize;
use std::path::PathBuf;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

static CONN_IDS: IdGen = IdGen::new("conn");
static HISTORY_IDS: IdGen = IdGen::new("hist");
static SNIPPET_IDS: IdGen = IdGen::new("snip");

/// Resolve (and create) the app data dir — mirrors `ssh_trust_host`.
fn app_data_dir(app: &tauri::AppHandle) -> Result<PathBuf, DbError> {
    use tauri::Manager;
    let dir = app.path().app_data_dir().map_err(|e| DbError::Io(e.to_string()))?;
    std::fs::create_dir_all(&dir).map_err(|e| DbError::Io(e.to_string()))?;
    Ok(dir)
}

/// Seconds since the Unix epoch as a string — best-effort `when` timestamp.
fn now_stamp() -> String {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs().to_string())
        .unwrap_or_default()
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ConnectResult {
    pub conn_id: String,
    pub version: String,
    pub capabilities: Capabilities,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ConnectionTestInfoEntry {
    pub key: String,
    pub value: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ConnectionTestInfo {
    pub version: String,
    pub latency_ms: u64,
    pub db_type: crate::db::DatabaseType,
    pub capabilities: Capabilities,
    pub read_only: bool,
    pub is_production: bool,
    pub tls_active: bool,
    pub mtls_configured: bool,
    pub server_info: Vec<ConnectionTestInfoEntry>,
}

/// Execute optional user-configured `init_script` right after connecting.
/// When the connection is read-only protected (`read_only` or matching `production_databases`),
/// every statement/command is strictly validated BEFORE executing ANY statement:
/// - Non-SQL engines (Redis/MongoDB/Elasticsearch): strictly read-only commands only.
/// - SQL engines: only safe session-configuration statements (`SET`, `USE`, read-only `PRAGMA`,
///   pure `SELECT`). Any DML/DDL/mutating PRAGMA immediately fails with `DbError::ReadOnlyBlocked`
///   and executes nothing.
pub async fn run_init_script(drv: &dyn Driver, args: &ConnectArgs) -> Result<(), DbError> {
    let Some(script) = args
        .init_script
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return Ok(());
    };
    let safety_cfg = crate::db::safety::ConnectionSafetyConfig::from_connect_args(args);
    let safety = crate::db::safety::ConnectionSafetyState::new("init_script".into(), safety_cfg);
    let is_protected = safety.is_read_only_effective(None);

    if matches!(
        drv.db_type(),
        crate::db::DatabaseType::Redis
            | crate::db::DatabaseType::Mongodb
            | crate::db::DatabaseType::Elasticsearch
    ) {
        if is_protected {
            if drv.db_type() == crate::db::DatabaseType::Redis {
                for line in script.lines().map(str::trim).filter(|l| !l.is_empty()) {
                    safety.assert_operation_allowed(drv.db_type(), line, None)?;
                }
            } else {
                safety.assert_operation_allowed(drv.db_type(), script, None)?;
            }
        }
        drv.query(script, 0).await?;
        return Ok(());
    }

    let dialect = crate::db::sql::types::SqlDialect::from_database_type(
        drv.db_type(),
        args.driver_profile.as_deref(),
    );
    let options = crate::db::sql::types::SqlParsingOptions::for_dialect(dialect);
    let mut splitter = crate::db::sql::splitter::SqlStatementSplitter::with_options(options);
    let mut stmts = splitter.push_chunk(script);
    let (tail, unclosed) = splitter.finish_with_status();
    stmts.extend(tail);

    if is_protected {
        if unclosed {
            return Err(DbError::ReadOnlyBlocked {
                conn_id: "init_script".into(),
                reason: "unclosed SQL literal or comment in init_script".into(),
            });
        }
        if stmts.is_empty() {
            let check = crate::db::sql::risk::classify_sql_risk_for_dialect(dialect, script);
            if !check.is_read_only {
                return Err(DbError::ReadOnlyBlocked {
                    conn_id: "init_script".into(),
                    reason: check.reason,
                });
            }
        }
        // Validate EVERY statement upfront before executing ANY statement.
        for stmt in &stmts {
            let trimmed = stmt.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Err(reason) =
                crate::db::sql::risk::validate_read_only_init_statement(dialect, trimmed)
            {
                return Err(DbError::ReadOnlyBlocked {
                    conn_id: "init_script".into(),
                    reason,
                });
            }
        }
    }

    for stmt in stmts {
        if !stmt.trim().is_empty() {
            drv.query(&stmt, 0).await?;
        }
    }
    Ok(())
}

#[tauri::command]
pub async fn db_connect(
    args: ConnectArgs,
    mgr: tauri::State<'_, ConnManager>,
    app: tauri::AppHandle,
) -> Result<ConnectResult, DbError> {
    let kh_dir = app_data_dir(&app)?;
    let drv: std::sync::Arc<dyn driver::Driver> =
        std::sync::Arc::new(driver::connect_managed(&args, Some(kh_dir.as_path())).await?);
    let version = drv.test().await?;
    if let Err(err) = run_init_script(drv.as_ref(), &args).await {
        drv.close();
        drop(drv);
        return Err(err);
    }
    let caps = drv.capabilities();
    let id = CONN_IDS.next();
    let sink: std::sync::Arc<dyn crate::events::EventSink> =
        std::sync::Arc::new(crate::events::TauriSink(app));
    mgr.insert_from_args(id.clone(), drv, &args, Some(sink)).await;
    Ok(ConnectResult { conn_id: id, version, capabilities: caps })
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TestConnResult {
    pub version: String,
    pub latency_ms: u64,
}

/// Transport-agnostic core for `db_test_connection` (used by Desktop, Web Server, scan, and tests).
/// Any ephemeral SSH/proxy tunnel opened for the test is dropped and yielded before returning.
pub async fn db_test_connection_core(
    args: ConnectArgs,
    known_hosts_dir: Option<&std::path::Path>,
) -> Result<TestConnResult, DbError> {
    let started = Instant::now();
    let drv = driver::connect_managed(&args, known_hosts_dir).await?;
    let version = drv.test().await?;
    let latency_ms = started.elapsed().as_millis() as u64;
    drv.close();
    drop(drv);
    tokio::task::yield_now().await;
    Ok(TestConnResult { version, latency_ms })
}

/// Ephemeral connectivity test: build a driver, run `test()` (returns the server
/// version string), and report the round-trip latency. The driver (and any temporary
/// tunnel) is dropped immediately before returning — it is NOT inserted into ConnManager.
#[tauri::command]
pub async fn db_test_connection(
    args: ConnectArgs,
    app: tauri::AppHandle,
) -> Result<TestConnResult, DbError> {
    let kh_dir = app_data_dir(&app)?;
    db_test_connection_core(args, Some(kh_dir.as_path())).await
}

/// Ephemeral transport test (`db_test_transport`): validates SSH tunnel / SOCKS5 / HTTP CONNECT
/// reachability to `target_host:target_port`, enforcing `known_hosts` TOFU for SSH tunnels and
/// releasing any ephemeral local port before returning.
#[tauri::command]
pub async fn db_test_transport(
    transport: crate::db::transport::DbTransportConfig,
    target_host: String,
    target_port: u16,
    app: tauri::AppHandle,
) -> Result<crate::db::transport::TransportTestResult, DbError> {
    let kh_dir = app_data_dir(&app)?;
    crate::db::transport::test_transport(&transport, &target_host, target_port, Some(kh_dir.as_path())).await
}

/// Transport-agnostic core for `db_test_connection_info` (rich diagnostics, drops ephemeral driver).
pub async fn db_test_connection_info_core(
    args: ConnectArgs,
    known_hosts_dir: Option<&std::path::Path>,
) -> Result<ConnectionTestInfo, DbError> {
    let started = Instant::now();
    let drv = driver::connect_managed(&args, known_hosts_dir).await?;
    let version = drv.test().await?;
    let latency_ms = started.elapsed().as_millis() as u64;
    let capabilities = drv.capabilities();
    let mut server_info = vec![
        ConnectionTestInfoEntry { key: "version".into(), value: version.clone() },
        ConnectionTestInfoEntry { key: "engine".into(), value: format!("{:?}", args.db_type) },
    ];
    if let Ok(Some(ns)) = drv.default_namespace().await {
        server_info.push(ConnectionTestInfoEntry { key: "defaultNamespace".into(), value: ns });
    }
    let tls_active = args.ssl
        || args
            .ssl_mode
            .as_deref()
            .is_some_and(|m| !matches!(m.trim().to_ascii_lowercase().as_str(), "" | "disable" | "disabled"));
    let mtls_configured = args.has_client_mtls();
    drv.close();
    drop(drv);
    tokio::task::yield_now().await;
    Ok(ConnectionTestInfo {
        version,
        latency_ms,
        db_type: args.db_type,
        capabilities,
        read_only: args.read_only,
        is_production: args.is_production,
        tls_active,
        mtls_configured,
        server_info,
    })
}

#[tauri::command]
pub async fn db_test_connection_info(
    args: ConnectArgs,
    app: tauri::AppHandle,
) -> Result<ConnectionTestInfo, DbError> {
    let kh_dir = app_data_dir(&app)?;
    db_test_connection_info_core(args, Some(kh_dir.as_path())).await
}

#[tauri::command]
pub async fn db_unlock_writes(
    conn_id: String,
    duration_secs: u64,
    reason: Option<String>,
    password: Option<String>,
    mgr: tauri::State<'_, ConnManager>,
) -> Result<crate::db::safety::WriteUnlockState, DbError> {
    mgr.unlock_writes_with_password(&conn_id, duration_secs, reason, password)
        .await
}

#[tauri::command]
pub async fn db_lock_writes(
    conn_id: String,
    mgr: tauri::State<'_, ConnManager>,
) -> Result<crate::db::safety::WriteUnlockState, DbError> {
    mgr.lock_writes(&conn_id).await
}

#[tauri::command]
pub async fn db_write_unlock_state(
    conn_id: String,
    mgr: tauri::State<'_, ConnManager>,
) -> Result<crate::db::safety::WriteUnlockState, DbError> {
    mgr.write_unlock_state(&conn_id).await
}

#[tauri::command]
pub async fn db_connection_parameters(
    conn_id: String,
    mgr: tauri::State<'_, ConnManager>,
) -> Result<crate::db::safety::ConnectionParametersInfo, DbError> {
    mgr.connection_parameters(&conn_id).await
}

/// Transport-agnostic core for changing an expired database password.
/// Never logs or persists old or new credentials.
pub async fn db_change_expired_password_core(
    args: ConnectArgs,
    new_password: String,
    known_hosts_dir: Option<&std::path::Path>,
) -> Result<String, DbError> {
    use crate::db::dialect::quote_ident;
    use crate::db::DatabaseType as DT;

    if new_password.is_empty() {
        return Err(DbError::QueryFailed("New password must not be empty".into()));
    }
    if !matches!(args.db_type, DT::Postgres | DT::Mysql | DT::Sqlserver | DT::Jdbc) {
        return Err(DbError::Unsupported(
            "Expired password rotation is not supported for this engine".into(),
        ));
    }
    let escaped_pw = new_password.replace('\'', "''");
    let sql = match args.db_type {
        DT::Postgres => {
            if args.user.trim().is_empty() {
                return Err(DbError::QueryFailed("Username is required to change password".into()));
            }
            format!("ALTER USER {} WITH PASSWORD '{escaped_pw}'", quote_ident(DT::Postgres, &args.user))
        }
        DT::Mysql => format!("ALTER USER USER() IDENTIFIED BY '{escaped_pw}'"),
        DT::Sqlserver => {
            if args.user.trim().is_empty() {
                return Err(DbError::QueryFailed("Login name is required to change password".into()));
            }
            format!("ALTER LOGIN {} WITH PASSWORD = '{escaped_pw}'", quote_ident(DT::Sqlserver, &args.user))
        }
        DT::Jdbc => {
            if args.user.trim().is_empty() {
                return Err(DbError::QueryFailed("Username is required to change password".into()));
            }
            format!("ALTER USER {} IDENTIFIED BY \"{escaped_pw}\"", quote_ident(DT::Jdbc, &args.user))
        }
        _ => unreachable!(),
    };

    let drv = driver::connect_managed(&args, known_hosts_dir).await?;
    let res = drv.query(&sql, 0).await;
    drv.close();
    drop(drv);
    tokio::task::yield_now().await;
    res?;
    Ok("Password updated".into())
}

#[tauri::command]
pub async fn db_change_expired_password(
    args: ConnectArgs,
    new_password: String,
    app: tauri::AppHandle,
) -> Result<String, DbError> {
    let kh_dir = app_data_dir(&app)?;
    db_change_expired_password_core(args, new_password, Some(kh_dir.as_path())).await
}

#[tauri::command]
pub async fn db_disconnect(conn_id: String, mgr: tauri::State<'_, ConnManager>, state: tauri::State<'_, crate::db::SqlFileState>)
    -> Result<(), DbError> {
    state.cancel_connection(&conn_id);
    if mgr.remove(&conn_id).await { Ok(()) } else { Err(DbError::NotFound(conn_id)) }
}

#[tauri::command]
pub async fn db_query(conn_id: String, sql: String, max_rows: Option<u32>, default_namespace: Option<String>,
    conn_name: Option<String>, engine: Option<String>, profile_id: Option<String>, execution_id: Option<String>, timeout_ms: Option<u64>, query_session_id: Option<String>,
    mgr: tauri::State<'_, ConnManager>, app: tauri::AppHandle) -> Result<QueryResult, DbError> {
    let started = Instant::now();
    let activity_kind = history::classify_activity_kind(&sql).to_string();
    let query_res = mgr
        .query_in_session(
            &conn_id,
            &sql,
            max_rows.unwrap_or(1000),
            default_namespace.as_deref(),
            execution_id.as_deref(),
            timeout_ms,
            query_session_id.as_deref(),
        )
        .await;
    let dur = format!("{}ms", started.elapsed().as_millis());
    match query_res {
        Ok(mut result) => {
            mgr.externalize_large_values(
                &conn_id,
                None,
                &mut result,
                crate::db::large_value::DEFAULT_LARGE_VALUE_THRESHOLD,
            );
            // Best-effort: record a history entry on success. Never fail the query if
            // history persistence has a problem.
            if let Ok(dir) = app_data_dir(&app) {
                let entry = HistoryEntry {
                    id: HISTORY_IDS.next(),
                    kind: "sql".into(),
                    target: conn_id,
                    text: sql,
                    when: now_stamp(),
                    dur,
                    name: conn_name,
                    engine,
                    profile_id,
                    success: true,
                    affected_rows: result.rows_affected,
                    error: None,
                    activity_kind,
                    rollback_sql: None,
                };
                let list = history::append_capped(history::load_history(&dir), entry, history::MAX_HISTORY);
                let _ = history::save_history(&dir, &list);
            }
            Ok(result)
        }
        Err(err) => {
            if let Ok(dir) = app_data_dir(&app) {
                let entry = HistoryEntry {
                    id: HISTORY_IDS.next(),
                    kind: "sql".into(),
                    target: conn_id,
                    text: sql,
                    when: now_stamp(),
                    dur,
                    name: conn_name,
                    engine,
                    profile_id,
                    success: false,
                    affected_rows: None,
                    error: Some(err.to_string()),
                    activity_kind,
                    rollback_sql: None,
                };
                let list = history::append_capped(history::load_history(&dir), entry, history::MAX_HISTORY);
                let _ = history::save_history(&dir, &list);
            }
            Err(err)
        }
    }
}

pub(crate) fn split_query_core(db: crate::db::DatabaseType, sql: &str) -> Result<Vec<String>, DbError> {
    if matches!(db, crate::db::DatabaseType::Redis | crate::db::DatabaseType::Mongodb | crate::db::DatabaseType::Elasticsearch) {
        return Err(DbError::Unsupported("SQL statement splitting requires a SQL engine".into()));
    }
    if sql.len() > 8 * 1024 * 1024 { return Err(DbError::Unsupported("Query editor scripts are limited to 8 MiB".into())); }
    let statements = crate::db::sql_file::split_sql_statements_for_database(sql, db);
    if statements.len() > 100 { return Err(DbError::Unsupported("Query editor scripts are limited to 100 statements; use SQL file execution for larger scripts".into())); }
    Ok(statements)
}

#[tauri::command]
pub async fn db_split_query(conn_id: String, sql: String, mgr: tauri::State<'_, ConnManager>) -> Result<Vec<String>, DbError> {
    let driver = mgr.get(&conn_id).await.ok_or(DbError::NotFound(conn_id))?;
    split_query_core(driver.db_type(), &sql)
}

/// Request cancellation of one execution; the db_query response confirms termination.
#[tauri::command]
pub async fn db_cancel_query(conn_id: String, execution_id: String, query_session_id: Option<String>, mgr: tauri::State<'_, ConnManager>) -> Result<(), DbError> {
    mgr.cancel_query_in_session(&conn_id, &execution_id, query_session_id.as_deref()).await
}

#[tauri::command]
pub async fn db_open_query_session(conn_id:String,mgr:tauri::State<'_,ConnManager>)->Result<crate::db::query_session::QuerySessionInfo,DbError>{
    mgr.open_query_session(&conn_id).await
}
#[tauri::command]
pub async fn db_close_query_session(conn_id:String,query_session_id:String,mgr:tauri::State<'_,ConnManager>)->Result<(),DbError>{
    mgr.close_query_session(&conn_id,&query_session_id).await
}
#[tauri::command]
pub async fn db_query_session_status(conn_id:String,query_session_id:String,mgr:tauri::State<'_,ConnManager>)->Result<crate::db::query_session::QuerySessionInfo,DbError>{
    mgr.query_session_status(&conn_id,&query_session_id).await
}
#[tauri::command]
pub async fn db_query_session_ping(conn_id:String,query_session_id:String,mgr:tauri::State<'_,ConnManager>)->Result<(),DbError>{
    mgr.touch_query_session(&conn_id,&query_session_id).await
}
#[tauri::command]
pub async fn db_query_session_transaction(conn_id:String,query_session_id:String,action:crate::db::query_session::TransactionAction,
    mgr:tauri::State<'_,ConnManager>)->Result<crate::db::query_session::QuerySessionInfo,DbError>{
    mgr.query_session_transaction(&conn_id,&query_session_id,action).await
}

/// Read persisted execution history (most-recent first) with optional filter.
#[tauri::command]
pub async fn db_history(
    filter: Option<history::HistoryFilter>,
    app: tauri::AppHandle,
) -> Result<Vec<HistoryEntry>, DbError> {
    let dir = app_data_dir(&app)?;
    let list = history::load_history(&dir);
    Ok(match filter {
        Some(f) => history::filter_history(&list, &f),
        None => list,
    })
}

/// Clear the persisted DB query history (writes an empty list).
#[tauri::command]
pub async fn db_clear_history(app: tauri::AppHandle) -> Result<(), DbError> {
    let dir = app_data_dir(&app)?;
    history::save_history(&dir, &[]).map_err(|e| DbError::Io(e.to_string()))
}

/// Delete a single persisted DB history entry by id (no-op if not found).
#[tauri::command]
pub async fn db_delete_history(id: String, app: tauri::AppHandle) -> Result<(), DbError> {
    let dir = app_data_dir(&app)?;
    let list: Vec<HistoryEntry> = history::load_history(&dir)
        .into_iter()
        .filter(|h| h.id != id)
        .collect();
    history::save_history(&dir, &list).map_err(|e| DbError::Io(e.to_string()))
}

/// Delete all persisted DB history entries belonging to a saved profile — invoked
/// when the connection profile itself is deleted, so its history doesn't linger.
#[tauri::command]
pub async fn db_delete_history_for_profile(profile_id: String, app: tauri::AppHandle) -> Result<(), DbError> {
    let dir = app_data_dir(&app)?;
    let list: Vec<HistoryEntry> = history::load_history(&dir)
        .into_iter()
        .filter(|h| h.profile_id.as_deref() != Some(profile_id.as_str()))
        .collect();
    history::save_history(&dir, &list).map_err(|e| DbError::Io(e.to_string()))
}

/// Read saved SQL snippets.
#[tauri::command]
pub async fn db_snippets(app: tauri::AppHandle) -> Result<Vec<SnippetEntry>, DbError> {
    let dir = app_data_dir(&app)?;
    Ok(history::load_snippets(&dir))
}

/// Append (or update by id) a saved snippet, then persist.
#[tauri::command]
pub async fn db_save_snippet(snippet: SnippetEntry, app: tauri::AppHandle) -> Result<(), DbError> {
    let dir = app_data_dir(&app)?;
    let mut list = history::load_snippets(&dir);
    let mut snippet = snippet;
    if snippet.id.is_empty() {
        snippet.id = SNIPPET_IDS.next();
    }
    match list.iter_mut().find(|s| s.id == snippet.id) {
        Some(existing) => *existing = snippet,
        None => list.push(snippet),
    }
    history::save_snippets(&dir, &list).map_err(|e| DbError::Io(e.to_string()))
}

#[tauri::command]
pub async fn db_schema_catalog(conn_id:String,mgr:tauri::State<'_,ConnManager>)->Result<crate::db::metadata::NamespaceCatalog,DbError>{
    let driver=mgr.get(&conn_id).await.ok_or(DbError::NotFound(conn_id))?;
    crate::db::metadata::catalog(driver.as_ref()).await
}
#[tauri::command]
pub async fn db_schema_namespace(conn_id:String,schema:String,mgr:tauri::State<'_,ConnManager>)->Result<crate::db::metadata::NamespaceObjects,DbError>{
    let driver=mgr.get(&conn_id).await.ok_or(DbError::NotFound(conn_id))?;
    crate::db::metadata::namespace(driver.as_ref(),&schema).await
}
#[tauri::command]
pub async fn db_search_objects(conn_id:String,pattern:String,limit:Option<usize>,execution_id:String,mgr:tauri::State<'_,ConnManager>)->Result<crate::db::metadata::ObjectSearch,DbError>{
    mgr.search_metadata(&conn_id,&pattern,limit.unwrap_or(200),&execution_id).await
}
#[tauri::command]
pub async fn db_cancel_metadata(conn_id:String,execution_id:String,mgr:tauri::State<'_,ConnManager>)->Result<(),DbError>{
    mgr.cancel_metadata(&conn_id,&execution_id).await
}

#[tauri::command]
pub async fn db_schema(conn_id: String, mgr: tauri::State<'_, ConnManager>)
    -> Result<Vec<(String, Vec<TableInfo>)>, DbError> {
    let drv = mgr.get(&conn_id).await.ok_or(DbError::NotFound(conn_id))?;
    let mut out = Vec::new();
    // 单个 schema 的表枚举失败不应拖垮整棵库结构树：达梦/Oracle 等会把系统
    // schema（SYS/SYSDBA…）一并列出，其中某个 list_tables 抛错时跳过它即可（该
    // schema 表为空），否则整个 db_schema 报错、前端回落 mock，"默认库/Schema"
    // 下拉会因 schemaOptions 退化为 1 项而消失。
    for s in drv.list_schemas().await? {
        let tables = drv.list_tables(&s).await.unwrap_or_default();
        out.push((s, tables));
    }
    Ok(out)
}

#[tauri::command]
pub async fn db_table_structure(conn_id: String, schema: String, table: String,
    mgr: tauri::State<'_, ConnManager>) -> Result<TableStructure, DbError> {
    let drv = mgr.get(&conn_id).await.ok_or(DbError::NotFound(conn_id))?;
    drv.table_structure(&schema, &table).await
}

/// Source/DDL of a view, function, or procedure. `kind` is one of
/// "view" | "function" | "procedure". Best-effort: engines without DDL
/// introspection return "" (the UI shows a "no definition" state).
#[tauri::command]
pub async fn db_object_source(conn_id: String, schema: String, name: String, kind: String,
    mgr: tauri::State<'_, ConnManager>) -> Result<String, DbError> {
    let drv = mgr.get(&conn_id).await.ok_or(DbError::NotFound(conn_id))?;
    drv.object_source(&schema, &name, &kind).await
}

/// Bounded completion metadata with explicit truncation and per-table errors.
#[tauri::command]
pub async fn db_column_catalog(conn_id: String, schema: String,
    mgr: tauri::State<'_, ConnManager>) -> Result<crate::db::metadata::ColumnCatalog, DbError> {
    let driver = mgr.get(&conn_id).await.ok_or(DbError::NotFound(conn_id))?;
    crate::db::metadata::columns(driver.as_ref(), &schema).await
}

/// Bulk column names for autocomplete: for each table in `schema`, its column
/// names. Reuses the driver's default `schema_columns` (best-effort, capped).
#[tauri::command]
pub async fn db_schema_columns(conn_id: String, schema: String,
    mgr: tauri::State<'_, ConnManager>) -> Result<Vec<(String, Vec<String>)>, DbError> {
    let drv = mgr.get(&conn_id).await.ok_or(DbError::NotFound(conn_id))?;
    drv.schema_columns(&schema).await
}

/// List stored functions/procedures in a schema, for the schema browser's
/// "Functions" section. Best-effort: engines without routine support return [].
#[tauri::command]
pub async fn db_schema_functions(conn_id: String, schema: String,
    mgr: tauri::State<'_, ConnManager>) -> Result<Vec<String>, DbError> {
    let drv = mgr.get(&conn_id).await.ok_or(DbError::NotFound(conn_id))?;
    drv.list_functions(&schema).await
}

/// Keyspace overview (DBSIZE + sampled type distribution) for KV engines (Redis),
/// shown in the structure panel in place of a table structure.
#[tauri::command]
pub async fn db_keyspace_info(conn_id: String, schema: String,
    mgr: tauri::State<'_, ConnManager>) -> Result<crate::db::driver::KeyspaceInfo, DbError> {
    let drv = mgr.get(&conn_id).await.ok_or(DbError::NotFound(conn_id))?;
    drv.keyspace_info(&schema).await
}

/// 对 Redis key 执行一次原生类型编辑(string/hash/list/set/zset 的增删改 + TTL)。
/// 把前端的 RedisEdit 翻译成命令 argv(build_confirmed_edit_argv,已单测),拼成可被
/// 统一 query() 路径无损解析的命令串(argv_to_command_string,已单测)后执行。仅 Redis
/// 引擎放行,其余引擎拒绝。`confirm` 是不可逆操作(DEL 整个 key)的确认门禁:未确认时
/// 拒绝执行(照 dbx 的 Confirm 档保护意图,前端再叠加确认弹窗)。返回受影响计数 ——
/// 经 rows_affected_from_result 从结果标量解析整数(HSET/SADD/DEL 等返回计数),
/// 无计数语义(SET 返回 OK / GET 返回值)时返回 0。
#[tauri::command]
pub async fn db_redis_edit(conn_id: String, edit: crate::db::drivers::redis_command::RedisEdit,
    confirm: Option<bool>, mgr: tauri::State<'_, ConnManager>) -> Result<u64, DbError> {
    use crate::db::drivers::redis_command::{argv_to_command_string, build_confirmed_edit_argv, rows_affected_from_result};
    mgr.assert_write_allowed(&conn_id, "redis edit", None).await?;
    let drv = mgr.get(&conn_id).await.ok_or_else(|| DbError::NotFound(conn_id.clone()))?;
    if drv.db_type() != crate::db::DatabaseType::Redis {
        return Err(DbError::Unsupported("db_redis_edit 仅支持 Redis 引擎".into()));
    }
    let argv = build_confirmed_edit_argv(&edit, confirm.unwrap_or(false)).map_err(DbError::QueryFailed)?;
    let cmd = argv_to_command_string(&argv);
    let r = drv.query(&cmd, 0).await?;
    Ok(rows_affected_from_result(&r).unwrap_or(0))
}

#[tauri::command]
pub async fn db_er_model(conn_id: String, schema: String,
    mgr: tauri::State<'_, ConnManager>) -> Result<Vec<ErRelation>, DbError> {
    let drv = mgr.get(&conn_id).await.ok_or(DbError::NotFound(conn_id))?;
    drv.er_relations(&schema).await
}

/// Translate an EditRequest into a SQL string, with guards against degenerate inputs.
/// `pub(crate)` so the web-server head (`server.rs`) reuses the identical preview/apply
/// gating instead of duplicating it.
pub(crate) fn build_sql(db: crate::db::DatabaseType, req: &EditRequest) -> Result<String, DbError> {
    if req.table.is_empty() { return Err(DbError::Unsupported("An explicit target table is required".into())); }
    if req.kind != "insert" && req.binary_pk_columns.is_none() && req.pk.iter().any(|(_, value)| value.as_str().is_some_and(|text|
        text.strip_prefix("0x").is_some_and(|hex| hex.len() % 2 == 0 && hex.bytes().all(|b| b.is_ascii_hexdigit())))) {
        return Err(DbError::Unsupported("Hex-encoded row keys require type-aware binary binding; use explicit SQL to avoid updating a different row".into()));
    }
    if req.kind != "insert" && req.pk.iter().any(|(_, value)| value.is_null()) {
        return Err(DbError::Unsupported("Row edits require a complete, non-null row key".into()));
    }
    if db == crate::db::DatabaseType::Clickhouse && req.kind != "insert" {
        return Err(DbError::Unsupported("ClickHouse primary keys are sorting keys, not unique row identities; use an explicit mutation query".into()));
    }
    Ok(match req.kind.as_str() {
        "update" => {
            if req.cells.is_empty() || req.pk.is_empty() {
                return Err(DbError::Unsupported(
                    "update requires changed cells and a primary key".into()));
            }
            crate::db::typed_value::edit_sql(db, req)?
        }
        "insert" => {
            if req.cells.is_empty() {
                return Err(DbError::Unsupported(
                    "insert requires at least one cell".into()));
            }
            crate::db::typed_value::edit_sql(db, req)?
        }
        "delete" => {
            if req.pk.is_empty() {
                return Err(DbError::Unsupported(
                    "delete requires a primary key".into()));
            }
            crate::db::typed_value::edit_sql(db, req)?
        }
        other => return Err(DbError::Unsupported(format!("edit kind {other}"))),
    })
}

#[tauri::command]
pub async fn db_preview_dml(conn_id: String, req: EditRequest,
    mgr: tauri::State<'_, ConnManager>) -> Result<String, DbError> {
    let drv = mgr.get(&conn_id).await.ok_or(DbError::NotFound(conn_id))?;
    if !drv.capabilities().writable {
        return Err(DbError::Unsupported("read-only engine".into()));
    }
    // Mongo/ES 的网格编辑走 SQL DML 路径,这两类引擎不支持 —— 在入口明确拒绝,
    // 而不是让生成的 SQL 在 query() 里报一个误导性的语法错误。
    if matches!(drv.db_type(), crate::db::DatabaseType::Mongodb | crate::db::DatabaseType::Elasticsearch | crate::db::DatabaseType::Redis) {
        return Err(DbError::Unsupported("editing via SQL DML is not supported for this engine".into()));
    }
    build_sql(drv.db_type(), &req)
}

/// Verify write permission across EVERY deduplicated target schema in `reqs` (including `None`),
/// so multi-schema edit batches cannot bypass `production_databases` by putting a non-prod schema first.
pub(crate) async fn assert_edits_write_allowed(
    mgr: &ConnManager,
    conn_id: &str,
    reqs: &[EditRequest],
) -> Result<(), DbError> {
    if reqs.is_empty() {
        return mgr
            .assert_write_allowed(conn_id, "apply grid edits", None)
            .await;
    }
    let mut seen_none = false;
    let mut seen_schemas = std::collections::HashSet::new();
    for req in reqs {
        match req.schema.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            None => {
                if !seen_none {
                    seen_none = true;
                    mgr.assert_write_allowed(conn_id, "apply grid edits", None)
                        .await?;
                }
            }
            Some(schema) => {
                if seen_schemas.insert(schema.to_ascii_lowercase()) {
                    mgr.assert_write_allowed(conn_id, "apply grid edits", Some(schema))
                        .await?;
                }
            }
        }
    }
    Ok(())
}

#[tauri::command]
pub async fn db_apply_edits(conn_id: String, reqs: Vec<EditRequest>,
    mgr: tauri::State<'_, ConnManager>, app: tauri::AppHandle) -> Result<u64, DbError> {
    assert_edits_write_allowed(&mgr, &conn_id, &reqs).await?;
    let drv = mgr.get(&conn_id).await.ok_or(DbError::NotFound(conn_id.clone()))?;
    let started = Instant::now();
    let affected = crate::db::write_ops::apply_edits(drv.as_ref(), &reqs).await?;
    if let Ok(dir) = app_data_dir(&app) {
        let summary_sql = reqs
            .iter()
            .filter_map(|r| build_sql(drv.db_type(), r).ok())
            .collect::<Vec<_>>()
            .join(";\n");
        if !summary_sql.is_empty() {
            let entry = HistoryEntry {
                id: HISTORY_IDS.next(),
                kind: "sql".into(),
                target: conn_id,
                text: summary_sql,
                when: now_stamp(),
                dur: format!("{}ms", started.elapsed().as_millis()),
                name: None,
                engine: Some(format!("{:?}", drv.db_type()).to_lowercase()),
                profile_id: None,
                success: true,
                affected_rows: Some(affected),
                error: None,
                activity_kind: "data_change".into(),
                rollback_sql: history::build_edits_rollback_sql(drv.db_type(), &reqs),
            };
            let list = history::append_capped(history::load_history(&dir), entry, history::MAX_HISTORY);
            let _ = history::save_history(&dir, &list);
        }
    }
    Ok(affected)
}

/// Execute a batch of raw statements (e.g. Data Compare's generated sync SQL) on `conn_id`
/// inside a single transaction. Any error rolls back the whole batch. Returns rows affected.
#[tauri::command]
pub async fn db_exec_batch(conn_id: String, statements: Vec<String>,
    mgr: tauri::State<'_, ConnManager>) -> Result<u64, DbError> {
    mgr.assert_write_allowed(&conn_id, "execute batch statements", None).await?;
    let drv = mgr.get(&conn_id).await.ok_or(DbError::NotFound(conn_id))?;
    if !drv.capabilities().writable {
        return Err(DbError::Unsupported("read-only engine".into()));
    }
    if matches!(drv.db_type(), crate::db::DatabaseType::Mongodb | crate::db::DatabaseType::Elasticsearch | crate::db::DatabaseType::Redis) {
        return Err(DbError::Unsupported("transactional batch execution is not supported for this engine".into()));
    }
    let stmts: Vec<String> = statements.into_iter().map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect();
    if stmts.is_empty() {
        return Ok(0);
    }
    drv.exec_batch(&stmts).await
}

/// 危险操作的统一前置：取连接、确认可写引擎与只读门禁。对象管理（DROP/RENAME/TRUNCATE/复制
/// 表结构）都要改写数据库结构，只读引擎或受只读锁保护的连接一律拒绝；具体引擎的能力差异由
/// db_admin_sql 的纯函数兜底（返回 Unsupported）。
pub(crate) async fn writable_drv(conn_id: &str, mgr: &ConnManager)
    -> Result<std::sync::Arc<dyn driver::Driver>, DbError> {
    let drv = mgr.get(conn_id).await.ok_or_else(|| DbError::NotFound(conn_id.to_string()))?;
    if !drv.capabilities().writable {
        return Err(DbError::Unsupported("read-only engine".into()));
    }
    mgr.assert_write_allowed(conn_id, "object administration write", None).await?;
    Ok(drv)
}

/// 把 DROP/ALTER DROP 执行结果里的「对象不存在」类错误归一化为成功（Ok(0)）。
///
/// 背景：并非所有引擎/语句都支持 `IF EXISTS`（如 MySQL 的 `DROP INDEX`、
/// `ALTER TABLE ... DROP FOREIGN KEY`、`sp_rename` 都不支持），因此无法在 SQL 层统一
/// 加 IF EXISTS。删除/重试或竞态下目标已不存在时，后端会抛出裸的「does not exist」类
/// DB 错误，前端无法与真实失败区分。这里在命令层把这类错误吞掉、当作幂等成功返回，
/// 真实失败（权限/语法/连接等）仍照常上抛。
pub(crate) fn drop_or_absent(result: Result<QueryResult, DbError>) -> Result<u64, DbError> {
    match result {
        Ok(r) => Ok(r.rows_affected.unwrap_or(0)),
        Err(DbError::QueryFailed(msg)) if is_object_absent_error(&msg) => Ok(0),
        Err(e) => Err(e),
    }
}

/// 判定一条 DB 错误消息是否属于「对象不存在」类（跨引擎，大小写无关）。
fn is_object_absent_error(msg: &str) -> bool {
    let m = msg.to_ascii_lowercase();
    // Postgres/通用：does not exist；SQLServer：…because it does not exist；
    // SQLite：no such index/trigger/table；MySQL：Can't DROP …check that…exists /
    // Unknown table / Unknown trigger (1051/1091/…)。
    m.contains("does not exist")
        || m.contains("no such index")
        || m.contains("no such trigger")
        || m.contains("no such table")
        || m.contains("unknown table")
        || m.contains("unknown trigger")
        || (m.contains("can't drop") && m.contains("check that"))
}

/// 删除一个数据库对象（表/视图/存储过程/函数）。生成方言正确的 DROP 后执行。
#[tauri::command]
pub async fn db_drop_object(conn_id: String, object_type: DatabaseObjectType,
    schema: Option<String>, name: String, mgr: tauri::State<'_, ConnManager>)
    -> Result<u64, DbError> {
    let drv = writable_drv(&conn_id, &mgr).await?;
    let sql = db_admin_sql::build_drop_object_sql(DropObjectSqlOptions {
        database_type: drv.db_type(), object_type, schema, name,
    }).map_err(DbError::Unsupported)?;
    drop_or_absent(drv.query(&sql, 0).await)
}

/// 删除表的子对象（索引/外键约束/触发器；列由前端 DDL 流程处理）。生成方言正确的
/// DROP / ALTER 后执行。
#[tauri::command]
pub async fn db_drop_table_child_object(conn_id: String, object_type: TableChildObjectType,
    schema: Option<String>, table: String, name: String, mgr: tauri::State<'_, ConnManager>)
    -> Result<u64, DbError> {
    let drv = writable_drv(&conn_id, &mgr).await?;
    let sql = db_admin_sql::build_drop_table_child_object_sql(DropTableChildObjectSqlOptions {
        database_type: drv.db_type(), object_type, schema, table_name: table, name,
    }).map_err(DbError::Unsupported)?;
    drop_or_absent(drv.query(&sql, 0).await)
}

/// 重命名一个数据库对象（表/视图，部分引擎支持过程/函数）。
#[tauri::command]
pub async fn db_rename_object(conn_id: String, object_type: DatabaseObjectType,
    schema: Option<String>, old_name: String, new_name: String, mgr: tauri::State<'_, ConnManager>)
    -> Result<u64, DbError> {
    let drv = writable_drv(&conn_id, &mgr).await?;
    let sql = db_admin_sql::build_rename_object_sql(RenameObjectSqlOptions {
        database_type: drv.db_type(), object_type, schema, old_name, new_name,
    }).map_err(DbError::Unsupported)?;
    let r = drv.query(&sql, 0).await?;
    Ok(r.rows_affected.unwrap_or(0))
}

/// 截断一张表（清空所有行）。SQLite/Rqlite/DuckDB 退化为 DELETE FROM。
#[tauri::command]
pub async fn db_truncate_table(conn_id: String, schema: Option<String>, table: String,
    mgr: tauri::State<'_, ConnManager>) -> Result<u64, DbError> {
    let drv = writable_drv(&conn_id, &mgr).await?;
    let sql = db_admin_sql::build_truncate_table_sql(TableAdminSqlOptions {
        database_type: drv.db_type(), schema, table_name: table,
    }).map_err(DbError::Unsupported)?;
    let r = drv.query(&sql, 0).await?;
    Ok(r.rows_affected.unwrap_or(0))
}

/// 保存编辑后的对象（视图/函数/存储过程）源码：按方言生成可执行的
/// CREATE OR REPLACE / CREATE OR ALTER 语句后执行。`kind` 取 "view"|"function"|
/// "procedure"（与 db_object_source 一致）。返回 rows_affected（DDL 多为 0）。
#[tauri::command]
pub async fn db_save_object_source(conn_id: String, schema: Option<String>, name: String,
    kind: String, source: String, mgr: tauri::State<'_, ConnManager>)
    -> Result<u64, DbError> {
    let drv = writable_drv(&conn_id, &mgr).await?;
    let object_type = ObjectSourceKind::parse(&kind)
        .ok_or_else(|| DbError::Unsupported(format!("unknown object kind: {kind}")))?;
    let sql = object_source_sql::build_executable_object_source_sql(EditableObjectSourceSqlInput {
        database_type: drv.db_type(), object_type, schema, name, source,
    }).map_err(DbError::Unsupported)?;
    let r = drv.query(&sql, 0).await?;
    Ok(r.rows_affected.unwrap_or(0))
}

/// 复制一张表的结构（不含数据），新建空表。
#[tauri::command]
pub async fn db_duplicate_table_structure(conn_id: String, schema: Option<String>,
    source: String, target: String, mgr: tauri::State<'_, ConnManager>) -> Result<u64, DbError> {
    let drv = writable_drv(&conn_id, &mgr).await?;
    let sql = db_admin_sql::build_duplicate_table_structure_sql(DuplicateTableStructureSqlOptions {
        database_type: drv.db_type(), schema, source_name: source, target_name: target,
    }).map_err(DbError::Unsupported)?;
    let r = drv.query(&sql, 0).await?;
    Ok(r.rows_affected.unwrap_or(0))
}

#[tauri::command]
pub async fn db_query_page(conn_id: String, sql: String, limit: u32, offset: u32, default_namespace: Option<String>, query_session_id: Option<String>,
    mgr: tauri::State<'_, ConnManager>) -> Result<QueryResult, DbError> {
    let mut result = if let Some(session) = query_session_id {
        mgr.query_page_in_session(&conn_id, &session, &sql, limit, offset, default_namespace.as_deref()).await?
    } else {
        let drv = mgr.get(&conn_id).await.ok_or_else(|| DbError::NotFound(conn_id.clone()))?;
        drv.paginated_query_with_default_namespace(&sql, limit, offset, default_namespace.as_deref()).await?
    };
    mgr.externalize_large_values(&conn_id, None, &mut result, crate::db::large_value::DEFAULT_LARGE_VALUE_THRESHOLD);
    Ok(result)
}

/// 执行计划(EXPLAIN)。按连接的引擎方言拼出 EXPLAIN (FORMAT JSON) / EXPLAIN
/// FORMAT=JSON / QUERY PLAN，只对单条保守只读查询放行，保留当前物理会话和 namespace。
/// PG/MySQL/DuckDB/SQLite/rqlite 支持；其他引擎或不安全/空 SQL 明确返回错误。
#[tauri::command]
pub async fn db_explain(conn_id: String, sql: String, default_namespace: Option<String>, query_session_id: Option<String>,
    mgr: tauri::State<'_, ConnManager>) -> Result<QueryResult, DbError> {
    let drv = mgr.get(&conn_id).await.ok_or_else(|| DbError::NotFound(conn_id.clone()))?;
    let built = query_explain_sql::build_explain_sql_for_profile(drv.db_type(), drv.driver_profile(), &sql);
    match built.sql {
        // 真机缺陷修复:必须沿用选中的 schema/库(default_namespace)执行 EXPLAIN,否则落
        // 连接默认库,对未限定库名的查询报「默认库.表 不存在」(与普通 db_query 一致)。
        Some(explain_sql) => mgr.query_in_session(&conn_id,&explain_sql,1000,default_namespace.as_deref(),None,None,query_session_id.as_deref()).await,
        None => Err(match built.reason.as_deref() {
            Some("unsupported") => DbError::Unsupported("此引擎不支持执行计划".into()),
            Some("empty") => DbError::QueryFailed("没有可解释的 SQL".into()),
            _ => DbError::QueryFailed("仅支持解释只读查询(SELECT/WITH/TABLE/VALUES)".into()),
        }),
    }
}

/// Paginated table-data preview. Delegates to the driver's `table_data`, which
/// for relational engines builds a dialect-correct `SELECT * FROM <qualified>`
/// and for non-SQL engines (MongoDB/Redis/Elasticsearch) fetches natively
/// (find/scan/_search) — so collections/keys/indices show their rows too.
#[tauri::command]
pub async fn db_table_preview(conn_id: String, schema: Option<String>, table: String,
    limit: u32, offset: u32, mgr: tauri::State<'_, ConnManager>) -> Result<QueryResult, DbError> {
    let drv = mgr.get(&conn_id).await.ok_or_else(|| DbError::NotFound(conn_id.clone()))?;
    let mut result = drv.table_data(schema.as_deref(), &table, limit, offset).await?;
    mgr.externalize_large_values(&conn_id, None, &mut result, crate::db::large_value::DEFAULT_LARGE_VALUE_THRESHOLD);
    Ok(result)
}

/// 服务端 WHERE / ORDER BY 的表数据查询(对齐 dbx 网格的 whereFilterInput/orderByInput)。
///
/// 用 `dialect::build_table_query_sql` 拼出方言正确的 `SELECT * FROM <qualified>
/// [WHERE <where>] [ORDER BY <order>]` + 分页后,经 `drv.query` 执行 —— 不改 7 个 driver
/// 的 `table_data` trait。`where_clause`/`order_by` 为用户输入的 SQL 片段(与 SQL 控制台同
/// 信任级别),空白片段不拼对应子句。Postgres 沿用 `ctid AS __ctid` 以支持无主键行编辑/删除。
///
/// 仅关系型 SQL 引擎可用;非 SQL 引擎(MongoDB/Redis/Elasticsearch)无此入口 —— 它们不能
/// 执行任意 SQL 片段,前端对这些引擎不暴露 WHERE/ORDER BY 输入框。
#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub async fn db_table_query(conn_id: String, schema: Option<String>, table: String,
    where_clause: Option<String>, order_by: Option<String>, limit: u32, offset: u32,
    mgr: tauri::State<'_, ConnManager>) -> Result<QueryResult, DbError> {
    let drv = mgr.get(&conn_id).await.ok_or_else(|| DbError::NotFound(conn_id.clone()))?;
    let mut result = drv.table_query(schema.as_deref(), &table, where_clause.as_deref(), order_by.as_deref(), limit, offset).await?;
    mgr.externalize_large_values(&conn_id, None, &mut result, crate::db::large_value::DEFAULT_LARGE_VALUE_THRESHOLD);
    Ok(result)
}

// ── Large-value chunked read / download / release (WU-04) ────────────────────

#[tauri::command]
pub async fn db_read_large_value_chunk(
    conn_id: String,
    handle_id: String,
    offset: u64,
    length: u64,
    mgr: tauri::State<'_, ConnManager>,
) -> Result<crate::db::large_value::LargeValueChunk, DbError> {
    mgr.read_large_value_chunk(&conn_id, None, &handle_id, offset, length)
}

#[tauri::command]
pub async fn db_download_large_value(
    conn_id: String,
    handle_id: String,
    path: Option<String>,
    mgr: tauri::State<'_, ConnManager>,
) -> Result<crate::db::large_value::LargeValueDownloadResult, DbError> {
    let dest = path
        .map(|p| p.trim().to_string())
        .filter(|p| !p.is_empty())
        .ok_or_else(|| DbError::QueryFailed("destination path is required in desktop mode".into()))?;
    let (data, mime_hint, _is_binary) = mgr.read_large_value_all(&conn_id, None, &handle_id)?;
    let byte_length = data.len() as u64;
    tokio::fs::write(&dest, &*data)
        .await
        .map_err(|e| DbError::Io(e.to_string()))?;
    Ok(crate::db::large_value::LargeValueDownloadResult {
        byte_length,
        mime_hint,
        path: Some(dest),
        download_token: None,
        download_url: None,
    })
}

#[tauri::command]
pub async fn db_release_large_value(
    conn_id: String,
    handle_id: String,
    mgr: tauri::State<'_, ConnManager>,
) -> Result<(), DbError> {
    mgr.release_large_value(&conn_id, None, &handle_id)
}

/// Write `contents` to `path` on disk. Used by the grid's CSV/JSON export, which
/// picks a destination via the dialog plugin and then asks the backend to write
/// the file (the webview `<a download>` trick is a no-op inside Tauri).
#[tauri::command]
pub async fn export_file(path: String, contents: String) -> Result<(), String> {
    std::fs::write(&path, contents).map_err(|e| e.to_string())
}

/// 把当前网格的列 + 行构建成 .xlsx 字节并写入 `path`。二进制不经 IPC 当字符串传:前端
/// 选好路径后把列名/行(JSON 值)传进来,后端用 xlsx_export::build_xlsx_workbook(手写
/// OOXML + zip 打包,纯函数已单测)生成字节直接落盘。
#[tauri::command]
pub async fn db_export_xlsx(
    columns: Vec<String>, rows: Vec<Vec<serde_json::Value>>, sheet_name: Option<String>, path: String,
) -> Result<(), String> {
    let bytes = crate::db::xlsx_export::build_xlsx_workbook(&crate::db::xlsx_export::XlsxWorksheetData {
        sheet_name,
        columns,
        rows,
    })?;
    std::fs::write(&path, bytes).map_err(|e| e.to_string())
}

/// 解析整库导出的「单表行上限」。
///
/// codex 评审阻断项修复：调用方**省略** `row_limit` 时返回 `None`（无上限，导出全部
/// 行），而不是默默截断到 10_000——后者会让还原时数据缺失却无任何报错。只有调用方
/// **显式**传入一个值（含 0：仅导结构不导行）时才按该值截断,且截断会在脚本里以
/// `(truncated)` 注释显式标注。
fn resolve_export_row_cap(row_limit: Option<u32>) -> Option<u32> {
    row_limit
}

/// 取数/写入时,是否用选中的 schema/库名限定。整库导出、跨库迁移共用。
///
/// 真机缺陷修复:原先用 `capabilities().schemas` 门控,但 MySQL 的 capabilities.schemas=false
/// (MySQL 库即 schema、无独立命名空间),导致 `table_data`/写入落回连接默认库而非用户
/// 选中的库,报「默认库.表 不存在」。正确语义与 `db_table_preview` 一致:只要选中了非空
/// schema 就透传给驱动(各驱动自行决定如何限定),为空才回落默认库。
fn resolve_schema_qualifier(schema: &str) -> Option<&str> {
    let s = schema.trim();
    if s.is_empty() { None } else { Some(s) }
}

/// 服务端 WHERE/ORDER BY 取数(db_table_query)是否用选中的 schema/库限定表名。
///
/// codex 阻断项[P1]修复:此前用 `capabilities().schemas` 作 has_schemas,但 MySQL 的
/// schemas=false(MySQL 库即 schema、无独立命名空间),导致用户选中的非默认库被丢弃,
/// `qualified_table` 生成裸表名 → 落连接默认库报「默认库.表 不存在」。正确语义与
/// `MysqlDriver::table_data` / 整库导出一致:只要选了非空 schema 就限定,空才回落默认库。
#[cfg(test)]
pub(crate) fn table_query_should_qualify(schema: Option<&str>) -> bool {
    schema.is_some_and(|s| !s.trim().is_empty())
}

/// 整库导出为 SQL 脚本（DDL + 数据 INSERT 批 + 头注释）。枚举所选 schema 下的表,
/// 逐表分页取数,DDL 由前端按结构面板已有逻辑生成后随 `table_ddls` 传入（后端不重复
/// 实现各引擎 DDL 反射）。脚本拼装走 export::build_database_sql_export（纯函数,已单测）。
///
/// 真实串流取数依赖驱动 I/O,无法本地单测：行获取照搬 table_data 既有模式,逐表累计。
#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub async fn db_export_database(conn_id: String, database: String, schema: String,
    selected_tables: Vec<String>, table_ddls: std::collections::HashMap<String, String>,
    include_structure: bool, include_data: bool, batch_size: Option<usize>, row_limit: Option<u32>,
    mgr: tauri::State<'_, ConnManager>) -> Result<String, DbError> {
    export_database_core(&mgr, conn_id, database, schema, selected_tables, table_ddls,
        include_structure, include_data, batch_size, row_limit).await
}

/// Transport-agnostic core for whole-DB SQL export (no AppHandle/emit) — shared by the Tauri
/// command above and the web `/api/invoke` head (`server.rs`) so the two heads cannot drift.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn export_database_core(
    mgr: &ConnManager, conn_id: String, database: String, schema: String,
    selected_tables: Vec<String>, table_ddls: std::collections::HashMap<String, String>,
    include_structure: bool, include_data: bool, batch_size: Option<usize>, row_limit: Option<u32>,
) -> Result<String, DbError> {
    let drv = mgr.get(&conn_id).await.ok_or_else(|| DbError::NotFound(conn_id.clone()))?;
    let has_schemas = !schema.trim().is_empty();
    let batch = batch_size.unwrap_or(crate::db::export::DEFAULT_INSERT_BATCH_SIZE);
    // None = 无上限（导出全部行）；Some(n) = 显式截断到 n 行并在脚本里标注 truncated。
    let cap = resolve_export_row_cap(row_limit);

    // 枚举要导出的表：未指定则取该 schema 下全部（排除视图，仅 kind=="table"）。
    let all = drv.list_tables(&schema).await?;
    let wanted: std::collections::HashSet<&str> = selected_tables.iter().map(String::as_str).collect();
    let tables_iter = all.iter().filter(|t| t.kind != "view"
        && (wanted.is_empty() || wanted.contains(t.name.as_str())));

    let schema_opt = resolve_schema_qualifier(&schema);
    let mut export_tables: Vec<crate::db::export::ExportTable> = Vec::new();

    for info in tables_iter {
        let name = &info.name;
        let has_locator = drv.table_has_row_identity(schema_opt, name).await?;
        let (mut columns, mut rows, mut truncated) = (Vec::new(), Vec::new(), false);
        let mut binary_cells=Vec::new();

        if include_data {
            // 分页取数，逐批累计到内存。cap=None 时导出全部行（无上限）；cap=Some(n)
            // 时截断到 n 行并标记 truncated（对齐 dbx 的可选整库行上限,但默认不静默截断）。
            let mut offset: u32 = 0;
            loop {
                let page = match cap {
                    Some(c) => {
                        let remaining = c.saturating_sub(rows.len() as u32);
                        if remaining == 0 { truncated = true; break; }
                        remaining.min(batch as u32)
                    }
                    None => batch as u32,
                };
                let res = drv.table_data(schema_opt, name, page, offset).await?;
                if columns.is_empty() {
                    // 去掉 Postgres / SQLite / Oracle 注入的 __ctid/__rowid 隐藏列（仅用于无主键行定位，非真实列）。
                    columns = res.columns.iter().map(|c| c.name.clone())
                        .filter(|c| !has_locator || !crate::db::dialect::is_internal_row_identity_column(c)).collect();
                }
                let ctid_idx = if has_locator { res.columns.iter().position(|c| crate::db::dialect::is_internal_row_identity_column(&c.name)) } else { None };
                let got = res.rows.len();
                let base=rows.len();
                binary_cells.extend(res.binary_cells.into_iter().filter_map(|[r,c]| {
                    if ctid_idx==Some(c) { None } else { Some([base+r,c-usize::from(ctid_idx.is_some_and(|i|i<c))]) }
                }));
                for row in res.rows {
                    let row: Vec<serde_json::Value> = match ctid_idx {
                        Some(i) => row.into_iter().enumerate()
                            .filter(|(j, _)| *j != i).map(|(_, v)| v).collect(),
                        None => row,
                    };
                    rows.push(row);
                }
                offset += got as u32;
                if (got as u32) < page { break; }
            }
        }

        export_tables.push(crate::db::export::ExportTable {
            display_name: name.clone(),
            schema: schema_opt.map(str::to_string),
            table_name: name.clone(),
            ddl: table_ddls.get(name).cloned(),
            columns,
            rows,
            binary_cells,
            truncated,
        });
    }

    // chrono 此处未启用 clock feature；用既有 now_stamp()（unix 秒）作时间戳即可。
    let exported_at = now_stamp();
    crate::db::export::build_database_sql_export(
        drv.db_type(), has_schemas, &database, &exported_at, &export_tables,
        include_structure, include_data, batch,
    )
}

// ── 表数据导入（CSV/TSV/JSON → 批量 INSERT）────────────────────────────────────

/// 文件预览结果：文件名/类型/大小 + 列 + 样本行（受 DEFAULT_PREVIEW_LIMIT 截断）+ 总行数。
/// 供导入对话框预览数据与初始化列映射。纯解析逻辑走 table_import（已单测）。
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportPreview {
    pub parse_options: Option<crate::db::table_import::ImportParseOptions>,
    pub source_fingerprint: String,
    pub binary_cells: Option<Vec<[usize; 2]>>,
    pub file_name: String,
    pub file_type: String,
    pub size_bytes: u64,
    pub columns: Vec<String>,
    pub rows: Vec<Vec<serde_json::Value>>,
    pub total_rows: usize,
    /// 预览是否被 DEFAULT_PREVIEW_LIMIT 截断（用于 UI 提示「仅展示前 N 行」）。
    pub truncated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sheet_names: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_sheet: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inferred_columns: Option<Vec<crate::db::table_import::InferredColumn>>,
}

/// 读取并预览导入文件。读文件 I/O 在此接线，解析为纯函数（table_import,已单测）。
#[tauri::command]
pub async fn db_import_preview(
    file_path: String,
    parse_options: Option<crate::db::table_import::ImportParseOptions>,
    db_type: Option<crate::db::DatabaseType>,
) -> Result<ImportPreview, DbError> {
    use crate::db::table_import as ti;
    ti::import_file_kind(&file_path).map_err(DbError::QueryFailed)?;
    // 读盘前先按元数据校验大小,超限直接拒绝（避免把过大文件读入内存导致 OOM）。
    let meta = tokio::fs::metadata(&file_path).await.map_err(|e| DbError::Io(e.to_string()))?;
    ti::check_import_size(meta.len() as usize).map_err(DbError::QueryFailed)?;
    let bytes = tokio::fs::read(&file_path).await.map_err(|e| DbError::Io(e.to_string()))?;
    crate::db::write_ops::import_preview_with_options_for_db(
        &file_path,
        &bytes,
        parse_options.as_ref(),
        db_type,
    )
}

/// 导入执行结果。
#[derive(Debug, Clone, Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportSummary {
    pub rows_imported: usize,
    pub total_rows: usize,
    #[serde(default)]
    pub rows_failed: usize,
    #[serde(default)]
    pub rows_skipped: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub error_rows: Vec<crate::db::table_import::ImportErrorRow>,
    #[serde(default)]
    pub error_rows_truncated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_csv_download_token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_csv_download_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_csv_content: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operation_id: Option<String>,
    #[serde(default)]
    pub used_copy: bool,
    #[serde(default)]
    pub created_table: bool,
}

/// 把文件按列映射导入目标表：解析全部行 → 校验映射 → 生成批量 INSERT / COPY → 执行。
///
/// 接入 WU-02 只读门禁与 WU-13 `OperationRegistry`（`operation_id` 取消 + `db://task-progress`）。
#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub async fn db_import_table(
    conn_id: String,
    schema: Option<String>,
    table: String,
    file_path: String,
    mappings: Vec<crate::db::table_import::ImportColumnMapping>,
    mode: String,
    batch_size: Option<usize>,
    allow_destructive: Option<bool>,
    parse_options: Option<crate::db::table_import::ImportParseOptions>,
    source_fingerprint: Option<String>,
    target_mode: Option<crate::db::table_import::ImportTargetMode>,
    create_columns: Option<Vec<crate::db::table_import::InferredColumn>>,
    conflict_strategy: Option<crate::db::table_import::ImportConflictStrategy>,
    conflict_keys: Option<Vec<String>>,
    continue_on_error: Option<bool>,
    operation_id: Option<String>,
    app: tauri::AppHandle,
    mgr: tauri::State<'_, ConnManager>,
) -> Result<ImportSummary, DbError> {
    mgr.assert_write_allowed(&conn_id, "import table", schema.as_deref()).await?;
    let drv = mgr.get(&conn_id).await.ok_or_else(|| DbError::NotFound(conn_id.clone()))?;
    let meta = tokio::fs::metadata(&file_path).await.map_err(|e| DbError::Io(e.to_string()))?;
    crate::db::table_import::check_import_size(meta.len() as usize).map_err(DbError::QueryFailed)?;
    let bytes = tokio::fs::read(&file_path).await.map_err(|e| DbError::Io(e.to_string()))?;

    let history_dir = app_data_dir(&app).ok();
    let sink: std::sync::Arc<dyn crate::events::EventSink> =
        std::sync::Arc::new(crate::events::TauriSink(app));
    let op_handle = mgr.operations().register(crate::db::task_history::RegisterOperation {
        operation_id,
        kind: crate::db::task_history::TaskKind::Import,
        title: format!("Import {table}"),
        conn_id: Some(conn_id.clone()),
        owner_id: None,
        history_dir,
        sink: Some(sink),
    })?;
    let op_id = op_handle.operation_id().to_string();
    let cancel = op_handle.token();
    let exec_opts = crate::db::write_ops::ImportExecutionOptions {
        target_mode: target_mode.unwrap_or_default(),
        create_columns,
        conflict_strategy: conflict_strategy.unwrap_or_default(),
        conflict_keys: conflict_keys.unwrap_or_default(),
        continue_on_error: continue_on_error.unwrap_or(false),
        operation_id: Some(op_id.clone()),
    };
    let progress = |processed: u64, total: u64| {
        op_handle.report_progress("importing", processed, Some(total), None);
    };
    match crate::db::write_ops::import_bytes_advanced(
        drv.as_ref(),
        schema.as_deref(),
        &table,
        &file_path,
        &bytes,
        &mappings,
        &mode,
        batch_size.unwrap_or(500),
        allow_destructive.unwrap_or(false),
        parse_options.as_ref(),
        source_fingerprint.as_deref(),
        &exec_opts,
        cancel,
        &progress,
    )
    .await
    {
        Ok(mut summary) => {
            summary.operation_id = Some(op_id);
            op_handle.complete(
                summary.rows_imported as u64,
                Some(summary.total_rows as u64),
                Some(bytes.len() as u64),
                std::path::Path::new(&file_path)
                    .file_name()
                    .and_then(|s| s.to_str())
                    .map(str::to_string),
                None,
                None,
            );
            Ok(summary)
        }
        Err(DbError::Cancelled) => {
            op_handle.cancel_and_finish(Some("importing".into()), 0, None);
            Err(DbError::Cancelled)
        }
        Err(err) => {
            op_handle.fail(Some("importing".into()), 0, None, err.to_string());
            Err(err)
        }
    }
}

// ── 跨库/跨表数据迁移（源表 → 列映射 → 按模式写目标表）──────────────────────────

/// 迁移执行结果。
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TransferSummary {
    pub rows_transferred: usize,
}

/// 把源连接的一张表按列映射迁移到目标连接的目标表。
///
/// 编排：分页从源表取数（照搬 db_export_database 的 table_data 分页 + 去 __ctid）→ 用源列名
/// 解析映射（transfer.rs 纯函数,已单测）→ 按模式生成目标写 SQL（Append/Overwrite/Upsert）→
/// 逐批在目标驱动执行。Overwrite 先清空目标表;支持事务的目标引擎把整个写过程包进事务。
///
/// 语句生成 + 映射 + 模式均为纯函数（transfer.rs,已单测）；真实双库执行走驱动 I/O,
/// 需真机验证（不同源/目标引擎的类型与字面量兼容性）。
#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub async fn db_transfer_table(
    source_conn_id: String, source_schema: Option<String>, source_table: String,
    target_conn_id: String, target_schema: Option<String>, target_table: String,
    mappings: Vec<crate::db::transfer::TransferColumnMapping>, mode: crate::db::transfer::TransferMode,
    upsert_keys: Option<Vec<String>>, batch_size: Option<usize>, allow_destructive: Option<bool>,
    mgr: tauri::State<'_, ConnManager>, app: tauri::AppHandle,
) -> Result<TransferSummary, DbError> {
    use tauri::Emitter;
    mgr.assert_write_allowed(&target_conn_id, "transfer table to target", target_schema.as_deref()).await?;
    let source = mgr.get(&source_conn_id).await.ok_or(DbError::NotFound(source_conn_id.clone()))?;
    let target = mgr.get(&target_conn_id).await.ok_or(DbError::NotFound(target_conn_id.clone()))?;
    if source_conn_id == target_conn_id && source_schema == target_schema && source_table == target_table {
        return Err(DbError::QueryFailed("Source and target must not be the same table".into()));
    }
    let progress = |transferred: u64, done: bool| {
        let _ = app.emit("db://transfer-progress", serde_json::json!({"transferred":transferred,"total":null,"done":done}));
    };
    crate::db::write_ops::transfer_table(source.as_ref(), source_schema.as_deref(), &source_table,
        target.as_ref(), target_schema.as_deref(), &target_table, &mappings, mode,
        &upsert_keys.unwrap_or_default(), batch_size.unwrap_or(1000), allow_destructive.unwrap_or(false), &progress).await
}

// ── JDBC driver management (DBeaver-style one-click download) ─────────────────

/// Resolve the directory where JDBC driver JARs live: `CATIO_JDBC_DRIVERS_DIR`
/// if set (dev/test + the value the app sets at startup), else
/// `<app_data>/jdbc/drivers`. Created if missing.
fn jdbc_drivers_dir(app: &tauri::AppHandle) -> Result<PathBuf, DbError> {
    if let Some(d) = std::env::var_os("CATIO_JDBC_DRIVERS_DIR") {
        let p = PathBuf::from(d);
        std::fs::create_dir_all(&p).map_err(|e| DbError::Io(e.to_string()))?;
        return Ok(p);
    }
    let dir = app_data_dir(app)?.join("jdbc").join("drivers");
    std::fs::create_dir_all(&dir).map_err(|e| DbError::Io(e.to_string()))?;
    Ok(dir)
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct JdbcDriverStatus {
    /// engine profile (e.g. "oracle").
    pub profile: String,
    /// the expected driver JAR is present in the drivers dir.
    pub installed: bool,
    /// expected JAR filename (when there is a known download), else None.
    pub file_name: Option<String>,
    /// has a one-click Maven download (false → user must supply the JAR).
    pub downloadable: bool,
    /// JDBC driver class, shown as a hint for manual installs.
    pub driver_class: Option<String>,
    /// directory the user can drop a manual JAR into.
    pub drivers_dir: String,
    /// 驱动目录下现有的全部 `*.jar` 文件名（让用户确认 jar 是否放对位置）。
    pub jars: Vec<String>,
}

fn jdbc_status(profile: &str, dir: &std::path::Path) -> JdbcDriverStatus {
    use crate::db::drivers::jdbc_config;
    let spec = jdbc_config::download_spec(profile);
    let (installed, file_name) = match &spec {
        Some(s) => (dir.join(&s.file_name).exists(), Some(s.file_name.clone())),
        None => (false, None),
    };
    let mut jars: Vec<String> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|x| x.to_str())
            .map(|x| x.eq_ignore_ascii_case("jar")) == Some(true))
        .filter_map(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
        .collect();
    jars.sort();
    JdbcDriverStatus {
        profile: profile.to_string(),
        installed,
        file_name,
        downloadable: spec.is_some(),
        driver_class: jdbc_config::driver_class(profile),
        drivers_dir: dir.to_string_lossy().into_owned(),
        jars,
    }
}

/// Report whether the JDBC driver for `profile` is installed + downloadable.
#[tauri::command]
pub async fn jdbc_driver_status(profile: String, app: tauri::AppHandle)
    -> Result<JdbcDriverStatus, DbError> {
    let dir = jdbc_drivers_dir(&app)?;
    Ok(jdbc_status(&profile, &dir))
}

/// Download the JDBC driver JAR for `profile` from Maven Central into the drivers
/// dir (streamed to a `.part` file then renamed). No-op if already present.
#[tauri::command]
pub async fn jdbc_download_driver(profile: String, app: tauri::AppHandle)
    -> Result<JdbcDriverStatus, DbError> {
    let dir = jdbc_drivers_dir(&app)?;
    download_driver_to_dir(&profile, &dir).await
}

/// Core (AppHandle-free) driver download — testable directly. Streams the Maven
/// JAR to `<dir>/<file>.part` then renames it into place; no-op if present.
pub async fn download_driver_to_dir(profile: &str, dir: &std::path::Path)
    -> Result<JdbcDriverStatus, DbError> {
    use crate::db::drivers::jdbc_config;
    use futures_util::StreamExt;
    use std::io::Write;

    let spec = jdbc_config::download_spec(profile).ok_or_else(|| {
        DbError::Unsupported(format!(
            "'{profile}' has no auto-download — place its driver JAR in {}",
            dir.to_string_lossy()
        ))
    })?;
    let target = dir.join(&spec.file_name);
    if !target.exists() {
        let resp = reqwest::Client::new()
            .get(&spec.url)
            .send().await
            .map_err(|e| DbError::Io(format!("driver download failed: {e}")))?;
        if !resp.status().is_success() {
            return Err(DbError::Io(format!("driver download failed: HTTP {}", resp.status())));
        }
        let tmp = dir.join(format!("{}.part", spec.file_name));
        {
            let mut file = std::fs::File::create(&tmp).map_err(|e| DbError::Io(e.to_string()))?;
            let mut stream = resp.bytes_stream();
            while let Some(chunk) = stream.next().await {
                let chunk = chunk.map_err(|e| DbError::Io(format!("driver download interrupted: {e}")))?;
                file.write_all(&chunk).map_err(|e| DbError::Io(e.to_string()))?;
            }
            file.flush().map_err(|e| DbError::Io(e.to_string()))?;
        }
        std::fs::rename(&tmp, &target).map_err(|e| DbError::Io(e.to_string()))?;
    }
    Ok(jdbc_status(profile, dir))
}

/// 核心（AppHandle-free）驱动导入：把用户选中的 `src` jar 复制进驱动目录。
/// 非 `.jar` 后缀直接拒绝；同名覆盖（用户主动选择即视为意图替换）。
pub fn import_driver_to_dir(profile: &str, src: &std::path::Path, dir: &std::path::Path)
    -> Result<JdbcDriverStatus, DbError> {
    let is_jar = src.extension().and_then(|x| x.to_str())
        .map(|x| x.eq_ignore_ascii_case("jar")) == Some(true);
    if !is_jar {
        return Err(DbError::Unsupported("只能导入 .jar 驱动文件".into()));
    }
    let file_name = src.file_name()
        .ok_or_else(|| DbError::Io("无效的文件名".into()))?;
    std::fs::create_dir_all(dir).map_err(|e| DbError::Io(e.to_string()))?;
    let target = dir.join(file_name);
    // 用户可能选中的就是驱动目录里已有的同一个 jar（如先下载再点"选择 JAR"）。
    // 此时 fs::copy 自我复制会报 OS 错误甚至截断文件——视为已就位，直接返回。
    let same_file = std::fs::canonicalize(src).ok()
        .zip(std::fs::canonicalize(&target).ok())
        .map(|(a, b)| a == b)
        .unwrap_or(false);
    if !same_file {
        std::fs::copy(src, &target).map_err(|e| DbError::Io(e.to_string()))?;
    }
    Ok(jdbc_status(profile, dir))
}

/// 把用户选中的驱动 jar 复制进驱动目录，返回刷新后的状态。
#[tauri::command]
pub async fn jdbc_import_driver(profile: String, path: String, app: tauri::AppHandle)
    -> Result<JdbcDriverStatus, DbError> {
    let dir = jdbc_drivers_dir(&app)?;
    import_driver_to_dir(&profile, std::path::Path::new(&path), &dir)
}

/// 在系统文件管理器中打开驱动目录（Windows explorer / macOS open / Linux xdg-open）。
#[tauri::command]
pub async fn jdbc_open_drivers_dir(app: tauri::AppHandle) -> Result<(), DbError> {
    let dir = jdbc_drivers_dir(&app)?;
    #[cfg(target_os = "windows")]
    let program = "explorer";
    #[cfg(target_os = "macos")]
    let program = "open";
    #[cfg(all(unix, not(target_os = "macos")))]
    let program = "xdg-open";
    std::process::Command::new(program)
        .arg(&dir)
        .spawn()
        .map_err(|e| DbError::Io(format!("打开驱动目录失败: {e}")))?;
    Ok(())
}

// ── SQL 文件批量执行（选文件 → 按方言切分 → 逐句执行 + 进度/错误恢复 + 取消）─────────
//
// 语句切分为纯函数（sql_file.rs,已单测）；本处为 I/O 编排（照搬 scan 的
// CancellationToken + app.emit 进度、db_import_table 的逐句驱动执行）,需真机验证落库。

/// Stream and strictly decode the complete file without executing it. Spool is
/// auto-deleted after preview; the fingerprint binds later execution to this content.
#[tauri::command]
pub async fn db_sql_file_preview(conn_id: String, file_path: String,
    mgr: tauri::State<'_, ConnManager>) -> Result<crate::db::sql_file_io::SqlFilePreview, DbError> {
    let drv=mgr.get(&conn_id).await.ok_or_else(||DbError::NotFound(conn_id.clone()))?;
    let prepared=crate::db::sql_file_io::prepare_sql_file(std::path::Path::new(&file_path),drv.db_type(),
        &tokio_util::sync::CancellationToken::new(), |_|{}).await?;
    Ok(prepared.preview)
}

/// Scoped, bounded early cancellation also covers cancellation arriving before run.
#[tauri::command]
pub async fn db_cancel_sql_file(conn_id: String, execution_id: String,
    state: tauri::State<'_, crate::db::SqlFileState>) -> Result<(),DbError> {
    state.cancel(&conn_id,&execution_id)
}

#[tauri::command]
pub async fn db_run_sql_file(
    req: crate::db::sql_file::SqlFileRequest,
    mgr: tauri::State<'_, ConnManager>,
    state: tauri::State<'_, crate::db::SqlFileState>,
    app: tauri::AppHandle,
) -> Result<crate::db::sql_file::SqlFileProgress, DbError> {
    use tauri::Emitter;
    mgr.assert_write_allowed(&req.conn_id, "run SQL file", None)
        .await?;
    // Keep this RAII guard alive through preparation, execution AND physical cleanup.
    let guard = state.register(&req.conn_id, &req.execution_id)?;
    let drv = mgr
        .get(&req.conn_id)
        .await
        .ok_or_else(|| DbError::NotFound(req.conn_id.clone()))?;
    let history_dir = app_data_dir(&app).ok();
    let sink: std::sync::Arc<dyn crate::events::EventSink> =
        std::sync::Arc::new(crate::events::TauriSink(app.clone()));
    let file_title = std::path::Path::new(&req.file_path)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("query.sql")
        .to_string();
    let op_handle = mgr
        .operations()
        .register(crate::db::task_history::RegisterOperation {
            operation_id: req.operation_id.clone(),
            kind: crate::db::task_history::TaskKind::SqlFile,
            title: format!("Run SQL file {file_title}"),
            conn_id: Some(req.conn_id.clone()),
            owner_id: None,
            history_dir,
            sink: Some(sink),
        })?;
    let combined = tokio_util::sync::CancellationToken::new();
    if guard.token.is_cancelled() || op_handle.is_cancelled() {
        combined.cancel();
    }
    let bridge_dst = combined.clone();
    let t1 = guard.token.clone();
    let t2 = op_handle.token();
    let bridge = tokio::spawn(async move {
        tokio::select! {
            _ = t1.cancelled() => bridge_dst.cancel(),
            _ = t2.cancelled() => bridge_dst.cancel(),
            _ = bridge_dst.cancelled() => {}
        }
    });
    let receipt = crate::db::sql_file_io::execute_sql_file(drv, &req, combined, |progress| {
        if progress.total > 0 {
            op_handle.report_progress(
                progress.phase.as_deref().unwrap_or("executing"),
                (progress.success_count + progress.failure_count) as u64,
                Some(progress.total as u64),
                progress.bytes_read,
            );
        }
        let _ = app.emit("db://sql-file-progress", progress);
    })
    .await;
    bridge.abort();
    match receipt.status {
        crate::db::sql_file::SqlFileStatus::Done => {
            op_handle.complete(
                receipt.success_count as u64,
                Some(receipt.total as u64),
                receipt.bytes_read,
                Some(file_title),
                None,
                None,
            );
        }
        crate::db::sql_file::SqlFileStatus::Cancelled => {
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
    Ok(receipt)
}

// qualified-table tests moved to dialect.rs (`qualified_table`).

#[cfg(test)]
mod drop_absent_tests {
    use super::is_object_absent_error;

    #[test]
    fn detects_postgres_does_not_exist() {
        assert!(is_object_absent_error("ERROR: table \"orders\" does not exist"));
        assert!(is_object_absent_error("trigger \"t\" for table \"orders\" does not exist"));
    }

    #[test]
    fn detects_mysql_unknown_or_cant_drop() {
        // MySQL DROP INDEX / DROP FOREIGN KEY 不支持 IF EXISTS，重试/竞态时报这些。
        assert!(is_object_absent_error("Error 1091: Can't DROP 'idx_status'; check that column/key exists"));
        assert!(is_object_absent_error("Error 1051: Unknown table 'mydb.orders'"));
        assert!(is_object_absent_error("Unknown trigger 'trg_audit'"));
    }

    #[test]
    fn detects_sqlserver_and_sqlite() {
        assert!(is_object_absent_error("Cannot drop the index 'ix_status', because it does not exist"));
        assert!(is_object_absent_error("no such index: idx_status"));
        assert!(is_object_absent_error("no such trigger: trg_audit"));
    }

    #[test]
    fn does_not_match_real_failures() {
        assert!(!is_object_absent_error("permission denied for table orders"));
        assert!(!is_object_absent_error("syntax error at or near \"DROP\""));
        assert!(!is_object_absent_error("connection reset by peer"));
    }
}

#[cfg(test)]
mod jdbc_status_tests {
    use super::jdbc_status;
    use std::fs;

    #[test]
    fn lists_jars_present_in_dir() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("DmJdbcDriver18-8.1.3.62.jar"), b"x").unwrap();
        fs::write(dir.path().join("notes.txt"), b"x").unwrap();
        let s = jdbc_status("dameng", dir.path());
        assert_eq!(s.jars, vec!["DmJdbcDriver18-8.1.3.62.jar".to_string()]);
    }

    #[test]
    fn empty_dir_yields_no_jars() {
        let dir = tempfile::tempdir().unwrap();
        let s = jdbc_status("yashandb", dir.path());
        assert!(s.jars.is_empty());
    }

    #[test]
    fn import_copies_jar_into_dir() {
        let src = tempfile::tempdir().unwrap();
        let jar = src.path().join("DmJdbcDriver18-8.1.3.62.jar");
        fs::write(&jar, b"JARBYTES").unwrap();
        let dst = tempfile::tempdir().unwrap();

        let status = super::import_driver_to_dir("dameng", &jar, dst.path()).unwrap();
        assert!(dst.path().join("DmJdbcDriver18-8.1.3.62.jar").exists());
        assert!(status.jars.contains(&"DmJdbcDriver18-8.1.3.62.jar".to_string()));
    }

    #[test]
    fn import_rejects_non_jar() {
        let src = tempfile::tempdir().unwrap();
        let txt = src.path().join("driver.txt");
        fs::write(&txt, b"x").unwrap();
        let dst = tempfile::tempdir().unwrap();
        assert!(super::import_driver_to_dir("dameng", &txt, dst.path()).is_err());
    }

    #[test]
    fn import_of_jar_already_in_dir_is_a_noop_success() {
        // 用户选中的就是驱动目录里已有的 jar：不应自我复制报错或截断文件。
        let dir = tempfile::tempdir().unwrap();
        let jar = dir.path().join("DmJdbcDriver18-8.1.3.62.jar");
        fs::write(&jar, b"JARBYTES").unwrap();
        let status = super::import_driver_to_dir("dameng", &jar, dir.path()).unwrap();
        assert!(status.jars.contains(&"DmJdbcDriver18-8.1.3.62.jar".to_string()));
        assert_eq!(fs::read(&jar).unwrap(), b"JARBYTES", "原文件内容未被破坏");
    }
}

#[cfg(test)]
mod export_row_cap_tests {
    use super::resolve_export_row_cap;

    #[test]
    fn omitted_limit_means_unlimited_not_silent_10k_cap() {
        // codex 阻断项：调用方省略 row_limit 时,整库导出必须导出全部行（无上限），
        // 而不是默默截断到 10_000 导致还原数据缺失。
        assert_eq!(resolve_export_row_cap(None), None);
    }

    #[test]
    fn explicit_limit_is_respected() {
        // 调用方显式传入上限时,按该上限截断（用于预览/抽样导出）。
        assert_eq!(resolve_export_row_cap(Some(500)), Some(500));
        assert_eq!(resolve_export_row_cap(Some(10_000)), Some(10_000));
    }

    #[test]
    fn explicit_zero_limit_is_respected_not_treated_as_unlimited() {
        // 显式 0 与「省略」语义不同：0 表示只导结构不导行,不应被当成无上限。
        assert_eq!(resolve_export_row_cap(Some(0)), Some(0));
    }
}

#[cfg(test)]
mod export_schema_tests {
    use super::resolve_schema_qualifier;

    #[test]
    fn nonempty_schema_qualifies_regardless_of_engine_schema_capability() {
        // 真机缺陷:MySQL capabilities.schemas=false,但导出仍须用用户选中的库名限定取数,
        // 否则 table_data 落回连接默认库,报「默认库.表 不存在」。
        assert_eq!(resolve_schema_qualifier("eastmoney"), Some("eastmoney"));
    }

    #[test]
    fn blank_schema_falls_back_to_default_namespace() {
        assert_eq!(resolve_schema_qualifier(""), None);
        assert_eq!(resolve_schema_qualifier("   "), None);
    }
}

#[cfg(test)]
mod table_query_qualify_tests {
    use super::table_query_should_qualify;

    #[test]
    fn nonempty_schema_qualifies_regardless_of_engine_schema_capability() {
        // codex 阻断项[P1]:db_table_query 此前用 capabilities().schemas 作 has_schemas,
        // MySQL=false 会丢弃用户选中的库,生成裸表名(落连接默认库)。正确语义:只要选了
        // 非空 schema 就限定(`db`.`table`),与 MysqlDriver::table_data / 整库导出一致。
        assert!(table_query_should_qualify(Some("eastmoney")));
    }

    #[test]
    fn blank_or_absent_schema_does_not_qualify() {
        // 未选库 / 空白库名 → 不加库前缀,回落连接默认库。
        assert!(!table_query_should_qualify(None));
        assert!(!table_query_should_qualify(Some("")));
        assert!(!table_query_should_qualify(Some("   ")));
    }
}

// ── WU-05: Query editability analysis & parameterized conditional batch update ─

/// Analyze single-table or JOIN `SELECT` query editability and per-base-table column/PK mappings.
#[tauri::command]
pub async fn db_analyze_query_editability(
    conn_id: String,
    sql: String,
    mgr: tauri::State<'_, ConnManager>,
) -> Result<crate::db::dml::QueryEditabilityAnalysis, DbError> {
    let drv = mgr.get(&conn_id).await.ok_or_else(|| DbError::NotFound(conn_id.clone()))?;
    crate::db::write_ops::analyze_query_editability(drv.as_ref(), &sql).await
}

/// Preview (`dryRun: true`) or execute (`dryRun: false`) a conditional batch UPDATE.
/// Protected by `WU-02` read-only gate (`ConnManager::assert_write_allowed` + `GuardedDriver`).
#[tauri::command]
pub async fn db_execute_conditional_update(
    conn_id: String,
    req: crate::db::dml::ConditionalUpdateRequest,
    mgr: tauri::State<'_, ConnManager>,
) -> Result<crate::db::dml::ConditionalUpdateResult, DbError> {
    if !req.dry_run {
        mgr.assert_write_allowed(&conn_id, "conditional batch update", req.schema.as_deref())
            .await?;
    }
    let drv = mgr.get(&conn_id).await.ok_or_else(|| DbError::NotFound(conn_id.clone()))?;
    crate::db::write_ops::execute_conditional_update(drv.as_ref(), &req).await
}

// ── WU-07: DML change preview & SELECT * wildcard expansion ──────────────────

/// Read-only DML change preview (`UPDATE` / `DELETE` -> bounded `SELECT`).
/// Never executes any write statement; externalizes large cells in `sample` at UI RPC exit.
#[tauri::command]
pub async fn db_preview_dml_changes(
    conn_id: String,
    sql: String,
    default_namespace: Option<String>,
    max_rows: Option<u32>,
    mgr: tauri::State<'_, ConnManager>,
) -> Result<crate::db::dml_preview::DmlChangePreviewResult, DbError> {
    let drv = mgr
        .get(&conn_id)
        .await
        .ok_or_else(|| DbError::NotFound(conn_id.clone()))?;
    let mut preview = crate::db::dml_preview::preview_dml_changes_core(
        drv.as_ref(),
        &sql,
        default_namespace.as_deref(),
        max_rows.unwrap_or(100),
    )
    .await?;
    mgr.externalize_large_values(
        &conn_id,
        None,
        &mut preview.sample,
        crate::db::large_value::DEFAULT_LARGE_VALUE_THRESHOLD,
    );
    Ok(preview)
}

/// Expand `SELECT *` into a dialect-safely escaped explicit column list for `schema.table`.
#[tauri::command]
pub async fn db_expand_wildcard(
    conn_id: String,
    schema: Option<String>,
    table: String,
    table_alias: Option<String>,
    mgr: tauri::State<'_, ConnManager>,
) -> Result<crate::db::dml_preview::ExpandWildcardResult, DbError> {
    let drv = mgr
        .get(&conn_id)
        .await
        .ok_or_else(|| DbError::NotFound(conn_id.clone()))?;
    crate::db::dml_preview::expand_wildcard_core(
        drv.as_ref(),
        schema.as_deref(),
        &table,
        table_alias.as_deref(),
    )
    .await
}

// ── WU-08: Sandboxed SQL file library & dual-mode full-DB search ─────────────

fn desktop_sql_library_root(
    app: &tauri::AppHandle,
    dir: Option<&str>,
) -> Result<std::path::PathBuf, DbError> {
    if let Some(custom) = dir.map(str::trim).filter(|s| !s.is_empty()) {
        return Ok(std::path::PathBuf::from(custom));
    }
    Ok(app_data_dir(app)?.join("sql_library"))
}

#[tauri::command]
pub async fn db_sql_lib_list(
    dir: Option<String>,
    app: tauri::AppHandle,
) -> Result<crate::db::sql_library::SqlLibraryListing, DbError> {
    let root = desktop_sql_library_root(&app, dir.as_deref())?;
    crate::db::sql_library::list_library(&root)
}

#[tauri::command]
pub async fn db_sql_lib_save_file(
    dir: Option<String>,
    path: String,
    content: String,
    connection_id: Option<String>,
    connection_name: Option<String>,
    schema: Option<String>,
    expected_updated_at: Option<u64>,
    watchers: tauri::State<'_, std::sync::Arc<crate::db::sql_library::SqlLibraryWatcherRegistry>>,
    app: tauri::AppHandle,
) -> Result<crate::db::sql_library::SqlLibraryFile, DbError> {
    let root = desktop_sql_library_root(&app, dir.as_deref())?;
    let req = crate::db::sql_library::SqlLibrarySaveFileRequest {
        dir,
        path,
        content,
        connection_id,
        connection_name,
        schema,
        expected_updated_at,
    };
    let saved = crate::db::sql_library::save_file(&root, &req)?;
    watchers.notify_if_watching("desktop", &root, &saved.path, "modified");
    Ok(saved)
}

#[tauri::command]
pub async fn db_sql_lib_delete_file(
    dir: Option<String>,
    path: String,
    watchers: tauri::State<'_, std::sync::Arc<crate::db::sql_library::SqlLibraryWatcherRegistry>>,
    app: tauri::AppHandle,
) -> Result<bool, DbError> {
    let root = desktop_sql_library_root(&app, dir.as_deref())?;
    let deleted = crate::db::sql_library::delete_file(&root, &path)?;
    if deleted {
        watchers.notify_if_watching("desktop", &root, &path, "deleted");
    }
    Ok(deleted)
}

#[tauri::command]
pub async fn db_sql_lib_save_folder(
    dir: Option<String>,
    path: String,
    app: tauri::AppHandle,
) -> Result<crate::db::sql_library::SqlLibraryFolder, DbError> {
    let root = desktop_sql_library_root(&app, dir.as_deref())?;
    crate::db::sql_library::save_folder(&root, &path)
}

#[tauri::command]
pub async fn db_sql_lib_search_content(
    dir: Option<String>,
    keyword: String,
    max_results: Option<usize>,
    app: tauri::AppHandle,
) -> Result<Vec<crate::db::sql_library::SqlLibrarySearchHit>, DbError> {
    let root = desktop_sql_library_root(&app, dir.as_deref())?;
    crate::db::sql_library::search_content(&root, &keyword, max_results.unwrap_or(100))
}

#[tauri::command]
pub async fn db_sql_lib_watch_dir(
    dir: Option<String>,
    stop: Option<bool>,
    watchers: tauri::State<'_, std::sync::Arc<crate::db::sql_library::SqlLibraryWatcherRegistry>>,
    app: tauri::AppHandle,
) -> Result<crate::db::sql_library::SqlLibraryWatchStatus, DbError> {
    if stop.unwrap_or(false) {
        watchers.stop("desktop");
        return Ok(crate::db::sql_library::SqlLibraryWatchStatus {
            watching: false,
            dir: String::new(),
        });
    }
    let root = desktop_sql_library_root(&app, dir.as_deref())?;
    let sink: std::sync::Arc<dyn crate::events::EventSink> =
        std::sync::Arc::new(crate::events::TauriSink(app.clone()));
    watchers.watch(
        "desktop".into(),
        root,
        sink,
        std::time::Duration::from_millis(500),
    )
}

#[tauri::command]
pub async fn db_search_data(
    conn_id: String,
    schema: Option<String>,
    keyword: String,
    tables: Option<Vec<String>>,
    limit_per_table: Option<u32>,
    execution_id: Option<String>,
    mgr: tauri::State<'_, ConnManager>,
) -> Result<crate::db::db_search::DbDataSearchResult, DbError> {
    mgr.search_data(
        &conn_id,
        schema.as_deref(),
        &keyword,
        tables.as_deref(),
        limit_per_table.unwrap_or(50),
        execution_id.as_deref(),
    )
    .await
}

#[tauri::command]
pub async fn db_search_structure(
    conn_id: String,
    schema: Option<String>,
    keyword: String,
    execution_id: Option<String>,
    mgr: tauri::State<'_, ConnManager>,
) -> Result<crate::db::db_search::DbStructureSearchResult, DbError> {
    mgr.search_structure(
        &conn_id,
        schema.as_deref(),
        &keyword,
        execution_id.as_deref(),
    )
    .await
}

// ── WU-06: Column distinct values & foreign-key inline row preview ───────────

#[derive(Debug, Clone, Serialize, serde::Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct DistinctValueBucket {
    pub value: serde_json::Value,
    pub count: u64,
}

#[derive(Debug, Clone, Serialize, serde::Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ColumnDistinctValuesResult {
    pub column: String,
    pub items: Vec<DistinctValueBucket>,
    pub truncated: bool,
    pub limit: u32,
}

/// Core implementation for `db_column_distinct_values`, shared by Tauri desktop,
/// Web server (`server.rs`), and integration tests.
pub async fn column_distinct_values_core(
    drv: &dyn crate::db::driver::Driver,
    schema: Option<&str>,
    table: &str,
    column: &str,
    where_clause: Option<&str>,
    limit: u32,
) -> Result<ColumnDistinctValuesResult, DbError> {
    let has_schemas = schema.is_some_and(|s| !s.trim().is_empty());
    let (sql, effective_limit) = crate::db::dialect::build_column_distinct_values_sql(
        drv.db_type(),
        has_schemas,
        schema,
        table,
        column,
        where_clause,
        limit,
    )?;
    let res = drv.query(&sql, effective_limit + 1).await?;
    let mut items = Vec::with_capacity(res.rows.len().min(effective_limit as usize));
    for row in res.rows.iter().take(effective_limit as usize) {
        let value = row.first().cloned().unwrap_or(serde_json::Value::Null);
        let count = row
            .get(1)
            .and_then(|v| {
                v.as_u64()
                    .or_else(|| v.as_i64().and_then(|n| u64::try_from(n).ok()))
                    .or_else(|| v.as_f64().filter(|f| f.is_finite() && *f >= 0.0).map(|f| f as u64))
                    .or_else(|| v.as_str().and_then(|s| s.trim().parse::<u64>().ok()))
            })
            .unwrap_or(0);
        items.push(DistinctValueBucket { value, count });
    }
    let truncated = res.truncated || res.rows.len() > effective_limit as usize;
    Ok(ColumnDistinctValuesResult {
        column: column.to_string(),
        items,
        truncated,
        limit: effective_limit,
    })
}

/// Core implementation for `db_fetch_fk_preview` (single or composite FK keys).
/// Callers at UI RPC exits must run `ConnManager::externalize_large_values` on the result.
pub async fn fetch_fk_preview_core(
    drv: &dyn crate::db::driver::Driver,
    ref_schema: Option<&str>,
    ref_table: &str,
    key_pairs: &[(String, serde_json::Value)],
) -> Result<QueryResult, DbError> {
    let has_schemas = ref_schema.is_some_and(|s| !s.trim().is_empty());
    let sql = crate::db::dialect::build_fk_preview_sql(
        drv.db_type(),
        has_schemas,
        ref_schema,
        ref_table,
        key_pairs,
    )?;
    let mut res = drv.query(&sql, 1).await?;
    if res.rows.len() > 1 {
        res.rows.truncate(1);
    }
    Ok(res)
}

#[tauri::command]
pub async fn db_column_distinct_values(
    conn_id: String,
    schema: Option<String>,
    table: String,
    column: String,
    where_clause: Option<String>,
    limit: Option<u32>,
    mgr: tauri::State<'_, ConnManager>,
) -> Result<ColumnDistinctValuesResult, DbError> {
    let drv = mgr
        .get(&conn_id)
        .await
        .ok_or_else(|| DbError::NotFound(conn_id.clone()))?;
    column_distinct_values_core(
        drv.as_ref(),
        schema.as_deref(),
        &table,
        &column,
        where_clause.as_deref(),
        limit.unwrap_or(crate::db::dialect::MAX_DISTINCT_VALUES_LIMIT),
    )
    .await
}

#[tauri::command]
pub async fn db_fetch_fk_preview(
    conn_id: String,
    ref_schema: Option<String>,
    ref_table: String,
    key_pairs: Vec<(String, serde_json::Value)>,
    mgr: tauri::State<'_, ConnManager>,
) -> Result<QueryResult, DbError> {
    let drv = mgr
        .get(&conn_id)
        .await
        .ok_or_else(|| DbError::NotFound(conn_id.clone()))?;
    let mut res = fetch_fk_preview_core(
        drv.as_ref(),
        ref_schema.as_deref(),
        &ref_table,
        &key_pairs,
    )
    .await?;
    mgr.externalize_large_values(
        &conn_id,
        None,
        &mut res,
        crate::db::large_value::DEFAULT_LARGE_VALUE_THRESHOLD,
    );
    Ok(res)
}

// ── WU-09: Native DDL, extended objects, dependencies, stats & 11 admin ops ──

pub(crate) async fn table_ddl_core(
    conn_id: &str,
    schema: &str,
    table: &str,
    include_storage: bool,
    mgr: &ConnManager,
) -> Result<driver::NativeDdlResult, DbError> {
    let drv = mgr
        .get(conn_id)
        .await
        .ok_or_else(|| DbError::NotFound(conn_id.to_string()))?;
    drv.table_ddl(schema, table, include_storage).await
}

pub(crate) async fn list_extended_objects_core(
    conn_id: &str,
    schema: &str,
    mgr: &ConnManager,
) -> Result<driver::ExtendedObjects, DbError> {
    let drv = mgr
        .get(conn_id)
        .await
        .ok_or_else(|| DbError::NotFound(conn_id.to_string()))?;
    drv.list_extended_objects(schema).await
}

pub(crate) async fn object_dependencies_core(
    conn_id: &str,
    schema: &str,
    name: &str,
    object_type: Option<&str>,
    mgr: &ConnManager,
) -> Result<Vec<driver::ObjectDependency>, DbError> {
    let drv = mgr
        .get(conn_id)
        .await
        .ok_or_else(|| DbError::NotFound(conn_id.to_string()))?;
    crate::db::native_ddl::object_dependencies_for(drv.as_ref(), schema, name, object_type).await
}

pub(crate) async fn table_stats_core(
    conn_id: &str,
    schema: &str,
    table: &str,
    mgr: &ConnManager,
) -> Result<driver::TableStats, DbError> {
    let drv = mgr
        .get(conn_id)
        .await
        .ok_or_else(|| DbError::NotFound(conn_id.to_string()))?;
    crate::db::native_ddl::table_stats_for(drv.as_ref(), schema, table).await
}

pub(crate) async fn create_database_core(
    conn_id: &str,
    name: String,
    charset: Option<String>,
    collation: Option<String>,
    owner: Option<String>,
    mgr: &ConnManager,
) -> Result<u64, DbError> {
    let drv = writable_drv(conn_id, mgr).await?;
    let sql = db_admin_sql::build_create_database_sql(db_admin_sql::CreateDatabaseSqlOptions {
        database_type: drv.db_type(),
        name,
        charset,
        collation,
        owner,
    })
    .map_err(DbError::Unsupported)?;
    let r = drv.query(&sql, 0).await?;
    Ok(r.rows_affected.unwrap_or(0))
}

pub(crate) async fn drop_database_core(
    conn_id: &str,
    name: String,
    if_exists: bool,
    mgr: &ConnManager,
) -> Result<u64, DbError> {
    let drv = writable_drv(conn_id, mgr).await?;
    let sql = db_admin_sql::build_drop_database_sql(db_admin_sql::DropDatabaseSqlOptions {
        database_type: drv.db_type(),
        name,
        if_exists,
    })
    .map_err(DbError::Unsupported)?;
    drop_or_absent(drv.query(&sql, 0).await)
}

pub(crate) async fn alter_database_core(
    conn_id: &str,
    name: String,
    new_name: Option<String>,
    charset: Option<String>,
    collation: Option<String>,
    owner: Option<String>,
    mgr: &ConnManager,
) -> Result<u64, DbError> {
    let drv = writable_drv(conn_id, mgr).await?;
    let sql = db_admin_sql::build_alter_database_sql(db_admin_sql::AlterDatabaseSqlOptions {
        database_type: drv.db_type(),
        name,
        new_name,
        charset,
        collation,
        owner,
    })
    .map_err(DbError::Unsupported)?;
    let r = drv.query(&sql, 0).await?;
    Ok(r.rows_affected.unwrap_or(0))
}

pub(crate) async fn attach_database_core(
    conn_id: &str,
    path: String,
    alias: String,
    read_only: bool,
    web_mode: bool,
    mgr: &ConnManager,
) -> Result<u64, DbError> {
    let drv = writable_drv(conn_id, mgr).await?;
    let sql = db_admin_sql::build_attach_database_sql(
        db_admin_sql::AttachDatabaseSqlOptions {
            database_type: drv.db_type(),
            path,
            alias,
            read_only,
        },
        web_mode,
    )
    .map_err(DbError::Unsupported)?;
    let r = drv.query(&sql, 0).await?;
    Ok(r.rows_affected.unwrap_or(0))
}

pub(crate) async fn create_schema_core(
    conn_id: &str,
    name: String,
    if_not_exists: bool,
    authorization: Option<String>,
    mgr: &ConnManager,
) -> Result<u64, DbError> {
    let drv = writable_drv(conn_id, mgr).await?;
    let sql = db_admin_sql::build_create_schema_sql(db_admin_sql::CreateSchemaSqlOptions {
        database_type: drv.db_type(),
        name,
        if_not_exists,
        authorization,
    })
    .map_err(DbError::Unsupported)?;
    let r = drv.query(&sql, 0).await?;
    Ok(r.rows_affected.unwrap_or(0))
}

pub(crate) async fn drop_schema_core(
    conn_id: &str,
    name: String,
    if_exists: bool,
    cascade: bool,
    mgr: &ConnManager,
) -> Result<u64, DbError> {
    let drv = writable_drv(conn_id, mgr).await?;
    let sql = db_admin_sql::build_drop_schema_sql(db_admin_sql::DropSchemaSqlOptions {
        database_type: drv.db_type(),
        name,
        if_exists,
        cascade,
    })
    .map_err(DbError::Unsupported)?;
    drop_or_absent(drv.query(&sql, 0).await)
}

pub(crate) async fn empty_table_core(
    conn_id: &str,
    schema: Option<String>,
    table: String,
    mgr: &ConnManager,
) -> Result<u64, DbError> {
    let drv = writable_drv(conn_id, mgr).await?;
    let sql = db_admin_sql::build_empty_table_sql(TableAdminSqlOptions {
        database_type: drv.db_type(),
        schema,
        table_name: table,
    })
    .map_err(DbError::Unsupported)?;
    let r = drv.query(&sql, 0).await?;
    Ok(r.rows_affected.unwrap_or(0))
}

pub(crate) async fn duplicate_table_with_data_core(
    conn_id: &str,
    schema: Option<String>,
    source: String,
    target: String,
    mgr: &ConnManager,
) -> Result<u64, DbError> {
    let drv = writable_drv(conn_id, mgr).await?;
    let sql = db_admin_sql::build_duplicate_table_with_data_sql(DuplicateTableStructureSqlOptions {
        database_type: drv.db_type(),
        schema,
        source_name: source,
        target_name: target,
    })
    .map_err(DbError::Unsupported)?;
    let r = drv.query(&sql, 0).await?;
    Ok(r.rows_affected.unwrap_or(0))
}

pub(crate) async fn refresh_materialized_view_core(
    conn_id: &str,
    schema: Option<String>,
    name: String,
    concurrently: bool,
    mgr: &ConnManager,
) -> Result<u64, DbError> {
    let drv = writable_drv(conn_id, mgr).await?;
    let sql = db_admin_sql::build_refresh_materialized_view_sql(
        db_admin_sql::RefreshMaterializedViewSqlOptions {
            database_type: drv.db_type(),
            schema,
            name,
            concurrently,
        },
    )
    .map_err(DbError::Unsupported)?;
    let r = drv.query(&sql, 0).await?;
    Ok(r.rows_affected.unwrap_or(0))
}

pub(crate) async fn vacuum_table_core(
    conn_id: &str,
    schema: Option<String>,
    table: Option<String>,
    full: bool,
    analyze: bool,
    mgr: &ConnManager,
) -> Result<u64, DbError> {
    let drv = writable_drv(conn_id, mgr).await?;
    let sql = db_admin_sql::build_vacuum_table_sql(db_admin_sql::VacuumTableSqlOptions {
        database_type: drv.db_type(),
        schema,
        table_name: table,
        full,
        analyze,
    })
    .map_err(DbError::Unsupported)?;
    let r = drv.query(&sql, 0).await?;
    Ok(r.rows_affected.unwrap_or(0))
}

pub(crate) async fn execute_procedure_core(
    conn_id: &str,
    schema: Option<String>,
    name: String,
    kind: Option<String>,
    params: Vec<db_admin_sql::ProcedureParamValue>,
    max_rows: u32,
    mgr: &ConnManager,
) -> Result<QueryResult, DbError> {
    let drv = writable_drv(conn_id, mgr).await?;
    let sql = db_admin_sql::build_execute_procedure_sql(db_admin_sql::ExecuteProcedureSqlOptions {
        database_type: drv.db_type(),
        schema,
        name,
        kind,
        params,
    })
    .map_err(DbError::Unsupported)?;
    drv.query(&sql, max_rows).await
}

#[tauri::command]
pub async fn db_table_ddl(
    conn_id: String,
    schema: String,
    table: String,
    include_storage: Option<bool>,
    mgr: tauri::State<'_, ConnManager>,
) -> Result<driver::NativeDdlResult, DbError> {
    table_ddl_core(&conn_id, &schema, &table, include_storage.unwrap_or(true), &mgr).await
}

#[tauri::command]
pub async fn db_list_extended_objects(
    conn_id: String,
    schema: String,
    mgr: tauri::State<'_, ConnManager>,
) -> Result<driver::ExtendedObjects, DbError> {
    list_extended_objects_core(&conn_id, &schema, &mgr).await
}

#[tauri::command]
pub async fn db_object_dependencies(
    conn_id: String,
    schema: String,
    name: String,
    object_type: Option<String>,
    mgr: tauri::State<'_, ConnManager>,
) -> Result<Vec<driver::ObjectDependency>, DbError> {
    object_dependencies_core(&conn_id, &schema, &name, object_type.as_deref(), &mgr).await
}

#[tauri::command]
pub async fn db_table_stats(
    conn_id: String,
    schema: String,
    table: String,
    mgr: tauri::State<'_, ConnManager>,
) -> Result<driver::TableStats, DbError> {
    table_stats_core(&conn_id, &schema, &table, &mgr).await
}

#[tauri::command]
pub async fn db_create_database(
    conn_id: String,
    name: String,
    charset: Option<String>,
    collation: Option<String>,
    owner: Option<String>,
    mgr: tauri::State<'_, ConnManager>,
) -> Result<u64, DbError> {
    create_database_core(&conn_id, name, charset, collation, owner, &mgr).await
}

#[tauri::command]
pub async fn db_drop_database(
    conn_id: String,
    name: String,
    if_exists: Option<bool>,
    mgr: tauri::State<'_, ConnManager>,
) -> Result<u64, DbError> {
    drop_database_core(&conn_id, name, if_exists.unwrap_or(false), &mgr).await
}

#[tauri::command]
pub async fn db_alter_database(
    conn_id: String,
    name: String,
    new_name: Option<String>,
    charset: Option<String>,
    collation: Option<String>,
    owner: Option<String>,
    mgr: tauri::State<'_, ConnManager>,
) -> Result<u64, DbError> {
    alter_database_core(&conn_id, name, new_name, charset, collation, owner, &mgr).await
}

#[tauri::command]
pub async fn db_attach_database(
    conn_id: String,
    path: String,
    alias: String,
    read_only: Option<bool>,
    mgr: tauri::State<'_, ConnManager>,
) -> Result<u64, DbError> {
    attach_database_core(&conn_id, path, alias, read_only.unwrap_or(false), false, &mgr).await
}

#[tauri::command]
pub async fn db_create_schema(
    conn_id: String,
    name: String,
    if_not_exists: Option<bool>,
    authorization: Option<String>,
    mgr: tauri::State<'_, ConnManager>,
) -> Result<u64, DbError> {
    create_schema_core(&conn_id, name, if_not_exists.unwrap_or(false), authorization, &mgr).await
}

#[tauri::command]
pub async fn db_drop_schema(
    conn_id: String,
    name: String,
    if_exists: Option<bool>,
    cascade: Option<bool>,
    mgr: tauri::State<'_, ConnManager>,
) -> Result<u64, DbError> {
    drop_schema_core(&conn_id, name, if_exists.unwrap_or(false), cascade.unwrap_or(false), &mgr).await
}

#[tauri::command]
pub async fn db_empty_table(
    conn_id: String,
    schema: Option<String>,
    table: String,
    mgr: tauri::State<'_, ConnManager>,
) -> Result<u64, DbError> {
    empty_table_core(&conn_id, schema, table, &mgr).await
}

#[tauri::command]
pub async fn db_duplicate_table_with_data(
    conn_id: String,
    schema: Option<String>,
    source: String,
    target: String,
    mgr: tauri::State<'_, ConnManager>,
) -> Result<u64, DbError> {
    duplicate_table_with_data_core(&conn_id, schema, source, target, &mgr).await
}

#[tauri::command]
pub async fn db_refresh_materialized_view(
    conn_id: String,
    schema: Option<String>,
    name: String,
    concurrently: Option<bool>,
    mgr: tauri::State<'_, ConnManager>,
) -> Result<u64, DbError> {
    refresh_materialized_view_core(&conn_id, schema, name, concurrently.unwrap_or(false), &mgr).await
}

#[tauri::command]
pub async fn db_vacuum_table(
    conn_id: String,
    schema: Option<String>,
    table: Option<String>,
    full: Option<bool>,
    analyze: Option<bool>,
    mgr: tauri::State<'_, ConnManager>,
) -> Result<u64, DbError> {
    vacuum_table_core(&conn_id, schema, table, full.unwrap_or(false), analyze.unwrap_or(false), &mgr).await
}

#[tauri::command]
pub async fn db_execute_procedure(
    conn_id: String,
    schema: Option<String>,
    name: String,
    kind: Option<String>,
    params: Vec<db_admin_sql::ProcedureParamValue>,
    max_rows: Option<u32>,
    mgr: tauri::State<'_, ConnManager>,
) -> Result<QueryResult, DbError> {
    let mut res = execute_procedure_core(
        &conn_id,
        schema,
        name,
        kind,
        params,
        max_rows.unwrap_or(1000),
        &mgr,
    )
    .await?;
    mgr.externalize_large_values(
        &conn_id,
        None,
        &mut res,
        crate::db::large_value::DEFAULT_LARGE_VALUE_THRESHOLD,
    );
    Ok(res)
}

// ── WU-11: Cross-connection Schema Diff, CSPRNG plan cache & tamper-proof DDL deploy ──

#[tauri::command]
pub async fn db_prepare_schema_diff(
    source_conn_id: String,
    source_schema: String,
    target_conn_id: String,
    target_schema: String,
    options: Option<crate::db::sql::schema_diff::SchemaDiffOptions>,
    mgr: tauri::State<'_, ConnManager>,
) -> Result<crate::db::schema_diff_runner::SchemaDiffSnapshot, DbError> {
    crate::db::schema_diff_runner::prepare_schema_diff_core(
        &mgr,
        None,
        &source_conn_id,
        &source_schema,
        &target_conn_id,
        &target_schema,
        options,
    )
    .await
}

#[tauri::command]
pub async fn db_build_schema_sync_plan(
    diff_id: String,
    selected_object_ids: Vec<String>,
    enable_rollback: Option<bool>,
    mgr: tauri::State<'_, ConnManager>,
) -> Result<crate::db::schema_diff_runner::SchemaSyncPlan, DbError> {
    crate::db::schema_diff_runner::build_schema_sync_plan_core(
        &mgr,
        None,
        true,
        &diff_id,
        selected_object_ids,
        enable_rollback.unwrap_or(true),
    )
    .await
}

#[tauri::command]
pub async fn db_deploy_schema_sync(
    diff_id: String,
    plan_id: String,
    expected_target_fingerprint: String,
    mgr: tauri::State<'_, ConnManager>,
) -> Result<crate::db::schema_diff_runner::SchemaSyncDeployResult, DbError> {
    crate::db::schema_diff_runner::deploy_schema_sync_core(
        &mgr,
        None,
        true,
        &diff_id,
        &plan_id,
        &expected_target_fingerprint,
    )
    .await
}

// ── WU-13: Unified Data Jobs (OperationRegistry) & Streaming Export ─────────

#[tauri::command]
pub async fn db_task_history_list(
    limit: Option<usize>,
    app: tauri::AppHandle,
    mgr: tauri::State<'_, ConnManager>,
) -> Result<Vec<crate::db::task_history::TaskHistoryEntry>, DbError> {
    let dir = app_data_dir(&app)?;
    Ok(mgr.list_task_history(&dir, None, limit))
}

#[tauri::command]
pub async fn db_task_cancel(
    operation_id: String,
    mgr: tauri::State<'_, ConnManager>,
) -> Result<bool, DbError> {
    mgr.cancel_operation_checked(&operation_id, None)
        .map_err(DbError::from)
}

#[tauri::command]
pub async fn db_start_export(
    req: crate::db::streaming_export::StreamingExportRequest,
    operation_id: Option<String>,
    app: tauri::AppHandle,
    mgr: tauri::State<'_, ConnManager>,
) -> Result<crate::db::streaming_export::StreamingExportResult, DbError> {
    let target_path = req
        .path
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(std::path::PathBuf::from)
        .ok_or_else(|| DbError::QueryFailed("Export destination path is required".into()))?;
    let history_dir = app_data_dir(&app).ok();
    let sink: std::sync::Arc<dyn crate::events::EventSink> =
        std::sync::Arc::new(crate::events::TauriSink(app));
    crate::db::streaming_export::start_streaming_export(
        &mgr,
        req,
        operation_id,
        None,
        history_dir,
        crate::db::streaming_export::ExportDestination::Desktop { path: target_path },
        Some(sink),
    )
    .await
}

// ── WU-10: Multi-change table structure designer, visual CREATE TABLE & SQLite safe rebuild ──

/// Execute DDL statements on an independent `fork_query_session()` (NEVER `exec_batch`, which
/// rejects DDL). Wraps in `BEGIN` / `COMMIT` / `ROLLBACK` when `transactional_ddl == true`.
/// When `transactional_ddl == false` (MySQL/Oracle/etc.), reports the exact number of already-
/// succeeded statements on failure without falsely claiming rollback.
async fn execute_ddl_statements_via_fork(
    drv: &dyn Driver,
    statements: &[String],
    transactional_ddl: bool,
) -> Result<usize, DbError> {
    if statements.is_empty() {
        return Ok(0);
    }

    let cancel = tokio_util::sync::CancellationToken::new();
    let (session, owns_session) = match drv.fork_query_session().await {
        Ok(s) => (Some(s), true),
        Err(DbError::Unsupported(_)) => (None, false),
        Err(e) => return Err(e),
    };

    let target: &dyn Driver = session.as_deref().unwrap_or(drv);
    let use_tx = transactional_ddl && owns_session && target.capabilities().transactions;

    if use_tx {
        if let Err(e) = target
            .transaction_command(crate::db::query_session::TransactionAction::Begin, cancel.clone())
            .await
        {
            if let Some(s) = &session {
                let _ = s.close_query_session().await;
            }
            return Err(e);
        }
    }

    let mut executed = 0usize;
    for (idx, stmt) in statements.iter().enumerate() {
        let trimmed = stmt.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Err(err) = target.query(trimmed, 0).await {
            if use_tx {
                let _ = target
                    .transaction_command(
                        crate::db::query_session::TransactionAction::Rollback,
                        cancel.clone(),
                    )
                    .await;
                if let Some(s) = &session {
                    let _ = s.close_query_session().await;
                }
                return Err(err);
            }
            if let Some(s) = &session {
                let _ = s.close_query_session().await;
            }
            return Err(DbError::QueryFailed(format!(
                "Statement {}/{} failed after {} statement(s) already succeeded (non-transactional DDL — earlier statements were NOT rolled back): {}",
                idx + 1,
                statements.len(),
                executed,
                err
            )));
        }
        executed += 1;
    }

    if use_tx {
        if let Err(err) = target
            .transaction_command(
                crate::db::query_session::TransactionAction::Commit,
                cancel.clone(),
            )
            .await
        {
            let _ = target
                .transaction_command(
                    crate::db::query_session::TransactionAction::Rollback,
                    cancel,
                )
                .await;
            if let Some(s) = &session {
                let _ = s.close_query_session().await;
            }
            return Err(err);
        }
    }

    if let Some(s) = &session {
        let _ = s.close_query_session().await;
    }
    Ok(executed)
}

pub async fn preview_create_table_core(
    conn_id: &str,
    schema: Option<&str>,
    plan: &crate::db::sql::table_alter::TableCreatePlan,
    mgr: &ConnManager,
) -> Result<crate::db::sql::table_alter::CreateTablePreview, DbError> {
    let drv = mgr
        .get(conn_id)
        .await
        .ok_or_else(|| DbError::NotFound(conn_id.to_string()))?;
    crate::db::sql::table_alter::build_create_table_preview(
        drv.db_type(),
        drv.driver_profile(),
        schema,
        plan,
    )
}

pub async fn apply_create_table_core(
    conn_id: &str,
    schema: Option<&str>,
    plan: &crate::db::sql::table_alter::TableCreatePlan,
    mgr: &ConnManager,
) -> Result<crate::db::sql::table_alter::DdlApplyResult, DbError> {
    mgr.assert_write_allowed(conn_id, "create table", schema)
        .await?;
    let drv = writable_drv(conn_id, mgr).await?;
    let preview = crate::db::sql::table_alter::build_create_table_preview(
        drv.db_type(),
        drv.driver_profile(),
        schema,
        plan,
    )?;
    let total_statements = preview.statements.len();
    let statements_executed =
        execute_ddl_statements_via_fork(drv.as_ref(), &preview.statements, preview.transactional_ddl)
            .await?;

    let ns = schema.unwrap_or("");
    let fingerprint = match drv.table_structure(ns, plan.table_name.trim()).await {
        Ok(st) => {
            let raw_ddl = if drv.db_type() == crate::db::DatabaseType::Sqlite {
                crate::db::sqlite_rebuild::introspect_sqlite_table_on_driver(
                    drv.as_ref(),
                    ns,
                    plan.table_name.trim(),
                )
                .await
                .ok()
                .map(|s| s.raw_table_sql)
            } else {
                None
            };
            Some(crate::db::sql::table_alter::compute_structure_fingerprint(
                schema,
                plan.table_name.trim(),
                &st,
                raw_ddl.as_deref(),
            ))
        }
        Err(_) => None,
    };

    Ok(crate::db::sql::table_alter::DdlApplyResult {
        statements_executed,
        total_statements,
        used_rebuild: false,
        transactional_ddl: preview.transactional_ddl,
        fingerprint,
        warnings: preview.warnings,
    })
}

pub async fn preview_table_alter_core(
    conn_id: &str,
    schema: &str,
    table: &str,
    plan: &crate::db::sql::table_alter::TableStructureChangePlan,
    mgr: &ConnManager,
) -> Result<crate::db::sql::table_alter::AlterPreview, DbError> {
    let drv = mgr
        .get(conn_id)
        .await
        .ok_or_else(|| DbError::NotFound(conn_id.to_string()))?;
    let structure = drv.table_structure(schema, table).await?;
    let schema_opt = if schema.trim().is_empty() {
        None
    } else {
        Some(schema.trim())
    };

    if drv.db_type() == crate::db::DatabaseType::Sqlite {
        let snap =
            crate::db::sqlite_rebuild::introspect_sqlite_table_on_driver(drv.as_ref(), schema, table)
                .await?;
        let fingerprint = crate::db::sql::table_alter::compute_structure_fingerprint(
            schema_opt,
            table,
            &structure,
            Some(&snap.raw_table_sql),
        );
        if crate::db::sql::table_alter::sqlite_plan_requires_rebuild(&structure, plan) {
            let rebuild_plan =
                crate::db::sqlite_rebuild::build_sqlite_rebuild_plan(&snap, plan, "preview")?;
            let mut warnings = rebuild_plan.warnings.clone();
            warnings.push(
                "SQLite safe rebuild protocol: PRAGMA foreign_keys = OFF outside transaction -> BEGIN IMMEDIATE -> recreate table -> copy data -> DROP old -> RENAME tmp -> recreate indexes/triggers/views -> PRAGMA foreign_key_check (0 rows) -> COMMIT -> RAII restore PRAGMA foreign_keys."
                    .into(),
            );
            return Ok(crate::db::sql::table_alter::AlterPreview {
                statements: rebuild_plan.preview_statements(),
                requires_rebuild: true,
                transactional_ddl: true,
                warnings,
                fingerprint,
            });
        }
        return crate::db::sql::table_alter::build_table_alter_preview(
            drv.db_type(),
            drv.driver_profile(),
            schema_opt,
            table,
            &structure,
            Some(&snap.raw_table_sql),
            plan,
        );
    }

    crate::db::sql::table_alter::build_table_alter_preview(
        drv.db_type(),
        drv.driver_profile(),
        schema_opt,
        table,
        &structure,
        None,
        plan,
    )
}

pub async fn apply_table_alter_core(
    conn_id: &str,
    schema: &str,
    table: &str,
    plan: &crate::db::sql::table_alter::TableStructureChangePlan,
    expected_fingerprint: &str,
    mgr: &ConnManager,
) -> Result<crate::db::sql::table_alter::DdlApplyResult, DbError> {
    let schema_opt = if schema.trim().is_empty() {
        None
    } else {
        Some(schema.trim())
    };
    mgr.assert_write_allowed(conn_id, "alter table structure", schema_opt)
        .await?;
    let drv = writable_drv(conn_id, mgr).await?;

    let structure = drv.table_structure(schema, table).await?;

    if drv.db_type() == crate::db::DatabaseType::Sqlite {
        let snap =
            crate::db::sqlite_rebuild::introspect_sqlite_table_on_driver(drv.as_ref(), schema, table)
                .await?;
        let actual_fp = crate::db::sql::table_alter::compute_structure_fingerprint(
            schema_opt,
            table,
            &structure,
            Some(&snap.raw_table_sql),
        );
        if actual_fp != expected_fingerprint.trim() {
            return Err(DbError::FingerprintMismatch {
                expected: expected_fingerprint.trim().to_string(),
                actual: actual_fp,
            });
        }
        if crate::db::sql::table_alter::sqlite_plan_requires_rebuild(&structure, plan) {
            let suffix = format!("{:08x}", rand::random::<u32>());
            let rebuild_plan =
                crate::db::sqlite_rebuild::build_sqlite_rebuild_plan(&snap, plan, &suffix)?;
            let receipt =
                crate::db::sqlite_rebuild::execute_rebuild_on_driver(drv.clone(), &rebuild_plan)
                    .await?;
            let next_fp = match (
                drv.table_structure(schema, table).await,
                crate::db::sqlite_rebuild::introspect_sqlite_table_on_driver(
                    drv.as_ref(),
                    schema,
                    table,
                )
                .await,
            ) {
                (Ok(st2), Ok(snap2)) => Some(
                    crate::db::sql::table_alter::compute_structure_fingerprint(
                        schema_opt,
                        table,
                        &st2,
                        Some(&snap2.raw_table_sql),
                    ),
                ),
                _ => None,
            };
            return Ok(crate::db::sql::table_alter::DdlApplyResult {
                statements_executed: receipt.statements_executed,
                total_statements: receipt.statements_executed,
                used_rebuild: true,
                transactional_ddl: true,
                fingerprint: next_fp,
                warnings: rebuild_plan.warnings,
            });
        }
        let preview = crate::db::sql::table_alter::build_table_alter_preview(
            drv.db_type(),
            drv.driver_profile(),
            schema_opt,
            table,
            &structure,
            Some(&snap.raw_table_sql),
            plan,
        )?;
        let total = preview.statements.len();
        let executed = execute_ddl_statements_via_fork(
            drv.as_ref(),
            &preview.statements,
            preview.transactional_ddl,
        )
        .await?;
        let next_fp = match (
            drv.table_structure(schema, table).await,
            crate::db::sqlite_rebuild::introspect_sqlite_table_on_driver(
                drv.as_ref(),
                schema,
                table,
            )
            .await,
        ) {
            (Ok(st2), Ok(snap2)) => Some(
                crate::db::sql::table_alter::compute_structure_fingerprint(
                    schema_opt,
                    table,
                    &st2,
                    Some(&snap2.raw_table_sql),
                ),
            ),
            _ => None,
        };
        return Ok(crate::db::sql::table_alter::DdlApplyResult {
            statements_executed: executed,
            total_statements: total,
            used_rebuild: false,
            transactional_ddl: preview.transactional_ddl,
            fingerprint: next_fp,
            warnings: preview.warnings,
        });
    }

    let preview = crate::db::sql::table_alter::build_table_alter_preview(
        drv.db_type(),
        drv.driver_profile(),
        schema_opt,
        table,
        &structure,
        None,
        plan,
    )?;
    if preview.fingerprint != expected_fingerprint.trim() {
        return Err(DbError::FingerprintMismatch {
            expected: expected_fingerprint.trim().to_string(),
            actual: preview.fingerprint,
        });
    }
    let total = preview.statements.len();
    let executed = execute_ddl_statements_via_fork(
        drv.as_ref(),
        &preview.statements,
        preview.transactional_ddl,
    )
    .await?;
    let next_fp = drv
        .table_structure(schema, table)
        .await
        .ok()
        .map(|st2| {
            crate::db::sql::table_alter::compute_structure_fingerprint(schema_opt, table, &st2, None)
        });
    Ok(crate::db::sql::table_alter::DdlApplyResult {
        statements_executed: executed,
        total_statements: total,
        used_rebuild: false,
        transactional_ddl: preview.transactional_ddl,
        fingerprint: next_fp,
        warnings: preview.warnings,
    })
}

#[tauri::command]
pub async fn db_preview_create_table(
    conn_id: String,
    schema: Option<String>,
    plan: crate::db::sql::table_alter::TableCreatePlan,
    mgr: tauri::State<'_, ConnManager>,
) -> Result<crate::db::sql::table_alter::CreateTablePreview, DbError> {
    preview_create_table_core(&conn_id, schema.as_deref(), &plan, &mgr).await
}

#[tauri::command]
pub async fn db_apply_create_table(
    conn_id: String,
    schema: Option<String>,
    plan: crate::db::sql::table_alter::TableCreatePlan,
    mgr: tauri::State<'_, ConnManager>,
) -> Result<crate::db::sql::table_alter::DdlApplyResult, DbError> {
    apply_create_table_core(&conn_id, schema.as_deref(), &plan, &mgr).await
}

#[tauri::command]
pub async fn db_preview_table_alter(
    conn_id: String,
    schema: String,
    table: String,
    plan: crate::db::sql::table_alter::TableStructureChangePlan,
    mgr: tauri::State<'_, ConnManager>,
) -> Result<crate::db::sql::table_alter::AlterPreview, DbError> {
    preview_table_alter_core(&conn_id, &schema, &table, &plan, &mgr).await
}

#[tauri::command]
pub async fn db_apply_table_alter(
    conn_id: String,
    schema: String,
    table: String,
    plan: crate::db::sql::table_alter::TableStructureChangePlan,
    expected_fingerprint: String,
    mgr: tauri::State<'_, ConnManager>,
) -> Result<crate::db::sql::table_alter::DdlApplyResult, DbError> {
    apply_table_alter_core(&conn_id, &schema, &table, &plan, &expected_fingerprint, &mgr).await
}

// ── WU-12: Batch multi-table streaming Data Compare & truncation-safe sync ───

#[tauri::command]
pub async fn db_data_compare_batch(
    req: crate::db::data_compare::BatchCompareRequest,
    operation_id: Option<String>,
    app: tauri::AppHandle,
    mgr: tauri::State<'_, ConnManager>,
) -> Result<crate::db::data_compare::BatchCompareResult, DbError> {
    let history_dir = app_data_dir(&app).ok();
    let sink: std::sync::Arc<dyn crate::events::EventSink> =
        std::sync::Arc::new(crate::events::TauriSink(app));
    crate::db::data_compare::run_batch_compare_core(
        &mgr,
        None,
        req,
        operation_id,
        history_dir,
        Some(sink),
    )
    .await
}

#[tauri::command]
pub async fn db_build_data_compare_sync_sql(
    compare_id: String,
    selection: Option<crate::db::data_compare::DataCompareSyncSelection>,
    mgr: tauri::State<'_, ConnManager>,
) -> Result<crate::db::data_compare::DataCompareSyncSqlResult, DbError> {
    crate::db::data_compare::build_data_compare_sync_sql_core(
        &mgr,
        None,
        true,
        &compare_id,
        selection,
    )
    .await
}

#[tauri::command]
pub async fn db_apply_data_compare_sync(
    compare_id: String,
    selection: Option<crate::db::data_compare::DataCompareSyncSelection>,
    operation_id: Option<String>,
    app: tauri::AppHandle,
    mgr: tauri::State<'_, ConnManager>,
) -> Result<crate::db::data_compare::DataCompareSyncApplyResult, DbError> {
    let history_dir = app_data_dir(&app).ok();
    let sink: std::sync::Arc<dyn crate::events::EventSink> =
        std::sync::Arc::new(crate::events::TauriSink(app));
    crate::db::data_compare::apply_data_compare_sync_core(
        &mgr,
        None,
        true,
        &compare_id,
        selection,
        operation_id,
        history_dir,
        Some(sink),
    )
    .await
}

// ── WU-15: Multi-object structure + data cross-DB transfer & query-result direct transfer ──

#[tauri::command]
pub async fn db_plan_transfer(
    req: crate::db::transfer_structure_plan::MultiObjectTransferPlanRequest,
    mgr: tauri::State<'_, ConnManager>,
) -> Result<crate::db::transfer_structure_plan::TransferPlanSummary, DbError> {
    crate::db::transfer_runner::plan_transfer_core(&mgr, None, req).await
}

#[tauri::command]
pub async fn db_start_transfer(
    plan_id: String,
    expected_target_fingerprint: String,
    operation_id: Option<String>,
    app: tauri::AppHandle,
    mgr: tauri::State<'_, ConnManager>,
) -> Result<crate::db::transfer_runner::MultiObjectTransferResult, DbError> {
    let history_dir = app_data_dir(&app).ok();
    let sink: std::sync::Arc<dyn crate::events::EventSink> =
        std::sync::Arc::new(crate::events::TauriSink(app));
    crate::db::transfer_runner::start_transfer_core(
        &mgr,
        None,
        true,
        &plan_id,
        &expected_target_fingerprint,
        operation_id,
        history_dir,
        Some(sink),
    )
    .await
}

#[tauri::command]
pub async fn db_transfer_query_result(
    req: crate::db::transfer_runner::QueryResultTransferRequest,
    operation_id: Option<String>,
    app: tauri::AppHandle,
    mgr: tauri::State<'_, ConnManager>,
) -> Result<crate::db::transfer_runner::QueryResultTransferReceipt, DbError> {
    let history_dir = app_data_dir(&app).ok();
    let sink: std::sync::Arc<dyn crate::events::EventSink> =
        std::sync::Arc::new(crate::events::TauriSink(app));
    crate::db::transfer_runner::transfer_query_result_core(
        &mgr,
        None,
        req,
        operation_id,
        history_dir,
        Some(sink),
    )
    .await
}

// ── WU-14: Import DDL preview, SQL dump table inspection & multi-file SQL execution ──

pub async fn preview_import_ddl_core(
    conn_id: &str,
    schema: Option<&str>,
    table: &str,
    columns: &[crate::db::table_import::InferredColumn],
    mgr: &ConnManager,
) -> Result<String, DbError> {
    let drv = mgr
        .get(conn_id)
        .await
        .ok_or_else(|| DbError::NotFound(conn_id.to_string()))?;
    let adapted: Vec<crate::db::table_import::InferredColumn> = columns
        .iter()
        .map(|c| {
            let mut copy = c.clone();
            if copy.sql_type.trim().is_empty() {
                copy.sql_type =
                    crate::db::table_import::sql_type_for_inferred(drv.db_type(), copy.inferred_type)
                        .to_string();
            }
            copy
        })
        .collect();
    crate::db::table_import::build_inferred_create_table_ddl(
        drv.db_type(),
        drv.capabilities().schemas || drv.db_type() == crate::db::DatabaseType::Mysql,
        schema.filter(|s| !s.trim().is_empty()),
        table,
        &adapted,
    )
    .map_err(DbError::QueryFailed)
}

#[tauri::command]
pub async fn db_preview_import_ddl(
    conn_id: String,
    schema: Option<String>,
    table: String,
    columns: Vec<crate::db::table_import::InferredColumn>,
    mgr: tauri::State<'_, ConnManager>,
) -> Result<String, DbError> {
    preview_import_ddl_core(&conn_id, schema.as_deref(), &table, &columns, &mgr).await
}

#[tauri::command]
pub async fn db_inspect_sql_file_tables(
    conn_id: String,
    file_path: String,
    mgr: tauri::State<'_, ConnManager>,
) -> Result<crate::db::sql_file::SqlFileTablesInspection, DbError> {
    let drv = mgr
        .get(&conn_id)
        .await
        .ok_or_else(|| DbError::NotFound(conn_id.clone()))?;
    crate::db::sql_file_io::inspect_sql_file_tables(
        std::path::Path::new(&file_path),
        None,
        drv.db_type(),
        &crate::db::sql_file_io::SqlFilePrepareOptions::default(),
        &tokio_util::sync::CancellationToken::new(),
    )
    .await
}

#[tauri::command]
pub async fn db_run_sql_files(
    req: crate::db::sql_file::SqlFilesRequest,
    mgr: tauri::State<'_, ConnManager>,
    state: tauri::State<'_, crate::db::SqlFileState>,
    app: tauri::AppHandle,
) -> Result<crate::db::sql_file::SqlFilesReceipt, DbError> {
    use tauri::Emitter;
    mgr.assert_write_allowed(&req.conn_id, "run SQL files", None)
        .await?;
    let guard = state.register(&req.conn_id, &req.execution_id)?;
    let drv = mgr
        .get(&req.conn_id)
        .await
        .ok_or_else(|| DbError::NotFound(req.conn_id.clone()))?;
    let history_dir = app_data_dir(&app).ok();
    let sink: std::sync::Arc<dyn crate::events::EventSink> =
        std::sync::Arc::new(crate::events::TauriSink(app.clone()));
    let op_handle = mgr
        .operations()
        .register(crate::db::task_history::RegisterOperation {
            operation_id: req.operation_id.clone(),
            kind: crate::db::task_history::TaskKind::SqlFile,
            title: format!("Run {} SQL file(s)", req.files.len()),
            conn_id: Some(req.conn_id.clone()),
            owner_id: None,
            history_dir,
            sink: Some(sink),
        })?;
    let combined = tokio_util::sync::CancellationToken::new();
    if guard.token.is_cancelled() || op_handle.is_cancelled() {
        combined.cancel();
    }
    let bridge_dst = combined.clone();
    let t1 = guard.token.clone();
    let t2 = op_handle.token();
    let bridge = tokio::spawn(async move {
        tokio::select! {
            _ = t1.cancelled() => bridge_dst.cancel(),
            _ = t2.cancelled() => bridge_dst.cancel(),
            _ = bridge_dst.cancelled() => {}
        }
    });
    let mut req_with_op = req;
    req_with_op.operation_id = Some(op_handle.operation_id().to_string());
    let prep_opts = crate::db::sql_file_io::SqlFilePrepareOptions {
        allow_includes: true,
        max_include_depth: crate::db::sql_file::MAX_INCLUDE_DEPTH,
        selected_tables: req_with_op.selected_tables.clone(),
    };
    let receipt = crate::db::sql_file_io::execute_sql_files_with_options(
        drv,
        &req_with_op,
        None,
        &prep_opts,
        combined,
        |progress| {
            if progress.total > 0 {
                op_handle.report_progress(
                    progress.phase.as_deref().unwrap_or("executing"),
                    (progress.success_count + progress.failure_count) as u64,
                    Some(progress.total as u64),
                    progress.bytes_read,
                );
            }
            let _ = app.emit("db://sql-file-progress", progress);
        },
    )
    .await;
    bridge.abort();
    match receipt.status {
        crate::db::sql_file::SqlFileStatus::Done => {
            op_handle.complete(
                receipt.success_count as u64,
                Some(receipt.total_statements as u64),
                None,
                Some(format!("{} files", receipt.total_files)),
                None,
                None,
            );
        }
        crate::db::sql_file::SqlFileStatus::Cancelled => {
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
    Ok(receipt)
}
