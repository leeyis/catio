// adapted from dbx crates/dbx-core/src/db/duckdb_driver.rs + schema.rs, Apache-2.0
//
// Async-wrapping choice: DuckDbDriver holds Arc<tokio::sync::Mutex<duckdb::Connection>>.
// All Driver methods lock the mutex and call duckdb synchronously *without* spawn_blocking.
// Rationale: duckdb::Connection is !Sync. For DuckDB (local/in-memory, fast ops) doing the sync
// work while holding a tokio async Mutex is acceptable — no network latency, no long blocking.
// The critical correctness requirement for :memory: is satisfied: the SAME Connection instance
// is reused across all calls (no new open per query).
//
// NOTE: the module name `duckdb` shadows the `duckdb` crate. Inside this file we use the crate
// via its canonical name because `use duckdb as ...` re-exports would be confusing; instead we
// rely on `::duckdb` (crate-root) where disambiguation is required. In practice, local `use`
// statements resolve unambiguously because the module file path is src/db/drivers/duckdb.rs and
// the compiler knows `duckdb` at use-site refers to the extern crate, not the module itself.

use async_trait::async_trait;
use duckdb::Connection;
use std::sync::Arc;
use tokio::sync::Mutex;

use crate::db::{DbError, DatabaseType};
use crate::db::dialect::quote_ident;
use crate::db::driver::{ConnectArgs, Driver, TableInfo, TableStructure, ColumnDef, IndexDef, ForeignKeyDef, ErRelation};
use crate::db::result::{QueryResult, ColumnInfo, safe_i64_to_json, binary_to_json};

pub struct DuckDbDriver {
    conn: Arc<Mutex<Connection>>,
    closed: std::sync::atomic::AtomicBool,
    is_query_session: bool,
}

struct DuckQueryCompletion {
    state: Arc<parking_lot::Mutex<Option<Arc<duckdb::InterruptHandle>>>>,
    done: tokio_util::sync::CancellationToken,
}
impl Drop for DuckQueryCompletion {
    fn drop(&mut self) { self.state.lock().take(); self.done.cancel(); }
}

impl DuckDbDriver {
    pub async fn connect(args: &ConnectArgs) -> Result<Self, DbError> {
        let path = args.host.clone();
        // Open in-memory or file connection
        let conn = if path.trim().eq_ignore_ascii_case(":memory:") {
            Connection::open_in_memory()
                .map_err(|e| DbError::ConnectFailed(e.to_string()))?
        } else {
            Connection::open(&path)
                .map_err(|e| DbError::ConnectFailed(e.to_string()))?
        };
        if args.web_sandbox {
            // Web Server security redline: disable DuckDB host filesystem / HTTP external access.
            conn.execute_batch("SET enable_external_access = false")
                .map_err(|e| DbError::ConnectFailed(format!("Failed to lock DuckDB external access: {e}")))?;
        }
        // Validate connectivity with a trivial query
        conn.execute_batch("SELECT 1")
            .map_err(|e| DbError::ConnectFailed(e.to_string()))?;
        Ok(Self { conn: Arc::new(Mutex::new(conn)), closed: std::sync::atomic::AtomicBool::new(false), is_query_session: false })
    }
}

