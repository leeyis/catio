// adapted from dbx crates/dbx-core/src/db/sqlserver.rs, Apache-2.0
use async_trait::async_trait;
use futures_util::TryStreamExt;
use std::sync::Arc;
use tiberius::{AuthMethod, Client, ColumnData, Config, FromSql, QueryItem};
use tokio::net::TcpStream;
use tokio::sync::Mutex;
use tokio_util::compat::{Compat, TokioAsyncWriteCompatExt};

use crate::db::{DatabaseType, DbError};
use crate::db::driver::{
    ColumnDef, ConnectArgs, Driver, ErRelation, ForeignKeyDef, IndexDef, TableInfo, TableStructure, TriggerDef,
};
use crate::db::result::{binary_to_json, safe_i64_to_json, ColumnInfo, QueryResult};

/// Column introspection SQL for SQL Server. `s`/`t` are already single-quote-escaped.
/// Column 5 (0-based) is the column comment from sys.extended_properties (MS_Description, class=1).
fn sqlserver_columns_sql(s: &str, t: &str) -> String {
    format!(
        "SELECT c.COLUMN_NAME, CASE WHEN c.DATA_TYPE IN ('char','varchar','nchar','nvarchar','binary','varbinary') THEN c.DATA_TYPE+'('+CASE WHEN c.CHARACTER_MAXIMUM_LENGTH=-1 THEN 'max' ELSE CAST(c.CHARACTER_MAXIMUM_LENGTH AS varchar(20)) END+')' WHEN c.DATA_TYPE IN ('decimal','numeric') THEN c.DATA_TYPE+'('+CAST(c.NUMERIC_PRECISION AS varchar(20))+','+CAST(c.NUMERIC_SCALE AS varchar(20))+')' WHEN c.DATA_TYPE IN ('datetime2','datetimeoffset','time') THEN c.DATA_TYPE+'('+CAST(c.DATETIME_PRECISION AS varchar(20))+')' ELSE c.DATA_TYPE END, c.IS_NULLABLE, c.COLUMN_DEFAULT, \
         CASE WHEN kcu.COLUMN_NAME IS NOT NULL THEN 1 ELSE 0 END AS IS_PK, \
         CAST(( \
           SELECT ep.value FROM sys.extended_properties ep \
           WHERE ep.class = 1 \
             AND ep.major_id = OBJECT_ID('{s}.{t}') \
             AND ep.minor_id = COLUMNPROPERTY(OBJECT_ID('{s}.{t}'), c.COLUMN_NAME, 'ColumnId') \
             AND ep.name = 'MS_Description' \
         ) AS NVARCHAR(MAX)) AS COL_COMMENT \
         FROM INFORMATION_SCHEMA.COLUMNS c \
         LEFT JOIN INFORMATION_SCHEMA.KEY_COLUMN_USAGE kcu \
           ON c.TABLE_SCHEMA = kcu.TABLE_SCHEMA \
           AND c.TABLE_NAME = kcu.TABLE_NAME \
           AND c.COLUMN_NAME = kcu.COLUMN_NAME \
           AND kcu.CONSTRAINT_NAME IN ( \
             SELECT CONSTRAINT_NAME FROM INFORMATION_SCHEMA.TABLE_CONSTRAINTS \
             WHERE CONSTRAINT_TYPE = 'PRIMARY KEY' \
               AND TABLE_SCHEMA = '{s}' AND TABLE_NAME = '{t}' \
           ) \
         WHERE c.TABLE_SCHEMA = '{s}' AND c.TABLE_NAME = '{t}' \
         ORDER BY c.ORDINAL_POSITION"
    )
}

/// Table-comment SQL for SQL Server (sys.extended_properties, class=1, minor_id=0, MS_Description).
fn sqlserver_table_comment_sql(s: &str, t: &str) -> String {
    format!(
        "SELECT CAST(ep.value AS NVARCHAR(MAX)) AS TBL_COMMENT \
         FROM sys.extended_properties ep \
         WHERE ep.class = 1 AND ep.minor_id = 0 \
           AND ep.major_id = OBJECT_ID('{s}.{t}') \
           AND ep.name = 'MS_Description'"
    )
}

/// Tiberius client wrapped in a mutex because `Client` needs `&mut self` for queries.
pub struct SqlServerDriver {
    client: Arc<Mutex<Client<Compat<TcpStream>>>>,
    args: ConnectArgs,
    shutdown: std::net::TcpStream,
    closed: std::sync::atomic::AtomicBool,
}

// Adapted from DBX's SQL Server transport decision: RPC sp_executesql must not
// change @@TRANCOUNT or own a #temp table that must survive into a later query.
async fn sqlserver_control(client: &mut Client<Compat<TcpStream>>, sql: &str) -> Result<(),DbError> {
    client.simple_query(sql).await.map_err(|e|DbError::QueryFailed(e.to_string()))?
        .into_results().await.map_err(|e|DbError::QueryFailed(e.to_string()))?;
    Ok(())
}
fn needs_session_batch(sql: &str) -> bool {
    let Ok(words)=crate::db::pagination::statement_words(DatabaseType::Sqlserver,sql) else { return true; };
    // A # inside a CREATE statement may be a quoted temp-table name. Routing an
    // ordinary CREATE conservatively as a batch has no affected-row ambiguity.
    if words.first().is_some_and(|w|w=="CREATE") && sql.contains('#') {return true;}
    if words.first().is_some_and(|w|matches!(w.as_str(),"SET"|"USE"|"DECLARE"|"PRINT")) { return true; }
    if words.iter().any(|w|matches!(w.as_str(),"COMMIT"|"ROLLBACK")) { return true; }
    if words.windows(2).any(|pair|pair[0]=="BEGIN" && matches!(pair[1].as_str(),"TRAN"|"TRANSACTION"|"DISTRIBUTED")) { return true; }
    words.first().is_some_and(|w|matches!(w.as_str(),"CREATE"|"ALTER")) &&
        words.iter().take(4).any(|w|matches!(w.as_str(),"SCHEMA"|"VIEW"|"FUNCTION"|"PROCEDURE"|"TRIGGER"))
}

