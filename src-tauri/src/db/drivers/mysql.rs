// adapted from dbx crates/dbx-core/src/db/mysql.rs (+ ob_oracle.rs for oceanbase-oracle), Apache-2.0
use async_trait::async_trait;
use futures_util::StreamExt;
use mysql_async::{Opts, OptsBuilder, Pool, prelude::*};
use mysql_async::consts::ColumnType;
use crate::db::{DbError, DatabaseType};
use crate::db::driver::{ConnectArgs, Driver, TableInfo, TableStructure, ErRelation};
use crate::db::result::QueryResult;

pub struct MySqlDriver {
    pool: Pool,
    is_query_session: bool,
    opts: Opts,
    console: tokio::sync::Mutex<Option<mysql_async::Conn>>,
    console_poisoned: std::sync::Arc<std::sync::atomic::AtomicBool>,
    profile: Option<String>,
    /// The database name we connected to (used as the single "schema").
    database: String,
}

async fn mysql_interrupt(opts: Opts, id: u32) -> Result<(), DbError> {
    tokio::time::timeout(std::time::Duration::from_secs(5), async move {
        let mut control = mysql_async::Conn::new(opts).await?;
        control.query_drop(format!("KILL QUERY {id}")).await?;
        control.disconnect().await
    }).await.map_err(|_| DbError::QueryFailed("MySQL cancellation request timed out".into()))?
        .map_err(|_| DbError::QueryFailed("MySQL cancellation failed; verify the query outcome before retrying a write".into()))
}
struct MysqlCancelOnDrop { opts: Opts, id: u32, armed: bool,
    poisoned: std::sync::Arc<std::sync::atomic::AtomicBool> }
impl Drop for MysqlCancelOnDrop {
    fn drop(&mut self) {
        if !self.armed { return; }
        self.poisoned.store(true, std::sync::atomic::Ordering::SeqCst);
        let opts = self.opts.clone(); let id = self.id;
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move { let _ = mysql_interrupt(opts, id).await; });
        }
    }
}

impl MySqlDriver {
    pub async fn connect(args: &ConnectArgs) -> Result<Self, DbError> {
        let db = args.database.clone().unwrap_or_default();
        let opts = build_mysql_opts(args)?;
        let pool = Pool::new(opts.clone());
        // Validate by acquiring a connection (honoring optional connect_timeout_secs)
        let conn_res = if let Some(secs) = args.connect_timeout_secs.filter(|s| *s > 0) {
            tokio::time::timeout(std::time::Duration::from_secs(secs), pool.get_conn())
                .await
                .map_err(|_| DbError::ConnectFailed(format!("MySQL connection timed out after {secs}s")))?
        } else {
            pool.get_conn().await
        };
        let _conn = conn_res.map_err(|e| {
            let s = e.to_string();
            if s.contains("Access denied") {
                DbError::AuthFailed
            } else {
                DbError::ConnectFailed(s)
            }
        })?;
        Ok(Self { pool, is_query_session: false, opts, profile: args.driver_profile.clone(), database: db,
            console: tokio::sync::Mutex::new(None), console_poisoned: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)) })
    }
}

