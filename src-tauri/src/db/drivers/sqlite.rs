// adapted from dbx crates/dbx-core/src/db/sqlite.rs, Apache-2.0
//
// Each driver owns one mutexed physical connection; query and batch work runs on
// blocking workers with engine cancellation. Named, random shared-memory URIs let
// query tabs share a database while isolating their transactions and temp tables.

use async_trait::async_trait;
use rusqlite::types::ValueRef;
use rusqlite::Connection;
use std::sync::Arc;
use tokio::sync::Mutex;

use crate::db::{DbError, DatabaseType};
use crate::db::driver::{ConnectArgs, Driver, TableInfo, TableStructure, ColumnDef, IndexDef, ForeignKeyDef, TriggerDef, ErRelation};
use crate::db::result::{QueryResult, ColumnInfo, safe_i64_to_json, binary_to_json};

pub struct SqliteDriver {
    conn: Arc<Mutex<Connection>>,
    path: String,
    web_sandbox: bool,
    closed: std::sync::atomic::AtomicBool,
}

fn sqlite_web_sandbox_auth_decision(
    context: &rusqlite::hooks::AuthContext<'_>,
) -> rusqlite::hooks::Authorization {
    use rusqlite::hooks::{AuthAction, Authorization};
    match context.action {
        AuthAction::Attach { filename } => {
            // Allow `:memory:` and `""` (required by SQLite's internal `VACUUM` temp DB).
            // Reject all named host paths; dynamic expression `ATTACH ('/path/' || ...)` arrives
            // as `AuthAction::Unknown { code: SQLITE_ATTACH, arg1: None, .. }` and is denied below.
            if filename.is_empty() || filename.eq_ignore_ascii_case(":memory:") {
                Authorization::Allow
            } else {
                Authorization::Deny
            }
        }
        AuthAction::Function { function_name } => {
            if function_name.eq_ignore_ascii_case("load_extension")
                || function_name.eq_ignore_ascii_case("readfile")
                || function_name.eq_ignore_ascii_case("writefile")
                || function_name.eq_ignore_ascii_case("edit")
                || function_name.eq_ignore_ascii_case("lsmode")
            {
                Authorization::Deny
            } else {
                Authorization::Allow
            }
        }
        AuthAction::Pragma { pragma_name, .. } => {
            if pragma_name.eq_ignore_ascii_case("temp_store_directory")
                || pragma_name.eq_ignore_ascii_case("data_store_directory")
                || pragma_name.eq_ignore_ascii_case("writable_schema")
            {
                Authorization::Deny
            } else {
                Authorization::Allow
            }
        }
        AuthAction::Unknown { code, .. }
            if matches!(
                code,
                rusqlite::ffi::SQLITE_ATTACH
                    | rusqlite::ffi::SQLITE_FUNCTION
                    | rusqlite::ffi::SQLITE_PRAGMA
                    | rusqlite::ffi::SQLITE_COPY
            ) =>
        {
            // Fail-closed: SQLite passes NULL arg1 for non-literal ATTACH expressions
            // like `ATTACH ('/path/' || 'catio.db') AS s`, which rusqlite maps to
            // `AuthAction::Unknown { code: SQLITE_ATTACH, arg1: None, .. }`.
            Authorization::Deny
        }
        _ => Authorization::Allow,
    }
}

fn install_sqlite_web_sandbox_authorizer(conn: &Connection) {
    conn.authorizer(Some(|context: rusqlite::hooks::AuthContext<'_>| {
        sqlite_web_sandbox_auth_decision(&context)
    }));
}