/// Hold the exclusive client until rollback completes, even if the caller drops its future.
struct PendingTransaction {
    client: Option<tokio::sync::OwnedMutexGuard<Client<Compat<TcpStream>>>>,
}

impl Drop for PendingTransaction {
    fn drop(&mut self) {
        if let Some(mut client) = self.client.take() {
            if let Ok(runtime) = tokio::runtime::Handle::try_current() {
                runtime.spawn(async move {
                    let _ = sqlserver_control(&mut client, "IF @@TRANCOUNT > 0 ROLLBACK TRANSACTION").await;
                });
            }
        }
    }
}

/// SQL Server (`tiberius 0.12.3`) does not support TLS client certificates (mTLS).
/// Fail closed with `DbError::Unsupported` whenever `client_cert_path` or `client_key_path` is set,
/// matching `capabilities.mtls == false`.
pub(crate) fn validate_sqlserver_mtls(args: &ConnectArgs) -> Result<(), DbError> {
    if args.has_client_mtls() {
        return Err(DbError::Unsupported(
            "SQL Server driver (tiberius 0.12) does not support mTLS client certificates".into(),
        ));
    }
    Ok(())
}

impl SqlServerDriver {
    pub async fn connect(args: &ConnectArgs) -> Result<Self, DbError> {
        validate_sqlserver_mtls(args)?;
        let port = args.port;
        let host = args.host.clone();
        let user = args.user.clone();
        let pass = args.secret.clone().unwrap_or_default();
        let database = args.database.clone();

        let mut config = Config::new();
        // Use original logical hostname for TLS SNI when tunneled through 127.0.0.1:<local_port>,
        // while dialing the actual TCP socket at (args.host, args.port).
        config.host(
            args.tls_server_name
                .as_deref()
                .filter(|s| !s.is_empty())
                .unwrap_or(&host),
        );
        config.port(port);
        config.authentication(AuthMethod::sql_server(&user, &pass));
        if let Some(db) = &database {
            config.database(db);
        }
        // 证书信任策略:默认(ssl 未开)信任自签,便于内网/测试;ssl 开启后
        // 按 ca_cert_path / ssl_reject_unauthorized 决定校验方式。
        match sqlserver_trust_mode(args) {
            SqlServerTrust::TrustAll => config.trust_cert(),
            SqlServerTrust::TrustCa(path) => config.trust_cert_ca(path),
            SqlServerTrust::Verify => {}
        }

        let connect_timeout = std::time::Duration::from_secs(
            args.connect_timeout_secs.filter(|s| *s > 0).unwrap_or(30),
        );
        let tcp = tokio::time::timeout(connect_timeout, TcpStream::connect((host.as_str(), port)))
            .await
            .map_err(|_| DbError::ConnectFailed("SQL Server TCP connection timed out".into()))?
            .map_err(|e| DbError::ConnectFailed(e.to_string()))?;
        let tcp=tcp.into_std().map_err(|e|DbError::ConnectFailed(e.to_string()))?;
        let shutdown=tcp.try_clone().map_err(|e|DbError::ConnectFailed(e.to_string()))?;
        let tcp=TcpStream::from_std(tcp).map_err(|e|DbError::ConnectFailed(e.to_string()))?;
        let client = Client::connect(config, tcp.compat_write())
            .await
            .map_err(|e| map_tiberius_error(e))?;

        Ok(Self {
            client: Arc::new(Mutex::new(client)), args:args.clone(),shutdown,closed:std::sync::atomic::AtomicBool::new(false),
        })
    }
}

/// SQL Server 的证书信任决策(纯函数,便于单测)。tiberius 默认对 TDS 流加密,
/// 这里决定是否校验服务器证书:
/// - `TrustAll`: 跳过校验(自签/测试,或显式 ssl_reject_unauthorized=false);
/// - `TrustCa(path)`: 用自定义 CA PEM 校验;
/// - `Verify`: 走系统信任根正常校验。
#[derive(Debug, PartialEq, Eq)]
enum SqlServerTrust {
    TrustAll,
    TrustCa(String),
    Verify,
}

fn sqlserver_trust_mode(args: &crate::db::driver::ConnectArgs) -> SqlServerTrust {
    // ssl 未显式开启:保持历史行为(信任自签证书,兼容内网/测试实例)。
    if !args.ssl {
        return SqlServerTrust::TrustAll;
    }
    if let Some(path) = args.ca_cert_path.as_deref().map(str::trim).filter(|p| !p.is_empty()) {
        return SqlServerTrust::TrustCa(path.to_string());
    }
    if args.ssl_reject_unauthorized == Some(false) {
        return SqlServerTrust::TrustAll;
    }
    SqlServerTrust::Verify
}

#[cfg(test)]
mod trust_tests {
    use super::{sqlserver_trust_mode, SqlServerTrust};
    use crate::db::driver::ConnectArgs;
    use crate::db::DatabaseType;

    fn args() -> ConnectArgs {
        ConnectArgs {
            db_type: DatabaseType::Sqlserver,
            host: "h".into(),
            port: 1433,
            user: "sa".into(),
            database: None,
            driver_profile: None,
            options: None,
            secret: None,
            ssl: false,
            ssl_mode: None,
            ca_cert_path: None,
            ssl_reject_unauthorized: None,
            transport: None,
            tls_server_name: None,
            ..Default::default()
        }
    }

    #[test]
    fn ssl_off_trusts_all_for_backward_compat() {
        assert_eq!(sqlserver_trust_mode(&args()), SqlServerTrust::TrustAll);
    }

    #[test]
    fn ssl_on_verifies_by_default() {
        let mut a = args();
        a.ssl = true;
        assert_eq!(sqlserver_trust_mode(&a), SqlServerTrust::Verify);
    }