/// Decode Arrow directly: duckdb-rs ValueRef converts DECIMAL(38,s) through a
/// 96-bit rust_decimal mantissa, which can panic. No lossy intermediate conversion.
fn duck_arrow_value(column: &dyn duckdb::arrow::array::Array, row: usize) -> Result<serde_json::Value, DbError> {
    use duckdb::arrow::{array::*, datatypes::*};
    use serde_json::Value as J;
    if column.is_null(row) { return Ok(J::Null); }
    macro_rules! array { ($t:ty) => { column.as_any().downcast_ref::<$t>()
        .ok_or_else(|| DbError::QueryFailed("Unexpected DuckDB Arrow column representation".into()))? }; }
    macro_rules! list { ($t:ty) => {{ let values = array!($t).value(row);
        J::Array((0..values.len()).map(|i| duck_arrow_value(values.as_ref(), i)).collect::<Result<Vec<_>, _>>()?) }}; }
    macro_rules! dictionary { ($t:ty) => {{ let values = array!(DictionaryArray<$t>);
        duck_arrow_value(values.values().as_ref(), values.keys().value(row) as usize)? }}; }
    Ok(match column.data_type() {
        DataType::Boolean => J::Bool(array!(BooleanArray).value(row)),
        DataType::Int8 => safe_i64_to_json(array!(Int8Array).value(row) as i64),
        DataType::Int16 => safe_i64_to_json(array!(Int16Array).value(row) as i64),
        DataType::Int32 => safe_i64_to_json(array!(Int32Array).value(row) as i64),
        DataType::Int64 => safe_i64_to_json(array!(Int64Array).value(row)),
        DataType::UInt8 => safe_i64_to_json(array!(UInt8Array).value(row) as i64),
        DataType::UInt16 => safe_i64_to_json(array!(UInt16Array).value(row) as i64),
        DataType::UInt32 => safe_i64_to_json(array!(UInt32Array).value(row) as i64),
        DataType::UInt64 => { let v = array!(UInt64Array).value(row); if v <= i64::MAX as u64 { safe_i64_to_json(v as i64) } else { J::String(v.to_string()) } },
        DataType::Float32 => { let v = array!(Float32Array).value(row); serde_json::Number::from_f64(v as f64).map(J::Number).unwrap_or_else(|| J::String(v.to_string())) },
        DataType::Float64 => { let v = array!(Float64Array).value(row); serde_json::Number::from_f64(v).map(J::Number).unwrap_or_else(|| J::String(v.to_string())) },
        DataType::Decimal128(_, scale) => J::String(crate::db::result::decimal_i128_to_string(array!(Decimal128Array).value(row), *scale)),
        DataType::Binary => binary_to_json(array!(BinaryArray).value(row)),
        DataType::LargeBinary => binary_to_json(array!(LargeBinaryArray).value(row)),
        DataType::FixedSizeBinary(_) => binary_to_json(array!(FixedSizeBinaryArray).value(row)),
        DataType::List(_) => list!(ListArray),
        DataType::LargeList(_) => list!(LargeListArray),
        DataType::FixedSizeList(_, _) => list!(FixedSizeListArray),
        DataType::Struct(fields) => {
            let value = array!(StructArray);
            J::Object(fields.iter().enumerate().map(|(i, field)| Ok((field.name().clone(),
                duck_arrow_value(value.column(i).as_ref(), row)?))).collect::<Result<_, DbError>>()?)
        }
        DataType::Map(_, _) => {
            let entries = array!(MapArray).value(row);
            J::Array((0..entries.len()).map(|i| Ok(serde_json::json!({
                "key": duck_arrow_value(entries.column(0).as_ref(), i)?,
                "value": duck_arrow_value(entries.column(1).as_ref(), i)?,
            }))).collect::<Result<Vec<_>, DbError>>()?)
        }
        DataType::Union(_, _) => { let values = array!(UnionArray); duck_arrow_value(values.child(values.type_id(row)).as_ref(), values.value_offset(row))? }
        DataType::Dictionary(key, _) => match key.as_ref() {
            DataType::Int8 => dictionary!(Int8Type), DataType::Int16 => dictionary!(Int16Type),
            DataType::Int32 => dictionary!(Int32Type), DataType::Int64 => dictionary!(Int64Type),
            DataType::UInt8 => dictionary!(UInt8Type), DataType::UInt16 => dictionary!(UInt16Type),
            DataType::UInt32 => dictionary!(UInt32Type), DataType::UInt64 => dictionary!(UInt64Type),
            _ => return Err(DbError::Unsupported("Unsupported DuckDB dictionary key type".into())),
        },
        // Arrow's formatter preserves date/time units, timezone, strings, intervals
        // and Decimal256 without converting through epoch integers or Debug dumps.
        _ => J::String(duckdb::arrow::util::display::array_value_to_string(column, row)
            .map_err(|e| DbError::QueryFailed(e.to_string()))?),
    })
}

/// Resolve "main" to the actual DuckDB catalog name via `current_database()`.
/// Adapted from dbx crates/dbx-core/src/schema.rs duckdb_catalog_name, Apache-2.0.
fn resolve_catalog(conn: &Connection, database: &str) -> Result<String, DbError> {
    if database.trim().is_empty() || database == "main" {
        conn.query_row("SELECT current_database()", [], |row| row.get::<_, String>(0))
            .map_err(|e| DbError::QueryFailed(e.to_string()))
    } else {
        Ok(database.to_string())
    }
}

fn duckdb_query_on_conn(conn: &Connection, sql: &str, max_rows: u32) -> Result<QueryResult, DbError> {
    let started_total = std::time::Instant::now();
    if !crate::db::pagination::returns_rows(DatabaseType::Duckdb, sql) {
        let started_exec = std::time::Instant::now();
        let affected = conn.execute(sql, []).map_err(|e| DbError::QueryFailed(e.to_string()))?;
        let execute_ms = started_exec.elapsed().as_millis() as u64;
        return Ok(crate::db::typed_value::mark_binary_columns(QueryResult {
            binary_cells: Vec::new(),
            large_values: Vec::new(),
            columns: vec![],
            rows: vec![],
            rows_affected: Some(affected as u64),
            truncated: false,
            timing: Some(crate::db::result::QueryTiming {
                total_ms: started_total.elapsed().as_millis() as u64,
                connect_ms: Some(0),
                parse_ms: Some(0),
                execute_ms: Some(execute_ms),
                fetch_ms: Some(0),
            }),
            ..Default::default()
        }));
    }
    let started_parse = std::time::Instant::now();
    let mut stmt = conn.prepare(sql).map_err(|e| DbError::QueryFailed(e.to_string()))?;
    let parse_ms = started_parse.elapsed().as_millis() as u64;
    let started_exec = std::time::Instant::now();
    let arrow = stmt.query_arrow([]).map_err(|e| DbError::QueryFailed(e.to_string()))?;
    let execute_ms = started_exec.elapsed().as_millis() as u64;
    let started_fetch = std::time::Instant::now();
    let schema = arrow.get_schema();
    let columns = schema.fields().iter().map(|field| ColumnInfo {
        name: field.name().clone(),
        type_name: match field.data_type() {
            duckdb::arrow::datatypes::DataType::Timestamp(_, Some(_)) => "TIMESTAMPTZ".into(),
            ty => ty.to_string(),
        }, pk: false,
    }).collect();
    let mut rows = Vec::new(); let mut truncated = false;
    'batches: for batch in arrow {
        for row in 0..batch.num_rows() {
            if rows.len() >= max_rows as usize { truncated = true; break 'batches; }
            rows.push(batch.columns().iter().map(|column| duck_arrow_value(column.as_ref(), row))
                .collect::<Result<Vec<_>, _>>()?);
        }
    }
    let fetch_ms = started_fetch.elapsed().as_millis() as u64;
    Ok(crate::db::typed_value::mark_binary_columns(QueryResult {
        binary_cells: Vec::new(),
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
    }))
}