fn restore_sqlite_authorizer(conn: &Connection, web_sandbox: bool) {
    if web_sandbox {
        install_sqlite_web_sandbox_authorizer(conn);
    } else {
        conn.authorizer(
            None::<fn(rusqlite::hooks::AuthContext<'_>) -> rusqlite::hooks::Authorization>,
        );
    }
}

fn configure_sqlite_connection(conn: &Connection, web_sandbox: bool) -> Result<(), DbError> {
    // Enforce declared foreign keys by default; an explicit PRAGMA remains a
    // user-controlled session setting. Do not silently accept orphan rows.
    conn.pragma_update(None, "foreign_keys", true)
        .map_err(|e| DbError::ConnectFailed(e.to_string()))?;
    if web_sandbox {
        conn.set_db_config(rusqlite::config::DbConfig::SQLITE_DBCONFIG_DEFENSIVE, true)
            .map_err(|e| DbError::ConnectFailed(format!("Failed to enable SQLite defensive mode: {e}")))?;
        conn.load_extension_disable()
            .map_err(|e| DbError::ConnectFailed(format!("Failed to disable SQLite load_extension: {e}")))?;
        install_sqlite_web_sandbox_authorizer(conn);
    }
    Ok(())
}

/// Pre-execution sandbox guard blocking `VACUUM ... INTO <host_file>` in web server mode.
/// Strips SQLite line/block comments and quoted literals/identifiers before checking tokens
/// so comments cannot evade detection and strings like `SELECT 'VACUUM INTO'` are unaffected.
fn assert_sqlite_web_sandbox_sql(sql: &str) -> Result<(), DbError> {
    let chars: Vec<char> = sql.chars().collect();
    let mut i = 0usize;
    let mut words: Vec<String> = Vec::new();
    while i < chars.len() {
        let ch = chars[i];
        let next = chars.get(i + 1).copied();
        if ch.is_whitespace() {
            i += 1;
            continue;
        }
        if ch == '-' && next == Some('-') {
            i += 2;
            while i < chars.len() && chars[i] != '\n' {
                i += 1;
            }
            continue;
        }
        if ch == '/' && next == Some('*') {
            i += 2;
            while i + 1 < chars.len() && !(chars[i] == '*' && chars[i + 1] == '/') {
                i += 1;
            }
            i = (i + 2).min(chars.len());
            continue;
        }
        if matches!(ch, '\'' | '"' | '`' | '[') {
            let close = if ch == '[' { ']' } else { ch };
            i += 1;
            while i < chars.len() {
                if chars[i] == close {
                    i += 1;
                    if close != ']' && i < chars.len() && chars[i] == close {
                        i += 1;
                        continue;
                    }
                    break;
                }
                i += 1;
            }
            continue;
        }
        if ch.is_ascii_alphabetic() || ch == '_' {
            let start = i;
            while i < chars.len() && (chars[i].is_ascii_alphanumeric() || chars[i] == '_') {
                i += 1;
            }
            let word: String = chars[start..i].iter().collect();
            words.push(word.to_ascii_uppercase());
            continue;
        }
        i += 1;
    }
    if let Some(vac_pos) = words.iter().position(|w| w == "VACUUM") {
        if words[vac_pos + 1..].iter().any(|w| w == "INTO") {
            return Err(DbError::Unsupported(
                "VACUUM INTO host file is disabled in web server mode".into(),
            ));
        }
    }
    Ok(())
}

impl SqliteDriver {
    pub async fn connect(args: &ConnectArgs) -> Result<Self, DbError> {
        // A random URI shares only this database across physical tab sessions.
        // The UI/profile still contains :memory:, not the private runtime URI.
        let path=if args.host.trim().eq_ignore_ascii_case(":memory:") {
            format!("file:catio-{:032x}?mode=memory&cache=shared",rand::random::<u128>())
        } else {args.host.clone()};
        let conn=Connection::open_with_flags(&path,rusqlite::OpenFlags::default() | rusqlite::OpenFlags::SQLITE_OPEN_URI)
            .map_err(|e|DbError::ConnectFailed(e.to_string()))?;
        configure_sqlite_connection(&conn, args.web_sandbox)?;
        // Validate connectivity with a trivial query
        conn.execute_batch("SELECT 1")
            .map_err(|e| DbError::ConnectFailed(e.to_string()))?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
            path,
            web_sandbox: args.web_sandbox,
            closed: std::sync::atomic::AtomicBool::new(false),
        })
    }
}

/// Map a rusqlite ValueRef to serde_json::Value.
/// Adapted from dbx crates/dbx-core/src/db/sqlite.rs value_ref_to_json, Apache-2.0.
fn value_ref_to_json(val: ValueRef<'_>) -> serde_json::Value {
    match val {
        ValueRef::Null => serde_json::Value::Null,
        ValueRef::Integer(v) => safe_i64_to_json(v),
        ValueRef::Real(v) => serde_json::Number::from_f64(v)
            .map(serde_json::Value::Number)
            .unwrap_or(serde_json::Value::Null),
        ValueRef::Text(v) => serde_json::Value::String(
            String::from_utf8_lossy(v).to_string(),
        ),
        ValueRef::Blob(v) => binary_to_json(v),
    }
}

fn sqlite_query_on_conn(
    conn: &Connection,
    sql: &str,
    max_rows: u32,
    web_sandbox: bool,
) -> Result<QueryResult, DbError> {
        use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
        use std::sync::atomic::{AtomicBool, Ordering};
        if web_sandbox {
            assert_sqlite_web_sandbox_sql(sql)?;
        }
        // Classify the engine's top-level write during preparation, not a SQL prefix
        // (WITH/EXPLAIN/comments make prefix checks unreliable). Shadow-table writes
        // performed later by virtual-table DDL must not become an affected-row receipt.
        // In web_sandbox mode we ALSO enforce the sandbox authorizer during prepare AND
        // restore the persistent sandbox authorizer immediately afterwards.
        let dml = Arc::new(AtomicBool::new(false));
        let observed = dml.clone();
        let command = Arc::new(AtomicBool::new(false));
        let observed_command = command.clone();
        conn.authorizer(Some(move |context: AuthContext<'_>| {
            if web_sandbox
                && sqlite_web_sandbox_auth_decision(&context) == Authorization::Deny
            {
                return Authorization::Deny;
            }
            if context.accessor.is_none() {
                match context.action {
                    AuthAction::Insert { table_name } | AuthAction::Delete { table_name }
                    | AuthAction::Update { table_name, .. } => {
                        if !table_name.starts_with("sqlite_") { observed.store(true, Ordering::Relaxed); }
                    }
                    AuthAction::Read { .. } | AuthAction::Select | AuthAction::Function { .. } | AuthAction::Recursive => {}
                    _ => { observed_command.store(true, Ordering::Relaxed); }
                }
            }
            Authorization::Allow
        }));
        let started_total = std::time::Instant::now();
        let started_parse = std::time::Instant::now();
        let prepared = conn.prepare(sql);
        let parse_ms = started_parse.elapsed().as_millis() as u64;
        // Restore persistent web sandbox authorizer (or clear in desktop mode) on both Ok and Err.
        restore_sqlite_authorizer(conn, web_sandbox);
        let mut stmt = prepared.map_err(|e| DbError::QueryFailed(e.to_string()))?;

        let col_count = stmt.column_count();

        // Non-row-returning statement (DDL, INSERT, UPDATE, DELETE)
        // Do not confuse command completion with directly affected user rows.
        if col_count == 0 {
            // sqlite3_changes is unchanged by DDL/session commands. Only trust the
            // statement's direct change count when this execution changed total_changes.
            // Do not report the delta itself: it also includes trigger/FK side effects.
            let before = conn.total_changes();
            let started_exec = std::time::Instant::now();
            let direct = stmt.execute([])
                .map_err(|e| DbError::QueryFailed(e.to_string()))?;
            let execute_ms = started_exec.elapsed().as_millis() as u64;
            let affected = if dml.load(Ordering::Relaxed) && !command.load(Ordering::Relaxed) && conn.total_changes() != before { direct } else { 0 };
            return Ok(QueryResult {
                binary_cells: Vec::new(),
                large_values: Vec::new(),
                columns: vec![],
                rows: vec![],
                rows_affected: Some(affected as u64),
                truncated: false,
                timing: Some(crate::db::result::QueryTiming {
                    total_ms: started_total.elapsed().as_millis() as u64,
                    connect_ms: Some(0),
                    parse_ms: Some(parse_ms),
                    execute_ms: Some(execute_ms),
                    fetch_ms: Some(0),
                }),
                ..Default::default()
            });
        }

        // Build column info using column_decltype feature (name + declared type)
        let columns: Vec<ColumnInfo> = stmt.columns().into_iter().map(|c| {
            let name = c.name().to_string();
            let type_name = c.decl_type().unwrap_or("").to_string();
            ColumnInfo { name, type_name, pk: false }
        }).collect();

        let mut rows: Vec<Vec<serde_json::Value>> = Vec::new();
        let mut binary_cells = Vec::new();
        let mut truncated = false;

        let started_exec = std::time::Instant::now();
        let mut query_rows = stmt.query([])
            .map_err(|e| DbError::QueryFailed(e.to_string()))?;
        let execute_ms = started_exec.elapsed().as_millis() as u64;

        let started_fetch = std::time::Instant::now();
        while let Some(row) = query_rows.next()
            .map_err(|e| DbError::QueryFailed(e.to_string()))?
        {
            if rows.len() as u32 >= max_rows {
                truncated = true;
                break;
            }
            let mut out = Vec::with_capacity(col_count);
            for i in 0..col_count {
                let raw = row.get_ref(i).map_err(|e| DbError::QueryFailed(e.to_string()))?;
                if matches!(raw, ValueRef::Blob(_)) { binary_cells.push([rows.len(), i]); }
                let val = value_ref_to_json(raw);
                out.push(val);
            }
            rows.push(out);
        }
        let fetch_ms = started_fetch.elapsed().as_millis() as u64;

        Ok(QueryResult {
            binary_cells,
            large_values: Vec::new(),
            columns,
            rows,
            rows_affected: None,
            truncated,
            timing: Some(crate::db::result::QueryTiming {
                total_ms: started_total.elapsed().as_millis() as u64,
                connect_ms: Some(0),
                parse_ms: Some(parse_ms),
                execute_ms: Some(execute_ms),
                fetch_ms: Some(fetch_ms),
            }),
            ..Default::default()
        })
}