/// 构建 mysql_async 连接 URL 的查询串(含前导 `?`,空则返回空串)。
/// 把用户的 options 与 SSL/TLS 开关合并:ssl=true 注入 `require_ssl=true`;
/// insecure 时再加 `verify_ca=false&verify_identity=false` 跳过证书/主机名校验。
fn build_mysql_query(options: Option<&str>, ssl: bool, insecure: bool) -> String {
    let mut parts: Vec<String> = options
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|o| {
            o.trim_start_matches(['?', '&'])
                .split('&')
                .filter(|p| !p.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();

    fn has_key(parts: &[String], key: &str) -> bool {
        parts.iter().any(|p| {
            p.split_once('=').map(|(k, _)| k.trim()).unwrap_or(p.trim()).eq_ignore_ascii_case(key)
        })
    }

    if ssl {
        if !has_key(&parts, "require_ssl") && !has_key(&parts, "ssl-mode") && !has_key(&parts, "sslmode") {
            parts.push("require_ssl=true".to_string());
        }
        if insecure {
            if !has_key(&parts, "verify_ca") {
                parts.push("verify_ca=false".to_string());
            }
            if !has_key(&parts, "verify_identity") {
                parts.push("verify_identity=false".to_string());
            }
        }
    }

    if parts.is_empty() {
        String::new()
    } else {
        format!("?{}", parts.join("&"))
    }
}

/// Check whether `args.options` explicitly enables `prefer_socket=true` or `prefer_socket=1`.
/// Defaults to `false` so Unix handshakes do not issue `SELECT @@socket` (which fails on
/// TDSQL, StarRocks, Apache Doris, and SelectDB with ERROR 1193).
fn options_prefer_socket(options: Option<&str>) -> bool {
    let Some(raw) = options.map(str::trim).filter(|s| !s.is_empty()) else {
        return false;
    };
    let mut enabled = false;
    for part in raw.trim_start_matches(['?', '&']).split('&') {
        if let Some((k, v)) = part.split_once('=') {
            if k.trim().eq_ignore_ascii_case("prefer_socket") {
                enabled = matches!(v.trim().to_ascii_lowercase().as_str(), "true" | "1");
            }
        }
    }
    enabled
}

/// Normalize `prefer_socket=1`/`0` to `true`/`false` before handing the query string to
/// `mysql_async::Opts::from_url`, which only parses `true`/`false` for boolean URL params.
fn normalize_mysql_url_query(query: &str) -> String {
    let Some(body) = query.strip_prefix('?') else {
        return query.to_string();
    };
    let normalized: Vec<String> = body
        .split('&')
        .map(|part| {
            if let Some((k, v)) = part.split_once('=') {
                if k.trim().eq_ignore_ascii_case("prefer_socket") {
                    match v.trim() {
                        "1" => return format!("{}=true", k.trim()),
                        "0" => return format!("{}=false", k.trim()),
                        _ => {}
                    }
                }
            }
            part.to_string()
        })
        .collect();
    format!("?{}", normalized.join("&"))
}

/// 构建 mysql_async 的 `Opts`:先用 URL 携带 require_ssl/verify_ca 等开关解析出
/// 基础 Opts;若开启 SSL 且提供了自定义 CA 证书路径,则在解析出的 `SslOpts` 上注入
/// 该根证书(URL 查询串无法表达自定义 CA,只能经 `SslOpts::with_root_certs`)。
/// 对齐 dbx 的 ssl + ca_cert_path 能力;无 CA / 无 TLS 时行为与原 URL 路径一致。
fn build_mysql_opts(args: &ConnectArgs) -> Result<Opts, DbError> {
    if args.web_sandbox {
        crate::db::driver::validate_web_sandbox_options(args.options.as_deref())?;
    }
    let ssl_enabled = match args.ssl_mode.as_deref().map(|m| m.trim().to_ascii_lowercase()) {
        Some(ref m) if m == "disable" || m == "disabled" => false,
        Some(ref m) if !m.is_empty() => true,
        _ => args.ssl,
    };
    let insecure = args.ssl_reject_unauthorized == Some(false)
        && !matches!(
            args.ssl_mode.as_deref().map(|m| m.trim().to_ascii_lowercase()).as_deref(),
            Some("verify-ca" | "verify_ca" | "verify-full" | "verify_full" | "verify-identity")
        );
    let query = normalize_mysql_url_query(&build_mysql_query(args.options.as_deref(), ssl_enabled, insecure));
    let prefer_socket = options_prefer_socket(args.options.as_deref());
    // Parse ONLY non-secret driver options as a URL. Credentials and database names
    // are typed fields, never URL-interpolated (@, /, #, %, Unicode stay literal).
    let opts = Opts::from_url(&format!("mysql://localhost{query}"))
        .map_err(|_| DbError::ConnectFailed("Invalid MySQL advanced connection options".into()))?;
    let builder = OptsBuilder::from_opts(opts)
        .ip_or_hostname(args.host.clone())
        .tcp_port(args.port)
        .user(Some(args.user.clone()))
        .pass(args.secret.clone())
        .db_name(args.database.clone())
        .prefer_socket(prefer_socket);
    let opts: Opts = builder.into();

    // 自定义 CA 与 mTLS 客户端证书仅在 TLS 开启时注入到 SslOpts。
    let ca = args.ca_cert_path.as_deref().map(str::trim).filter(|p| !p.is_empty());
    let mtls = if ssl_enabled { args.client_mtls_paths()? } else { None };
    if ssl_enabled && (ca.is_some() || mtls.is_some()) {
        let mut ssl = opts.ssl_opts().cloned().unwrap_or_default();
        if let Some(path) = ca {
            ssl = ssl.with_root_certs(vec![std::path::PathBuf::from(path).into()]);
        }
        if let Some((cert_path, key_path)) = mtls {
            let identity = mysql_async::ClientIdentity::new(
                std::path::PathBuf::from(cert_path).into(),
                std::path::PathBuf::from(key_path).into(),
            );
            ssl = ssl.with_client_identity(Some(identity));
        }
        return Ok(OptsBuilder::from_opts(opts).ssl_opts(ssl).into());
    }
    Ok(opts)
}

// ── value extraction helpers (adapted from dbx db/mysql.rs) ──────────────────

fn row_get<T, I>(row: &mysql_async::Row, index: I) -> Option<T>
where
    T: mysql_async::prelude::FromValue,
    I: mysql_async::prelude::ColumnIndex,
{
    row.get_opt::<T, I>(index).and_then(|r| r.ok())
}

/// Extract a String from a row column by position, falling back via Vec<u8>.
fn get_str(row: &mysql_async::Row, idx: usize) -> String {
    row_get::<String, _>(row, idx)
        .or_else(|| {
            row_get::<Vec<u8>, _>(row, idx)
                .map(|b| String::from_utf8_lossy(&b).to_string())
        })
        .unwrap_or_default()
}

/// Locate a column index by name using ASCII case-insensitive matching
/// (Databend returns lowercase `information_schema` column names like `table_name`,
/// while MySQL/MariaDB return uppercase `TABLE_NAME`).
fn find_col_index_ci(col_names: &[&str], target: &str) -> Option<usize> {
    col_names.iter().position(|c| c.eq_ignore_ascii_case(target))
}

fn row_col_index_ci(row: &mysql_async::Row, name: &str) -> Option<usize> {
    let cols = row.columns_ref();
    let names: Vec<std::borrow::Cow<'_, str>> = cols.iter().map(|c| c.name_str()).collect();
    let refs: Vec<&str> = names.iter().map(|c| c.as_ref()).collect();
    find_col_index_ci(&refs, name)
}

fn row_get_by_name<T>(row: &mysql_async::Row, name: &str) -> Option<T>
where
    T: mysql_async::prelude::FromValue,
{
    let idx = row_col_index_ci(row, name)?;
    row_get::<T, _>(row, idx)
}

fn get_bool_flag_by_name(row: &mysql_async::Row, name: &str) -> bool {
    let Some(idx) = row_col_index_ci(row, name) else {
        return false;
    };
    if let Some(v) = row_get::<i64, _>(row, idx) {
        return v != 0;
    }
    if let Some(v) = row_get::<u64, _>(row, idx) {
        return v != 0;
    }
    if let Some(v) = row_get::<bool, _>(row, idx) {
        return v;
    }
    get_opt_str_by_name(row, name)
        .map(|s| matches!(s.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
        .unwrap_or(false)
}

/// Extract an optional String from a row column by name (case-insensitive).
fn get_opt_str_by_name(row: &mysql_async::Row, name: &str) -> Option<String> {
    let idx = row_col_index_ci(row, name)?;
    row_get::<String, _>(row, idx).or_else(|| {
        row_get::<Vec<u8>, _>(row, idx)
            .map(|b| String::from_utf8_lossy(&b).to_string())
    })
}

/// Extract a String from a row column by name (case-insensitive).
fn get_str_by_name(row: &mysql_async::Row, name: &str) -> String {
    get_opt_str_by_name(row, name).unwrap_or_default()
}

/// Quote a string value for use in SQL (single-quoted).
fn quote_value(s: &str) -> String {
    crate::db::dml::value_to_sql_for(DatabaseType::Mysql, &serde_json::Value::String(s.into()))
}

/// Map a single MySQL row column value to serde_json::Value.
/// Adapted from dbx crates/dbx-core/src/db/mysql.rs mysql_value_to_json.
fn mysql_value_to_json(row: &mysql_async::Row, idx: usize) -> serde_json::Value {
    use crate::db::result::{safe_i64_to_json, binary_to_json};
    use serde_json::Value;

    let Some(column) = row.columns_ref().get(idx) else {
        return Value::Null;
    };

    // Check for NULL
    let Some(raw_val) = row.as_ref(idx) else {
        return Value::Null;
    };
    if matches!(raw_val, mysql_async::Value::NULL) {
        return Value::Null;
    }

    if column.character_set() == 63 && matches!(column.column_type(),
        ColumnType::MYSQL_TYPE_STRING | ColumnType::MYSQL_TYPE_VAR_STRING | ColumnType::MYSQL_TYPE_VARCHAR) {
        if let Some(bytes) = row_get::<Vec<u8>, _>(row, idx) { return binary_to_json(&bytes); }
    }
    match column.column_type() {
        ColumnType::MYSQL_TYPE_TINY
        | ColumnType::MYSQL_TYPE_SHORT
        | ColumnType::MYSQL_TYPE_LONG
        | ColumnType::MYSQL_TYPE_INT24
        | ColumnType::MYSQL_TYPE_YEAR => {
            if let Some(v) = row_get::<i64, _>(row, idx) {
                return safe_i64_to_json(v);
            }
            if let Some(v) = row_get::<u64, _>(row, idx) {
                return if v <= i64::MAX as u64 {
                    safe_i64_to_json(v as i64)
                } else {
                    Value::String(v.to_string())
                };
            }
        }
        ColumnType::MYSQL_TYPE_LONGLONG => {
            // BIGINT — may exceed JS safe integer, stringify if needed
            if let Some(v) = row_get::<i64, _>(row, idx) {
                return safe_i64_to_json(v);
            }
            if let Some(v) = row_get::<u64, _>(row, idx) {
                return Value::String(v.to_string());
            }
        }
        ColumnType::MYSQL_TYPE_FLOAT => {
            if let Some(v) = row_get::<f32, _>(row, idx) {
                return serde_json::Number::from_f64(v as f64)
                    .map(Value::Number)
                    .unwrap_or(Value::Null);
            }
        }
        ColumnType::MYSQL_TYPE_DOUBLE => {
            if let Some(v) = row_get::<f64, _>(row, idx) {
                return serde_json::Number::from_f64(v)
                    .map(Value::Number)
                    .unwrap_or(Value::Null);
            }
        }
        ColumnType::MYSQL_TYPE_DECIMAL | ColumnType::MYSQL_TYPE_NEWDECIMAL => {
            // Return as string to preserve precision
            if let Some(v) = row_get::<rust_decimal::Decimal, _>(row, idx) {
                return Value::String(v.to_string());
            }
            if let Some(v) = row_get::<String, _>(row, idx) {
                return Value::String(v);
            }
        }
        ColumnType::MYSQL_TYPE_BIT => {
            if let Some(bytes) = row_get::<Vec<u8>, _>(row, idx) {
                let val = bytes.iter().fold(0u64, |acc, &b| (acc << 8) | b as u64);
                return Value::String(val.to_string());
            }
        }
        ColumnType::MYSQL_TYPE_BLOB
        | ColumnType::MYSQL_TYPE_LONG_BLOB
        | ColumnType::MYSQL_TYPE_MEDIUM_BLOB
        | ColumnType::MYSQL_TYPE_TINY_BLOB => {
            // binary charset (63) → hex; otherwise TEXT → string
            if column.character_set() == 63 {
                if let Some(bytes) = row_get::<Vec<u8>, _>(row, idx) {
                    return binary_to_json(&bytes);
                }
            }
            // TEXT column stored as BLOB type with non-binary charset
            if let Some(v) = row_get::<String, _>(row, idx) {
                return Value::String(v);
            }
            if let Some(bytes) = row_get::<Vec<u8>, _>(row, idx) {
                return Value::String(String::from_utf8_lossy(&bytes).to_string());
            }
        }
        ColumnType::MYSQL_TYPE_GEOMETRY => {
            if let Some(bytes) = row_get::<Vec<u8>, _>(row, idx) {
                return binary_to_json(&bytes);
            }
        }
        ColumnType::MYSQL_TYPE_TIMESTAMP
        | ColumnType::MYSQL_TYPE_TIMESTAMP2
        | ColumnType::MYSQL_TYPE_DATETIME
        | ColumnType::MYSQL_TYPE_DATETIME2
        | ColumnType::MYSQL_TYPE_DATE
        | ColumnType::MYSQL_TYPE_NEWDATE => {
            if let Some(v) = row_get::<chrono::NaiveDateTime, _>(row, idx) {
                return Value::String(v.to_string());
            }
            if let Some(v) = row_get::<chrono::NaiveDate, _>(row, idx) {
                return Value::String(v.to_string());
            }
        }
        ColumnType::MYSQL_TYPE_TIME | ColumnType::MYSQL_TYPE_TIME2 => {
            if let Some(v) = row_get::<chrono::NaiveTime, _>(row, idx) {
                return Value::String(v.to_string());
            }
        }
        ColumnType::MYSQL_TYPE_JSON => {
            if let Some(v) = row_get::<String, _>(row, idx) {
                return Value::String(v);
            }
        }
        _ => {}
    }

    // Generic fallback: try String, then i64, then bytes
    if let Some(v) = row_get::<String, _>(row, idx) {
        return Value::String(v);
    }
    if let Some(v) = row_get::<i64, _>(row, idx) {
        return safe_i64_to_json(v);
    }
    if let Some(v) = row_get::<f64, _>(row, idx) {
        return serde_json::Number::from_f64(v)
            .map(Value::Number)
            .unwrap_or(Value::Null);
    }
    if let Some(bytes) = row_get::<Vec<u8>, _>(row, idx) {
        return Value::String(String::from_utf8_lossy(&bytes).to_string());
    }
    Value::Null
}

async fn mysql_query_on_conn(
    conn: &mut mysql_async::Conn,
    sql: &str,
    max_rows: u32,
) -> Result<QueryResult, DbError> {
    use crate::db::result::{ColumnInfo, QueryTiming, ResultSetPage, ServerMessage};
    use serde_json::Value;

    let started_total = std::time::Instant::now();
    let started_exec = std::time::Instant::now();
    let mut result = conn.query_iter(sql).await
        .map_err(|e| DbError::QueryFailed(e.to_string()))?;
    let execute_ms = started_exec.elapsed().as_millis() as u64;

    let started_fetch = std::time::Instant::now();
    let mut pages: Vec<ResultSetPage> = Vec::new();
    let mut total_warnings: u16 = 0;

    // Drain all result sets (supports CALL stored procedures returning multiple sets).
    while !result.is_empty() {
        total_warnings = total_warnings.saturating_add(result.warnings());
        let columns: Vec<ColumnInfo> = result
            .columns()
            .as_deref()
            .unwrap_or(&[])
            .iter()
            .map(|c| {
                let kind = c.column_type();
                let type_name = if matches!(
                    kind,
                    ColumnType::MYSQL_TYPE_BLOB
                        | ColumnType::MYSQL_TYPE_LONG_BLOB
                        | ColumnType::MYSQL_TYPE_MEDIUM_BLOB
                        | ColumnType::MYSQL_TYPE_TINY_BLOB
                ) {
                    if c.character_set() == 63 { "BLOB".into() } else { "TEXT".into() }
                } else if c.character_set() == 63
                    && matches!(
                        kind,
                        ColumnType::MYSQL_TYPE_STRING
                            | ColumnType::MYSQL_TYPE_VAR_STRING
                            | ColumnType::MYSQL_TYPE_VARCHAR
                    )
                {
                    "VARBINARY".into()
                } else {
                    format!("{kind:?}")
                };
                ColumnInfo {
                    name: c.name_str().to_string(),
                    type_name,
                    pk: false,
                }
            })
            .collect();

        if columns.is_empty() {
            let affected = result.affected_rows();
            // Advance past empty/OK packet (draining this set without dropping subsequent sets).
            let _ = result
                .stream::<mysql_async::Row>()
                .await
                .map_err(|e| DbError::QueryFailed(e.to_string()))?;
            pages.push(ResultSetPage {
                label: Some(format!("Result {}", pages.len() + 1)),
                columns: vec![],
                rows: vec![],
                binary_cells: vec![],
                large_values: vec![],
                rows_affected: Some(affected),
                truncated: false,
            });
            continue;
        }

        let mut rows: Vec<Vec<Value>> = Vec::new();
        let mut truncated = false;
        if let Some(mut stream) = result
            .stream::<mysql_async::Row>()
            .await
            .map_err(|e| DbError::QueryFailed(e.to_string()))?
        {
            while let Some(row_result) = stream.next().await {
                let row = row_result.map_err(|e| DbError::QueryFailed(e.to_string()))?;
                if rows.len() as u32 >= max_rows {
                    truncated = true;
                    continue;
                }
                let values: Vec<Value> = (0..row.len()).map(|i| mysql_value_to_json(&row, i)).collect();
                rows.push(values);
            }
        }
        pages.push(ResultSetPage {
            label: Some(format!("Result {}", pages.len() + 1)),
            columns,
            rows,
            binary_cells: Vec::new(),
            large_values: Vec::new(),
            rows_affected: None,
            truncated,
        });
    }

    let final_affected = result.affected_rows();
    total_warnings = total_warnings.saturating_add(result.warnings());
    result.drop_result().await.map_err(|e| DbError::QueryFailed(e.to_string()))?;
    let fetch_ms = started_fetch.elapsed().as_millis() as u64;

    // Capture MySQL server warnings via SHOW WARNINGS when warnings were reported
    // (avoiding infinite recursion if the query itself was SHOW WARNINGS).
    let mut messages: Vec<ServerMessage> = Vec::new();
    let trimmed_upper = sql.trim_start().to_ascii_uppercase();
    if total_warnings > 0 && !trimmed_upper.starts_with("SHOW WARNINGS") {
        if let Ok(warn_rows) = conn.query::<mysql_async::Row, _>("SHOW WARNINGS LIMIT 50").await {
            let ts = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .ok();
            for row in warn_rows {
                let level = row_get::<String, _>(&row, 0).unwrap_or_else(|| "Warning".into());
                let code = row_get::<u64, _>(&row, 1).map(|c| c.to_string());
                let msg = row_get::<String, _>(&row, 2).unwrap_or_default();
                let sev = match level.to_ascii_lowercase().as_str() {
                    "error" => "error",
                    "note" => "notice",
                    _ => "warning",
                };
                if !msg.is_empty() {
                    messages.push(ServerMessage {
                        severity: sev.into(),
                        message: msg,
                        code,
                        timestamp_ms: ts,
                    });
                }
            }
        }
    }

    let timing = Some(QueryTiming {
        total_ms: started_total.elapsed().as_millis() as u64,
        connect_ms: None,
        parse_ms: None,
        execute_ms: Some(execute_ms),
        fetch_ms: Some(fetch_ms),
    });

    if pages.is_empty() {
        return Ok(crate::db::typed_value::mark_binary_columns(QueryResult {
            binary_cells: Vec::new(),
            large_values: Vec::new(),
            columns: vec![],
            rows: vec![],
            rows_affected: Some(final_affected),
            truncated: false,
            messages,
            timing,
            ..Default::default()
        }));
    }

    // Prefer the first row-returning page if multiple pages exist (e.g. CALL proc() emits a trailing OK packet).
    let row_pages: Vec<ResultSetPage> = pages
        .iter()
        .filter(|p| !p.columns.is_empty())
        .cloned()
        .collect();
    let effective_pages = if !row_pages.is_empty() { row_pages } else { pages };
    let first = effective_pages[0].clone();
    let multi = if effective_pages.len() > 1 {
        Some(effective_pages)
    } else {
        None
    };

    Ok(crate::db::typed_value::mark_binary_columns(QueryResult {
        binary_cells: Vec::new(),
        large_values: Vec::new(),
        columns: first.columns,
        rows: first.rows,
        rows_affected: first.rows_affected,
        truncated: first.truncated,
        result_sets: multi,
        messages,
        timing,
        ..Default::default()
    }))
}

fn quote_mysql_ident(s: &str) -> String {
    format!("`{}`", s.replace('`', "``"))
}

async fn current_mysql_database(conn: &mut mysql_async::Conn) -> Result<Option<String>, DbError> {
    let row: Option<mysql_async::Row> = conn
        .query_first("SELECT DATABASE()")
        .await
        .map_err(|e| DbError::QueryFailed(e.to_string()))?;
    Ok(row.and_then(|r| get_opt_str_by_name(&r, "DATABASE()").or_else(|| row_get::<String, _>(&r, 0))))
}

#[async_trait]
impl Driver for MySqlDriver {
    fn db_type(&self) -> DatabaseType {
        DatabaseType::Mysql
    }

    fn driver_profile(&self) -> Option<&str> {
        self.profile.as_deref()
    }

    async fn test(&self) -> Result<String, DbError> {
        let mut conn = self.pool.get_conn().await
            .map_err(|e| DbError::ConnectFailed(e.to_string()))?;
        let row: Option<mysql_async::Row> = conn
            .query_first("SELECT version()")
            .await
            .map_err(|e| DbError::QueryFailed(e.to_string()))?;
        let version = row
            .map(|r| get_str(&r, 0))
            .unwrap_or_else(|| "unknown".to_string());
        Ok(version)
    }

    async fn query(&self, sql: &str, max_rows: u32) -> Result<QueryResult, DbError> {
        if self.is_query_session {return self.query_cancellable(sql,max_rows,None,tokio_util::sync::CancellationToken::new()).await;}
        let mut conn = self.pool.get_conn().await
            .map_err(|e| DbError::ConnectFailed(e.to_string()))?;
        mysql_query_on_conn(&mut conn, sql, max_rows).await
    }

    async fn ensure_atomic_table(&self, schema: Option<&str>, table: &str) -> Result<(), DbError> {
        if self.profile.as_deref() == Some("oceanbase-oracle") { return Ok(()); }
        let database = schema.filter(|s| !s.trim().is_empty()).unwrap_or(&self.database);
        let mut conn = self.pool.get_conn().await.map_err(|e| DbError::ConnectFailed(e.to_string()))?;
        // Use text protocol (`query_first`) rather than binary `exec_first` (`COM_STMT_PREPARE`),
        // which triggers Doris/SelectDB FE wire parse errors and Databend unsupported-prepare errors.
        let sql = mysql_table_engine_sql(database, table);
        let row: Option<mysql_async::Row> = conn
            .query_first(&sql)
            .await
            .map_err(|e| DbError::QueryFailed(e.to_string()))?;
        let engine = row.as_ref().map(|r| get_str(r, 0)).unwrap_or_default();
        if is_transactional_mysql_engine(&engine, self.profile.as_deref()) { Ok(()) }
        else { Err(DbError::Unsupported(format!("Atomic writes require transactional target storage; detected '{}' (views and unknown tables are not eligible)", engine))) }
    }

    fn close(&self) {
        self.console_poisoned.store(true, std::sync::atomic::Ordering::SeqCst);
        if let Ok(mut console) = self.console.try_lock() { console.take(); }
    }
    fn supports_query_cancel(&self) -> bool { true }
    async fn fork_query_session(&self) -> Result<std::sync::Arc<dyn Driver>,DbError> {
        if self.console_poisoned.load(std::sync::atomic::Ordering::SeqCst) {return Err(DbError::NotFound("closed connection".into()));}
        let child=Self{pool:self.pool.clone(),is_query_session:true,opts:self.opts.clone(),profile:self.profile.clone(),database:self.database.clone(),
            console:tokio::sync::Mutex::new(None),console_poisoned:std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false))};
        child.query("SELECT 1",1).await?;
        Ok(std::sync::Arc::new(child))
    }
    async fn transaction_state(&self) -> Result<crate::db::query_session::TransactionState,DbError> {
        use crate::db::query_session::TransactionState as T;
        if self.console_poisoned.load(std::sync::atomic::Ordering::SeqCst) {return Err(DbError::NotFound("closed SQL session".into()));}
        let mut console=self.console.lock().await;let Some(conn)=console.as_mut() else {return Ok(T::Idle);};
        // A failed statement clears last_ok_packet; COM_PING obtains fresh status
        // without starting/committing a SQL transaction or parsing SQL text.
        conn.ping().await.map_err(|e|DbError::QueryFailed(e.to_string()))?;
        Ok(conn.last_ok_packet().map(|packet|if packet.status_flags().contains(mysql_async::consts::StatusFlags::SERVER_STATUS_IN_TRANS){T::Active}else{T::Idle}).unwrap_or(T::Unknown))
    }
    async fn close_query_session(&self) -> Result<(),DbError> {
        self.console_poisoned.store(true,std::sync::atomic::Ordering::SeqCst);
        if let Some(mut conn)=self.console.lock().await.take() {let _=conn.query_drop("ROLLBACK").await;let _=conn.disconnect().await;}
        Ok(())
    }

    async fn query_cancellable(&self, sql: &str, max_rows: u32, namespace: Option<&str>,
        cancel: tokio_util::sync::CancellationToken) -> Result<QueryResult, DbError> {
        let mut console = tokio::select! {
            _ = cancel.cancelled() => return Err(DbError::Cancelled),
            console = self.console.lock() => console,
        };
        if self.console_poisoned.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(DbError::ConnectFailed("SQL session was interrupted without confirmation; reconnect this database".into()));
        }
        if console.is_none() {
            *console = Some(tokio::select! {
                _ = cancel.cancelled() => return Err(DbError::Cancelled),
                conn = mysql_async::Conn::new(self.opts.clone()) => conn.map_err(|e| DbError::ConnectFailed(e.to_string()))?,
            });
        }
        let conn = console.as_mut().expect("console owns its client");
        let mut cleanup = MysqlCancelOnDrop { opts: self.opts.clone(), id: conn.id(), armed: true, poisoned: self.console_poisoned.clone() };
        if let Some(namespace) = namespace.filter(|s| !s.trim().is_empty() && !crate::db::pagination::transaction_control(DatabaseType::Mysql,sql)) {
            conn.query_drop(format!("USE {}", quote_mysql_ident(namespace))).await
                .map_err(|e| DbError::QueryFailed(e.to_string()))?;
        }
        if cancel.is_cancelled() { cleanup.armed = false; return Err(DbError::Cancelled); }
        let result = {
            let mut operation = Box::pin(mysql_query_on_conn(conn, sql, max_rows));
            tokio::select! {
                result = &mut operation => result,
                _ = cancel.cancelled() => {
                    mysql_interrupt(cleanup.opts.clone(), cleanup.id).await?;
                    match tokio::time::timeout(std::time::Duration::from_secs(5), &mut operation).await {
                        Ok(Ok(result)) => Ok(result),
                        Ok(Err(_)) => Err(DbError::Cancelled),
                        Err(_) => Err(DbError::QueryFailed("Cancellation could not be confirmed; query connection was closed".into())),
                    }
                }
            }
        };
        cleanup.armed = false;
        result
    }

    async fn exec_statement_batch(&self, statements: crate::db::driver::StatementBatch) -> Result<u64, DbError> {
        let mut conn = self.pool.get_conn().await
            .map_err(|e| DbError::ConnectFailed(e.to_string()))?;
        if uses_text_protocol_transactions(self.profile.as_deref()) {
            // Avoid `start_transaction` (which may issue COM_STMT_PREPARE on Databend/Doris/SelectDB/StarRocks).
            let tx_started = match conn.query_drop("BEGIN").await {
                Ok(()) => true,
                Err(begin_err) => {
                    let collected: Vec<String> = statements.collect::<Result<Vec<_>, _>>()?;
                    if collected.len() == 1 {
                        let affected = match exec_text_protocol_dml(&mut conn, self.profile.as_deref(), collected[0].as_str()).await {
                            Ok(n) => n,
                            Err(e) => {
                                let _ = conn.disconnect().await;
                                return Err(DbError::QueryFailed(e.to_string()));
                            }
                        };
                        return Ok(affected);
                    }
                    let _ = conn.disconnect().await;
                    return Err(DbError::QueryFailed(begin_err.to_string()));
                }
            };
            let mut affected = 0u64;
            for s in statements {
                let sql = match s {
                    Ok(sql) => sql,
                    Err(err) => {
                        if tx_started && conn.query_drop("ROLLBACK").await.is_err() {
                            let _ = conn.disconnect().await;
                        }
                        return Err(err);
                    }
                };
                let stmt_affected = match exec_text_protocol_dml(&mut conn, self.profile.as_deref(), sql.as_str()).await {
                    Ok(n) => n,
                    Err(e) => {
                        if tx_started && conn.query_drop("ROLLBACK").await.is_err() {
                            let _ = conn.disconnect().await;
                        }
                        return Err(DbError::QueryFailed(e.to_string()));
                    }
                };
                affected += stmt_affected;
            }
            if tx_started {
                if let Err(e) = conn.query_drop("COMMIT").await {
                    if conn.query_drop("ROLLBACK").await.is_err() {
                        let _ = conn.disconnect().await;
                    }
                    return Err(DbError::QueryFailed(e.to_string()));
                }
            }
            return Ok(affected);
        }
        // Dropping `tx` without commit() rolls back (mysql_async Transaction Drop).
        let mut tx = conn.start_transaction(mysql_async::TxOpts::default()).await
            .map_err(|e| DbError::QueryFailed(e.to_string()))?;
        let mut affected = 0u64;
        for s in statements {
            tx.query_drop(s?.as_str()).await.map_err(|e| DbError::QueryFailed(e.to_string()))?;
            affected += tx.affected_rows();
        }
        tx.commit().await.map_err(|e| DbError::QueryFailed(e.to_string()))?;
        Ok(affected)
    }

    async fn exec_checked_dml_batch(
        &self,
        statements: &[crate::db::driver::CheckedStatement],
    ) -> Result<Vec<u64>, DbError> {
        let validated = crate::db::driver::validate_checked_dml_statements(DatabaseType::Mysql, statements)?;
        if validated.is_empty() {
            return Ok(Vec::new());
        }
        let mut conn = self.pool.get_conn().await
            .map_err(|e| DbError::ConnectFailed(e.to_string()))?;
        if uses_text_protocol_transactions(self.profile.as_deref()) {
            // Databend rejects `COM_STMT_PREPARE` issued by `mysql_async::Conn::start_transaction`,
            // while text-protocol `BEGIN` / `COMMIT` / `ROLLBACK` + `query_drop` works cleanly.
            let tx_started = match conn.query_drop("BEGIN").await {
                Ok(()) => true,
                Err(begin_err) => {
                    if validated.len() == 1 {
                        false
                    } else {
                        let _ = conn.disconnect().await;
                        return Err(DbError::QueryFailed(begin_err.to_string()));
                    }
                }
            };
            let mut counts = Vec::with_capacity(validated.len());
            for (idx, (sql, expected)) in validated.iter().enumerate() {
                let affected = match exec_text_protocol_dml(&mut conn, self.profile.as_deref(), sql.as_str()).await {
                    Ok(n) => n,
                    Err(e) => {
                        if tx_started {
                            if conn.query_drop("ROLLBACK").await.is_err() {
                                let _ = conn.disconnect().await;
                            }
                        } else {
                            let _ = conn.disconnect().await;
                        }
                        return Err(DbError::QueryFailed(e.to_string()));
                    }
                };
                if let Err(err) = crate::db::driver::check_expected_rows(idx, affected, *expected) {
                    if tx_started {
                        if conn.query_drop("ROLLBACK").await.is_err() {
                            let _ = conn.disconnect().await;
                        }
                    }
                    return Err(err);
                }
                counts.push(affected);
            }
            if tx_started {
                if let Err(e) = conn.query_drop("COMMIT").await {
                    if conn.query_drop("ROLLBACK").await.is_err() {
                        let _ = conn.disconnect().await;
                    }
                    return Err(DbError::QueryFailed(e.to_string()));
                }
            }
            return Ok(counts);
        }
        let mut tx = conn.start_transaction(mysql_async::TxOpts::default()).await
            .map_err(|e| DbError::QueryFailed(e.to_string()))?;
        let mut counts = Vec::with_capacity(validated.len());
        for (idx, (sql, expected)) in validated.iter().enumerate() {
            tx.query_drop(sql.as_str()).await.map_err(|e| DbError::QueryFailed(e.to_string()))?;
            let affected = tx.affected_rows();
            if let Err(err) = crate::db::driver::check_expected_rows(idx, affected, *expected) {
                let _ = tx.rollback().await;
                return Err(err);
            }
            counts.push(affected);
        }
        tx.commit().await.map_err(|e| DbError::QueryFailed(e.to_string()))?;
        Ok(counts)
    }

    async fn query_with_default_namespace(&self, sql: &str, max_rows: u32, default_namespace: Option<&str>)
        -> Result<QueryResult, DbError> {
        if self.is_query_session {return self.query_cancellable(sql,max_rows,default_namespace,tokio_util::sync::CancellationToken::new()).await;}
        let Some(database) = default_namespace.map(str::trim).filter(|s| !s.is_empty()) else {
            return self.query(sql, max_rows).await;
        };
        let mut conn = self.pool.get_conn().await
            .map_err(|e| DbError::ConnectFailed(e.to_string()))?;
        let original_database = current_mysql_database(&mut conn).await?;
        if original_database.as_deref() != Some(database) {
            conn.query_drop(format!("USE {}", quote_mysql_ident(database))).await
                .map_err(|e| DbError::QueryFailed(e.to_string()))?;
        }
        let result = mysql_query_on_conn(&mut conn, sql, max_rows).await;
        if original_database.as_deref() != Some(database) {
            let reset = match original_database.as_deref().filter(|s| !s.is_empty()) {
                Some(db) => conn.query_drop(format!("USE {}", quote_mysql_ident(db))).await,
                None => {
                    // MySQL has no "USE none"; dropping the connection is safer
                    // than returning a database-scoped session to the pool.
                    return match conn.disconnect().await {
                        Ok(()) => result,
                        Err(e) => Err(DbError::QueryFailed(e.to_string())),
                    };
                }
            };
            if let Err(e) = reset {
                let _ = conn.disconnect().await;
                return Err(DbError::QueryFailed(e.to_string()));
            }
        }
        result
    }

    // ── Introspection ──────────────────────────────────────────────────────────
    // MySQL has no schema namespace: list_schemas returns the connected DB name.
    // list_tables / table_structure / er_relations operate within that database.
    // OceanBase-Oracle mode uses Oracle system views (ALL_TABLES/ALL_USERS/etc.)
    // via the same mysql_async connection — branch by driver_profile.
    // SQL adapted from dbx crates/dbx-core/src/db/mysql.rs + ob_oracle.rs, Apache-2.0.

    async fn default_namespace(&self)->Result<Option<String>,DbError> {
        if !self.database.is_empty(){return Ok(Some(self.database.clone()));}
        let result=self.query("SELECT DATABASE()",1).await?;
        Ok(result.rows.first().and_then(|r|r.first()).and_then(|v|v.as_str()).map(str::to_string))
    }
    async fn list_schemas(&self) -> Result<Vec<String>, DbError> {
        if self.profile.as_deref() == Some("oceanbase-oracle") {
            // OceanBase-Oracle: schemas = users/owners
            let mut conn = self.pool.get_conn().await
                .map_err(|e| DbError::ConnectFailed(e.to_string()))?;
            let sql = "SELECT USERNAME FROM ALL_USERS \
                       WHERE USERNAME NOT IN ('SYS','LBACSYS','ORAAUDITOR','__public') \
                       ORDER BY USERNAME";
            let result = conn.query_iter(sql).await
                .map_err(|e| DbError::QueryFailed(e.to_string()))?;
            let rows: Vec<mysql_async::Row> = result
                .collect_and_drop()
                .await
                .map_err(|e| DbError::QueryFailed(e.to_string()))?;
            return Ok(rows.iter().map(|r| get_str(r, 0)).collect());
        }
        // Standard MySQL: expose databases as namespaces so the query console can
        // choose a default database, matching DBX's catalog-scoped execution model.
        let mut conn = self.pool.get_conn().await
            .map_err(|e| DbError::ConnectFailed(e.to_string()))?;
        let result = conn.query_iter(
            "SELECT SCHEMA_NAME FROM information_schema.SCHEMATA \
             WHERE SCHEMA_NAME NOT IN ('information_schema','mysql','performance_schema','sys') \
             ORDER BY CASE WHEN SCHEMA_NAME = DATABASE() THEN 0 ELSE 1 END, SCHEMA_NAME"
        ).await.map_err(|e| DbError::QueryFailed(e.to_string()))?;
        let rows: Vec<mysql_async::Row> = result
            .collect_and_drop()
            .await
            .map_err(|e| DbError::QueryFailed(e.to_string()))?;
        let mut schemas: Vec<String> = rows.iter().map(|r| get_str(r, 0)).filter(|s| !s.is_empty()).collect();
        if schemas.is_empty() && !self.database.is_empty() {
            schemas.push(self.database.clone());
        }
        Ok(schemas)
    }

    async fn list_tables(&self, schema: &str) -> Result<Vec<TableInfo>, DbError> {
        if self.profile.as_deref() == Some("oceanbase-oracle") {
            return self.ob_list_tables(schema).await;
        }
        // Standard MySQL — adapted from dbx list_tables / information_schema.TABLES
        let sql = format!(
            "SELECT TABLE_NAME, TABLE_TYPE \
             FROM information_schema.TABLES \
             WHERE TABLE_SCHEMA = {} \
             ORDER BY TABLE_NAME",
            quote_value(schema),
        );
        let mut conn = self.pool.get_conn().await
            .map_err(|e| DbError::ConnectFailed(e.to_string()))?;
        let result = conn.query_iter(&sql).await
            .map_err(|e| DbError::QueryFailed(e.to_string()))?;
        let rows: Vec<mysql_async::Row> = result
            .collect_and_drop()
            .await
            .map_err(|e| DbError::QueryFailed(e.to_string()))?;
        Ok(rows.iter().map(|r| {
            let table_type = get_str_by_name(r, "TABLE_TYPE");
            let kind = if table_type.eq_ignore_ascii_case("VIEW") { "view" } else { "table" };
            TableInfo {
                name: get_str_by_name(r, "TABLE_NAME"),
                kind: kind.into(),
                rows_estimate: None,
            }
        }).collect())
    }

    async fn table_data(&self, schema: Option<&str>, table: &str, limit: u32, offset: u32)
        -> Result<QueryResult, DbError> {
        let qualified = match schema.map(str::trim).filter(|s| !s.is_empty()) {
            Some(s) => format!("{}.{}", quote_mysql_ident(s), quote_mysql_ident(table)),
            None => quote_mysql_ident(table),
        };
        self.paginated_query(&format!("SELECT * FROM {}", qualified), limit, offset).await
    }

    async fn table_structure(&self, schema: &str, table: &str) -> Result<TableStructure, DbError> {
        if self.profile.as_deref() == Some("oceanbase-oracle") {
            return self.ob_table_structure(schema, table).await;
        }
        self.mysql_table_structure(schema, table).await
    }

    async fn er_relations(&self, schema: &str) -> Result<Vec<ErRelation>, DbError> {
        if self.profile.as_deref() == Some("oceanbase-oracle") {
            return self.ob_er_relations(schema).await;
        }
        self.mysql_er_relations(schema).await
    }

    async fn list_functions(&self, schema: &str) -> Result<Vec<String>, DbError> {
        // information_schema.routines includes both FUNCTION and PROCEDURE routines.
        // Analytical engines such as Databend lack this view -> degrade gracefully to empty Vec.
        let sql = format!(
            "SELECT routine_name FROM information_schema.routines \
             WHERE routine_schema = {} ORDER BY routine_name",
            quote_value(schema),
        );
        let mut conn = self.pool.get_conn().await
            .map_err(|e| DbError::ConnectFailed(e.to_string()))?;
        let result = match conn.query_iter(&sql).await {
            Ok(r) => r,
            Err(e) => {
                let msg = e.to_string();
                if is_missing_info_schema_view_error(&msg) {
                    return Ok(Vec::new());
                }
                return Err(DbError::QueryFailed(msg));
            }
        };
        let rows: Vec<mysql_async::Row> = match result.collect_and_drop().await {
            Ok(rows) => rows,
            Err(e) => {
                let msg = e.to_string();
                if is_missing_info_schema_view_error(&msg) {
                    return Ok(Vec::new());
                }
                return Err(DbError::QueryFailed(msg));
            }
        };
        Ok(rows.iter().map(|r| get_str(r, 0)).collect())
    }

    async fn object_source(&self, schema: &str, name: &str, kind: &str) -> Result<String, DbError> {
        // SHOW CREATE {VIEW|FUNCTION|PROCEDURE} `schema`.`name` — the create text is
        // in the 2nd column of the returned row. Best-effort: any error → "".
        let stmt = match kind {
            "view" => "VIEW",
            "function" => "FUNCTION",
            "procedure" => "PROCEDURE",
            _ => return Ok(String::new()),
        };
        // For SHOW CREATE VIEW the create text is column index 1; for FUNCTION /
        // PROCEDURE the routine name is col 0 and the create text is col 2.
        let text_idx = if kind == "view" { 1 } else { 2 };
        let sql = format!(
            "SHOW CREATE {} `{}`.`{}`",
            stmt,
            schema.replace('`', "``"),
            name.replace('`', "``"),
        );
        let mut conn = match self.pool.get_conn().await {
            Ok(c) => c,
            Err(_) => return Ok(String::new()),
        };
        let row: Option<mysql_async::Row> = match conn.query_first(&sql).await {
            Ok(r) => r,
            Err(_) => return Ok(String::new()),
        };
        Ok(row.map(|r| get_str(&r, text_idx)).unwrap_or_default())
    }

    async fn table_ddl(
        &self,
        schema: &str,
        table: &str,
        include_storage: bool,
    ) -> Result<crate::db::driver::NativeDdlResult, DbError> {
        let mut conn = self.pool.get_conn().await
            .map_err(|e| DbError::ConnectFailed(e.to_string()))?;
        if self.profile.as_deref() == Some("oceanbase-oracle") {
            let ob_sql = format!(
                "SELECT DBMS_METADATA.GET_DDL('TABLE', {t}, {s}) FROM DUAL",
                t = quote_value(table),
                s = quote_value(schema),
            );
            if let Ok(Some(row)) = conn.query_first::<mysql_async::Row, _>(&ob_sql).await {
                let raw = get_str(&row, 0);
                if !raw.trim().is_empty() {
                    let trimmed = raw.trim();
                    let ddl = if trimmed.ends_with(';') { trimmed.to_string() } else { format!("{trimmed};") };
                    return Ok(crate::db::driver::NativeDdlResult {
                        source: "native".into(),
                        ddl,
                        warnings: Vec::new(),
                        engine_detail: Some("DBMS_METADATA.GET_DDL".into()),
                    });
                }
            }
        } else {
            let qtable = if schema.trim().is_empty() {
                format!("`{}`", table.replace('`', "``"))
            } else {
                format!("`{}`.`{}`", schema.replace('`', "``"), table.replace('`', "``"))
            };
            let show_sql = format!("SHOW CREATE TABLE {qtable}");
            if let Ok(Some(row)) = conn.query_first::<mysql_async::Row, _>(&show_sql).await {
                let raw = get_str(&row, 1);
                if !raw.trim().is_empty() {
                    let formatted = if include_storage {
                        raw.trim().to_string()
                    } else {
                        crate::db::native_ddl::strip_mysql_storage_options(&raw)
                    };
                    let ddl = if formatted.ends_with(';') { formatted } else { format!("{formatted};") };
                    return Ok(crate::db::driver::NativeDdlResult {
                        source: "native".into(),
                        ddl,
                        warnings: Vec::new(),
                        engine_detail: Some("SHOW CREATE TABLE".into()),
                    });
                }
            }
        }
        drop(conn);
        let st = self.table_structure(schema, table).await?;
        Ok(crate::db::native_ddl::reconstruct_table_ddl(
            DatabaseType::Mysql,
            Some(schema),
            table,
            &st,
            include_storage,
        ))
    }

    async fn list_extended_objects(
        &self,
        schema: &str,
    ) -> Result<crate::db::driver::ExtendedObjects, DbError> {
        let mut ext = crate::db::driver::ExtendedObjects::default();
        if self.profile.as_deref() == Some("oceanbase-oracle") {
            return Ok(ext);
        }
        let mut conn = match self.pool.get_conn().await {
            Ok(c) => c,
            Err(_) => return Ok(ext),
        };
        let ev_sql = format!(
            "SELECT EVENT_NAME, STATUS, EVENT_COMMENT FROM information_schema.EVENTS \
             WHERE EVENT_SCHEMA = {} ORDER BY EVENT_NAME",
            quote_value(schema)
        );
        if let Ok(res) = conn.query_iter(&ev_sql).await {
            if let Ok(rows) = res.collect_and_drop::<mysql_async::Row>().await {
                for r in rows {
                    let name = get_str(&r, 0);
                    if !name.is_empty() {
                        ext.events.push(crate::db::driver::ExtendedObjectItem {
                            name,
                            schema: Some(schema.to_string()),
                            detail: get_opt_str_by_name(&r, "STATUS"),
                            comment: get_opt_str_by_name(&r, "EVENT_COMMENT").filter(|s| !s.is_empty()),
                        });
                    }
                }
            }
        }
        Ok(ext)
    }
}

// ── Standard MySQL introspection helpers ────────────────────────────────────

/// Build the column introspection SQL for standard MySQL.
/// Includes c.COLUMN_COMMENT so the「备注」column can be populated.
fn mysql_columns_sql(schema: &str, table: &str) -> String {
    format!(
        "SELECT c.COLUMN_NAME, c.COLUMN_TYPE, c.IS_NULLABLE, c.COLUMN_DEFAULT, c.EXTRA, \
         c.COLUMN_KEY, c.COLUMN_COMMENT, \
         CASE WHEN pk.COLUMN_NAME IS NOT NULL THEN 1 ELSE 0 END AS is_pk, \
         CASE WHEN fk.COLUMN_NAME IS NOT NULL THEN 1 ELSE 0 END AS is_fk \
         FROM information_schema.COLUMNS c \
         LEFT JOIN information_schema.KEY_COLUMN_USAGE pk \
           ON pk.TABLE_SCHEMA = c.TABLE_SCHEMA \
           AND pk.TABLE_NAME = c.TABLE_NAME \
           AND pk.COLUMN_NAME = c.COLUMN_NAME \
           AND pk.CONSTRAINT_NAME = 'PRIMARY' \
         LEFT JOIN information_schema.KEY_COLUMN_USAGE fk \
           ON fk.TABLE_SCHEMA = c.TABLE_SCHEMA \
           AND fk.TABLE_NAME = c.TABLE_NAME \
           AND fk.COLUMN_NAME = c.COLUMN_NAME \
           AND fk.REFERENCED_TABLE_NAME IS NOT NULL \
         WHERE c.TABLE_SCHEMA = {s} AND c.TABLE_NAME = {t} \
         ORDER BY c.ORDINAL_POSITION",
        s = quote_value(schema),
        t = quote_value(table),
    )
}

/// Fallback column introspection SQL querying only `information_schema.COLUMNS`
/// (used when an analytical MySQL-wire engine lacks `KEY_COLUMN_USAGE`).
fn mysql_columns_fallback_sql(schema: &str, table: &str) -> String {
    format!(
        "SELECT c.COLUMN_NAME, c.COLUMN_TYPE, c.IS_NULLABLE, c.COLUMN_DEFAULT, c.EXTRA, \
         c.COLUMN_KEY, c.COLUMN_COMMENT, 0 AS is_pk, 0 AS is_fk \
         FROM information_schema.COLUMNS c \
         WHERE c.TABLE_SCHEMA = {s} AND c.TABLE_NAME = {t} \
         ORDER BY c.ORDINAL_POSITION",
        s = quote_value(schema),
        t = quote_value(table),
    )
}

/// Build the table-comment SQL for standard MySQL (information_schema.TABLES.TABLE_COMMENT).
fn mysql_table_comment_sql(schema: &str, table: &str) -> String {
    format!(
        "SELECT TABLE_COMMENT FROM information_schema.TABLES \
         WHERE TABLE_SCHEMA = {s} AND TABLE_NAME = {t}",
        s = quote_value(schema),
        t = quote_value(table),
    )
}

/// Build the trigger-list SQL for standard MySQL (information_schema.TRIGGERS).
/// 列:TRIGGER_NAME / ACTION_TIMING(BEFORE|AFTER) / EVENT_MANIPULATION(INSERT|UPDATE|DELETE)。
fn mysql_triggers_sql(schema: &str, table: &str) -> String {
    format!(
        "SELECT TRIGGER_NAME, ACTION_TIMING, EVENT_MANIPULATION \
         FROM information_schema.TRIGGERS \
         WHERE TRIGGER_SCHEMA = {s} AND EVENT_OBJECT_TABLE = {t} \
         ORDER BY TRIGGER_NAME",
        s = quote_value(schema),
        t = quote_value(table),
    )
}

impl MySqlDriver {
    /// table_structure for standard MySQL.
    /// Adapted from dbx list_columns/list_indexes/list_foreign_keys, Apache-2.0.
    async fn mysql_table_structure(
        &self,
        schema: &str,
        table: &str,
    ) -> Result<TableStructure, DbError> {
        use crate::db::driver::{ColumnDef, IndexDef, ForeignKeyDef, TriggerDef};

        let mut conn = self.pool.get_conn().await
            .map_err(|e| DbError::ConnectFailed(e.to_string()))?;

        // ---- columns ----
        // adapted from dbx columns_sql (information_schema.COLUMNS + KEY_COLUMN_USAGE for PK)
        let col_sql = mysql_columns_sql(schema, table);
        let col_rows: Vec<mysql_async::Row> = match conn.query_iter(&col_sql).await {
            Ok(result) => match result.collect_and_drop().await {
                Ok(rows) => rows,
                Err(e) if is_missing_info_schema_view_error(&e.to_string()) => {
                    let fb_sql = mysql_columns_fallback_sql(schema, table);
                    conn.query_iter(&fb_sql)
                        .await
                        .map_err(|err| DbError::QueryFailed(err.to_string()))?
                        .collect_and_drop()
                        .await
                        .map_err(|err| DbError::QueryFailed(err.to_string()))?
                }
                Err(e) => return Err(DbError::QueryFailed(e.to_string())),
            },
            Err(e) if is_missing_info_schema_view_error(&e.to_string()) => {
                let fb_sql = mysql_columns_fallback_sql(schema, table);
                conn.query_iter(&fb_sql)
                    .await
                    .map_err(|err| DbError::QueryFailed(err.to_string()))?
                    .collect_and_drop()
                    .await
                    .map_err(|err| DbError::QueryFailed(err.to_string()))?
            }
            Err(e) => return Err(DbError::QueryFailed(e.to_string())),
        };

        let columns: Vec<ColumnDef> = col_rows.iter().map(|r| {
            let column_key = get_str_by_name(r, "COLUMN_KEY");
            let is_pk = get_bool_flag_by_name(r, "is_pk")
                || column_key.eq_ignore_ascii_case("PRI");
            let is_fk = get_bool_flag_by_name(r, "is_fk");
            let is_uni = column_key.eq_ignore_ascii_case("UNI");
            let key = if is_pk { "PK" } else if is_fk { "FK" } else if is_uni { "UNI" } else { "" };
            let nullable = get_str_by_name(r, "IS_NULLABLE").eq_ignore_ascii_case("YES");
            ColumnDef {
                name: get_str_by_name(r, "COLUMN_NAME"),
                type_name: get_str_by_name(r, "COLUMN_TYPE"),
                nullable,
                default: get_opt_str_by_name(r, "COLUMN_DEFAULT"),
                key: key.into(),
                comment: get_str_by_name(r, "COLUMN_COMMENT"),
            }
        }).collect();

        // ---- indexes ----
        // Query raw rows from information_schema.STATISTICS and group in Rust to avoid
        // `GROUP_CONCAT(... ORDER BY ... SEPARATOR ...)` syntax incompatibilities on
        // Apache Doris, SelectDB, and Databend. Degrade gracefully when STATISTICS is missing.
        let idx_sql = mysql_indexes_sql(schema, table);
        let idx_rows: Vec<mysql_async::Row> = match conn.query_iter(&idx_sql).await {
            Ok(res) => match res.collect_and_drop().await {
                Ok(rows) => rows,
                Err(e) if is_missing_info_schema_view_error(&e.to_string()) => Vec::new(),
                Err(e) => return Err(DbError::QueryFailed(e.to_string())),
            },
            Err(e) if is_missing_info_schema_view_error(&e.to_string()) => Vec::new(),
            Err(e) => return Err(DbError::QueryFailed(e.to_string())),
        };

        let raw_idx_rows: Vec<RawMysqlIndexRow> = idx_rows
            .iter()
            .map(|r| RawMysqlIndexRow {
                index_name: get_str_by_name(r, "INDEX_NAME"),
                column_name: get_str_by_name(r, "COLUMN_NAME"),
                seq_in_index: row_get_by_name::<i64>(r, "SEQ_IN_INDEX")
                    .or_else(|| row_get_by_name::<u64>(r, "SEQ_IN_INDEX").and_then(|v| i64::try_from(v).ok()))
                    .unwrap_or(0),
                non_unique: row_get_by_name::<i64>(r, "NON_UNIQUE")
                    .or_else(|| row_get_by_name::<u64>(r, "NON_UNIQUE").and_then(|v| i64::try_from(v).ok()))
                    .unwrap_or(1),
                index_type: get_str_by_name(r, "INDEX_TYPE"),
            })
            .collect();
        let indexes: Vec<IndexDef> = group_mysql_index_rows(raw_idx_rows, &columns);

        // ---- foreign keys ----
        // adapted from dbx list_foreign_keys (KEY_COLUMN_USAGE + REFERENTIAL_CONSTRAINTS).
        // Degrade gracefully when an analytical engine lacks these views.
        let fk_sql = format!(
            "SELECT kcu.CONSTRAINT_NAME, kcu.COLUMN_NAME, \
             kcu.REFERENCED_TABLE_SCHEMA, kcu.REFERENCED_TABLE_NAME, kcu.REFERENCED_COLUMN_NAME, \
             rc.DELETE_RULE, rc.UPDATE_RULE \
             FROM information_schema.KEY_COLUMN_USAGE kcu \
             JOIN information_schema.REFERENTIAL_CONSTRAINTS rc \
               ON rc.CONSTRAINT_NAME = kcu.CONSTRAINT_NAME \
               AND rc.CONSTRAINT_SCHEMA = kcu.TABLE_SCHEMA \
             WHERE kcu.TABLE_SCHEMA = {s} AND kcu.TABLE_NAME = {t} \
             AND kcu.REFERENCED_TABLE_NAME IS NOT NULL \
             ORDER BY kcu.CONSTRAINT_NAME, kcu.ORDINAL_POSITION",
            s = quote_value(schema),
            t = quote_value(table),
        );
        let fk_rows: Vec<mysql_async::Row> = match conn.query_iter(&fk_sql).await {
            Ok(res) => match res.collect_and_drop().await {
                Ok(rows) => rows,
                Err(e) if is_missing_info_schema_view_error(&e.to_string()) => Vec::new(),
                Err(e) => return Err(DbError::QueryFailed(e.to_string())),
            },
            Err(e) if is_missing_info_schema_view_error(&e.to_string()) => Vec::new(),
            Err(e) => return Err(DbError::QueryFailed(e.to_string())),
        };

        let fks: Vec<ForeignKeyDef> = fk_rows.iter().map(|r| {
            let ref_schema = get_str_by_name(r, "REFERENCED_TABLE_SCHEMA");
            let ref_table = get_str_by_name(r, "REFERENCED_TABLE_NAME");
            let ref_col = get_str_by_name(r, "REFERENCED_COLUMN_NAME");
            ForeignKeyDef {
                column: get_str_by_name(r, "COLUMN_NAME"),
                references: format!("{}.{}.{}", ref_schema, ref_table, ref_col),
                on_delete: get_opt_str_by_name(r, "DELETE_RULE")
                    .unwrap_or_else(|| "NO ACTION".into()),
                on_update: get_opt_str_by_name(r, "UPDATE_RULE")
                    .unwrap_or_else(|| "NO ACTION".into()),
                constraint_name: get_opt_str_by_name(r, "CONSTRAINT_NAME"),
            }
        }).collect();

        // ---- triggers ----
        // information_schema.TRIGGERS：按表过滤,带触发时机/事件用于展示。
        let trg_sql = mysql_triggers_sql(schema, table);
        let trg_rows: Vec<mysql_async::Row> = match conn.query_iter(&trg_sql).await {
            Ok(res) => match res.collect_and_drop().await {
                Ok(rows) => rows,
                Err(e) if is_missing_info_schema_view_error(&e.to_string()) => Vec::new(),
                Err(e) => return Err(DbError::QueryFailed(e.to_string())),
            },
            Err(e) if is_missing_info_schema_view_error(&e.to_string()) => Vec::new(),
            Err(e) => return Err(DbError::QueryFailed(e.to_string())),
        };
        let triggers: Vec<TriggerDef> = trg_rows.iter().map(|r| TriggerDef {
            name: get_str_by_name(r, "TRIGGER_NAME"),
            timing: get_opt_str_by_name(r, "ACTION_TIMING"),
            event: get_opt_str_by_name(r, "EVENT_MANIPULATION"),
        }).collect();

        // ---- table comment ----
        let comment_sql = mysql_table_comment_sql(schema, table);
        let comment = conn.query_first::<mysql_async::Row, _>(&comment_sql).await
            .ok()
            .flatten()
            .map(|r| get_str(&r, 0))
            .unwrap_or_default();

        // ---- constraints (CHECK / UNIQUE / PRIMARY KEY, best-effort for MySQL 5.7 compat) ----
        let constraints: Vec<crate::db::driver::ConstraintDef> = {
            let csql = format!(
                "SELECT tc.CONSTRAINT_NAME, tc.CONSTRAINT_TYPE, cc.CHECK_CLAUSE \
                 FROM information_schema.TABLE_CONSTRAINTS tc \
                 LEFT JOIN information_schema.CHECK_CONSTRAINTS cc \
                   ON cc.CONSTRAINT_SCHEMA = tc.CONSTRAINT_SCHEMA AND cc.CONSTRAINT_NAME = tc.CONSTRAINT_NAME \
                 WHERE tc.TABLE_SCHEMA = {s} AND tc.TABLE_NAME = {t} \
                   AND tc.CONSTRAINT_TYPE IN ('CHECK', 'UNIQUE', 'PRIMARY KEY') \
                 ORDER BY tc.CONSTRAINT_NAME",
                s = quote_value(schema),
                t = quote_value(table),
            );
            match conn.query_iter(&csql).await {
                Ok(res) => res
                    .collect_and_drop::<mysql_async::Row>()
                    .await
                    .map(|rows| {
                        rows.iter()
                            .map(|r| crate::db::driver::ConstraintDef {
                                name: get_str(r, 0),
                                kind: get_str(r, 1),
                                expression: get_opt_str_by_name(r, "CHECK_CLAUSE").unwrap_or_default(),
                                columns: Vec::new(),
                                enforced: Some(true),
                            })
                            .collect()
                    })
                    .unwrap_or_default(),
                Err(_) => Vec::new(),
            }
        };

        // ---- partitions (information_schema.PARTITIONS, best-effort) ----
        let partitions: Vec<crate::db::driver::PartitionDef> = {
            let psql = format!(
                "SELECT PARTITION_NAME, PARTITION_METHOD, PARTITION_EXPRESSION, PARTITION_DESCRIPTION, TABLE_ROWS, DATA_LENGTH \
                 FROM information_schema.PARTITIONS \
                 WHERE TABLE_SCHEMA = {s} AND TABLE_NAME = {t} AND PARTITION_NAME IS NOT NULL \
                 ORDER BY PARTITION_ORDINAL_POSITION",
                s = quote_value(schema),
                t = quote_value(table),
            );
            match conn.query_iter(&psql).await {
                Ok(res) => res
                    .collect_and_drop::<mysql_async::Row>()
                    .await
                    .map(|rows| {
                        rows.iter()
                            .map(|r| {
                                let method = get_opt_str_by_name(r, "PARTITION_METHOD");
                                let pexpr = get_opt_str_by_name(r, "PARTITION_EXPRESSION").unwrap_or_default();
                                let pdesc = get_opt_str_by_name(r, "PARTITION_DESCRIPTION").unwrap_or_default();
                                let expression = if !pdesc.is_empty() && !pexpr.is_empty() {
                                    format!("{pexpr} => {pdesc}")
                                } else if !pdesc.is_empty() {
                                    pdesc
                                } else {
                                    pexpr
                                };
                                crate::db::driver::PartitionDef {
                                    name: get_str(r, 0),
                                    strategy: method,
                                    expression,
                                    rows_estimate: row_get_by_name::<i64>(r, "TABLE_ROWS"),
                                    size_bytes: row_get_by_name::<i64>(r, "DATA_LENGTH"),
                                }
                            })
                            .collect()
                    })
                    .unwrap_or_default(),
                Err(_) => Vec::new(),
            }
        };

        // ---- table options (ENGINE, COLLATION, AUTO_INCREMENT) ----
        let options: Option<crate::db::driver::TableOptions> = {
            let osql = format!(
                "SELECT ENGINE, TABLE_COLLATION, CAST(AUTO_INCREMENT AS CHAR) \
                 FROM information_schema.TABLES \
                 WHERE TABLE_SCHEMA = {s} AND TABLE_NAME = {t}",
                s = quote_value(schema),
                t = quote_value(table),
            );
            conn.query_first::<mysql_async::Row, _>(&osql)
                .await
                .ok()
                .flatten()
                .map(|r| {
                    let engine = get_opt_str_by_name(&r, "ENGINE").filter(|s| !s.is_empty());
                    let collation = get_opt_str_by_name(&r, "TABLE_COLLATION").filter(|s| !s.is_empty());
                    let charset = collation.as_deref().and_then(|c| c.split('_').next()).map(str::to_string);
                    let auto_increment = {
                        let s = get_str(&r, 2);
                        if s.is_empty() { None } else { Some(s) }
                    };
                    crate::db::driver::TableOptions {
                        engine,
                        charset,
                        collation,
                        auto_increment,
                        ..Default::default()
                    }
                })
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

    /// er_relations for standard MySQL.
    async fn mysql_er_relations(&self, schema: &str) -> Result<Vec<ErRelation>, DbError> {
        let mut conn = self.pool.get_conn().await.map_err(|e| DbError::ConnectFailed(e.to_string()))?;
        let sql = format!(
            "SELECT k.TABLE_NAME,k.COLUMN_NAME,k.REFERENCED_TABLE_NAME,k.REFERENCED_COLUMN_NAME, \
             k.TABLE_SCHEMA,k.REFERENCED_TABLE_SCHEMA,k.CONSTRAINT_NAME,k.ORDINAL_POSITION, \
             (SELECT COUNT(*) FROM information_schema.KEY_COLUMN_USAGE x \
              WHERE x.CONSTRAINT_SCHEMA=k.CONSTRAINT_SCHEMA AND x.TABLE_NAME=k.TABLE_NAME AND x.CONSTRAINT_NAME=k.CONSTRAINT_NAME) \
             FROM information_schema.KEY_COLUMN_USAGE k WHERE k.TABLE_SCHEMA={s} AND k.REFERENCED_TABLE_NAME IS NOT NULL \
             ORDER BY k.TABLE_NAME,k.CONSTRAINT_NAME,k.ORDINAL_POSITION", s=quote_value(schema));
        let rows: Vec<mysql_async::Row> = match conn.query_iter(&sql).await {
            Ok(res) => match res.collect_and_drop().await {
                Ok(rows) => rows,
                Err(e) if is_missing_info_schema_view_error(&e.to_string()) => return Ok(Vec::new()),
                Err(e) => return Err(DbError::QueryFailed(e.to_string())),
            },
            Err(e) if is_missing_info_schema_view_error(&e.to_string()) => return Ok(Vec::new()),
            Err(e) => return Err(DbError::QueryFailed(e.to_string())),
        };
        Ok(ErRelation::complete_groups(rows.iter().map(|r| ErRelation {
            from:get_str(r,0),from_col:get_str(r,1),to:get_str(r,2),to_col:get_str(r,3),
            from_schema:Some(get_str(r,4)),to_schema:Some(get_str(r,5)),constraint_id:Some(get_str(r,6)),
            ordinal:row_get::<u32,_>(r, 7),column_count:row_get::<u32,_>(r, 8),
        }).collect()))
    }
}

/// Build the column introspection SQL for the OceanBase-Oracle path.
/// Joins ALL_COL_COMMENTS so column comments populate the「备注」column.
fn ob_columns_sql(schema: &str, table: &str) -> String {
    format!(
        "SELECT c.COLUMN_NAME, c.DATA_TYPE, c.NULLABLE, c.DATA_DEFAULT, \
         c.DATA_LENGTH, c.DATA_PRECISION, c.DATA_SCALE, c.COLUMN_ID, \
         CASE WHEN cc.COLUMN_NAME IS NOT NULL THEN 1 ELSE 0 END AS IS_PK, \
         cm.COMMENTS AS COL_COMMENT \
         FROM ALL_TAB_COLUMNS c \
         LEFT JOIN ( \
           SELECT cols.OWNER, cols.TABLE_NAME, cols.COLUMN_NAME \
           FROM ALL_CONS_COLUMNS cols \
           JOIN ALL_CONSTRAINTS con \
             ON con.CONSTRAINT_NAME = cols.CONSTRAINT_NAME AND con.OWNER = cols.OWNER \
           WHERE con.CONSTRAINT_TYPE = 'P' \
         ) cc ON cc.OWNER = c.OWNER AND cc.TABLE_NAME = c.TABLE_NAME AND cc.COLUMN_NAME = c.COLUMN_NAME \
         LEFT JOIN ALL_COL_COMMENTS cm \
           ON cm.OWNER = c.OWNER AND cm.TABLE_NAME = c.TABLE_NAME AND cm.COLUMN_NAME = c.COLUMN_NAME \
         WHERE c.OWNER = {s} AND c.TABLE_NAME = {t} \
         ORDER BY c.COLUMN_ID",
        s = quote_value(schema),
        t = quote_value(table),
    )
}

/// Build the table-comment SQL for the OceanBase-Oracle path (ALL_TAB_COMMENTS).
fn ob_table_comment_sql(schema: &str, table: &str) -> String {
    format!(
        "SELECT COMMENTS FROM ALL_TAB_COMMENTS \
         WHERE OWNER = {s} AND TABLE_NAME = {t}",
        s = quote_value(schema),
        t = quote_value(table),
    )
}

// ── OceanBase-Oracle introspection helpers ───────────────────────────────────
// Adapted from dbx crates/dbx-core/src/db/ob_oracle.rs, Apache-2.0.
// Uses Oracle system views (ALL_TABLES, ALL_VIEWS, ALL_INDEXES, ALL_CONSTRAINTS, etc.)
// over the same mysql_async connection. Untested here (no OceanBase instance),
// but faithfully adapted from dbx ob_oracle.rs patterns.

impl MySqlDriver {
    async fn ob_list_tables(&self, schema: &str) -> Result<Vec<TableInfo>, DbError> {
        let sql = format!(
            "SELECT TABLE_NAME, 'TABLE' AS TABLE_TYPE FROM ALL_TABLES WHERE OWNER = {s} \
             UNION ALL \
             SELECT VIEW_NAME, 'VIEW' AS TABLE_TYPE FROM ALL_VIEWS WHERE OWNER = {s} \
             ORDER BY 1",
            s = quote_value(schema),
        );
        let mut conn = self.pool.get_conn().await
            .map_err(|e| DbError::ConnectFailed(e.to_string()))?;
        let result = conn.query_iter(&sql).await
            .map_err(|e| DbError::QueryFailed(e.to_string()))?;
        let rows: Vec<mysql_async::Row> = result
            .collect_and_drop()
            .await
            .map_err(|e| DbError::QueryFailed(e.to_string()))?;
        Ok(rows.iter().map(|r| {
            let table_type = get_str(r, 1);
            let kind = if table_type.eq_ignore_ascii_case("VIEW") { "view" } else { "table" };
            TableInfo {
                name: get_str(r, 0),
                kind: kind.into(),
                rows_estimate: None,
            }
        }).collect())
    }

    async fn ob_table_structure(
        &self,
        schema: &str,
        table: &str,
    ) -> Result<TableStructure, DbError> {
        use crate::db::driver::{ColumnDef, IndexDef, ForeignKeyDef, TriggerDef};

        let mut conn = self.pool.get_conn().await
            .map_err(|e| DbError::ConnectFailed(e.to_string()))?;

        // ---- columns (ALL_TAB_COLUMNS + PK join) ----
        // (OceanBase-Oracle path)
        let col_sql = ob_columns_sql(schema, table);
        let result = conn.query_iter(&col_sql).await
            .map_err(|e| DbError::QueryFailed(e.to_string()))?;
        let col_rows: Vec<mysql_async::Row> = result
            .collect_and_drop()
            .await
            .map_err(|e| DbError::QueryFailed(e.to_string()))?;

        let columns: Vec<ColumnDef> = col_rows.iter().map(|r| {
            let is_pk = row_get::<i32, _>(r, 8).unwrap_or(0) == 1;
            let is_nullable = get_str(r, 2) == "Y";
            ColumnDef {
                name: get_str(r, 0),
                type_name: get_str(r, 1),
                nullable: is_nullable,
                default: {
                    let d = get_str(r, 3).trim().to_string();
                    if d.is_empty() { None } else { Some(d) }
                },
                key: if is_pk { "PK" } else { "" }.into(),
                comment: get_str(r, 9),
            }
        }).collect();

        // ---- indexes (ALL_INDEXES + ALL_IND_COLUMNS with LISTAGG) ----
        let idx_sql = format!(
            "SELECT ai.INDEX_NAME, \
             LISTAGG(aic.COLUMN_NAME, ', ') WITHIN GROUP (ORDER BY aic.COLUMN_POSITION) AS COLUMNS, \
             ai.UNIQUENESS, \
             CASE WHEN ac.CONSTRAINT_TYPE = 'P' THEN 1 ELSE 0 END AS IS_PRIMARY \
             FROM ALL_INDEXES ai \
             JOIN ALL_IND_COLUMNS aic ON ai.INDEX_NAME = aic.INDEX_NAME AND ai.TABLE_OWNER = aic.TABLE_OWNER \
             LEFT JOIN ALL_CONSTRAINTS ac \
               ON ac.INDEX_NAME = ai.INDEX_NAME AND ac.OWNER = ai.TABLE_OWNER AND ac.CONSTRAINT_TYPE = 'P' \
             WHERE ai.TABLE_OWNER = {s} AND ai.TABLE_NAME = {t} \
             GROUP BY ai.INDEX_NAME, ai.UNIQUENESS, ac.CONSTRAINT_TYPE \
             ORDER BY ai.INDEX_NAME",
            s = quote_value(schema),
            t = quote_value(table),
        );
        let result = conn.query_iter(&idx_sql).await
            .map_err(|e| DbError::QueryFailed(e.to_string()))?;
        let idx_rows: Vec<mysql_async::Row> = result
            .collect_and_drop()
            .await
            .map_err(|e| DbError::QueryFailed(e.to_string()))?;

        let indexes: Vec<IndexDef> = idx_rows.iter().map(|r| {
            let unique = get_str(r, 2) == "UNIQUE";
            let cols_csv = get_str(r, 1);
            let column_defs = crate::db::native_ddl::build_index_column_defs(&cols_csv, &columns);
            IndexDef {
                name: get_str(r, 0),
                columns: cols_csv,
                unique,
                method: "B-TREE".into(),
                column_defs,
                predicate: None,
            }
        }).collect();

        // ---- foreign keys (ALL_CONSTRAINTS + ALL_CONS_COLUMNS) ----
        let fk_sql = format!(
            "SELECT ac.CONSTRAINT_NAME, acc.COLUMN_NAME, \
             ac2.OWNER AS R_OWNER, ac2.TABLE_NAME AS R_TABLE, acc2.COLUMN_NAME AS R_COLUMN \
             FROM ALL_CONSTRAINTS ac \
             JOIN ALL_CONS_COLUMNS acc \
               ON ac.CONSTRAINT_NAME = acc.CONSTRAINT_NAME AND ac.OWNER = acc.OWNER \
             JOIN ALL_CONSTRAINTS ac2 \
               ON ac.R_CONSTRAINT_NAME = ac2.CONSTRAINT_NAME AND ac.R_OWNER = ac2.OWNER \
             JOIN ALL_CONS_COLUMNS acc2 \
               ON ac2.CONSTRAINT_NAME = acc2.CONSTRAINT_NAME AND ac2.OWNER = acc2.OWNER \
               AND acc.POSITION = acc2.POSITION \
             WHERE ac.CONSTRAINT_TYPE = 'R' AND ac.OWNER = {s} AND ac.TABLE_NAME = {t} \
             ORDER BY ac.CONSTRAINT_NAME, acc.POSITION",
            s = quote_value(schema),
            t = quote_value(table),
        );
        let result = conn.query_iter(&fk_sql).await
            .map_err(|e| DbError::QueryFailed(e.to_string()))?;
        let fk_rows: Vec<mysql_async::Row> = result
            .collect_and_drop()
            .await
            .map_err(|e| DbError::QueryFailed(e.to_string()))?;

        let fks: Vec<ForeignKeyDef> = fk_rows.iter().map(|r| {
            let cn = get_str(r, 0);
            ForeignKeyDef {
                column: get_str(r, 1),
                references: format!("{}.{}.{}", get_str(r, 2), get_str(r, 3), get_str(r, 4)),
                on_delete: "NO ACTION".into(),
                on_update: "NO ACTION".into(),
                constraint_name: if cn.is_empty() { None } else { Some(cn) },
            }
        }).collect();

        // ---- triggers (ALL_TRIGGERS) ----
        let trg_sql = format!(
            "SELECT TRIGGER_NAME, TRIGGERING_EVENT, TRIGGER_TYPE FROM ALL_TRIGGERS \
             WHERE TABLE_OWNER = {s} AND TABLE_NAME = {t} ORDER BY TRIGGER_NAME",
            s = quote_value(schema),
            t = quote_value(table),
        );
        let triggers: Vec<TriggerDef> = match conn.query_iter(&trg_sql).await {
            Ok(res) => res.collect_and_drop::<mysql_async::Row>().await
                .map(|rows| rows.iter().map(|r| TriggerDef {
                    name: get_str(r, 0),
                    timing: { let s = get_str(r, 2); if s.is_empty() { None } else { Some(s) } },
                    event: { let s = get_str(r, 1); if s.is_empty() { None } else { Some(s) } },
                }).collect())
                .unwrap_or_default(),
            Err(_) => Vec::new(), // best-effort: ALL_TRIGGERS 不可用时留空
        };

        // ---- table comment ----
        let comment_sql = ob_table_comment_sql(schema, table);
        let comment = conn.query_first::<mysql_async::Row, _>(&comment_sql).await
            .ok()
            .flatten()
            .map(|r| get_str(&r, 0))
            .unwrap_or_default();

        Ok(TableStructure {
            comment,
            columns,
            indexes,
            fks,
            triggers,
            ..Default::default()
        })
    }

    async fn ob_er_relations(&self, schema: &str) -> Result<Vec<ErRelation>, DbError> {
        let mut conn=self.pool.get_conn().await.map_err(|e|DbError::ConnectFailed(e.to_string()))?;
        let sql=format!("SELECT ac.TABLE_NAME,acc.COLUMN_NAME,ac2.TABLE_NAME,acc2.COLUMN_NAME,ac.OWNER,ac2.OWNER,ac.CONSTRAINT_NAME,acc.POSITION \
            FROM ALL_CONSTRAINTS ac JOIN ALL_CONS_COLUMNS acc ON ac.CONSTRAINT_NAME=acc.CONSTRAINT_NAME AND ac.OWNER=acc.OWNER \
            JOIN ALL_CONSTRAINTS ac2 ON ac.R_CONSTRAINT_NAME=ac2.CONSTRAINT_NAME AND ac.R_OWNER=ac2.OWNER \
            JOIN ALL_CONS_COLUMNS acc2 ON ac2.CONSTRAINT_NAME=acc2.CONSTRAINT_NAME AND ac2.OWNER=acc2.OWNER AND acc.POSITION=acc2.POSITION \
            WHERE ac.CONSTRAINT_TYPE='R' AND ac.OWNER={s} ORDER BY ac.TABLE_NAME,ac.CONSTRAINT_NAME,acc.POSITION",s=quote_value(schema));
        let result=conn.query_iter(&sql).await.map_err(|e|DbError::QueryFailed(e.to_string()))?;
        let rows:Vec<mysql_async::Row>=result.collect_and_drop().await.map_err(|e|DbError::QueryFailed(e.to_string()))?;
        Ok(ErRelation::complete_groups(rows.iter().map(|r|ErRelation{
            from:get_str(r,0),from_col:get_str(r,1),to:get_str(r,2),to_col:get_str(r,3),
            from_schema:Some(get_str(r,4)),to_schema:Some(get_str(r,5)),constraint_id:Some(get_str(r,6)),ordinal:r.get::<u32,_>(7),column_count:None,
        }).collect()))
    }
}

#[cfg(test)]
mod tls_query_tests {
    use super::build_mysql_query;

    #[test]
    fn no_tls_no_options_is_empty() {
        assert_eq!(build_mysql_query(None, false, false), "");
        assert_eq!(build_mysql_query(Some(""), false, false), "");
    }

    #[test]
    fn options_only_pass_through() {
        assert_eq!(build_mysql_query(Some("pool_max=4"), false, false), "?pool_max=4");
        // 去掉前导 ? / & 后再拼。
        assert_eq!(build_mysql_query(Some("?pool_max=4"), false, false), "?pool_max=4");
    }

    #[test]
    fn tls_injects_require_ssl() {
        assert_eq!(build_mysql_query(None, true, false), "?require_ssl=true");
        assert_eq!(build_mysql_query(Some("pool_max=4"), true, false), "?pool_max=4&require_ssl=true");
    }

    #[test]
    fn tls_insecure_disables_ca_verify() {
        assert_eq!(
            build_mysql_query(None, true, true),
            "?require_ssl=true&verify_ca=false&verify_identity=false"
        );
    }
}

#[cfg(test)]
mod opts_ca_tests {
    use super::build_mysql_opts;
    use crate::db::driver::ConnectArgs;
    use crate::db::DatabaseType;

    fn args() -> ConnectArgs {
        ConnectArgs {
            db_type: DatabaseType::Mysql,
            host: "h".into(),
            port: 3306,
            user: "u".into(),
            database: Some("d".into()),
            driver_profile: None,
            options: None,
            secret: Some("pw".into()),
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
    fn no_ssl_has_no_ssl_opts() {
        let opts = build_mysql_opts(&args()).expect("opts build");
        assert!(opts.ssl_opts().is_none(), "未开 TLS 不应带 ssl_opts");
    }

    #[test]
    fn ssl_without_ca_has_ssl_opts_but_no_root_certs() {
        let mut a = args();
        a.ssl = true;
        let opts = build_mysql_opts(&a).expect("opts build");
        let ssl = opts.ssl_opts().expect("require_ssl 应产生 ssl_opts");
        assert!(ssl.root_certs().is_empty(), "未提供 CA 时不应注入根证书");
    }

    #[test]
    fn ssl_with_ca_path_injects_root_cert() {
        let mut a = args();
        a.ssl = true;
        a.ca_cert_path = Some("/etc/ssl/myca.pem".into());
        let opts = build_mysql_opts(&a).expect("opts build");
        let ssl = opts.ssl_opts().expect("ssl_opts 应存在");
        let roots = ssl.root_certs();
        assert_eq!(roots.len(), 1, "应注入一个自定义 CA 证书路径");
    }

    #[test]
    fn ca_path_ignored_when_ssl_off() {
        let mut a = args();
        a.ssl = false;
        a.ca_cert_path = Some("/etc/ssl/myca.pem".into());
        let opts = build_mysql_opts(&a).expect("opts build");
        assert!(opts.ssl_opts().is_none(), "TLS 关闭时 CA 路径无效,不应产生 ssl_opts");
    }
}

#[cfg(test)]
mod comment_sql_tests {
    use super::{mysql_columns_sql, mysql_table_comment_sql, ob_columns_sql, ob_table_comment_sql};

    #[test]
    fn standard_columns_sql_selects_column_comment() {
        let sql = mysql_columns_sql("mydb", "users");
        assert!(sql.contains("COLUMN_COMMENT"), "标准列 SQL 必须 SELECT COLUMN_COMMENT");
        assert!(sql.contains("'mydb'") && sql.contains("'users'"));
    }

    #[test]
    fn standard_table_comment_sql_selects_table_comment() {
        let sql = mysql_table_comment_sql("mydb", "users");
        assert!(sql.contains("TABLE_COMMENT"), "表注释 SQL 必须 SELECT TABLE_COMMENT");
        assert!(sql.contains("information_schema.TABLES"));
    }

    #[test]
    fn ob_columns_sql_selects_col_comments() {
        let sql = ob_columns_sql("SCOTT", "EMP");
        assert!(sql.contains("ALL_COL_COMMENTS"), "OB-Oracle 列 SQL 必须 JOIN ALL_COL_COMMENTS");
        assert!(sql.contains("COL_COMMENT"));
    }

    #[test]
    fn ob_table_comment_sql_selects_tab_comments() {
        let sql = ob_table_comment_sql("SCOTT", "EMP");
        assert!(sql.contains("ALL_TAB_COMMENTS"), "OB-Oracle 表注释 SQL 必须查 ALL_TAB_COMMENTS");
    }
}

#[derive(Debug, Clone)]
struct RawMysqlIndexRow {
    index_name: String,
    column_name: String,
    seq_in_index: i64,
    non_unique: i64,
    index_type: String,
}

/// Raw per-column index query against `information_schema.STATISTICS` (no `GROUP_CONCAT`).
fn mysql_indexes_sql(schema: &str, table: &str) -> String {
    format!(
        "SELECT INDEX_NAME, COLUMN_NAME, SEQ_IN_INDEX, NON_UNIQUE, INDEX_TYPE \
         FROM information_schema.STATISTICS \
         WHERE TABLE_SCHEMA = {s} AND TABLE_NAME = {t} \
         ORDER BY INDEX_NAME, SEQ_IN_INDEX",
        s = quote_value(schema),
        t = quote_value(table),
    )
}

/// Group raw `information_schema.STATISTICS` rows into `IndexDef`s in Rust,
/// ordering columns by `SEQ_IN_INDEX` without relying on `GROUP_CONCAT(... SEPARATOR ...)`.
fn group_mysql_index_rows(
    mut rows: Vec<RawMysqlIndexRow>,
    columns: &[crate::db::driver::ColumnDef],
) -> Vec<crate::db::driver::IndexDef> {
    use std::collections::BTreeMap;

    rows.sort_by(|a, b| {
        a.index_name
            .cmp(&b.index_name)
            .then_with(|| a.seq_in_index.cmp(&b.seq_in_index))
    });

    let mut grouped: BTreeMap<String, Vec<RawMysqlIndexRow>> = BTreeMap::new();
    for row in rows {
        if row.index_name.trim().is_empty() {
            continue;
        }
        grouped.entry(row.index_name.clone()).or_default().push(row);
    }

    grouped
        .into_iter()
        .map(|(name, items)| {
            let cols: Vec<String> = items
                .iter()
                .map(|r| r.column_name.trim().to_string())
                .filter(|c| !c.is_empty())
                .collect();
            let cols_csv = cols.join(", ");
            let unique = items.iter().map(|r| r.non_unique).min().unwrap_or(1) == 0;
            let method = items
                .iter()
                .map(|r| r.index_type.trim())
                .find(|s| !s.is_empty())
                .unwrap_or_default()
                .to_string();
            let column_defs = crate::db::native_ddl::build_index_column_defs(&cols_csv, columns);
            crate::db::driver::IndexDef {
                name,
                columns: cols_csv,
                unique,
                method,
                column_defs,
                predicate: None,
            }
        })
        .collect()
}

/// True when a MySQL-wire error indicates a missing/unsupported `information_schema` view
/// (e.g. Databend `UnknownTable`), while preserving real permission/auth/transport errors.
fn is_missing_info_schema_view_error(err_msg: &str) -> bool {
    let lower = err_msg.to_ascii_lowercase();
    if lower.contains("access denied")
        || lower.contains("permission denied")
        || lower.contains("command denied")
        || lower.contains("privilege")
        || lower.contains("lost connection")
        || lower.contains("gone away")
        || lower.contains("timed out")
        || lower.contains("broken pipe")
        || lower.contains("connection refused")
    {
        return false;
    }
    lower.contains("unknowntable")
        || lower.contains("unknown table")
        || lower.contains("doesn't exist")
        || lower.contains("does not exist")
        || lower.contains("not found")
        || lower.contains("not supported")
        || lower.contains("unsupported")
        || lower.contains("not implemented")
        || lower.contains("error 1109")
        || lower.contains("error 1146")
}

/// Text-protocol engine lookup SQL for `ensure_atomic_table` (avoids `COM_STMT_PREPARE`).
fn mysql_table_engine_sql(database: &str, table: &str) -> String {
    format!(
        "SELECT ENGINE FROM information_schema.TABLES WHERE TABLE_SCHEMA = {s} AND TABLE_NAME = {t}",
        s = quote_value(database),
        t = quote_value(table),
    )
}

/// Analytical MySQL-wire variants that reject or mishandle `COM_STMT_PREPARE` transactions.
fn uses_text_protocol_transactions(profile: Option<&str>) -> bool {
    profile.map(str::trim).is_some_and(|p| {
        matches!(
            p.to_ascii_lowercase().as_str(),
            "databend" | "doris" | "selectdb" | "starrocks"
        )
    })
}

fn is_databend_profile(profile: Option<&str>) -> bool {
    profile
        .map(str::trim)
        .is_some_and(|p| p.eq_ignore_ascii_case("databend"))
}

/// Databend returns DML affected-row counts as a single-row, single-column result set
/// (e.g. `number of rows updated = 1`) while leaving MySQL OK `affected_rows()` at 0.
/// Parse a non-negative integer from the first cell (`UInt`, `Int`, or numeric ASCII string),
/// falling back to `fallback_affected` when absent or non-numeric.
fn parse_databend_dml_affected_rows(
    first_cell: Option<&mysql_async::Value>,
    fallback_affected: u64,
) -> u64 {
    match first_cell {
        Some(mysql_async::Value::UInt(n)) => *n,
        Some(mysql_async::Value::Int(n)) => u64::try_from(*n).unwrap_or(fallback_affected),
        Some(mysql_async::Value::Bytes(bytes)) => std::str::from_utf8(bytes)
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok())
            .unwrap_or(fallback_affected),
        _ => fallback_affected,
    }
}

async fn exec_text_protocol_dml(
    conn: &mut mysql_async::Conn,
    profile: Option<&str>,
    sql: &str,
) -> Result<u64, mysql_async::Error> {
    if is_databend_profile(profile) {
        let row = conn.query_first::<mysql_async::Row, _>(sql).await?;
        let fallback = conn.affected_rows();
        let first_cell = row.as_ref().and_then(|r| r.as_ref(0));
        return Ok(parse_databend_dml_affected_rows(first_cell, fallback));
    }
    conn.query_drop(sql).await?;
    Ok(conn.affected_rows())
}

fn is_transactional_mysql_engine(engine: &str, profile: Option<&str>) -> bool {
    match engine.trim().to_ascii_uppercase().as_str() {
        "INNODB" | "NDB" | "NDBCLUSTER" | "ROCKSDB" => true,
        // Databend's native MVCC transactional storage engine is FUSE.
        "FUSE" => profile
            .map(str::trim)
            .is_some_and(|p| p.eq_ignore_ascii_case("databend")),
        _ => false,
    }
}

#[cfg(test)]
mod compat_tests {
    use super::*;
    use crate::db::driver::{ColumnDef, ConnectArgs};
    use crate::db::DatabaseType;

    fn base_args() -> ConnectArgs {
        ConnectArgs {
            db_type: DatabaseType::Mysql,
            host: "127.0.0.1".into(),
            port: 3306,
            user: "root".into(),
            database: Some("testdb".into()),
            ..Default::default()
        }
    }

    #[test]
    fn default_mysql_opts_disables_prefer_socket_unless_explicitly_enabled() {
        let default_opts = build_mysql_opts(&base_args()).expect("default opts");
        assert!(
            !default_opts.prefer_socket(),
            "默认必须关闭 prefer_socket 以避免 TDSQL/StarRocks/Doris/SelectDB 握手 SELECT @@socket 报错"
        );

        let mut opt_true = base_args();
        opt_true.options = Some("prefer_socket=true".into());
        assert!(build_mysql_opts(&opt_true).unwrap().prefer_socket());

        let mut opt_one = base_args();
        opt_one.options = Some("tcp_nodelay=true&prefer_socket=1".into());
        assert!(build_mysql_opts(&opt_one).unwrap().prefer_socket());

        let mut opt_zero = base_args();
        opt_zero.options = Some("prefer_socket=0".into());
        assert!(!build_mysql_opts(&opt_zero).unwrap().prefer_socket());

        let mut opt_false = base_args();
        opt_false.options = Some("prefer_socket=false".into());
        assert!(!build_mysql_opts(&opt_false).unwrap().prefer_socket());
    }

    #[test]
    fn find_col_index_ci_matches_lowercase_databend_and_uppercase_mysql_columns() {
        let databend_cols = ["table_name", "table_type", "column_name", "IS_PK"];
        assert_eq!(find_col_index_ci(&databend_cols, "TABLE_NAME"), Some(0));
        assert_eq!(find_col_index_ci(&databend_cols, "TABLE_TYPE"), Some(1));
        assert_eq!(find_col_index_ci(&databend_cols, "COLUMN_NAME"), Some(2));
        assert_eq!(find_col_index_ci(&databend_cols, "is_pk"), Some(3));
        assert_eq!(find_col_index_ci(&databend_cols, "missing"), None);
    }

    #[test]
    fn mysql_indexes_sql_avoids_group_concat_and_groups_rows_in_rust() {
        let sql = mysql_indexes_sql("app", "orders");
        assert!(
            !sql.to_ascii_uppercase().contains("GROUP_CONCAT"),
            "索引 SQL 不得含 GROUP_CONCAT: {sql}"
        );
        assert!(
            !sql.to_ascii_uppercase().contains("SEPARATOR"),
            "索引 SQL 不得含 SEPARATOR: {sql}"
        );
        assert!(sql.contains("information_schema.STATISTICS"), "{sql}");

        let cols = vec![
            ColumnDef { name: "id".into(), type_name: "bigint".into(), nullable: false, default: None, key: "PK".into(), comment: String::new() },
            ColumnDef { name: "org_id".into(), type_name: "bigint".into(), nullable: false, default: None, key: String::new(), comment: String::new() },
            ColumnDef { name: "created_at".into(), type_name: "datetime".into(), nullable: true, default: None, key: String::new(), comment: String::new() },
        ];
        let grouped = group_mysql_index_rows(
            vec![
                RawMysqlIndexRow { index_name: "idx_org_ts".into(), column_name: "created_at".into(), seq_in_index: 2, non_unique: 1, index_type: "BTREE".into() },
                RawMysqlIndexRow { index_name: "PRIMARY".into(), column_name: "id".into(), seq_in_index: 1, non_unique: 0, index_type: "BTREE".into() },
                RawMysqlIndexRow { index_name: "idx_org_ts".into(), column_name: "org_id".into(), seq_in_index: 1, non_unique: 1, index_type: "BTREE".into() },
            ],
            &cols,
        );
        assert_eq!(grouped.len(), 2);
        assert_eq!(grouped[0].name, "PRIMARY");
        assert!(grouped[0].unique);
        assert_eq!(grouped[0].columns, "id");
        assert_eq!(grouped[1].name, "idx_org_ts");
        assert!(!grouped[1].unique);
        assert_eq!(grouped[1].columns, "org_id, created_at");
        assert_eq!(grouped[1].method, "BTREE");
    }

    #[test]
    fn missing_info_schema_view_error_degrades_only_unknown_or_unsupported() {
        for err in [
            r#"ERROR 1105 (HY000): UnknownTable: Unknown table "default"."information_schema".routines"#,
            "ERROR 1109 (42S02): Unknown table 'REFERENTIAL_CONSTRAINTS' in information_schema",
            "ERROR 1146 (42S02): Table 'information_schema.TRIGGERS' doesn't exist",
            "Feature not supported in Databend",
        ] {
            assert!(is_missing_info_schema_view_error(err), "should degrade for: {err}");
        }
        for err in [
            "ERROR 1045 (28000): Access denied for user 'u'@'%'",
            "ERROR 1142 (42000): SELECT command denied to user 'u'@'%' for table 'ROUTINES'",
            "Lost connection to MySQL server during query",
            "Connection timed out",
        ] {
            assert!(!is_missing_info_schema_view_error(err), "must NOT swallow real error: {err}");
        }
    }

    #[test]
    fn mysql_table_engine_sql_uses_text_protocol_and_olap_tx_profile_detection() {
        let sql = mysql_table_engine_sql("app", "o'connor");
        assert!(!sql.contains('?'), "不得使用二进制预处理占位符 ?: {sql}");
        assert!(sql.contains("information_schema.TABLES"), "{sql}");
        assert!(sql.contains("o''connor") || sql.contains(r"o\'connor"), "{sql}");

        for p in ["databend", "doris", "selectdb", "starrocks", "Databend"] {
            assert!(uses_text_protocol_transactions(Some(p)), "{p} must use text protocol tx");
        }
        for p in [None, Some("mysql"), Some("mariadb"), Some("tidb"), Some("tdsql")] {
            assert!(!uses_text_protocol_transactions(p), "{p:?} keeps standard MySQL tx");
        }
        assert!(is_transactional_mysql_engine("InnoDB", None));
        assert!(is_transactional_mysql_engine("FUSE", Some("databend")));
        assert!(!is_transactional_mysql_engine("Doris", Some("doris")));
        assert!(!is_transactional_mysql_engine("StarRocks", Some("starrocks")));
        assert!(!is_transactional_mysql_engine("MyISAM", None));
    }

    #[test]
    fn databend_dml_affected_rows_parses_result_set_or_falls_back() {
        assert!(is_databend_profile(Some("databend")));
        assert!(is_databend_profile(Some("Databend")));
        assert!(is_databend_profile(Some(" DATABEND ")));
        assert!(!is_databend_profile(Some("doris")));
        assert!(!is_databend_profile(None));

        // u64 cell from result set
        assert_eq!(
            parse_databend_dml_affected_rows(Some(&mysql_async::Value::UInt(1)), 0),
            1
        );
        // non-negative i64 cell from result set
        assert_eq!(
            parse_databend_dml_affected_rows(Some(&mysql_async::Value::Int(3)), 0),
            3
        );
        // negative i64 falls back to conn.affected_rows()
        assert_eq!(
            parse_databend_dml_affected_rows(Some(&mysql_async::Value::Int(-1)), 2),
            2
        );
        // text-protocol numeric string cell ("1", " 42 ")
        assert_eq!(
            parse_databend_dml_affected_rows(Some(&mysql_async::Value::Bytes(b"1".to_vec())), 0),
            1
        );
        assert_eq!(
            parse_databend_dml_affected_rows(Some(&mysql_async::Value::Bytes(b" 42 ".to_vec())), 0),
            42
        );
        // non-numeric string / NULL / None falls back to conn.affected_rows()
        assert_eq!(
            parse_databend_dml_affected_rows(Some(&mysql_async::Value::Bytes(b"ok".to_vec())), 5),
            5
        );
        assert_eq!(
            parse_databend_dml_affected_rows(Some(&mysql_async::Value::NULL), 4),
            4
        );
        assert_eq!(parse_databend_dml_affected_rows(None, 7), 7);
    }
}