#[async_trait]
impl Driver for DuckDbDriver {
    fn db_type(&self) -> DatabaseType { DatabaseType::Duckdb }

    async fn test(&self) -> Result<String, DbError> {
        let conn = self.conn.lock().await;
        let version: String = conn
            .query_row("SELECT version()", [], |row| row.get(0))
            .map_err(|e| DbError::QueryFailed(e.to_string()))?;
        Ok(format!("DuckDB {}", version))
    }

    async fn exec_statement_batch(&self, statements: crate::db::driver::StatementBatch) -> Result<u64, DbError> {
        let conn = self.conn.clone();
        tokio::task::spawn_blocking(move || {
            let mut conn = conn.blocking_lock();
            let tx = conn.transaction().map_err(|e| DbError::QueryFailed(e.to_string()))?;
            let mut affected = 0u64;
            for s in statements {
                affected += tx.execute(s?.as_str(), []).map_err(|e| DbError::QueryFailed(e.to_string()))? as u64;
            }
            tx.commit().map_err(|e| DbError::QueryFailed(e.to_string()))?;
            Ok(affected)
        }).await.map_err(|e| DbError::QueryFailed(e.to_string()))?
    }

    async fn exec_checked_dml_batch(
        &self,
        statements: &[crate::db::driver::CheckedStatement],
    ) -> Result<Vec<u64>, DbError> {
        let validated = crate::db::driver::validate_checked_dml_statements(DatabaseType::Duckdb, statements)?;
        if validated.is_empty() {
            return Ok(Vec::new());
        }
        let conn = self.conn.clone();
        tokio::task::spawn_blocking(move || {
            let mut conn = conn.blocking_lock();
            let tx = conn.transaction().map_err(|e| DbError::QueryFailed(e.to_string()))?;
            let mut counts = Vec::with_capacity(validated.len());
            for (idx, (sql, expected)) in validated.iter().enumerate() {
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

    fn supports_query_cancel(&self) -> bool { true }
    fn close(&self) {self.closed.store(true,std::sync::atomic::Ordering::SeqCst);}
    async fn fork_query_session(&self) -> Result<Arc<dyn Driver>,DbError> {
        if self.closed.load(std::sync::atomic::Ordering::SeqCst) {return Err(DbError::NotFound("closed connection".into()));}
        let conn=self.conn.lock().await.try_clone().map_err(|e|DbError::ConnectFailed(e.to_string()))?;
        Ok(Arc::new(Self{conn:Arc::new(Mutex::new(conn)),closed:std::sync::atomic::AtomicBool::new(false),is_query_session:true}))
    }
    async fn transaction_state(&self) -> Result<crate::db::query_session::TransactionState,DbError> {
        use crate::db::query_session::TransactionState as T;
        if self.closed.load(std::sync::atomic::Ordering::SeqCst) {return Err(DbError::NotFound("closed SQL session".into()));}
        let conn=self.conn.lock().await;
        // duckdb-rs 1.10503.1 exposes is_autocommit(), but its implementation is
        // a literal 'true'. Observe two actual transaction IDs while holding the
        // same connection lock: autocommit creates a new transaction per probe.
        let probe=||conn.query_row("SELECT CAST(system.main.txid_current() AS VARCHAR)",[],|r|r.get::<_,String>(0));
        match probe().and_then(|first|probe().map(|second|(first,second))) {
            Ok((first,second))=>Ok(if first==second {T::Active}else{T::Idle}),
            Err(e) if e.to_string().to_ascii_lowercase().contains("aborted")=>Ok(T::Failed),
            Err(_)=>Ok(T::Unknown),
        }
    }
    async fn close_query_session(&self) -> Result<(),DbError> {
        self.close();let conn=self.conn.lock().await;
        if let Err(error)=conn.execute_batch("ROLLBACK") {
            if !error.to_string().to_ascii_lowercase().contains("no transaction is active") {return Err(DbError::QueryFailed(error.to_string()));}
        }
        Ok(())
    }

    async fn query(&self, sql: &str, max_rows: u32) -> Result<QueryResult, DbError> {
        self.query_cancellable(sql, max_rows, None, tokio_util::sync::CancellationToken::new()).await
    }

    async fn query_with_default_namespace(&self, sql: &str, max_rows: u32, namespace: Option<&str>) -> Result<QueryResult, DbError> {
        self.query_cancellable(sql, max_rows, namespace, tokio_util::sync::CancellationToken::new()).await
    }

    async fn query_cancellable(&self, sql: &str, max_rows: u32, namespace: Option<&str>, cancel: tokio_util::sync::CancellationToken) -> Result<QueryResult, DbError> {
        let conn = tokio::select! {
            _ = cancel.cancelled() => return Err(DbError::Cancelled),
            conn = self.conn.clone().lock_owned() => conn,
        };
        if self.closed.load(std::sync::atomic::Ordering::SeqCst) {return Err(DbError::NotFound("closed SQL session".into()));}
        let state = Arc::new(parking_lot::Mutex::new(Some(conn.interrupt_handle())));
        let done = tokio_util::sync::CancellationToken::new();
        let watcher_state = state.clone(); let watcher_done = done.clone(); let watcher_cancel = cancel.clone();
        let watcher = tokio::spawn(async move {
            tokio::select! { _ = watcher_done.cancelled() => return, _ = watcher_cancel.cancelled() => {} }
            loop {
                // Checking the active handle and interrupting are one critical section.
                // Completion clears it BEFORE releasing the connection: never interrupt
                // the next tab's query. Repetition closes the cancel-before-start race.
                if let Some(handle) = watcher_state.lock().as_ref() { handle.interrupt(); }
                tokio::select! {
                    _ = watcher_done.cancelled() => break,
                    _ = tokio::time::sleep(std::time::Duration::from_millis(10)) => {}
                }
            }
        });
        let abandoned = cancel.clone().drop_guard();
        let sql = sql.to_string(); let namespace = namespace.map(str::to_string);
        let is_query_session=self.is_query_session;
        let result = tokio::task::spawn_blocking(move || {
            let _completion = DuckQueryCompletion { state: state.clone(), done };
            if cancel.is_cancelled() { return Err(DbError::Cancelled); }
            let result = (|| {
                let original = if let Some(schema) = namespace.as_deref().filter(|s| !s.trim().is_empty() && !crate::db::pagination::transaction_control(DatabaseType::Duckdb,&sql)) {
                    let current: String = conn.query_row("SELECT current_schema()", [], |r| r.get(0))
                        .map_err(|e| DbError::QueryFailed(e.to_string()))?;
                    conn.execute_batch(&format!("USE {}", quote_ident(DatabaseType::Duckdb, schema)))
                        .map_err(|e| DbError::QueryFailed(e.to_string()))?;
                    if is_query_session {None}else{Some(current)}
                } else { None };
                let result = duckdb_query_on_conn(&conn, &sql, max_rows);
                // Stop interrupts before restoring session state; the lock is still held.
                state.lock().take();
                if let Some(original) = original {
                    conn.execute_batch(&format!("USE {}", quote_ident(DatabaseType::Duckdb, &original)))
                        .map_err(|e| DbError::QueryFailed(e.to_string()))?;
                }
                result
            })();
            if result.is_err() && cancel.is_cancelled() { Err(DbError::Cancelled) } else { result }
        }).await.map_err(|e| DbError::QueryFailed(e.to_string()))?;
        let _ = watcher.await;
        let _ = abandoned.disarm();
        result
    }

    async fn default_namespace(&self)->Result<Option<String>,DbError> {
        let result=self.query("SELECT current_schema()",1).await?;
        Ok(result.rows.first().and_then(|r|r.first()).and_then(|v|v.as_str()).filter(|s|!s.is_empty()).map(str::to_string))
    }
    async fn list_schemas(&self) -> Result<Vec<String>, DbError> {
        // adapted from dbx crates/dbx-core/src/schema.rs duckdb_list_schemas, Apache-2.0
        // Query information_schema.schemata, excluding system schemas.
        let conn = self.conn.lock().await;
        let catalog = resolve_catalog(&conn, "main")?;
        let mut stmt = conn.prepare(
            "SELECT schema_name FROM information_schema.schemata \
             WHERE catalog_name = ? \
               AND schema_name NOT IN ('information_schema', 'pg_catalog') \
             ORDER BY schema_name",
        ).map_err(|e| DbError::QueryFailed(e.to_string()))?;

        let rows = stmt.query_map([catalog.as_str()], |row| row.get::<_, String>(0))
            .map_err(|e| DbError::QueryFailed(e.to_string()))?;

        let mut schemas = Vec::new();
        for item in rows {
            let name = item.map_err(|e| DbError::QueryFailed(e.to_string()))?;
            schemas.push(name);
        }
        Ok(schemas)
    }

    async fn list_tables(&self, schema: &str) -> Result<Vec<TableInfo>, DbError> {
        // adapted from dbx crates/dbx-core/src/schema.rs duckdb_query_tables_in_database, Apache-2.0
        let conn = self.conn.lock().await;
        let catalog = resolve_catalog(&conn, "main")?;
        let schema_name = if schema.is_empty() { "main" } else { schema };

        let mut stmt = conn.prepare(
            "SELECT table_name, table_type \
             FROM information_schema.tables \
             WHERE table_catalog = ? AND table_schema = ? \
             ORDER BY table_name",
        ).map_err(|e| DbError::QueryFailed(e.to_string()))?;

        let rows = stmt.query_map(
            [catalog.as_str(), schema_name],
            |row| {
                let name: String = row.get(0)?;
                let ttype: String = row.get(1)?;
                Ok((name, ttype))
            },
        ).map_err(|e| DbError::QueryFailed(e.to_string()))?;

        let mut tables = Vec::new();
        for item in rows {
            let (name, ttype) = item.map_err(|e| DbError::QueryFailed(e.to_string()))?;
            // DuckDB table_type values: "BASE TABLE", "VIEW", "LOCAL TEMPORARY"
            let kind = if ttype.to_uppercase().contains("VIEW") { "view" } else { "table" };
            tables.push(TableInfo { name, kind: kind.into(), rows_estimate: None });
        }
        Ok(tables)
    }

    async fn table_structure(&self, schema: &str, table: &str) -> Result<TableStructure, DbError> {
        // adapted from dbx crates/dbx-core/src/schema.rs duckdb_query_columns_in_database_with_attached, Apache-2.0
        let conn = self.conn.lock().await;
        let catalog = resolve_catalog(&conn, "main")?;
        let schema_name = if schema.is_empty() { "main" } else { schema };

        // ---- PK columns via information_schema.table_constraints + key_column_usage ----
        let mut pk_stmt = conn.prepare(
            "SELECT kcu.column_name \
             FROM information_schema.table_constraints tc \
             JOIN information_schema.key_column_usage kcu \
               ON tc.constraint_name = kcu.constraint_name \
              AND tc.table_schema    = kcu.table_schema \
              AND tc.table_name      = kcu.table_name \
             WHERE tc.constraint_type = 'PRIMARY KEY' \
               AND tc.table_catalog = ? \
               AND tc.table_schema  = ? \
               AND tc.table_name    = ? \
             ORDER BY kcu.ordinal_position",
        ).map_err(|e| DbError::QueryFailed(e.to_string()))?;

        let pk_rows = pk_stmt.query_map(
            [catalog.as_str(), schema_name, table],
            |row| row.get::<_, String>(0),
        ).map_err(|e| DbError::QueryFailed(e.to_string()))?;

        let primary_keys: std::collections::HashSet<String> = pk_rows
            .filter_map(|r| r.ok())
            .collect();

        // ---- FK info via information_schema.referential_constraints + key_column_usage ----
        // DuckDB FK introspection is limited; best-effort via constraint tables.
        let fks_result = query_fks(&conn, &catalog, schema_name, table);
        let (fk_cols, fks) = fks_result.unwrap_or_else(|_| (std::collections::HashSet::new(), vec![]));

        // ---- Indexes via duckdb_indexes() table function ----
        // DuckDB has limited index introspection; use duckdb_indexes() if available, else empty.
        let indexes = query_indexes(&conn, schema_name, table).unwrap_or_else(|_| vec![]);

        // ---- Per-column comments via duckdb_columns() (DuckDB-specific view) ----
        // Best-effort: empty map if the view/column is unavailable.
        let column_comments = query_column_comments(&conn, &catalog, schema_name, table)
            .unwrap_or_default();

        // ---- Table comment via duckdb_tables() (DuckDB-specific view) ----
        let table_comment = query_table_comment(&conn, &catalog, schema_name, table)
            .unwrap_or_default();

        // Build uni_cols from indexes for "UNI" annotation
        let uni_cols: std::collections::HashSet<String> = indexes.iter()
            .filter(|idx| idx.unique && !idx.columns.contains(','))
            .map(|idx| idx.columns.trim().to_string())
            .filter(|c| !c.is_empty())
            .collect();

        // ---- Columns via information_schema.columns ----
        let mut col_stmt = conn.prepare(
            "SELECT column_name, data_type, is_nullable, column_default \
             FROM information_schema.columns \
             WHERE table_catalog = ? AND table_schema = ? AND table_name = ? \
             ORDER BY ordinal_position",
        ).map_err(|e| DbError::QueryFailed(e.to_string()))?;

        let col_rows = col_stmt.query_map(
            [catalog.as_str(), schema_name, table],
            |row| {
                let name: String = row.get(0)?;
                let type_name: String = row.get(1)?;
                let is_nullable: String = row.get(2).unwrap_or_else(|_| "YES".to_string());
                let default: Option<String> = row.get(3)?;
                Ok((name, type_name, is_nullable, default))
            },
        ).map_err(|e| DbError::QueryFailed(e.to_string()))?;

        let columns: Vec<ColumnDef> = col_rows
            .filter_map(|r| r.ok())
            .map(|(name, type_name, is_nullable, default)| {
                let nullable = is_nullable.eq_ignore_ascii_case("YES");
                // Key precedence: PK > FK > UNI > ""
                let key = if primary_keys.contains(&name) {
                    "PK"
                } else if fk_cols.contains(&name) {
                    "FK"
                } else if uni_cols.contains(&name) {
                    "UNI"
                } else {
                    ""
                };
                let comment = column_comments.get(&name).cloned().unwrap_or_default();
                ColumnDef {
                    name,
                    type_name,
                    nullable,
                    default,
                    key: key.into(),
                    comment,
                }
            })
            .collect();

        let mut indexes = indexes;
        for ix in &mut indexes {
            ix.column_defs = crate::db::native_ddl::build_index_column_defs(&ix.columns, &columns);
        }

        let constraints = query_duckdb_constraints(&conn, &catalog, schema_name, table).unwrap_or_default();

        // DuckDB 暂无表级触发器概念(本驱动不内省触发器)。
        Ok(TableStructure {
            comment: table_comment,
            columns,
            indexes,
            fks,
            triggers: Vec::new(),
            constraints,
            partitions: Vec::new(),
            options: None,
        })
    }

    async fn table_ddl(
        &self,
        schema: &str,
        table: &str,
        include_storage: bool,
    ) -> Result<crate::db::driver::NativeDdlResult, DbError> {
        let conn = self.conn.lock().await;
        let catalog = resolve_catalog(&conn, "main")?;
        let eff_schema = if schema.is_empty() { "main" } else { schema };
        let table_sql: Option<String> = conn
            .query_row(
                "SELECT sql FROM duckdb_tables() \
                 WHERE database_name = ? AND schema_name = ? AND table_name = ?",
                [catalog.as_str(), eff_schema, table],
                |r| r.get::<_, Option<String>>(0),
            )
            .ok()
            .flatten();

        let Some(raw_sql) = table_sql.filter(|s| !s.trim().is_empty()) else {
            drop(conn);
            let st = self.table_structure(schema, table).await?;
            return Ok(crate::db::native_ddl::reconstruct_table_ddl(
                DatabaseType::Duckdb,
                Some(eff_schema),
                table,
                &st,
                include_storage,
            ));
        };

        let mut parts: Vec<String> = Vec::new();
        let trimmed = raw_sql.trim();
        parts.push(if trimmed.ends_with(';') {
            trimmed.to_string()
        } else {
            format!("{trimmed};")
        });

        // Indexes
        if let Ok(mut stmt) = conn.prepare(
            "SELECT sql FROM duckdb_indexes() WHERE schema_name = ? AND table_name = ? ORDER BY index_name",
        ) {
            if let Ok(rows) = stmt.query_map([eff_schema, table], |r| r.get::<_, Option<String>>(0)) {
                for sql in rows.flatten().flatten() {
                    let s = sql.trim();
                    if !s.is_empty() {
                        parts.push(if s.ends_with(';') { s.to_string() } else { format!("{s};") });
                    }
                }
            }
        }

        // Table & column comments
        let qtable = crate::db::dialect::qualified_table(DatabaseType::Duckdb, true, Some(eff_schema), table);
        if let Ok(tcomment) = query_table_comment(&conn, &catalog, eff_schema, table) {
            if !tcomment.trim().is_empty() {
                parts.push(format!(
                    "COMMENT ON TABLE {qtable} IS {};",
                    crate::db::dialect::quote_literal(tcomment.trim())
                ));
            }
        }
        if let Ok(ccomments) = query_column_comments(&conn, &catalog, eff_schema, table) {
            let mut sorted: Vec<_> = ccomments.into_iter().collect();
            sorted.sort_by(|a, b| a.0.cmp(&b.0));
            for (cname, ctext) in sorted {
                if !ctext.trim().is_empty() {
                    parts.push(format!(
                        "COMMENT ON COLUMN {qtable}.{} IS {};",
                        crate::db::dialect::quote_ident(DatabaseType::Duckdb, &cname),
                        crate::db::dialect::quote_literal(ctext.trim())
                    ));
                }
            }
        }

        Ok(crate::db::driver::NativeDdlResult {
            source: "native".into(),
            ddl: parts.join("\n"),
            warnings: Vec::new(),
            engine_detail: Some("duckdb_tables()".into()),
        })
    }

    async fn list_extended_objects(
        &self,
        schema: &str,
    ) -> Result<crate::db::driver::ExtendedObjects, DbError> {
        let conn = self.conn.lock().await;
        let eff_schema = if schema.is_empty() { "main" } else { schema };
        let mut ext = crate::db::driver::ExtendedObjects::default();

        if let Ok(mut stmt) = conn.prepare(
            "SELECT sequence_name, start_value, increment_by, comment \
             FROM duckdb_sequences() WHERE schema_name = ? ORDER BY sequence_name",
        ) {
            if let Ok(rows) = stmt.query_map([eff_schema], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, Option<i64>>(1).ok().flatten(),
                    r.get::<_, Option<i64>>(2).ok().flatten(),
                    r.get::<_, Option<String>>(3).ok().flatten(),
                ))
            }) {
                for (name, start, inc, comment) in rows.flatten() {
                    let detail = match (start, inc) {
                        (Some(s), Some(i)) => Some(format!("START {s} INCREMENT {i}")),
                        _ => None,
                    };
                    ext.sequences.push(crate::db::driver::ExtendedObjectItem {
                        name,
                        schema: Some(eff_schema.to_string()),
                        detail,
                        comment,
                    });
                }
            }
        }

        if let Ok(mut stmt) = conn.prepare(
            "SELECT type_name, logical_type, comment \
             FROM duckdb_types() WHERE schema_name = ? AND NOT internal ORDER BY type_name",
        ) {
            if let Ok(rows) = stmt.query_map([eff_schema], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, Option<String>>(1).ok().flatten(),
                    r.get::<_, Option<String>>(2).ok().flatten(),
                ))
            }) {
                for (name, logical_type, comment) in rows.flatten() {
                    ext.custom_types.push(crate::db::driver::ExtendedObjectItem {
                        name,
                        schema: Some(eff_schema.to_string()),
                        detail: logical_type,
                        comment,
                    });
                }
            }
        }

        Ok(ext)
    }

    async fn er_relations(&self, schema: &str) -> Result<Vec<ErRelation>, DbError> {
        let conn=self.conn.lock().await;
        let catalog=resolve_catalog(&conn,"main")?;
        let namespace=if schema.is_empty(){"main"}else{schema};
        let mut stmt=conn.prepare("SELECT k.table_name,k.column_name,p.table_name,p.column_name,k.table_schema,p.table_schema,k.constraint_name,k.ordinal_position \
            FROM information_schema.table_constraints c JOIN information_schema.key_column_usage k \
            ON c.constraint_catalog=k.constraint_catalog AND c.constraint_schema=k.constraint_schema AND c.constraint_name=k.constraint_name AND c.table_name=k.table_name \
            JOIN information_schema.referential_constraints r ON c.constraint_catalog=r.constraint_catalog AND c.constraint_schema=r.constraint_schema AND c.constraint_name=r.constraint_name \
            JOIN information_schema.key_column_usage p ON r.unique_constraint_catalog=p.constraint_catalog AND r.unique_constraint_schema=p.constraint_schema AND r.unique_constraint_name=p.constraint_name \
            AND p.ordinal_position=k.position_in_unique_constraint \
            WHERE c.constraint_type='FOREIGN KEY' AND k.table_catalog=? AND k.table_schema=? ORDER BY k.table_name,k.constraint_name,k.ordinal_position")
            .map_err(|e|DbError::QueryFailed(e.to_string()))?;
        let rows=stmt.query_map([catalog.as_str(),namespace],|r|Ok(ErRelation{
            from:r.get(0)?,from_col:r.get(1)?,to:r.get(2)?,to_col:r.get(3)?,from_schema:Some(r.get(4)?),to_schema:Some(r.get(5)?),constraint_id:Some(r.get(6)?),
            ordinal:Some(r.get::<_,i64>(7)? as u32),column_count:None,
        })).map_err(|e|DbError::QueryFailed(e.to_string()))?.collect::<Result<Vec<_>,_>>().map_err(|e|DbError::QueryFailed(e.to_string()))?;
        Ok(ErRelation::complete_groups(rows))
    }
}