    #[test]
    fn ssl_on_with_ca_uses_ca() {
        let mut a = args();
        a.ssl = true;
        a.ca_cert_path = Some("/etc/ssl/ca.pem".into());
        assert_eq!(sqlserver_trust_mode(&a), SqlServerTrust::TrustCa("/etc/ssl/ca.pem".into()));
    }

    #[test]
    fn ssl_on_insecure_trusts_all() {
        let mut a = args();
        a.ssl = true;
        a.ssl_reject_unauthorized = Some(false);
        assert_eq!(sqlserver_trust_mode(&a), SqlServerTrust::TrustAll);
    }
}

fn map_tiberius_error(e: tiberius::error::Error) -> DbError {
    let msg = e.to_string();
    // Tiberius wraps auth failure messages with "Login failed" or "18456"
    if msg.contains("18456")
        || msg.contains("Login failed")
        || msg.contains("login failed")
        || msg.contains("password")
    {
        DbError::AuthFailed
    } else {
        DbError::ConnectFailed(msg)
    }
}

/// Map a tiberius ColumnData cell to serde_json::Value.
/// Type order mirrors dbx sqlserver.rs sqlserver_cell_to_json.
fn cell_to_json(cell: &ColumnData<'static>) -> serde_json::Value {
    // DBX sqlserver.rs (Apache-2.0): decode raw i128 + scale before Decimal.
    // SQL Server DECIMAL(38,s) exceeds rust_decimal's precision and can panic.
    if let ColumnData::Numeric(value) = cell {
        return value.as_ref().map(|n| serde_json::Value::String(sqlserver_numeric(n.value(), n.scale())))
            .unwrap_or(serde_json::Value::Null);
    }
    if let ColumnData::Guid(Some(value)) = cell { return serde_json::Value::String(value.to_string()); }
    if let Ok(Some(value)) = <&tiberius::xml::XmlData as FromSql>::from_sql(cell) {
        return serde_json::Value::String(value.as_ref().to_string());
    }
    // String types first (varchar, nvarchar, char, text, xml)
    if let Ok(Some(v)) = <&str as FromSql>::from_sql(cell) {
        return serde_json::Value::String(v.to_string());
    }
    // Datetime types
    if let Ok(Some(v)) = <chrono::NaiveDateTime as FromSql>::from_sql(cell) {
        return serde_json::Value::String(v.to_string());
    }
    if let Ok(Some(v)) = <chrono::NaiveDate as FromSql>::from_sql(cell) {
        return serde_json::Value::String(v.to_string());
    }
    if let Ok(Some(v)) = <chrono::NaiveTime as FromSql>::from_sql(cell) {
        return serde_json::Value::String(v.to_string());
    }
    if let Ok(Some(v)) = <chrono::DateTime<chrono::FixedOffset> as FromSql>::from_sql(cell) {
        return serde_json::Value::String(v.to_rfc3339());
    }
    // Numeric integers (tinyint=u8, smallint=i16, int=i32, bigint=i64)
    if let Ok(Some(v)) = <u8 as FromSql>::from_sql(cell) {
        return serde_json::Value::Number(v.into());
    }
    if let Ok(Some(v)) = <i16 as FromSql>::from_sql(cell) {
        return serde_json::Value::Number(v.into());
    }
    if let Ok(Some(v)) = <i32 as FromSql>::from_sql(cell) {
        return serde_json::Value::Number(v.into());
    }
    if let Ok(Some(v)) = <i64 as FromSql>::from_sql(cell) {
        return safe_i64_to_json(v);
    }
    // Float
    if let Ok(Some(v)) = <f32 as FromSql>::from_sql(cell) {
        return serde_json::Number::from_f64(v as f64)
            .map(serde_json::Value::Number)
            .unwrap_or(serde_json::Value::Null);
    }
    if let Ok(Some(v)) = <f64 as FromSql>::from_sql(cell) {
        return serde_json::Number::from_f64(v)
            .map(serde_json::Value::Number)
            .unwrap_or(serde_json::Value::Null);
    }
    // Bool (bit)
    if let Ok(Some(v)) = <bool as FromSql>::from_sql(cell) {
        return serde_json::Value::Bool(v);
    }
    // Binary (varbinary)
    if let Ok(Some(v)) = <Vec<u8> as tiberius::FromSqlOwned>::from_sql_owned(cell.clone()) {
        return binary_to_json(&v);
    }
    serde_json::Value::Null
}

fn sqlserver_numeric(value: i128, scale: u8) -> String {
    if scale == 0 { return value.to_string(); }
    let digits = value.unsigned_abs().to_string(); let scale = scale as usize;
    let sign = if value < 0 { "-" } else { "" };
    if digits.len() > scale {
        let (whole, fraction) = digits.split_at(digits.len() - scale);
        format!("{sign}{whole}.{fraction}")
    } else { format!("{sign}0.{digits:0>scale$}") }
}

/// Detect whether SQL begins with a keyword that returns rows.
fn is_row_returning(sql: &str) -> bool {
    crate::db::pagination::returns_rows(DatabaseType::Sqlserver, sql)
}

#[async_trait]
impl Driver for SqlServerDriver {
    fn db_type(&self) -> DatabaseType {
        DatabaseType::Sqlserver
    }

    async fn test(&self) -> Result<String, DbError> {
        let mut client = self.client.lock().await;
        let stream = client
            .query("SELECT @@VERSION", &[])
            .await
            .map_err(|e| DbError::QueryFailed(e.to_string()))?;
        let rows = stream
            .into_first_result()
            .await
            .map_err(|e| DbError::QueryFailed(e.to_string()))?;
        let version = rows
            .first()
            .and_then(|row| row.try_get::<&str, _>(0).ok().flatten())
            .unwrap_or("")
            .to_string();
        Ok(version)
    }