#[async_trait]
impl Driver for SqliteDriver {
    fn db_type(&self) -> DatabaseType { DatabaseType::Sqlite }

    async fn test(&self) -> Result<String, DbError> {
        let conn = self.conn.lock().await;
        let version: String = conn
            .query_row("SELECT sqlite_version()", [], |row| row.get(0))
            .map_err(|e| DbError::QueryFailed(e.to_string()))?;
        Ok(format!("SQLite {}", version))
    }

    async fn exec_statement_batch(&self, statements: crate::db::driver::StatementBatch) -> Result<u64, DbError> {
        let conn = self.conn.clone();
        let web_sandbox = self.web_sandbox;
        tokio::task::spawn_blocking(move || {
            let mut conn = conn.blocking_lock();
            let tx = conn.transaction().map_err(|e| DbError::QueryFailed(e.to_string()))?;
            let mut affected = 0u64;
            for s in statements {
                let sql = s?;
                if web_sandbox {
                    assert_sqlite_web_sandbox_sql(sql.as_str())?;
                }
                affected += tx.execute(sql.as_str(), []).map_err(|e| DbError::QueryFailed(e.to_string()))? as u64;
            }
            tx.commit().map_err(|e| DbError::QueryFailed(e.to_string()))?;
            Ok(affected)
        }).await.map_err(|e| DbError::QueryFailed(e.to_string()))?
    }

    async fn exec_checked_dml_batch(
        &self,
        statements: &[crate::db::driver::CheckedStatement],
    ) -> Result<Vec<u64>, DbError> {
        let validated = crate::db::driver::validate_checked_dml_statements(DatabaseType::Sqlite, statements)?;
        if validated.is_empty() {
            return Ok(Vec::new());
        }
        let conn = self.conn.clone();
        let web_sandbox = self.web_sandbox;
        tokio::task::spawn_blocking(move || {
            let mut conn = conn.blocking_lock();
            let tx = conn.transaction().map_err(|e| DbError::QueryFailed(e.to_string()))?;
            let mut counts = Vec::with_capacity(validated.len());
            for (idx, (sql, expected)) in validated.iter().enumerate() {
                if web_sandbox {
                    assert_sqlite_web_sandbox_sql(sql.as_str())?;
                }
                let affected = tx
                    .execute(sql.as_str(), [])
                    .map_err(|e| DbError::QueryFailed(e.to_string()))? as u64;
                if let Err(err) = crate::db::driver::check_expected_rows(idx, affected, *expected) {
                    let _ = tx.rollback();
                    return Err(err);
                }
                counts.push(affected);
            }
            tx.commit().map_err(|e| DbError::QueryFailed(e.to_string()))?;
            Ok(counts)
        })
        .await
        .map_err(|e| DbError::QueryFailed(e.to_string()))?
    }