/// Query foreign keys for a table from information_schema.
/// Returns (set of FK column names, list of ForeignKeyDef).
/// Best-effort: returns empty on any error (DuckDB FK introspection is limited).
fn query_fks(
    conn: &Connection,
    catalog: &str,
    schema: &str,
    table: &str,
) -> Result<(std::collections::HashSet<String>, Vec<ForeignKeyDef>), DbError> {
    // DuckDB supports information_schema.referential_constraints in newer versions;
    // use a JOIN approach on constraint tables similar to the PK query.
    let sql = "SELECT \
                 kcu.column_name, \
                 ccu.table_schema, \
                 ccu.table_name, \
                 ccu.column_name \
               FROM information_schema.table_constraints tc \
               JOIN information_schema.key_column_usage kcu \
                 ON tc.constraint_name = kcu.constraint_name \
                AND tc.table_schema    = kcu.table_schema \
                AND tc.table_name      = kcu.table_name \
               JOIN information_schema.referential_constraints rc \
                 ON tc.constraint_name = rc.constraint_name \
                AND tc.table_schema    = rc.constraint_schema \
               JOIN information_schema.key_column_usage ccu \
                 ON rc.unique_constraint_name = ccu.constraint_name \
                AND rc.unique_constraint_schema = ccu.constraint_schema \
               WHERE tc.constraint_type = 'FOREIGN KEY' \
                 AND tc.table_catalog = ? \
                 AND tc.table_schema  = ? \
                 AND tc.table_name    = ? \
               ORDER BY kcu.ordinal_position";

    let mut stmt = conn.prepare(sql)
        .map_err(|e| DbError::QueryFailed(e.to_string()))?;

    let rows = stmt.query_map(
        [catalog, schema, table],
        |row| {
            let from_col: String = row.get(0)?;
            let ref_schema: String = row.get(1)?;
            let ref_table: String = row.get(2)?;
            let ref_col: String = row.get(3)?;
            Ok((from_col, ref_schema, ref_table, ref_col))
        },
    ).map_err(|e| DbError::QueryFailed(e.to_string()))?;

    let mut fk_cols = std::collections::HashSet::new();
    let mut fks = Vec::new();

    for item in rows {
        let (from_col, ref_schema, ref_table, ref_col) = item
            .map_err(|e| DbError::QueryFailed(e.to_string()))?;
        fk_cols.insert(from_col.clone());
        fks.push(ForeignKeyDef {
            column: from_col,
            references: format!("{}.{}.{}", ref_schema, ref_table, ref_col),
            on_delete: "NO ACTION".into(),
            on_update: "NO ACTION".into(),
            // DuckDB 当前内省查询未带出约束名;留空,前端不提供删除外键入口。
            constraint_name: None,
        });
    }

    Ok((fk_cols, fks))
}