    async fn exec_statement_batch(&self, statements: crate::db::driver::StatementBatch) -> Result<u64, DbError> {
        let mut pending = PendingTransaction { client: Some(self.client.clone().lock_owned().await) };
        let client = pending.client.as_mut().expect("transaction owns client");
        sqlserver_control(client, "BEGIN TRANSACTION").await?;
        let mut affected = 0u64;
        for statement in statements {
            let result = client.execute(statement?.as_str(), &[]).await
                .map_err(|e| DbError::QueryFailed(e.to_string()))?;
            affected += result.rows_affected().iter().sum::<u64>();
        }
        sqlserver_control(client, "COMMIT TRANSACTION").await?;
        pending.client.take(); // commit succeeded; release without scheduling a rollback
        Ok(affected)
    }

    async fn exec_checked_dml_batch(
        &self,
        statements: &[crate::db::driver::CheckedStatement],
    ) -> Result<Vec<u64>, DbError> {
        let validated = crate::db::driver::validate_checked_dml_statements(DatabaseType::Sqlserver, statements)?;
        if validated.is_empty() {
            return Ok(Vec::new());
        }
        let mut pending = PendingTransaction { client: Some(self.client.clone().lock_owned().await) };
        let client = pending.client.as_mut().expect("transaction owns client");
        sqlserver_control(client, "BEGIN TRANSACTION").await?;
        let mut counts = Vec::with_capacity(validated.len());
        for (idx, (sql, expected)) in validated.iter().enumerate() {
            let result = client.execute(sql.as_str(), &[]).await
                .map_err(|e| DbError::QueryFailed(e.to_string()))?;
            let affected = result.rows_affected().iter().sum::<u64>();
            if let Err(err) = crate::db::driver::check_expected_rows(idx, affected, *expected) {
                let _ = sqlserver_control(client, "IF @@TRANCOUNT > 0 ROLLBACK TRANSACTION").await;
                pending.client.take();
                return Err(err);
            }
            counts.push(affected);
        }
        sqlserver_control(client, "COMMIT TRANSACTION").await?;
        pending.client.take();
        Ok(counts)
    }

    fn close(&self) {
        self.closed.store(true,std::sync::atomic::Ordering::SeqCst);
        let _=self.shutdown.shutdown(std::net::Shutdown::Both);
    }
    async fn fork_query_session(&self) -> Result<Arc<dyn Driver>,DbError> {
        if self.closed.load(std::sync::atomic::Ordering::SeqCst) {return Err(DbError::NotFound("closed connection".into()));}
        Ok(Arc::new(Self::connect(&self.args).await?))
    }
    async fn transaction_state(&self) -> Result<crate::db::query_session::TransactionState,DbError> {
        use crate::db::query_session::TransactionState as T;
        let result=self.query("SELECT XACT_STATE()",1).await?;
        Ok(match result.rows.first().and_then(|r|r.first()).and_then(|v|v.as_i64()){Some(0)=>T::Idle,Some(1)=>T::Active,Some(-1)=>T::Failed,_=>T::Unknown})
    }
    async fn close_query_session(&self) -> Result<(),DbError> {
        // SQL Server may still be running an uncancellable request. Closing this
        // session's own socket after the bounded grace period releases its locks.
        let _=tokio::time::timeout(std::time::Duration::from_secs(5),async {
            let mut client=self.client.lock().await;
            sqlserver_control(&mut client,"IF @@TRANCOUNT > 0 ROLLBACK TRANSACTION").await
        }).await;
        self.close();Ok(())
    }
    async fn query(&self, sql: &str, max_rows: u32) -> Result<QueryResult, DbError> {
        let mut client = self.client.lock().await;
        if self.closed.load(std::sync::atomic::Ordering::SeqCst) {return Err(DbError::NotFound("closed SQL session".into()));}
        let started_total = std::time::Instant::now();

        if is_row_returning(sql) || needs_session_batch(sql) {
            // SELECT / WITH / EXEC — stream ALL result sets, honouring max_rows per set
            let started_exec = std::time::Instant::now();
            let mut stream = client
                .simple_query(sql)
                .await
                .map_err(|e| DbError::QueryFailed(e.to_string()))?;
            let execute_ms = started_exec.elapsed().as_millis() as u64;

            let started_fetch = std::time::Instant::now();
            let mut pages_map: std::collections::BTreeMap<usize, crate::db::result::ResultSetPage> =
                std::collections::BTreeMap::new();

            while let Some(item) = stream
                .try_next()
                .await
                .map_err(|e| DbError::QueryFailed(e.to_string()))?
            {
                match item {
                    QueryItem::Metadata(meta) => {
                        let idx = meta.result_index();
                        let entry = pages_map.entry(idx).or_insert_with(|| crate::db::result::ResultSetPage {
                            label: Some(format!("Result {}", idx + 1)),
                            ..Default::default()
                        });
                        entry.columns = meta
                            .columns()
                            .iter()
                            .map(|c| ColumnInfo {
                                name: c.name().to_string(),
                                type_name: format!("{:?}", c.column_type()),
                                pk: false,
                            })
                            .collect();
                    }
                    QueryItem::Row(row) => {
                        let idx = row.result_index();
                        let entry = pages_map.entry(idx).or_insert_with(|| crate::db::result::ResultSetPage {
                            label: Some(format!("Result {}", idx + 1)),
                            ..Default::default()
                        });
                        if entry.rows.len() < max_rows as usize {
                            let vals: Vec<serde_json::Value> =
                                row.cells().map(|(_, cell)| cell_to_json(cell)).collect();
                            entry.rows.push(vals);
                        } else {
                            entry.truncated = true;
                        }
                    }
                }
            }
            let fetch_ms = started_fetch.elapsed().as_millis() as u64;

            let pages: Vec<crate::db::result::ResultSetPage> = pages_map.into_values().collect();
            let first = pages.first().cloned().unwrap_or_default();
            let multi = if pages.len() > 1 { Some(pages) } else { None };

            Ok(crate::db::typed_value::mark_binary_columns(QueryResult {
                binary_cells: Vec::new(),
                large_values: Vec::new(),
                columns: first.columns,
                rows: first.rows,
                rows_affected: None,
                truncated: first.truncated,
                result_sets: multi,
                timing: Some(crate::db::result::QueryTiming {
                    total_ms: started_total.elapsed().as_millis() as u64,
                    connect_ms: None,
                    parse_ms: None,
                    execute_ms: Some(execute_ms),
                    fetch_ms: Some(fetch_ms),
                }),
                ..Default::default()
            }))
        } else {
            // INSERT / UPDATE / DELETE / DDL — use execute for rows_affected
            let started_exec = std::time::Instant::now();
            let result = client
                .execute(sql, &[])
                .await
                .map_err(|e| DbError::QueryFailed(e.to_string()))?;
            let execute_ms = started_exec.elapsed().as_millis() as u64;
            let affected: u64 = result.rows_affected().iter().sum();
            Ok(crate::db::typed_value::mark_binary_columns(QueryResult {
                binary_cells: Vec::new(),
                large_values: Vec::new(),
                columns: vec![],
                rows: vec![],
                rows_affected: Some(affected),
                truncated: false,
                timing: Some(crate::db::result::QueryTiming {
                    total_ms: started_total.elapsed().as_millis() as u64,
                    connect_ms: None,
                    parse_ms: None,
                    execute_ms: Some(execute_ms),
                    fetch_ms: Some(0),
                }),
                ..Default::default()
            }))
        }
    }