    async fn table_has_row_identity(&self, schema: Option<&str>, table: &str) -> Result<bool, DbError> {
        let conn = self.conn.lock().await;
        let ns = schema.map(str::trim).filter(|s| !s.is_empty()).unwrap_or("main");
        let safe_ns = ns.replace('"', "\"\"");
        let safe_table = table.replace('"', "\"\"");

        // Must be a real table (not a view) and NOT declared WITHOUT ROWID.
        let ddl: Option<String> = conn
            .query_row(
                &format!("SELECT sql FROM \"{safe_ns}\".sqlite_master WHERE type = 'table' AND name = ?1"),
                [table],
                |row| row.get(0),
            )
            .ok()
            .flatten();
        let Some(ddl) = ddl else {
            return Ok(false);
        };
        if ddl.to_ascii_uppercase().contains("WITHOUT ROWID") {
            return Ok(false);
        }

        // Only expose hidden _rowid_ when the table has NO explicit primary key and no colliding column name.
        let mut info = conn
            .prepare(&format!("PRAGMA \"{safe_ns}\".table_info(\"{safe_table}\")"))
            .map_err(|e| DbError::QueryFailed(e.to_string()))?;
        let cols: Vec<(String, i32)> = info
            .query_map([], |row| Ok((row.get::<_, String>("name")?, row.get::<_, i32>("pk")?)))
            .map_err(|e| DbError::QueryFailed(e.to_string()))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| DbError::QueryFailed(e.to_string()))?;
        if cols.is_empty()
            || cols.iter().any(|(_, pk)| *pk > 0)
            || cols.iter().any(|(name, _)| {
                let low = name.to_ascii_lowercase();
                matches!(low.as_str(), "__rowid" | "__ctid" | "_rowid_")
            })
        {
            return Ok(false);
        }