/// Query indexes for a table using the duckdb_indexes() table function.
/// Returns empty Vec on any error (DuckDB index introspection is limited).
fn query_indexes(
    conn: &Connection,
    schema: &str,
    table: &str,
) -> Result<Vec<IndexDef>, DbError> {
    // duckdb_indexes() is a DuckDB-specific table function available in DuckDB >= 0.8
    let mut stmt = conn.prepare(
        "SELECT index_name, is_unique, sql \
         FROM duckdb_indexes() \
         WHERE schema_name = ? AND table_name = ? \
         ORDER BY index_name",
    ).map_err(|e| DbError::QueryFailed(e.to_string()))?;

    let rows = stmt.query_map(
        [schema, table],
        |row| {
            let name: String = row.get(0)?;
            let unique: bool = row.get(1)?;
            let sql: Option<String> = row.get(2)?;
            Ok((name, unique, sql))
        },
    ).map_err(|e| DbError::QueryFailed(e.to_string()))?;

    let mut indexes = Vec::new();
    for item in rows {
        let (name, unique, sql) = item
            .map_err(|e| DbError::QueryFailed(e.to_string()))?;
        // Extract column list from the SQL string (best effort)
        let columns = extract_index_columns(sql.as_deref()).unwrap_or_default();
        indexes.push(IndexDef {
            name,
            columns,
            unique,
            method: "art".into(), // DuckDB uses Adaptive Radix Tree (ART) indexes
            ..Default::default()
        });
    }

    Ok(indexes)
}