    async fn default_namespace(&self)->Result<Option<String>,DbError> {
        let result=self.query("SELECT SCHEMA_NAME()",1).await?;
        Ok(result.rows.first().and_then(|r|r.first()).and_then(|v|v.as_str()).filter(|s|!s.is_empty()).map(str::to_string))
    }
    async fn list_schemas(&self) -> Result<Vec<String>, DbError> {
        let mut client = self.client.lock().await;
        // Query sys.schemas; exclude system schemas; dbo first.
        // Adapted from dbx sqlserver.rs list_schemas.
        let stream = client
            .query(
                "SELECT s.name \
                 FROM sys.schemas s \
                 WHERE s.name NOT IN ('guest','INFORMATION_SCHEMA','sys') \
                   AND s.name NOT LIKE 'db[_]%' \
                 ORDER BY CASE WHEN s.name = 'dbo' THEN 0 ELSE 1 END, s.name",
                &[],
            )
            .await
            .map_err(|e| DbError::QueryFailed(e.to_string()))?;
        let rows = stream
            .into_first_result()
            .await
            .map_err(|e| DbError::QueryFailed(e.to_string()))?;
        Ok(rows
            .iter()
            .map(|r| r.try_get::<&str, _>(0).ok().flatten().unwrap_or("").to_string())
            .collect())
    }

    async fn list_tables(&self, schema: &str) -> Result<Vec<TableInfo>, DbError> {
        let mut client = self.client.lock().await;
        let s = schema.replace('\'', "''");
        let sql = format!(
            "SELECT TABLE_NAME, TABLE_TYPE \
             FROM INFORMATION_SCHEMA.TABLES \
             WHERE TABLE_SCHEMA = '{s}' \
             ORDER BY TABLE_NAME"
        );
        let stream = client
            .query(&*sql, &[])
            .await
            .map_err(|e| DbError::QueryFailed(e.to_string()))?;
        let rows = stream
            .into_first_result()
            .await
            .map_err(|e| DbError::QueryFailed(e.to_string()))?;
        Ok(rows
            .iter()
            .map(|r| {
                let table_type = r.try_get::<&str, _>(1).ok().flatten().unwrap_or("BASE TABLE");
                let kind = if table_type == "VIEW" { "view" } else { "table" };
                TableInfo {
                    name: r.try_get::<&str, _>(0).ok().flatten().unwrap_or("").to_string(),
                    kind: kind.into(),
                    rows_estimate: None,
                }
            })
            .collect())
    }