        // Confirm SQLite actually exposes `_rowid_` on this table (excludes virtual tables without rowid).
        let probe = format!("SELECT _rowid_ FROM \"{safe_ns}\".\"{safe_table}\" LIMIT 0");
        let ok = conn.prepare(&probe).is_ok();
        Ok(ok)
    }

    async fn validate_virtual_row_key(
        &self,
        schema: Option<&str>,
        table: &str,
        pk_columns: &[&str],
    ) -> Result<(), DbError> {
        let uses_rowid = pk_columns.iter().any(|c| {
            matches!(c.to_ascii_lowercase().as_str(), "_rowid_" | "rowid" | "oid")
        });
        if !uses_rowid {
            return Ok(());
        }
        let conn = self.conn.lock().await;
        let ns = schema.map(str::trim).filter(|s| !s.is_empty()).unwrap_or("main");
        let safe_ns = ns.replace('"', "\"\"");
        let safe_table = table.replace('"', "\"\"");

        // If the user actually declared a real column with that name, allow it.
        let mut info = conn
            .prepare(&format!("PRAGMA \"{safe_ns}\".table_info(\"{safe_table}\")"))
            .map_err(|e| DbError::QueryFailed(e.to_string()))?;
        let declared: Vec<String> = info
            .query_map([], |row| row.get::<_, String>("name"))
            .map_err(|e| DbError::QueryFailed(e.to_string()))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| DbError::QueryFailed(e.to_string()))?;
        let all_real = pk_columns
            .iter()
            .filter(|c| matches!(c.to_ascii_lowercase().as_str(), "_rowid_" | "rowid" | "oid"))
            .all(|c| declared.iter().any(|d| d.eq_ignore_ascii_case(c)));
        if all_real {
            return Ok(());
        }

        let ddl: Option<String> = conn
            .query_row(
                &format!("SELECT sql FROM \"{safe_ns}\".sqlite_master WHERE type = 'table' AND name = ?1"),
                [table],
                |row| row.get(0),
            )
            .ok()
            .flatten();
        if ddl.as_deref().is_some_and(|s| s.to_ascii_uppercase().contains("WITHOUT ROWID")) {
            return Err(DbError::Unsupported(
                "SQLite WITHOUT ROWID tables do not support _rowid_ writes; use the explicit primary key".into(),
            ));
        }
        let probe = format!("SELECT _rowid_ FROM \"{safe_ns}\".\"{safe_table}\" LIMIT 0");
        let probe_ok = conn.prepare(&probe).is_ok();
        if !probe_ok {
            return Err(DbError::Unsupported(
                "This SQLite table does not expose a writable _rowid_ locator".into(),
            ));
        }
        Ok(())
    }

    fn supports_query_cancel(&self) -> bool { true }
    fn close(&self) {self.closed.store(true,std::sync::atomic::Ordering::SeqCst);}
    async fn fork_query_session(&self) -> Result<Arc<dyn Driver>,DbError> {
        if self.closed.load(std::sync::atomic::Ordering::SeqCst) {return Err(DbError::NotFound("closed connection".into()));}
        let conn=Connection::open_with_flags(&self.path,rusqlite::OpenFlags::default() | rusqlite::OpenFlags::SQLITE_OPEN_URI)
            .map_err(|e|DbError::ConnectFailed(e.to_string()))?;
        configure_sqlite_connection(&conn, self.web_sandbox)?;
        Ok(Arc::new(Self{
            conn:Arc::new(Mutex::new(conn)),
            path:self.path.clone(),
            web_sandbox:self.web_sandbox,
            closed:std::sync::atomic::AtomicBool::new(false),
        }))
    }
    async fn transaction_state(&self) -> Result<crate::db::query_session::TransactionState,DbError> {
        if self.closed.load(std::sync::atomic::Ordering::SeqCst) {return Err(DbError::NotFound("closed SQL session".into()));}
        Ok(if self.conn.lock().await.is_autocommit(){crate::db::query_session::TransactionState::Idle}else{crate::db::query_session::TransactionState::Active})
    }
    async fn close_query_session(&self) -> Result<(),DbError> {
        self.close();let conn=self.conn.lock().await;
        if !conn.is_autocommit(){conn.execute_batch("ROLLBACK").map_err(|e|DbError::QueryFailed(e.to_string()))?;}
        Ok(())
    }

    async fn query(&self, sql: &str, max_rows: u32) -> Result<QueryResult, DbError> {
        self.query_cancellable(sql, max_rows, None, tokio_util::sync::CancellationToken::new()).await
    }

    async fn query_cancellable(&self, sql: &str, max_rows: u32, _namespace: Option<&str>,
        cancel: tokio_util::sync::CancellationToken) -> Result<QueryResult, DbError> {
        if cancel.is_cancelled() { return Err(DbError::Cancelled); }
        let conn = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(DbError::Cancelled),
            conn = self.conn.clone().lock_owned() => conn,
        };
        if cancel.is_cancelled() { return Err(DbError::Cancelled); }
        if self.closed.load(std::sync::atomic::Ordering::SeqCst) {return Err(DbError::NotFound("closed SQL session".into()));}
        let sql = sql.to_string();
        let web_sandbox = self.web_sandbox;
        tokio::task::spawn_blocking(move || {
            if cancel.is_cancelled() { return Err(DbError::Cancelled); }
            let hook = cancel.clone();
            // A progress hook handles cancellation-before-execution too. Calling only
            // sqlite3_interrupt before a statement starts would lose that signal.
            conn.progress_handler(1000, Some(move || hook.is_cancelled()));
            let result = sqlite_query_on_conn(&conn, &sql, max_rows, web_sandbox);
            conn.progress_handler(0, None::<fn() -> bool>);
            if result.is_err() && cancel.is_cancelled() { Err(DbError::Cancelled) } else { result }
        }).await.map_err(|e| DbError::QueryFailed(e.to_string()))?
    }

    async fn default_namespace(&self)->Result<Option<String>,DbError>{Ok(Some("main".into()))}
    async fn list_schemas(&self) -> Result<Vec<String>, DbError> {
        let conn = self.conn.lock().await;
        let mut stmt = conn
            .prepare("PRAGMA database_list")
            .map_err(|e| DbError::QueryFailed(e.to_string()))?;
        let rows: Vec<String> = stmt
            .query_map([], |row| row.get::<_, String>(1))
            .map_err(|e| DbError::QueryFailed(e.to_string()))?
            .filter_map(|r| r.ok())
            .filter(|name| !name.eq_ignore_ascii_case("temp"))
            .collect();
        if rows.is_empty() {
            Ok(vec!["main".to_string()])
        } else {
            Ok(rows)
        }
    }

    async fn list_tables(&self, schema: &str) -> Result<Vec<TableInfo>, DbError> {
        // adapted from dbx crates/dbx-core/src/db/sqlite.rs list_tables, Apache-2.0
        let conn = self.conn.lock().await;
        let ns = if schema.trim().is_empty() { "main" } else { schema.trim() };
        let safe_ns = ns.replace('"', "\"\"");
        let sql = format!(
            "SELECT name, type FROM \"{safe_ns}\".sqlite_master \
             WHERE type IN ('table', 'view') AND name NOT LIKE 'sqlite_%' \
             ORDER BY name"
        );
        let mut stmt = conn
            .prepare(&sql)
            .map_err(|e| DbError::QueryFailed(e.to_string()))?;

        let rows = stmt.query_map([], |row| {
            let name: String = row.get(0)?;
            let ttype: String = row.get(1)?;
            Ok((name, ttype))
        }).map_err(|e| DbError::QueryFailed(e.to_string()))?;

        let mut tables = Vec::new();
        for item in rows {
            let (name, ttype) = item.map_err(|e| DbError::QueryFailed(e.to_string()))?;
            let kind = if ttype == "view" { "view" } else { "table" };
            tables.push(TableInfo { name, kind: kind.into(), rows_estimate: None });
        }
        Ok(tables)
    }

    async fn table_structure(&self, schema: &str, table: &str) -> Result<TableStructure, DbError> {
        // adapted from dbx crates/dbx-core/src/db/sqlite.rs get_columns/list_indexes/list_foreign_keys, Apache-2.0
        let conn = self.conn.lock().await;
        let ns = if schema.trim().is_empty() { "main" } else { schema.trim() };
        let safe_ns = ns.replace('"', "\"\"");
        let safe_table = table.replace('"', "\"\"");

        // ---- collect FK columns for key annotation ----
        let fk_sql = format!("PRAGMA \"{safe_ns}\".foreign_key_list(\"{safe_table}\")");
        let mut fk_stmt = conn.prepare(&fk_sql)
            .map_err(|e| DbError::QueryFailed(e.to_string()))?;

        let fk_rows: Vec<(String, String, String, String, String)> = fk_stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>("from")?,      // local column
                    row.get::<_, String>("table")?,     // referenced table
                    row.get::<_, String>("to")?,        // referenced column
                    row.get::<_, String>("on_delete").unwrap_or_else(|_| "NO ACTION".into()),
                    row.get::<_, String>("on_update").unwrap_or_else(|_| "NO ACTION".into()),
                ))
            })
            .map_err(|e| DbError::QueryFailed(e.to_string()))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| DbError::QueryFailed(e.to_string()))?;

        let fk_cols: std::collections::HashSet<String> =
            fk_rows.iter().map(|(col, _, _, _, _)| col.clone()).collect();

        // ---- collect raw index SQLs from sqlite_master for partial predicate extraction ----
        let idx_sql_map: std::collections::HashMap<String, String> = {
            let mut m = std::collections::HashMap::new();
            let q = format!(
                "SELECT name, sql FROM \"{safe_ns}\".sqlite_master \
                 WHERE type = 'index' AND tbl_name = ?1 AND sql IS NOT NULL"
            );
            if let Ok(mut st) = conn.prepare(&q) {
                if let Ok(rows) = st.query_map([table], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))) {
                    for row in rows.flatten() {
                        m.insert(row.0, row.1);
                    }
                }
            }
            m
        };

        // ---- indexes via PRAGMA index_list + index_xinfo ----
        let idx_list_sql = format!("PRAGMA \"{safe_ns}\".index_list(\"{safe_table}\")");
        let mut idx_stmt = conn.prepare(&idx_list_sql)
            .map_err(|e| DbError::QueryFailed(e.to_string()))?;

        let idx_list: Vec<(String, bool, bool)> = idx_stmt
            .query_map([], |row| {
                let name: String = row.get("name")?;
                let unique: i32 = row.get("unique")?;
                let partial: i32 = row.get("partial").unwrap_or(0);
                Ok((name, unique != 0, partial != 0))
            })
            .map_err(|e| DbError::QueryFailed(e.to_string()))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| DbError::QueryFailed(e.to_string()))?;

        // ---- columns via PRAGMA table_info (needed for index column nullability) ----
        let col_sql = format!("PRAGMA \"{safe_ns}\".table_info(\"{safe_table}\")");
        let mut col_stmt = conn.prepare(&col_sql)
            .map_err(|e| DbError::QueryFailed(e.to_string()))?;
        let raw_cols: Vec<(String, String, i32, Option<String>, i32)> = col_stmt
            .query_map([], |row| {
                let name: String = row.get("name")?;
                let type_name: Option<String> = row.get("type")?;
                let notnull: i32 = row.get("notnull")?;
                let dflt: Option<String> = row.get("dflt_value")?;
                let pk: i32 = row.get("pk")?;
                Ok((name, type_name.unwrap_or_default(), notnull, dflt, pk))
            })
            .map_err(|e| DbError::QueryFailed(e.to_string()))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| DbError::QueryFailed(e.to_string()))?;
        let col_nullable: std::collections::HashMap<String, bool> = raw_cols
            .iter()
            .map(|(n, _, notnull, _, _)| (n.to_ascii_lowercase(), *notnull == 0))
            .collect();

        let mut indexes: Vec<IndexDef> = Vec::new();
        let mut uni_cols: std::collections::HashSet<String> = std::collections::HashSet::new();
        for (idx_name, unique, is_partial) in idx_list {
            let safe_idx = idx_name.replace('"', "\"\"");
            let xinfo_sql = format!("PRAGMA \"{safe_ns}\".index_xinfo(\"{safe_idx}\")");
            let mut col_names: Vec<String> = Vec::new();
            let mut column_defs: Vec<crate::db::driver::IndexColumnDef> = Vec::new();

            if let Ok(mut ci_stmt) = conn.prepare(&xinfo_sql) {
                let rows_res = ci_stmt.query_map([], |row| {
                    let cid: i32 = row.get("cid")?;
                    let name: Option<String> = row.get("name")?;
                    let desc: i32 = row.get("desc").unwrap_or(0);
                    let key: i32 = row.get("key").unwrap_or(1);
                    Ok((cid, name, desc != 0, key != 0))
                });
                if let Ok(rows) = rows_res {
                    for row in rows.flatten() {
                        let (cid, name_opt, is_desc, is_key) = row;
                        if !is_key {
                            continue;
                        }
                        let order = Some(if is_desc { "DESC".into() } else { "ASC".into() });
                        if cid == -2 || name_opt.is_none() {
                            col_names.push("<expr>".into());
                            column_defs.push(crate::db::driver::IndexColumnDef {
                                name: "<expr>".into(),
                                order,
                                nullable: None,
                                expression: Some("<expr>".into()),
                            });
                        } else if let Some(cn) = name_opt {
                            let nullable = col_nullable.get(&cn.to_ascii_lowercase()).copied();
                            col_names.push(cn.clone());
                            column_defs.push(crate::db::driver::IndexColumnDef {
                                name: cn,
                                order,
                                nullable,
                                expression: None,
                            });
                        }
                    }
                }
            }

            if unique && !is_partial && col_names.len() == 1 && column_defs.first().is_some_and(|d| d.expression.is_none()) {
                uni_cols.insert(col_names[0].clone());
            }

            let predicate = idx_sql_map
                .get(&idx_name)
                .and_then(|s| crate::db::native_ddl::extract_index_where_predicate(s))
                .or_else(|| is_partial.then(|| "WHERE ...".to_string()));

            indexes.push(IndexDef {
                name: idx_name,
                columns: col_names.join(", "),
                unique,
                method: "btree".into(),
                column_defs,
                predicate,
            });
        }

        let columns: Vec<ColumnDef> = raw_cols
            .into_iter()
            .map(|(name, type_name, notnull, default, pk)| {
                // Key precedence: PK > FK > UNI > ""
                let key = if pk > 0 {
                    "PK"
                } else if fk_cols.contains(&name) {
                    "FK"
                } else if uni_cols.contains(&name) {
                    "UNI"
                } else {
                    ""
                };
                ColumnDef {
                    name,
                    type_name,
                    nullable: notnull == 0,
                    default,
                    key: key.into(),
                    comment: String::new(),
                }
            })
            .collect();

        // ---- foreign keys ----
        let fks: Vec<ForeignKeyDef> = fk_rows.into_iter().map(|(col, ref_table, ref_col, on_delete, on_update)| {
            ForeignKeyDef {
                column: col,
                references: format!("{ns}.{ref_table}.{ref_col}"),
                on_delete,
                on_update,
                constraint_name: None,
            }
        }).collect();

        // ---- triggers via sqlite_master ----
        let trg_sql = format!(
            "SELECT name FROM \"{safe_ns}\".sqlite_master WHERE type = 'trigger' AND tbl_name = ?1 ORDER BY name"
        );
        let mut trg_stmt = conn.prepare(&trg_sql)
            .map_err(|e| DbError::QueryFailed(e.to_string()))?;
        let triggers: Vec<TriggerDef> = trg_stmt
            .query_map([table], |row| row.get::<_, String>(0))
            .map_err(|e| DbError::QueryFailed(e.to_string()))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| DbError::QueryFailed(e.to_string()))?
            .into_iter()
            .map(|name| TriggerDef { name, timing: None, event: None })
            .collect();

        // ---- CHECK constraints & table options via sqlite_master table DDL ----
        let table_sql: Option<String> = conn
            .query_row(
                &format!(
                    "SELECT sql FROM \"{safe_ns}\".sqlite_master WHERE type = 'table' AND name = ?1"
                ),
                [table],
                |row| row.get::<_, Option<String>>(0),
            )
            .ok()
            .flatten();

        let constraints = table_sql
            .as_deref()
            .map(crate::db::native_ddl::extract_sqlite_check_constraints)
            .unwrap_or_default();

        let options = table_sql.as_deref().and_then(|ddl| {
            let upper = ddl.to_ascii_uppercase();
            let mut params = Vec::new();
            if upper.contains("WITHOUT ROWID") {
                params.push("WITHOUT ROWID".to_string());
            }
            if upper.ends_with("STRICT") || upper.contains(") STRICT") || upper.contains(", STRICT") {
                params.push("STRICT".to_string());
            }
            if params.is_empty() {
                None
            } else {
                Some(crate::db::driver::TableOptions {
                    storage_parameters: params,
                    ..Default::default()
                })
            }
        });

        Ok(TableStructure {
            comment: String::new(),
            columns,
            indexes,
            fks,
            triggers,
            constraints,
            partitions: Vec::new(),
            options,
        })
    }

    async fn table_ddl(
        &self,
        schema: &str,
        table: &str,
        include_storage: bool,
    ) -> Result<crate::db::driver::NativeDdlResult, DbError> {
        let conn = self.conn.lock().await;
        let ns = if schema.trim().is_empty() { "main" } else { schema.trim() };
        let safe_ns = ns.replace('"', "\"\"");
        let table_sql: Option<String> = conn
            .query_row(
                &format!(
                    "SELECT sql FROM \"{safe_ns}\".sqlite_master WHERE type IN ('table', 'view') AND name = ?1"
                ),
                [table],
                |row| row.get::<_, Option<String>>(0),
            )
            .ok()
            .flatten();

        let Some(raw_table_sql) = table_sql.filter(|s| !s.trim().is_empty()) else {
            drop(conn);
            let st = self.table_structure(schema, table).await?;
            return Ok(crate::db::native_ddl::reconstruct_table_ddl(
                DatabaseType::Sqlite,
                Some(ns),
                table,
                &st,
                include_storage,
            ));
        };

        let mut parts: Vec<String> = Vec::new();
        let formatted_table = if include_storage {
            raw_table_sql.trim().to_string()
        } else {
            crate::db::native_ddl::strip_sqlite_storage_options(&raw_table_sql)
        };
        parts.push(if formatted_table.ends_with(';') {
            formatted_table
        } else {
            format!("{formatted_table};")
        });

        // Include explicit indexes and triggers for the table
        let aux_q = format!(
            "SELECT sql FROM \"{safe_ns}\".sqlite_master \
             WHERE type IN ('index', 'trigger') AND tbl_name = ?1 AND sql IS NOT NULL \
             ORDER BY CASE type WHEN 'index' THEN 0 ELSE 1 END, name"
        );
        if let Ok(mut stmt) = conn.prepare(&aux_q) {
            if let Ok(rows) = stmt.query_map([table], |r| r.get::<_, String>(0)) {
                for raw in rows.flatten() {
                    let s = raw.trim();
                    if !s.is_empty() {
                        parts.push(if s.ends_with(';') { s.to_string() } else { format!("{s};") });
                    }
                }
            }
        }

        Ok(crate::db::driver::NativeDdlResult {
            source: "native".into(),
            ddl: parts.join("\n\n"),
            warnings: Vec::new(),
            engine_detail: Some("sqlite_master".into()),
        })
    }

    async fn er_relations(&self, schema: &str) -> Result<Vec<ErRelation>, DbError> {
        let conn=self.conn.lock().await;
        let namespace=if schema.is_empty(){"main"}else{schema};
        let ns=namespace.replace('"',"\"\"");
        let mut stmt=conn.prepare(&format!("SELECT name FROM \"{ns}\".sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%' ORDER BY name"))
            .map_err(|e|DbError::QueryFailed(e.to_string()))?;
        let tables=stmt.query_map([],|row|row.get::<_,String>(0)).map_err(|e|DbError::QueryFailed(e.to_string()))?
            .collect::<Result<Vec<_>,_>>().map_err(|e|DbError::QueryFailed(e.to_string()))?;
        let mut relations=Vec::new();
        for table in tables {
            let quoted=table.replace('"',"\"\"");
            let mut stmt=conn.prepare(&format!("PRAGMA \"{ns}\".foreign_key_list(\"{quoted}\")")).map_err(|e|DbError::QueryFailed(e.to_string()))?;
            let keys=stmt.query_map([],|row|Ok((row.get::<_,i64>("id")?,row.get::<_,i64>("seq")?,row.get::<_,String>("from")?,row.get::<_,String>("table")?,row.get::<_,Option<String>>("to")?)))
                .map_err(|e|DbError::QueryFailed(e.to_string()))?.collect::<Result<Vec<_>,_>>().map_err(|e|DbError::QueryFailed(e.to_string()))?;
            for (id,seq,from_col,target,to_col) in &keys {
                let width=keys.iter().filter(|k|k.0==*id).count();
                let to_col=if let Some(col)=to_col{col.clone()}else{
                    // REFERENCES table with no explicit column list means its ordered PK.
                    let target_quoted=target.replace('"',"\"\"");
                    let mut primary=conn.prepare(&format!("PRAGMA \"{ns}\".table_info(\"{target_quoted}\")")).map_err(|e|DbError::QueryFailed(e.to_string()))?;
                    let mut columns=primary.query_map([],|row|Ok((row.get::<_,i64>("pk")?,row.get::<_,String>("name")?)))
                        .map_err(|e|DbError::QueryFailed(e.to_string()))?.collect::<Result<Vec<_>,_>>().map_err(|e|DbError::QueryFailed(e.to_string()))?;
                    columns.retain(|(pk,_)|*pk>0);columns.sort_by_key(|(pk,_)|*pk);
                    if columns.len()==width{columns.get(*seq as usize).map(|(_,name)|name.clone()).unwrap_or_default()}else{String::new()}
                };
                relations.push(ErRelation{from:table.clone(),from_col:from_col.clone(),to:target.clone(),to_col,
                    from_schema:Some(namespace.into()),to_schema:Some(namespace.into()),constraint_id:Some(format!("sqlite-fk-{id}")),
                    ordinal:Some(*seq as u32+1),column_count:Some(width as u32)});
            }
        }
        Ok(ErRelation::complete_groups(relations))
    }
}