/// Query per-column comments from the DuckDB-specific `duckdb_columns()` view.
/// Returns a map of column_name → comment (only non-empty comments are kept).
/// Best-effort: returns empty map on any error (older DuckDB without the comment column).
fn query_column_comments(
    conn: &Connection,
    catalog: &str,
    schema: &str,
    table: &str,
) -> Result<std::collections::HashMap<String, String>, DbError> {
    let mut stmt = conn.prepare(
        "SELECT column_name, comment \
         FROM duckdb_columns() \
         WHERE database_name = ? AND schema_name = ? AND table_name = ?",
    ).map_err(|e| DbError::QueryFailed(e.to_string()))?;

    let rows = stmt.query_map(
        [catalog, schema, table],
        |row| {
            let name: String = row.get(0)?;
            let comment: Option<String> = row.get(1)?;
            Ok((name, comment))
        },
    ).map_err(|e| DbError::QueryFailed(e.to_string()))?;

    let mut map = std::collections::HashMap::new();
    for item in rows {
        let (name, comment) = item.map_err(|e| DbError::QueryFailed(e.to_string()))?;
        if let Some(c) = comment.filter(|s| !s.is_empty()) {
            map.insert(name, c);
        }
    }
    Ok(map)
}

/// Query the table-level comment from the DuckDB-specific `duckdb_tables()` view.
/// Best-effort: returns empty string on any error (older DuckDB without the comment column).
fn query_table_comment(
    conn: &Connection,
    catalog: &str,
    schema: &str,
    table: &str,
) -> Result<String, DbError> {
    let comment: Option<String> = conn.query_row(
        "SELECT comment FROM duckdb_tables() \
         WHERE database_name = ? AND schema_name = ? AND table_name = ?",
        [catalog, schema, table],
        |row| row.get::<_, Option<String>>(0),
    ).map_err(|e| DbError::QueryFailed(e.to_string()))?;
    Ok(comment.unwrap_or_default())
}