    async fn table_structure(&self, schema: &str, table: &str) -> Result<TableStructure, DbError> {
        let mut client = self.client.lock().await;
        let s = schema.replace('\'', "''");
        let t = table.replace('\'', "''");

        // ---- columns with PK detection via INFORMATION_SCHEMA constraints ----
        // Adapted from dbx sqlserver.rs sqlserver_columns_sql.
        let col_sql = sqlserver_columns_sql(&s, &t);

        // Also query FK columns to mark them
        let fk_col_sql = format!(
            "SELECT kcu.COLUMN_NAME \
             FROM INFORMATION_SCHEMA.KEY_COLUMN_USAGE kcu \
             JOIN INFORMATION_SCHEMA.TABLE_CONSTRAINTS tc \
               ON tc.CONSTRAINT_NAME = kcu.CONSTRAINT_NAME \
               AND tc.TABLE_SCHEMA = kcu.TABLE_SCHEMA \
               AND tc.TABLE_NAME = kcu.TABLE_NAME \
             WHERE tc.CONSTRAINT_TYPE = 'FOREIGN KEY' \
               AND kcu.TABLE_SCHEMA = '{s}' AND kcu.TABLE_NAME = '{t}'"
        );

        let fk_col_stream = client
            .query(&*fk_col_sql, &[])
            .await
            .map_err(|e| DbError::QueryFailed(e.to_string()))?;
        let fk_col_rows = fk_col_stream
            .into_first_result()
            .await
            .map_err(|e| DbError::QueryFailed(e.to_string()))?;
        let fk_cols: std::collections::HashSet<String> = fk_col_rows
            .iter()
            .filter_map(|r| r.try_get::<&str, _>(0).ok().flatten().map(|s| s.to_string()))
            .collect();

        // Unique columns
        let uni_col_sql = format!(
            "SELECT kcu.COLUMN_NAME \
             FROM INFORMATION_SCHEMA.KEY_COLUMN_USAGE kcu \
             JOIN INFORMATION_SCHEMA.TABLE_CONSTRAINTS tc \
               ON tc.CONSTRAINT_NAME = kcu.CONSTRAINT_NAME \
               AND tc.TABLE_SCHEMA = kcu.TABLE_SCHEMA \
               AND tc.TABLE_NAME = kcu.TABLE_NAME \
             WHERE tc.CONSTRAINT_TYPE = 'UNIQUE' \
               AND kcu.TABLE_SCHEMA = '{s}' AND kcu.TABLE_NAME = '{t}'"
        );
        let uni_col_stream = client
            .query(&*uni_col_sql, &[])
            .await
            .map_err(|e| DbError::QueryFailed(e.to_string()))?;
        let uni_col_rows = uni_col_stream
            .into_first_result()
            .await
            .map_err(|e| DbError::QueryFailed(e.to_string()))?;
        let uni_cols: std::collections::HashSet<String> = uni_col_rows
            .iter()
            .filter_map(|r| r.try_get::<&str, _>(0).ok().flatten().map(|s| s.to_string()))
            .collect();

        let col_stream = client
            .query(&*col_sql, &[])
            .await
            .map_err(|e| DbError::QueryFailed(e.to_string()))?;
        let col_rows = col_stream
            .into_first_result()
            .await
            .map_err(|e| DbError::QueryFailed(e.to_string()))?;

        let columns: Vec<ColumnDef> = col_rows
            .iter()
            .map(|r| {
                let name = r.try_get::<&str, _>(0).ok().flatten().unwrap_or("").to_string();
                let type_name = r.try_get::<&str, _>(1).ok().flatten().unwrap_or("").to_string();
                let is_nullable = r.try_get::<&str, _>(2).ok().flatten().unwrap_or("NO") == "YES";
                let default = r.try_get::<&str, _>(3).ok().flatten().map(|s| s.to_string());
                let is_pk = r.try_get::<i32, _>(4).ok().flatten().unwrap_or(0) == 1;
                let is_fk = fk_cols.contains(&name);
                let is_uni = uni_cols.contains(&name);
                let key = if is_pk {
                    "PK"
                } else if is_fk {
                    "FK"
                } else if is_uni {
                    "UNI"
                } else {
                    ""
                };
                let comment = r.try_get::<&str, _>(5).ok().flatten().unwrap_or("").to_string();
                ColumnDef {
                    name,
                    type_name,
                    nullable: is_nullable,
                    default,
                    key: key.into(),
                    comment,
                }
            })
            .collect();

        // ---- indexes via sys.indexes / sys.index_columns ----
        // Adapted from dbx sqlserver.rs sqlserver_indexes_sql (uses FOR XML PATH for SQL Server 2012+ compat).
        let idx_sql = format!(
            "SELECT i.name, \
             STUFF(( \
               SELECT ',' + c2.name \
               FROM sys.index_columns ic2 \
               JOIN sys.columns c2 ON ic2.object_id = c2.object_id AND ic2.column_id = c2.column_id \
               WHERE ic2.object_id = i.object_id AND ic2.index_id = i.index_id AND ic2.is_included_column = 0 \
               ORDER BY ic2.key_ordinal \
               FOR XML PATH(''), TYPE).value('.', 'nvarchar(max)'), 1, 1, '') AS idx_cols, \
             i.is_unique, i.is_primary_key, i.type_desc, i.filter_definition \
             FROM sys.indexes i \
             WHERE i.object_id = OBJECT_ID('{s}.{t}') AND i.name IS NOT NULL \
             ORDER BY i.name"
        );
        let idx_stream = client
            .query(&*idx_sql, &[])
            .await
            .map_err(|e| DbError::QueryFailed(e.to_string()))?;
        let idx_rows = idx_stream
            .into_first_result()
            .await
            .map_err(|e| DbError::QueryFailed(e.to_string()))?;
        let indexes: Vec<IndexDef> = idx_rows
            .iter()
            .map(|r| {
                let cols_str = r.try_get::<&str, _>(1).ok().flatten().unwrap_or("");
                let column_defs = crate::db::native_ddl::build_index_column_defs(cols_str, &columns);
                let predicate = r
                    .try_get::<&str, _>(5)
                    .ok()
                    .flatten()
                    .map(|p| p.trim().to_string())
                    .filter(|p| !p.is_empty());
                IndexDef {
                    name: r.try_get::<&str, _>(0).ok().flatten().unwrap_or("").to_string(),
                    columns: cols_str.to_string(),
                    unique: r.try_get::<bool, _>(2).ok().flatten().unwrap_or(false),
                    method: r.try_get::<&str, _>(4).ok().flatten().unwrap_or("").to_string(),
                    column_defs,
                    predicate,
                }
            })
            .collect();

        // ---- foreign keys ----
        // Adapted from dbx sqlserver.rs list_foreign_keys.
        let fk_sql = format!(
            "SELECT fk.name, c.name AS col, \
             SCHEMA_NAME(rt.schema_id) AS ref_schema, rt.name AS ref_table, rc.name AS ref_col, \
             fk.delete_referential_action_desc, fk.update_referential_action_desc \
             FROM sys.foreign_keys fk \
             JOIN sys.foreign_key_columns fkc ON fk.object_id = fkc.constraint_object_id \
             JOIN sys.columns c ON fkc.parent_object_id = c.object_id AND fkc.parent_column_id = c.column_id \
             JOIN sys.tables rt ON fkc.referenced_object_id = rt.object_id \
             JOIN sys.columns rc ON fkc.referenced_object_id = rc.object_id AND fkc.referenced_column_id = rc.column_id \
             WHERE fk.parent_object_id = OBJECT_ID('{s}.{t}') \
             ORDER BY fk.name, fkc.constraint_column_id"
        );
        let fk_stream = client
            .query(&*fk_sql, &[])
            .await
            .map_err(|e| DbError::QueryFailed(e.to_string()))?;
        let fk_rows = fk_stream
            .into_first_result()
            .await
            .map_err(|e| DbError::QueryFailed(e.to_string()))?;
        let fks: Vec<ForeignKeyDef> = fk_rows
            .iter()
            .map(|r| {
                let ref_schema = r.try_get::<&str, _>(2).ok().flatten().unwrap_or("").to_string();
                let ref_table = r.try_get::<&str, _>(3).ok().flatten().unwrap_or("").to_string();
                let ref_col = r.try_get::<&str, _>(4).ok().flatten().unwrap_or("").to_string();
                ForeignKeyDef {
                    column: r.try_get::<&str, _>(1).ok().flatten().unwrap_or("").to_string(),
                    references: format!("{}.{}.{}", ref_schema, ref_table, ref_col),
                    on_delete: r
                        .try_get::<&str, _>(5)
                        .ok()
                        .flatten()
                        .unwrap_or("NO_ACTION")
                        .to_string(),
                    on_update: r
                        .try_get::<&str, _>(6)
                        .ok()
                        .flatten()
                        .unwrap_or("NO_ACTION")
                        .to_string(),
                    constraint_name: r.try_get::<&str, _>(0).ok().flatten().map(|s| s.to_string()),
                }
            })
            .collect();

        // ---- triggers (sys.triggers attached to this table) ----
        let trg_sql = format!(
            "SELECT tr.name FROM sys.triggers tr \
             WHERE tr.parent_id = OBJECT_ID('{s}.{t}') AND tr.is_ms_shipped = 0 \
             ORDER BY tr.name"
        );
        let triggers: Vec<TriggerDef> = match client.query(&*trg_sql, &[]).await {
            Ok(stream) => stream.into_first_result().await
                .map(|rows| rows.iter().map(|r| TriggerDef {
                    name: r.try_get::<&str, _>(0).ok().flatten().unwrap_or("").to_string(),
                    timing: None,
                    event: None,
                }).collect())
                .unwrap_or_default(),
            Err(_) => Vec::new(),
        };

        // ---- table comment (sys.extended_properties, minor_id = 0) ----
        let comment_sql = sqlserver_table_comment_sql(&s, &t);
        let comment = match client.query(&*comment_sql, &[]).await {
            Ok(stream) => stream
                .into_first_result()
                .await
                .ok()
                .and_then(|rows| {
                    rows.first()
                        .and_then(|r| r.try_get::<&str, _>(0).ok().flatten())
                        .map(|s| s.to_string())
                })
                .unwrap_or_default(),
            Err(_) => String::new(),
        };

        // ---- constraints (CHECK / PRIMARY KEY / UNIQUE) ----
        let con_sql = format!(
            "SELECT name, 'CHECK', definition, CASE WHEN is_disabled = 0 THEN 1 ELSE 0 END \
             FROM sys.check_constraints WHERE parent_object_id = OBJECT_ID('{s}.{t}') \
             UNION ALL \
             SELECT name, CASE type WHEN 'PK' THEN 'PRIMARY KEY' ELSE 'UNIQUE' END, '', 1 \
             FROM sys.key_constraints WHERE parent_object_id = OBJECT_ID('{s}.{t}') \
             ORDER BY 1"
        );
        let constraints: Vec<crate::db::driver::ConstraintDef> = match client.query(&*con_sql, &[]).await {
            Ok(stream) => stream
                .into_first_result()
                .await
                .map(|rows| {
                    rows.iter()
                        .map(|r| crate::db::driver::ConstraintDef {
                            name: r.try_get::<&str, _>(0).ok().flatten().unwrap_or("").to_string(),
                            kind: r.try_get::<&str, _>(1).ok().flatten().unwrap_or("CHECK").to_string(),
                            expression: r.try_get::<&str, _>(2).ok().flatten().unwrap_or("").to_string(),
                            columns: Vec::new(),
                            enforced: r.try_get::<i32, _>(3).ok().flatten().map(|v| v != 0),
                        })
                        .collect()
                })
                .unwrap_or_default(),
            Err(_) => Vec::new(),
        };

        // ---- partitions (sys.partitions when partitioned > 1) ----
        let part_sql = format!(
            "SELECT CAST(p.partition_number AS NVARCHAR(32)), p.rows, \
             SUM(a.total_pages) * 8192 AS size_bytes \
             FROM sys.partitions p \
             JOIN sys.allocation_units a ON p.partition_id = a.container_id \
             WHERE p.object_id = OBJECT_ID('{s}.{t}') AND p.index_id IN (0, 1) \
             GROUP BY p.partition_number, p.rows \
             ORDER BY p.partition_number"
        );
        let partitions: Vec<crate::db::driver::PartitionDef> = match client.query(&*part_sql, &[]).await {
            Ok(stream) => stream
                .into_first_result()
                .await
                .map(|rows| {
                    if rows.len() <= 1 {
                        return Vec::new();
                    }
                    rows.iter()
                        .map(|r| {
                            let num = r.try_get::<&str, _>(0).ok().flatten().unwrap_or("1");
                            crate::db::driver::PartitionDef {
                                name: format!("partition_{num}"),
                                strategy: Some("RANGE".into()),
                                expression: format!("PARTITION #{num}"),
                                rows_estimate: r.try_get::<i64, _>(1).ok().flatten(),
                                size_bytes: r.try_get::<i64, _>(2).ok().flatten(),
                            }
                        })
                        .collect()
                })
                .unwrap_or_default(),
            Err(_) => Vec::new(),
        };

        // ---- filegroup option ----
        let fg_sql = format!(
            "SELECT TOP 1 ds.name FROM sys.indexes i \
             JOIN sys.data_spaces ds ON ds.data_space_id = i.data_space_id \
             WHERE i.object_id = OBJECT_ID('{s}.{t}') AND i.index_id IN (0, 1)"
        );
        let options = match client.query(&*fg_sql, &[]).await {
            Ok(stream) => stream
                .into_first_result()
                .await
                .ok()
                .and_then(|rows| {
                    rows.first()
                        .and_then(|r| r.try_get::<&str, _>(0).ok().flatten())
                        .map(|fg| crate::db::driver::TableOptions {
                            tablespace: Some(fg.to_string()),
                            ..Default::default()
                        })
                }),
            Err(_) => None,
        };

        Ok(TableStructure {
            comment,
            columns,
            indexes,
            fks,
            triggers,
            constraints,
            partitions,
            options,
        })
    }