#[cfg(test)]
mod receipt_tests {
    use super::*;

    fn affected(conn: &Connection, sql: &str) -> Option<u64> {
        sqlite_query_on_conn(conn, sql, 100, false).unwrap().rows_affected
    }

    #[test]
    fn commands_do_not_inherit_previous_dml_changes() {
        let conn = Connection::open_in_memory().unwrap();
        assert_eq!(affected(&conn, "CREATE TABLE t(id INTEGER PRIMARY KEY, value TEXT)"), Some(0));
        assert_eq!(affected(&conn, "INSERT INTO t VALUES (1,'a'), (2,'b')"), Some(2));
        for sql in ["CREATE INDEX idx ON t(value)", "PRAGMA user_version=3", "BEGIN", "SAVEPOINT s", "RELEASE s", "COMMIT", "CREATE TABLE copy AS SELECT * FROM t", "DROP TABLE copy"] {
            assert_eq!(affected(&conn, sql), Some(0), "stale receipt for {sql}");
        }
        assert_eq!(affected(&conn, "UPDATE t SET value='none' WHERE id=999"), Some(0));
        assert_eq!(affected(&conn, "UPDATE t SET value='changed' WHERE id=1"), Some(1));
        assert_eq!(affected(&conn, "DELETE FROM t WHERE id=2"), Some(1));
    }