fn query_duckdb_constraints(
    conn: &Connection,
    catalog: &str,
    schema: &str,
    table: &str,
) -> Result<Vec<crate::db::driver::ConstraintDef>, DbError> {
    let mut stmt = conn
        .prepare(
            "SELECT constraint_index, constraint_type, constraint_text \
             FROM duckdb_constraints() \
             WHERE database_name = ? AND schema_name = ? AND table_name = ? \
             ORDER BY constraint_index",
        )
        .map_err(|e| DbError::QueryFailed(e.to_string()))?;
    let rows = stmt
        .query_map([catalog, schema, table], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        })
        .map_err(|e| DbError::QueryFailed(e.to_string()))?;
    let mut out = Vec::new();
    for row in rows.flatten() {
        let (idx, kind, text) = row;
        if kind.eq_ignore_ascii_case("NOT NULL") || kind.eq_ignore_ascii_case("FOREIGN KEY") {
            continue;
        }
        out.push(crate::db::driver::ConstraintDef {
            name: format!("{}_{}", kind.to_ascii_lowercase().replace(' ', "_"), idx),
            kind,
            expression: text,
            columns: Vec::new(),
            enforced: Some(true),
        });
    }
    Ok(out)
}

/// Extract column names from a DuckDB CREATE INDEX SQL string.
/// E.g.: "CREATE INDEX idx ON t(col1, col2)" → "col1, col2"
/// Returns None if the SQL is malformed or not parseable.
fn extract_index_columns(sql: Option<&str>) -> Option<String> {
    let sql = sql?;
    let open = sql.find('(')?;
    let close = sql.rfind(')')?;
    if open >= close {
        return None;
    }
    Some(sql[open + 1..close].trim().to_string())
}

#[cfg(test)]
mod comment_tests {
    use super::*;

    /// 端到端：建表 + COMMENT ON，验证列注释与表注释被读出并填入结构。
    #[tokio::test]
    async fn structure_populates_column_and_table_comments() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE t (id INTEGER PRIMARY KEY, name VARCHAR); \
             COMMENT ON TABLE t IS 'people table'; \
             COMMENT ON COLUMN t.name IS 'full name';",
        ).unwrap();
        let driver = DuckDbDriver { conn: Arc::new(Mutex::new(conn)), closed: std::sync::atomic::AtomicBool::new(false), is_query_session: false };

        let st = driver.table_structure("main", "t").await.unwrap();
        assert_eq!(st.comment, "people table", "表注释应来自 duckdb_tables().comment");

        let name_col = st.columns.iter().find(|c| c.name == "name").unwrap();
        assert_eq!(name_col.comment, "full name", "列注释应来自 duckdb_columns().comment");

        let id_col = st.columns.iter().find(|c| c.name == "id").unwrap();
        assert_eq!(id_col.comment, "", "无注释的列保持空字符串");
    }
}