    async fn table_ddl(
        &self,
        schema: &str,
        table: &str,
        include_storage: bool,
    ) -> Result<crate::db::driver::NativeDdlResult, DbError> {
        let st = self.table_structure(schema, table).await?;
        let mut res = crate::db::native_ddl::reconstruct_table_ddl(
            DatabaseType::Sqlserver,
            Some(schema),
            table,
            &st,
            include_storage,
        );
        res.source = "native".into();
        res.warnings.clear();
        res.engine_detail = Some("sys.catalog".into());
        Ok(res)
    }

    async fn list_extended_objects(
        &self,
        schema: &str,
    ) -> Result<crate::db::driver::ExtendedObjects, DbError> {
        let mut client = self.client.lock().await;
        let mut ext = crate::db::driver::ExtendedObjects::default();

        if let Ok(stream) = client
            .query(
                "SELECT name, CAST(start_value AS NVARCHAR(64)) FROM sys.sequences WHERE SCHEMA_NAME(schema_id) = @P1 ORDER BY name",
                &[&schema],
            )
            .await
        {
            if let Ok(rows) = stream.into_first_result().await {
                for r in rows {
                    ext.sequences.push(crate::db::driver::ExtendedObjectItem {
                        name: r.try_get::<&str, _>(0).ok().flatten().unwrap_or("").to_string(),
                        schema: Some(schema.to_string()),
                        detail: r.try_get::<&str, _>(1).ok().flatten().map(|v| format!("START {v}")),
                        comment: None,
                    });
                }
            }
        }

        if let Ok(stream) = client
            .query(
                "SELECT name, CASE WHEN is_table_type = 1 THEN 'TABLE TYPE' ELSE 'USER TYPE' END FROM sys.types WHERE is_user_defined = 1 AND SCHEMA_NAME(schema_id) = @P1 ORDER BY name",
                &[&schema],
            )
            .await
        {
            if let Ok(rows) = stream.into_first_result().await {
                for r in rows {
                    ext.custom_types.push(crate::db::driver::ExtendedObjectItem {
                        name: r.try_get::<&str, _>(0).ok().flatten().unwrap_or("").to_string(),
                        schema: Some(schema.to_string()),
                        detail: r.try_get::<&str, _>(1).ok().flatten().map(str::to_string),
                        comment: None,
                    });
                }
            }
        }

        if let Ok(stream) = client
            .query(
                "SELECT name, base_object_name FROM sys.synonyms WHERE SCHEMA_NAME(schema_id) = @P1 ORDER BY name",
                &[&schema],
            )
            .await
        {
            if let Ok(rows) = stream.into_first_result().await {
                for r in rows {
                    ext.synonyms.push(crate::db::driver::ExtendedObjectItem {
                        name: r.try_get::<&str, _>(0).ok().flatten().unwrap_or("").to_string(),
                        schema: Some(schema.to_string()),
                        detail: r.try_get::<&str, _>(1).ok().flatten().map(str::to_string),
                        comment: None,
                    });
                }
            }
        }

        Ok(ext)
    }