    #[test]
    fn virtual_table_commands_do_not_report_shadow_table_changes() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE t(id INTEGER); INSERT INTO t VALUES(1),(2);").unwrap();
        assert_eq!(affected(&conn, "CREATE VIRTUAL TABLE search USING fts5(body)"), Some(0));
        assert_eq!(affected(&conn, "INSERT INTO search VALUES('hello')"), Some(1));
        assert_eq!(affected(&conn, "DROP TABLE search"), Some(0));
        assert_eq!(affected(&conn, "WITH values_to_add(id) AS (SELECT 3) INSERT INTO t SELECT id FROM values_to_add"), Some(1));
        assert!(sqlite_query_on_conn(&conn, "INSERT invalid SQL", 10, false).is_err());
        assert_eq!(affected(&conn, "INSERT INTO t VALUES(4)"), Some(1));
    }

    #[test]
    fn row_count_excludes_trigger_side_effects() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE t(id INTEGER); CREATE TABLE audit(id INTEGER); CREATE TRIGGER tr AFTER INSERT ON t BEGIN INSERT INTO audit VALUES(new.id); INSERT INTO audit VALUES(new.id); END;").unwrap();
        assert_eq!(affected(&conn, "INSERT INTO t VALUES(1),(2)"), Some(2));
        assert_eq!(affected(&conn, "CREATE TABLE another(id INTEGER)"), Some(0));
        let result = sqlite_query_on_conn(&conn, "SELECT count(*) FROM audit", 100, false).unwrap();
        assert_eq!(result.rows_affected, None);
        assert_eq!(result.rows[0][0], serde_json::json!(4));
    }

    #[test]
    fn web_sandbox_blocks_attach_file_vacuum_into_and_load_extension() {
        let conn = Connection::open_in_memory().unwrap();
        configure_sqlite_connection(&conn, true).unwrap();
        assert!(sqlite_query_on_conn(&conn, "ATTACH DATABASE '/tmp/evil.db' AS e", 10, true).is_err());
        assert!(sqlite_query_on_conn(&conn, "ATTACH DATABASE ('/tmp/' || 'evil.db') AS e", 10, true).is_err());
        assert!(sqlite_query_on_conn(&conn, "VACUUM INTO '/tmp/evil_vac.db'", 10, true).is_err());
        assert!(sqlite_query_on_conn(&conn, "VACUUM main /* c */ INTO '/tmp/evil_vac.db'", 10, true).is_err());
        assert!(sqlite_query_on_conn(&conn, "SELECT load_extension('foo')", 10, true).is_err());
        // Legitimate :memory: attach and plain VACUUM remain allowed.
        sqlite_query_on_conn(&conn, "ATTACH DATABASE ':memory:' AS aux_mem", 10, true).unwrap();
        sqlite_query_on_conn(&conn, "VACUUM", 10, true).unwrap();
        sqlite_query_on_conn(&conn, "SELECT 'VACUUM INTO' AS s", 10, true).unwrap();
    }
}