    async fn er_relations(&self, schema: &str) -> Result<Vec<ErRelation>, DbError> {
        let mut client=self.client.lock().await;
        let sql="SELECT OBJECT_NAME(fk.parent_object_id),c.name,rt.name,rc.name,SCHEMA_NAME(fk.schema_id),SCHEMA_NAME(rt.schema_id),fk.name,fkc.constraint_column_id, \
            (SELECT COUNT(*) FROM sys.foreign_key_columns x WHERE x.constraint_object_id=fk.object_id) \
            FROM sys.foreign_keys fk JOIN sys.foreign_key_columns fkc ON fk.object_id=fkc.constraint_object_id \
            JOIN sys.columns c ON fkc.parent_object_id=c.object_id AND fkc.parent_column_id=c.column_id \
            JOIN sys.tables rt ON fkc.referenced_object_id=rt.object_id \
            JOIN sys.columns rc ON fkc.referenced_object_id=rc.object_id AND fkc.referenced_column_id=rc.column_id \
            WHERE SCHEMA_NAME(fk.schema_id)=@P1 ORDER BY OBJECT_NAME(fk.parent_object_id),fk.name,fkc.constraint_column_id";
        let rows=client.query(sql,&[&schema]).await.map_err(|e|DbError::QueryFailed(e.to_string()))?
            .into_first_result().await.map_err(|e|DbError::QueryFailed(e.to_string()))?;
        Ok(ErRelation::complete_groups(rows.iter().map(|r|{
            let text=|i|r.try_get::<&str,_>(i).ok().flatten().unwrap_or("").to_string();
            ErRelation{from:text(0),from_col:text(1),to:text(2),to_col:text(3),from_schema:Some(text(4)),to_schema:Some(text(5)),constraint_id:Some(text(6)),
                ordinal:r.try_get::<i32,_>(7).ok().flatten().map(|v|v as u32),column_count:r.try_get::<i32,_>(8).ok().flatten().map(|v|v as u32)}
        }).collect()))
    }
}

#[cfg(test)]
mod comment_sql_tests {
    use super::{sqlserver_columns_sql, sqlserver_table_comment_sql};

    #[test]
    fn columns_sql_selects_ms_description() {
        let sql = sqlserver_columns_sql("dbo", "Users");
        assert!(sql.contains("MS_Description"), "列 SQL 必须取 MS_Description 扩展属性");
        assert!(sql.contains("sys.extended_properties"));
        assert!(sql.contains("ep.class = 1"));
        assert!(sql.contains("COLUMNPROPERTY"));
    }

    #[test]
    fn table_comment_sql_uses_minor_id_zero() {
        let sql = sqlserver_table_comment_sql("dbo", "Users");
        assert!(sql.contains("MS_Description"), "表注释 SQL 必须取 MS_Description");
        assert!(sql.contains("ep.minor_id = 0"), "表注释用 minor_id = 0");
    }
}
