// adapted from dbx crates/dbx-core/src/db/postgres.rs, Apache-2.0
use async_trait::async_trait;
use deadpool_postgres::{Manager, ManagerConfig, Pool, PoolError, RecyclingMethod};
use tokio_postgres::NoTls;
use tokio_postgres::config::SslMode;
use tokio_postgres::error::SqlState;
use std::sync::Arc;
use crate::db::{DbError, DatabaseType};
use crate::db::dialect::quote_ident;
use crate::db::driver::{ConnectArgs, Driver, TableInfo, TableStructure, ErRelation};
use crate::db::result::QueryResult;

struct PgConsoleConn {
    client: tokio_postgres::Client,
    notices: Arc<parking_lot::Mutex<Vec<crate::db::result::ServerMessage>>>,
}

pub struct PostgresDriver {
    pool: Pool,
    pg_config: tokio_postgres::Config,
    tls_server_name: Option<String>,
    is_query_session: bool,
    backend_pid: std::sync::atomic::AtomicI64,
    catalog: PgCatalogDialect,
    cancel_tls: Option<rustls::ClientConfig>,
    // Console statements share a pinned session per connection; metadata and atomic
    // grid/import jobs keep their independent pool leases. Temp tables and explicit
    // BEGIN/COMMIT/ROLLBACK must not vanish between console executions.
    console: tokio::sync::Mutex<Option<PgConsoleConn>>,
    console_poisoned: Arc<std::sync::atomic::AtomicBool>,
    // Family dialect dispatch (cockroachdb/opengauss/kingbase/redshift/etc.)
    profile: Option<String>,
}

async fn pg_interrupt(token: &tokio_postgres::CancelToken, tls: Option<&rustls::ClientConfig>) -> Result<(), DbError> {
    let request = async {
        match tls {
            Some(config) => token.cancel_query(tokio_postgres_rustls::MakeRustlsConnect::new(config.clone())).await,
            None => token.cancel_query(NoTls).await,
        }
    };
    tokio::time::timeout(std::time::Duration::from_secs(5), request).await
        .map_err(|_| DbError::QueryFailed("Cancellation request timed out; query connection was closed".into()))?
        .map_err(|_| DbError::QueryFailed("Cancellation request failed; query connection was closed".into()))
}
struct PgCancelOnDrop { token: tokio_postgres::CancelToken, tls: Option<rustls::ClientConfig>, armed: bool,
    poisoned: Arc<std::sync::atomic::AtomicBool> }
impl Drop for PgCancelOnDrop {
    fn drop(&mut self) {
        if !self.armed { return; }
        self.poisoned.store(true, std::sync::atomic::Ordering::SeqCst);
        let token = self.token.clone(); let tls = self.tls.clone();
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move { let _ = pg_interrupt(&token, tls.as_ref()).await; });
        }
    }
}

/// Wraps `MakeRustlsConnect` so tunneled connections (`host = 127.0.0.1`) still send
/// the original `tls_server_name` as TLS SNI and verify the server certificate against it.
#[derive(Clone)]
struct SniOverrideMakeTlsConnect {
    inner: tokio_postgres_rustls::MakeRustlsConnect,
    server_name: Option<String>,
}

impl<S> tokio_postgres::tls::MakeTlsConnect<S> for SniOverrideMakeTlsConnect
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
    tokio_postgres_rustls::MakeRustlsConnect: tokio_postgres::tls::MakeTlsConnect<S>,
{
    type Stream = <tokio_postgres_rustls::MakeRustlsConnect as tokio_postgres::tls::MakeTlsConnect<S>>::Stream;
    type TlsConnect = <tokio_postgres_rustls::MakeRustlsConnect as tokio_postgres::tls::MakeTlsConnect<S>>::TlsConnect;
    type Error = <tokio_postgres_rustls::MakeRustlsConnect as tokio_postgres::tls::MakeTlsConnect<S>>::Error;

    fn make_tls_connect(&mut self, domain: &str) -> Result<Self::TlsConnect, Self::Error> {
        let sni = self
            .server_name
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or(domain);
        <tokio_postgres_rustls::MakeRustlsConnect as tokio_postgres::tls::MakeTlsConnect<S>>::make_tls_connect(
            &mut self.inner,
            sni,
        )
    }
}

impl PostgresDriver {
    pub async fn connect(args: &ConnectArgs) -> Result<Self, DbError> {
        let dbname = args.database.clone()
            .or_else(|| default_database(args.driver_profile.as_deref()))
            .unwrap_or_else(|| "postgres".into());
        let mut cfg = tokio_postgres::Config::new();
        cfg.host(&args.host).port(args.port).user(&args.user).dbname(&dbname);
        if let Some(pw) = &args.secret { cfg.password(pw); }
        if let Some(secs) = args.connect_timeout_secs.filter(|s| *s > 0) {
            cfg.connect_timeout(std::time::Duration::from_secs(secs));
        }
        cfg.ssl_mode(pg_ssl_mode(args));

        let cancel_tls = if pg_uses_tls(args) {
            Some(build_tls_config(args).map_err(DbError::ConnectFailed)?)
        } else { None };
        let pg_config = cfg.clone();
        let tls_server_name = args.tls_server_name.clone();
        // 仅 Disable 走纯 NoTls；其余(Require/Prefer)挂接 rustls connector。
        // Prefer 语义保持完整:cfg.ssl_mode 已设为 Prefer,tokio-postgres 会先尝试
        // TLS,若服务端拒绝 SSL 协商则自动以明文重连——挂接 connector 不会破坏这一
        // 回退(connector 只在服务端同意 SSL 时才被调用)。
        let pool = if !pg_uses_tls(args) {
            let mgr = Manager::from_config(cfg, NoTls, ManagerConfig {
                recycling_method: RecyclingMethod::Fast,
            });
            Pool::builder(mgr).max_size(4).build()
                .map_err(|e| DbError::ConnectFailed(e.to_string()))?
        } else {
            let tls_config = build_tls_config(args)
                .map_err(|e| DbError::ConnectFailed(e))?;
            let connector = SniOverrideMakeTlsConnect {
                inner: tokio_postgres_rustls::MakeRustlsConnect::new(tls_config),
                server_name: args.tls_server_name.clone(),
            };
            let mgr = Manager::from_config(cfg, connector, ManagerConfig {
                recycling_method: RecyclingMethod::Fast,
            });
            Pool::builder(mgr).max_size(4).build()
                .map_err(|e| DbError::ConnectFailed(e.to_string()))?
        };
        // 立即取一个连接验证可达 + 认证，并在 KingbaseES 等方言上探测系统目录（pg_catalog vs sys_catalog）
        let client = pool.get().await.map_err(map_pool_error)?;
        let catalog = detect_catalog_dialect(&client, args.driver_profile.as_deref()).await;
        drop(client);
        Ok(Self {
            pool,
            pg_config,
            tls_server_name,
            is_query_session: false,
            backend_pid: std::sync::atomic::AtomicI64::new(0),
            catalog,
            profile: args.driver_profile.clone(),
            cancel_tls,
            console: tokio::sync::Mutex::new(None),
            console_poisoned: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        })
    }

    /// Open a dedicated console/session PostgreSQL connection whose background driver
    /// loop captures `AsyncMessage::Notice` (PG RAISE NOTICE / WARNING) in real time.
    async fn connect_console(&self) -> Result<PgConsoleConn, DbError> {
        let notices: Arc<parking_lot::Mutex<Vec<crate::db::result::ServerMessage>>> =
            Arc::new(parking_lot::Mutex::new(Vec::new()));
        let notices_bg = notices.clone();

        fn push_notice(
            buf: &Arc<parking_lot::Mutex<Vec<crate::db::result::ServerMessage>>>,
            db_err: &tokio_postgres::error::DbError,
        ) {
            let mut list = buf.lock();
            if list.len() >= 200 {
                return;
            }
            let sev = db_err.severity().to_ascii_lowercase();
            let severity = match sev.as_str() {
                "warning" => "warning",
                "error" | "fatal" | "panic" => "error",
                "info" | "log" | "debug" => "info",
                _ => "notice",
            };
            let ts = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .ok();
            list.push(crate::db::result::ServerMessage {
                severity: severity.to_string(),
                message: db_err.message().to_string(),
                code: Some(db_err.code().code().to_string()),
                timestamp_ms: ts,
            });
        }

        let client = if let Some(ref tls_cfg) = self.cancel_tls {
            let connector = SniOverrideMakeTlsConnect {
                inner: tokio_postgres_rustls::MakeRustlsConnect::new(tls_cfg.clone()),
                server_name: self.tls_server_name.clone(),
            };
            let (client, mut connection) = self
                .pg_config
                .connect(connector)
                .await
                .map_err(|e| DbError::ConnectFailed(format_pg_error(&e)))?;
            tokio::spawn(async move {
                loop {
                    match futures_util::future::poll_fn(|cx| connection.poll_message(cx)).await {
                        Some(Ok(tokio_postgres::AsyncMessage::Notice(n))) => push_notice(&notices_bg, &n),
                        Some(Ok(_)) => {}
                        Some(Err(_)) | None => break,
                    }
                }
            });
            client
        } else {
            let (client, mut connection) = self
                .pg_config
                .connect(NoTls)
                .await
                .map_err(|e| DbError::ConnectFailed(format_pg_error(&e)))?;
            tokio::spawn(async move {
                loop {
                    match futures_util::future::poll_fn(|cx| connection.poll_message(cx)).await {
                        Some(Ok(tokio_postgres::AsyncMessage::Notice(n))) => push_notice(&notices_bg, &n),
                        Some(Ok(_)) => {}
                        Some(Err(_)) | None => break,
                    }
                }
            });
            client
        };

        Ok(PgConsoleConn { client, notices })
    }
}

/// 将 ConnectArgs 的 ssl/ssl_mode 映射为 tokio-postgres 的 `SslMode`。
///
/// 规则：ssl=false → Disable（无 TLS）。ssl=true 且未指定 ssl_mode → Require。
/// ssl_mode 字符串显式覆盖：disable/prefer/require/verify-ca/verify-full。
/// 注意 tokio-postgres 本身没有 verify-* 档位（证书校验由 rustls 验证器负责），
/// 故 verify-ca/verify-full 在协议层仍映射为 Require。
fn pg_ssl_mode(args: &crate::db::driver::ConnectArgs) -> SslMode {
    match args.ssl_mode.as_deref().map(|m| m.trim().to_ascii_lowercase()) {
        Some(ref m) if m == "disable" || m == "disabled" => SslMode::Disable,
        Some(ref m) if m == "prefer" || m == "preferred" => SslMode::Prefer,
        Some(ref m)
            if m == "require"
                || m == "required"
                || m == "verify-ca"
                || m == "verify_ca"
                || m == "verify-full"
                || m == "verify_full"
                || m == "verify-identity" =>
        {
            SslMode::Require
        }
        // 未指定 ssl_mode：由 ssl 开关决定。
        _ => {
            if args.ssl {
                SslMode::Require
            } else {
                SslMode::Disable
            }
        }
    }
}

/// 是否需要挂接 rustls TLS connector。除 `Disable` 外都需要——包括 `Prefer`:
/// connector 仅在服务端同意 SSL 协商时才会被 tokio-postgres 调用,服务端拒绝时
/// `Prefer` 仍按其语义回退到明文连接,故挂接 connector 不会破坏 `Prefer` 的降级。
fn pg_uses_tls(args: &crate::db::driver::ConnectArgs) -> bool {
    pg_ssl_mode(args) != SslMode::Disable
}

/// 是否接受无效服务器证书（自签/过期/主机名不符）。仅当用户显式把
/// ssl_reject_unauthorized 设为 false 时才接受；缺省与 true 都坚持校验。
fn pg_accepts_invalid_certs(args: &crate::db::driver::ConnectArgs) -> bool {
    args.ssl_reject_unauthorized == Some(false)
}

/// 读取 PEM 文件中的 CA 证书列表。文件缺失/无有效证书时返回 Err（不 panic）。
fn read_ca_certs(path: &str) -> Result<Vec<rustls::pki_types::CertificateDer<'static>>, String> {
    let data = std::fs::read(path).map_err(|e| format!("读取 CA 证书 {path} 失败: {e}"))?;
    let mut reader = std::io::BufReader::new(&data[..]);
    let certs: Vec<_> = rustls_pemfile::certs(&mut reader)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("解析 CA 证书 {path} 失败: {e}"))?;
    if certs.is_empty() {
        return Err(format!("CA 证书 {path} 中未找到有效证书"));
    }
    Ok(certs)
}

/// 读取 mTLS 客户端证书链与私钥（PEM）。
fn read_client_identity(
    cert_path: &str,
    key_path: &str,
) -> Result<(Vec<rustls::pki_types::CertificateDer<'static>>, rustls::pki_types::PrivateKeyDer<'static>), String> {
    let cert_data = std::fs::read(cert_path)
        .map_err(|e| format!("读取客户端证书 {cert_path} 失败: {e}"))?;
    let mut cert_reader = std::io::BufReader::new(&cert_data[..]);
    let certs: Vec<_> = rustls_pemfile::certs(&mut cert_reader)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("解析客户端证书 {cert_path} 失败: {e}"))?;
    if certs.is_empty() {
        return Err(format!("客户端证书 {cert_path} 中未找到有效证书"));
    }

    let key_data = std::fs::read(key_path)
        .map_err(|e| format!("读取客户端私钥 {key_path} 失败: {e}"))?;
    let mut key_reader = std::io::BufReader::new(&key_data[..]);
    let key = rustls_pemfile::private_key(&mut key_reader)
        .map_err(|e| format!("解析客户端私钥 {key_path} 失败: {e}"))?
        .ok_or_else(|| format!("客户端私钥 {key_path} 中未找到有效私钥"))?;
    Ok((certs, key))
}

/// 构建 rustls `ClientConfig`：
/// - 默认用系统/webpki 根 + 可选自定义 CA（ca_cert_path）校验服务器证书；
/// - 当 ssl_reject_unauthorized=Some(false) 时安装跳过校验的危险验证器（内网/测试）；
/// - 当提供 client_cert_path + client_key_path 时配置 mTLS 双向客户端认证。
fn build_tls_config(args: &crate::db::driver::ConnectArgs) -> Result<rustls::ClientConfig, String> {
    // 安装进程级默认 crypto provider（幂等，忽略已安装的情形）。
    let _ = rustls::crypto::ring::default_provider().install_default();

    let client_auth = match args.client_mtls_paths().map_err(|e| e.to_string())? {
        Some((cert_path, key_path)) => Some(read_client_identity(cert_path, key_path)?),
        None => None,
    };

    if pg_accepts_invalid_certs(args) {
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let builder = rustls::ClientConfig::builder()
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(no_verify::NoCertVerifier::new(provider)));
        return match client_auth {
            Some((certs, key)) => builder
                .with_client_auth_cert(certs, key)
                .map_err(|e| format!("配置 PostgreSQL mTLS 客户端证书失败: {e}")),
            None => Ok(builder.with_no_client_auth()),
        };
    }

    let mut root_store = rustls::RootCertStore::empty();
    // 内置 webpki 根（公共 CA）。
    root_store.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    // 追加自定义 CA（私有/自签 CA 颁发的服务器证书）。
    if let Some(path) = args.ca_cert_path.as_deref().map(str::trim).filter(|p| !p.is_empty()) {
        for cert in read_ca_certs(path)? {
            root_store
                .add(cert)
                .map_err(|e| format!("将 CA 证书加入信任库失败: {e}"))?;
        }
    }
    let builder = rustls::ClientConfig::builder().with_root_certificates(root_store);
    match client_auth {
        Some((certs, key)) => builder
            .with_client_auth_cert(certs, key)
            .map_err(|e| format!("配置 PostgreSQL mTLS 客户端证书失败: {e}")),
        None => Ok(builder.with_no_client_auth()),
    }
}

/// 跳过服务器证书校验的危险验证器，仅在用户显式关闭校验时使用。
/// 改编自 dbx postgres.rs 的 NoVerify 实现（Apache-2.0）。
mod no_verify {
    use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
    use rustls::crypto::{verify_tls12_signature, verify_tls13_signature, CryptoProvider};
    use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
    use std::sync::Arc;

    #[derive(Debug)]
    pub struct NoCertVerifier {
        provider: Arc<CryptoProvider>,
    }

    impl NoCertVerifier {
        pub fn new(provider: Arc<CryptoProvider>) -> Self {
            Self { provider }
        }
    }

    impl ServerCertVerifier for NoCertVerifier {
        fn verify_server_cert(
            &self,
            _end_entity: &CertificateDer<'_>,
            _intermediates: &[CertificateDer<'_>],
            _server_name: &ServerName<'_>,
            _ocsp_response: &[u8],
            _now: UnixTime,
        ) -> Result<ServerCertVerified, rustls::Error> {
            Ok(ServerCertVerified::assertion())
        }

        fn verify_tls12_signature(
            &self,
            message: &[u8],
            cert: &CertificateDer<'_>,
            dss: &rustls::DigitallySignedStruct,
        ) -> Result<HandshakeSignatureValid, rustls::Error> {
            verify_tls12_signature(message, cert, dss, &self.provider.signature_verification_algorithms)
        }

        fn verify_tls13_signature(
            &self,
            message: &[u8],
            cert: &CertificateDer<'_>,
            dss: &rustls::DigitallySignedStruct,
        ) -> Result<HandshakeSignatureValid, rustls::Error> {
            verify_tls13_signature(message, cert, dss, &self.provider.signature_verification_algorithms)
        }

        fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
            self.provider.signature_verification_algorithms.supported_schemes()
        }
    }
}

/// Format PostgreSQL server error details (SQLSTATE + message + optional detail/hint)
/// so connection/query errors never collapse to tokio-postgres's opaque "db error".
fn format_pg_db_error(
    code: &str,
    message: &str,
    detail: Option<&str>,
    hint: Option<&str>,
) -> String {
    let mut out = if code.is_empty() {
        message.to_string()
    } else {
        format!("[{code}] {message}")
    };
    if let Some(d) = detail.map(str::trim).filter(|s| !s.is_empty()) {
        out.push_str(" — ");
        out.push_str(d);
    }
    if let Some(h) = hint.map(str::trim).filter(|s| !s.is_empty()) {
        out.push_str(" (hint: ");
        out.push_str(h);
        out.push(')');
    }
    out
}

fn format_pg_error(e: &tokio_postgres::Error) -> String {
    if let Some(db) = e.as_db_error() {
        format_pg_db_error(db.code().code(), db.message(), db.detail(), db.hint())
    } else if let Some(src) = std::error::Error::source(e) {
        let base = e.to_string();
        let src_str = src.to_string();
        if base.contains(&src_str) {
            base
        } else {
            format!("{base}: {src_str}")
        }
    } else {
        e.to_string()
    }
}

/// Map a deadpool PoolError to DbError.
/// tokio_postgres::Error::Display returns "db error" (no details); match on PoolError::Backend
/// to extract SqlState for auth failures (28P01 = invalid_password, 28000 = invalid_auth)
/// and surface full SQLSTATE + server message for all other backend errors.
fn map_pool_error(e: PoolError) -> DbError {
    if let PoolError::Backend(ref pg_err) = e {
        if let Some(code) = pg_err.code() {
            if code == &SqlState::INVALID_PASSWORD
                || code == &SqlState::INVALID_AUTHORIZATION_SPECIFICATION
            {
                return DbError::AuthFailed;
            }
        }
        return DbError::ConnectFailed(format_pg_error(pg_err));
    }
    DbError::ConnectFailed(e.to_string())
}

/// Extract a human-readable message from a query error. `tokio_postgres::Error`'s
/// Display is the useless "db error"; the real server message (e.g. `relation
/// "foo" does not exist`) lives in `as_db_error()`. Append the server HINT when
/// present (Postgres often suggests the right schema-qualified name there).
fn pg_query_err(e: &tokio_postgres::Error) -> DbError {
    pg_query_err_with_sql(e, None)
}

fn pg_query_err_with_sql(e: &tokio_postgres::Error, sql: Option<&str>) -> DbError {
    if let Some(db) = e.as_db_error() {
        let mut msg = db.message().to_string();
        if let Some(sql_text) = sql {
            if let Some(tokio_postgres::error::ErrorPosition::Original(pos)) = db.position() {
                let ep = crate::db::result::offset_to_error_position(sql_text, *pos as usize);
                msg.push_str(&format!(" (line {}, col {})", ep.line, ep.column));
            }
        }
        if let Some(hint) = db.hint() {
            msg.push_str(" (hint: ");
            msg.push_str(hint);
            msg.push(')');
        }
        DbError::QueryFailed(msg)
    } else {
        DbError::QueryFailed(e.to_string())
    }
}

async fn pg_query_on_client(
    client: &tokio_postgres::Client,
    sql: &str,
    max_rows: u32,
) -> Result<QueryResult, DbError> {
    pg_query_on_client_timed(client, sql, max_rows, None).await
}

async fn pg_query_on_client_timed(
    client: &tokio_postgres::Client,
    sql: &str,
    max_rows: u32,
    connect_ms: Option<u64>,
) -> Result<QueryResult, DbError> {
    use crate::db::result::{ColumnInfo, QueryTiming, ResultSetPage};
    use futures_util::{StreamExt, pin_mut};
    use tokio_postgres::SimpleQueryMessage;

    let started_total = std::time::Instant::now();
    let started_parse = std::time::Instant::now();
    // Prepare obtains rich type metadata even for an empty result. If the user sent a
    // multi-command simple batch (`42601` / "cannot insert multiple commands into a prepared statement"),
    // fall back to multi-result-set `simple_query_raw` without failing.
    let prepared = match client.prepare(sql).await {
        Ok(stmt) => Some(stmt),
        Err(e) => {
            let is_multi_cmd = e.as_db_error().is_some_and(|db| {
                db.code() == &SqlState::SYNTAX_ERROR
                    && db.message().to_ascii_lowercase().contains("multiple commands")
            });
            if is_multi_cmd {
                None
            } else {
                return Err(pg_query_err_with_sql(&e, Some(sql)));
            }
        }
    };
    let parse_ms = started_parse.elapsed().as_millis() as u64;

    let started_exec = std::time::Instant::now();
    let stream = client
        .simple_query_raw(sql)
        .await
        .map_err(|e| pg_query_err_with_sql(&e, Some(sql)))?;
    let execute_ms = started_exec.elapsed().as_millis() as u64;

    let started_fetch = std::time::Instant::now();
    pin_mut!(stream);

    if let Some(stmt) = prepared {
        let columns: Vec<ColumnInfo> = stmt
            .columns()
            .iter()
            .map(|c| ColumnInfo {
                name: c.name().to_string(),
                type_name: c.type_().name().to_string(),
                pk: false,
            })
            .collect();
        let mut rows = Vec::new();
        let mut binary_cells = Vec::new();
        let mut affected = None;
        let mut truncated = false;
        while let Some(message) = stream.next().await {
            match message.map_err(|e| pg_query_err_with_sql(&e, Some(sql)))? {
                SimpleQueryMessage::Row(row) => {
                    if rows.len() >= max_rows as usize {
                        truncated = true;
                        continue;
                    }
                    for (i, col) in stmt.columns().iter().enumerate() {
                        if pg_base_type(col.type_()) == &tokio_postgres::types::Type::BYTEA
                            && row.get(i).is_some()
                        {
                            binary_cells.push([rows.len(), i]);
                        }
                    }
                    rows.push(
                        stmt.columns()
                            .iter()
                            .enumerate()
                            .map(|(i, col)| pg_text_value(row.get(i), col.type_()))
                            .collect::<Result<Vec<_>, _>>()?,
                    );
                }
                SimpleQueryMessage::CommandComplete(count) if columns.is_empty() => {
                    affected = Some(count);
                }
                _ => {}
            }
        }
        let fetch_ms = started_fetch.elapsed().as_millis() as u64;
        return Ok(QueryResult {
            binary_cells,
            large_values: Vec::new(),
            columns,
            rows,
            rows_affected: affected,
            truncated,
            timing: Some(QueryTiming {
                total_ms: started_total.elapsed().as_millis() as u64,
                connect_ms,
                parse_ms: Some(parse_ms),
                execute_ms: Some(execute_ms),
                fetch_ms: Some(fetch_ms),
            }),
            ..Default::default()
        });
    }

    // Multi-command simple query path: capture every result set cleanly into `ResultSetPage`s.
    let mut pages: Vec<ResultSetPage> = Vec::new();
    let mut current_cols: Vec<ColumnInfo> = Vec::new();
    let mut current_rows: Vec<Vec<serde_json::Value>> = Vec::new();
    let mut current_truncated = false;
    let mut saw_row_desc = false;

    while let Some(message) = stream.next().await {
        match message.map_err(|e| pg_query_err_with_sql(&e, Some(sql)))? {
            SimpleQueryMessage::RowDescription(desc) => {
                if saw_row_desc {
                    pages.push(ResultSetPage {
                        label: Some(format!("Result {}", pages.len() + 1)),
                        columns: std::mem::take(&mut current_cols),
                        rows: std::mem::take(&mut current_rows),
                        truncated: std::mem::take(&mut current_truncated),
                        ..Default::default()
                    });
                }
                saw_row_desc = true;
                current_cols = desc
                    .iter()
                    .map(|c| ColumnInfo {
                        name: c.name().to_string(),
                        type_name: "text".to_string(),
                        pk: false,
                    })
                    .collect();
            }
            SimpleQueryMessage::Row(row) => {
                if current_rows.len() >= max_rows as usize {
                    current_truncated = true;
                    continue;
                }
                let vals = (0..current_cols.len())
                    .map(|i| match row.get(i) {
                        Some(s) => serde_json::Value::String(s.to_string()),
                        None => serde_json::Value::Null,
                    })
                    .collect();
                current_rows.push(vals);
            }
            SimpleQueryMessage::CommandComplete(count) => {
                if saw_row_desc {
                    pages.push(ResultSetPage {
                        label: Some(format!("Result {}", pages.len() + 1)),
                        columns: std::mem::take(&mut current_cols),
                        rows: std::mem::take(&mut current_rows),
                        truncated: std::mem::take(&mut current_truncated),
                        ..Default::default()
                    });
                    saw_row_desc = false;
                } else {
                    pages.push(ResultSetPage {
                        label: Some(format!("Result {}", pages.len() + 1)),
                        rows_affected: Some(count),
                        ..Default::default()
                    });
                }
            }
            _ => {}
        }
    }
    if saw_row_desc {
        pages.push(ResultSetPage {
            label: Some(format!("Result {}", pages.len() + 1)),
            columns: current_cols,
            rows: current_rows,
            truncated: current_truncated,
            ..Default::default()
        });
    }

    let fetch_ms = started_fetch.elapsed().as_millis() as u64;
    let first = pages.first().cloned().unwrap_or_default();
    let multi = if pages.len() > 1 { Some(pages) } else { None };
    Ok(crate::db::typed_value::mark_binary_columns(QueryResult {
        columns: first.columns,
        rows: first.rows,
        binary_cells: first.binary_cells,
        rows_affected: first.rows_affected,
        truncated: first.truncated,
        result_sets: multi,
        timing: Some(QueryTiming {
            total_ms: started_total.elapsed().as_millis() as u64,
            connect_ms,
            parse_ms: Some(parse_ms),
            execute_ms: Some(execute_ms),
            fetch_ms: Some(fetch_ms),
        }),
        ..Default::default()
    }))
}

/// 协议族默认库名（照搬 dbx models/connection.rs default_database）。
/// PG-wire 兼容引擎（openGauss/GaussDB/KingBase/Vastbase）默认库即 "postgres"；
/// CockroachDB/KWDB 用 "defaultdb"，Redshift 用 "dev"，Highgo 用 "highgo"。
fn default_database(profile: Option<&str>) -> Option<String> {
    match profile {
        Some("cockroachdb") | Some("kwdb") => Some("defaultdb".into()),
        Some("redshift") => Some("dev".into()),
        Some("highgo") => Some("highgo".into()),
        _ => Some("postgres".into()),
    }
}

/// Column introspection SQL for PostgreSQL.
/// Params: $1 = schema, $2 = table. Column 7 (0-based) is the column comment via
/// col_description(table oid, attnum), resolved through pg_attribute for accuracy.
fn pg_columns_sql() -> &'static str {
    "SELECT c.column_name, \
     COALESCE((SELECT pg_catalog.format_type(a.atttypid,a.atttypmod) FROM pg_catalog.pg_attribute a JOIN pg_catalog.pg_class cl ON cl.oid=a.attrelid JOIN pg_catalog.pg_namespace ns ON ns.oid=cl.relnamespace WHERE ns.nspname=c.table_schema AND cl.relname=c.table_name AND a.attname=c.column_name AND a.attnum>0 AND NOT a.attisdropped), CASE WHEN c.data_type='USER-DEFINED' THEN c.udt_name ELSE c.data_type END) AS full_type, \
     c.is_nullable = 'YES' AS is_nullable, \
     c.column_default, \
     EXISTS ( \
       SELECT 1 FROM information_schema.table_constraints tc \
       JOIN information_schema.key_column_usage kcu \
         ON kcu.constraint_catalog = tc.constraint_catalog \
        AND kcu.constraint_schema  = tc.constraint_schema \
        AND kcu.constraint_name    = tc.constraint_name \
        AND kcu.table_schema       = tc.table_schema \
        AND kcu.table_name         = tc.table_name \
       WHERE tc.constraint_type = 'PRIMARY KEY' \
         AND tc.table_schema = c.table_schema \
         AND tc.table_name   = c.table_name \
         AND kcu.column_name = c.column_name \
     ) AS is_pk, \
     EXISTS ( \
       SELECT 1 FROM information_schema.table_constraints tc \
       JOIN information_schema.key_column_usage kcu \
         ON kcu.constraint_catalog = tc.constraint_catalog \
        AND kcu.constraint_schema  = tc.constraint_schema \
        AND kcu.constraint_name    = tc.constraint_name \
        AND kcu.table_schema       = tc.table_schema \
        AND kcu.table_name         = tc.table_name \
       WHERE tc.constraint_type = 'FOREIGN KEY' \
         AND tc.table_schema = c.table_schema \
         AND tc.table_name   = c.table_name \
         AND kcu.column_name = c.column_name \
     ) AS is_fk, \
     EXISTS ( \
       SELECT 1 FROM information_schema.table_constraints tc \
       JOIN information_schema.key_column_usage kcu \
         ON kcu.constraint_catalog = tc.constraint_catalog \
        AND kcu.constraint_schema  = tc.constraint_schema \
        AND kcu.constraint_name    = tc.constraint_name \
        AND kcu.table_schema       = tc.table_schema \
        AND kcu.table_name         = tc.table_name \
       WHERE tc.constraint_type = 'UNIQUE' \
         AND tc.table_schema = c.table_schema \
         AND tc.table_name   = c.table_name \
         AND kcu.column_name = c.column_name \
     ) AS is_uni, \
     ( \
       SELECT col_description(a.attrelid, a.attnum) \
       FROM pg_catalog.pg_attribute a \
       JOIN pg_catalog.pg_class cl ON cl.oid = a.attrelid \
       JOIN pg_catalog.pg_namespace nc ON nc.oid = cl.relnamespace \
       WHERE nc.nspname = c.table_schema AND cl.relname = c.table_name \
         AND a.attname = c.column_name \
     ) AS column_comment \
     FROM information_schema.columns c \
     WHERE c.table_schema = $1 AND c.table_name = $2 \
     ORDER BY c.ordinal_position"
}

/// Table-comment SQL for PostgreSQL (obj_description(c.oid, 'pg_class')).
/// Avoids PG 9.4 `to_regclass` / `::regclass` casts for openGauss / Vastbase / KWDB compatibility.
/// Params: $1 = schema, $2 = table.
fn pg_table_comment_sql() -> &'static str {
    "SELECT obj_description(c.oid, 'pg_class') \
     FROM pg_catalog.pg_class c \
     JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
     WHERE n.nspname = $1 AND c.relname = $2 \
     LIMIT 1"
}

/// Foreign-key introspection SQL for PostgreSQL. Params: $1 = schema, $2 = table.
/// Columns: 0=fk column, 1=ref schema, 2=ref table, 3=ref column, 4=delete rule,
/// 5=update rule, 6=constraint name (needed for DROP CONSTRAINT).
/// adapted from dbx list_foreign_keys L1646 + referential_constraints for on_delete/on_update
fn pg_fk_sql() -> &'static str {
    "SELECT fk.column_name, \
     pk.table_schema AS ref_schema, pk.table_name AS ref_table, pk.column_name AS ref_column, \
     rc.delete_rule, rc.update_rule, tc.constraint_name \
     FROM information_schema.table_constraints tc \
     JOIN information_schema.key_column_usage fk \
       ON fk.constraint_name   = tc.constraint_name \
       AND fk.constraint_schema = tc.constraint_schema \
       AND fk.table_schema      = tc.table_schema \
       AND fk.table_name        = tc.table_name \
     JOIN information_schema.referential_constraints rc \
       ON rc.constraint_name   = tc.constraint_name \
       AND rc.constraint_schema = tc.constraint_schema \
     JOIN information_schema.key_column_usage pk \
       ON pk.constraint_name   = rc.unique_constraint_name \
       AND pk.constraint_schema = rc.unique_constraint_schema \
       AND pk.ordinal_position  = fk.position_in_unique_constraint \
     WHERE tc.constraint_type = 'FOREIGN KEY' \
       AND fk.table_schema = $1 AND fk.table_name = $2 \
     ORDER BY fk.constraint_name, fk.ordinal_position"
}

/// Trigger-list SQL for PostgreSQL. Params: $1 = schema, $2 = table.
/// Columns: 0=trigger name, 1=timing (BEFORE/AFTER/INSTEAD OF), 2=events (comma list).
/// Excludes internal constraint-enforcement triggers (tgisinternal); groups by name
/// because pg_trigger has one row per event and we surface one entry per trigger.
fn pg_triggers_sql() -> &'static str {
    "SELECT t.tgname, \
     CASE \
       WHEN (t.tgtype & 64) <> 0 THEN 'INSTEAD OF' \
       WHEN (t.tgtype & 2) <> 0 THEN 'BEFORE' \
       ELSE 'AFTER' \
     END AS timing, \
     array_to_string(ARRAY[ \
       CASE WHEN (t.tgtype & 4)  <> 0 THEN 'INSERT' END, \
       CASE WHEN (t.tgtype & 8)  <> 0 THEN 'DELETE' END, \
       CASE WHEN (t.tgtype & 16) <> 0 THEN 'UPDATE' END \
     ]::text[], ' OR ') AS events \
     FROM pg_catalog.pg_trigger t \
     JOIN pg_catalog.pg_class c ON c.oid = t.tgrelid \
     JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
     WHERE n.nspname = $1 AND c.relname = $2 AND NOT t.tgisinternal \
     ORDER BY t.tgname"
}

#[cfg(test)]
mod comment_sql_tests {
    use super::{pg_columns_sql, pg_table_comment_sql, pg_fk_sql, pg_triggers_sql};

    #[test]
    fn columns_sql_selects_col_description() {
        let sql = pg_columns_sql();
        assert!(sql.contains("col_description"), "列 SQL 必须用 col_description 取列注释");
        assert!(sql.contains("column_comment"));
    }

    #[test]
    fn table_comment_sql_uses_obj_description() {
        let sql = pg_table_comment_sql();
        assert!(sql.contains("obj_description"), "表注释 SQL 必须用 obj_description");
        assert!(sql.contains("pg_class"));
    }

    #[test]
    fn fk_sql_selects_constraint_name() {
        // D1: FK 内省必须带出约束名,前端删除外键要用它。
        let sql = pg_fk_sql();
        assert!(sql.contains("tc.constraint_name"), "FK SQL 必须选出 constraint_name 以支持删除");
        assert!(sql.contains("referential_constraints"), "仍保留 on_delete/on_update 来源");
    }

    #[test]
    fn triggers_sql_uses_pg_trigger() {
        // D1: 触发器列表来自 pg_trigger,排除内部约束触发器(tgisinternal)。
        let sql = pg_triggers_sql();
        assert!(sql.contains("pg_trigger"), "触发器 SQL 必须查 pg_trigger");
        assert!(sql.contains("tgisinternal"), "应排除内部约束触发器");
    }
}

/// System-catalog dialect for PostgreSQL-wire engines:
/// - `PgCatalog`: PostgreSQL, CockroachDB, openGauss, GaussDB, Vastbase, HighGo, KWDB, Kingbase PG-mode.
/// - `SysCatalog`: KingbaseES V8R3 Oracle compatibility mode (`sys_catalog.sys_*`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PgCatalogDialect {
    PgCatalog,
    SysCatalog,
}

impl PgCatalogDialect {
    fn schema(self) -> &'static str {
        match self {
            Self::PgCatalog => "pg_catalog",
            Self::SysCatalog => "sys_catalog",
        }
    }

    fn prefix(self) -> &'static str {
        match self {
            Self::PgCatalog => "pg",
            Self::SysCatalog => "sys",
        }
    }

    fn table(self, suffix: &str) -> String {
        format!("{}.{}_{}", self.schema(), self.prefix(), suffix)
    }

    fn fn_call(self, suffix: &str) -> String {
        match self {
            Self::PgCatalog => format!("pg_{suffix}"),
            Self::SysCatalog => format!("sys_catalog.sys_{suffix}"),
        }
    }
}

fn is_kingbase_profile(profile: Option<&str>) -> bool {
    profile
        .map(str::trim)
        .is_some_and(|p| p.to_ascii_lowercase().contains("kingbase"))
}

async fn detect_catalog_dialect(
    client: &tokio_postgres::Client,
    profile: Option<&str>,
) -> PgCatalogDialect {
    if !is_kingbase_profile(profile) {
        return PgCatalogDialect::PgCatalog;
    }
    if client
        .query_opt("SELECT 1 FROM pg_catalog.pg_namespace LIMIT 1", &[])
        .await
        .is_ok()
    {
        return PgCatalogDialect::PgCatalog;
    }
    if client
        .query_opt("SELECT 1 FROM sys_catalog.sys_namespace LIMIT 1", &[])
        .await
        .is_ok()
    {
        return PgCatalogDialect::SysCatalog;
    }
    PgCatalogDialect::PgCatalog
}

/// Safely decode backend PID from either INT8 (CockroachDB, KWDB, openGauss/Vastbase 48-bit thread ID)
/// or INT4 (standard PostgreSQL / HighGo / Kingbase). Falls back to 0, never panicking.
fn decode_backend_pid_candidate(i64_val: Option<i64>, i32_val: Option<i32>) -> i64 {
    i64_val.or_else(|| i32_val.map(i64::from)).unwrap_or(0)
}

fn parse_backend_pid_row(row: &tokio_postgres::Row) -> i64 {
    let i64_val = row.try_get::<_, i64>(0).ok();
    let i32_val = row.try_get::<_, i32>(0).ok();
    let pid = decode_backend_pid_candidate(i64_val, i32_val);
    if i64_val.is_some() || i32_val.is_some() {
        return pid;
    }
    row.try_get::<_, u32>(0)
        .map(i64::from)
        .ok()
        .or_else(|| {
            row.try_get::<_, String>(0)
                .ok()
                .and_then(|s| s.trim().parse::<i64>().ok())
        })
        .unwrap_or(0)
}

fn pg_backend_pid_sql(dialect: PgCatalogDialect) -> &'static str {
    match dialect {
        PgCatalogDialect::PgCatalog => "SELECT pg_catalog.pg_backend_pid()",
        PgCatalogDialect::SysCatalog => "SELECT sys_catalog.sys_backend_pid()",
    }
}

async fn fetch_backend_pid(client: &tokio_postgres::Client, dialect: PgCatalogDialect) -> i64 {
    let fallback = match dialect {
        PgCatalogDialect::PgCatalog => PgCatalogDialect::SysCatalog,
        PgCatalogDialect::SysCatalog => PgCatalogDialect::PgCatalog,
    };
    if let Ok(row) = client.query_one(pg_backend_pid_sql(dialect), &[]).await {
        return parse_backend_pid_row(&row);
    }
    if let Ok(row) = client.query_one(pg_backend_pid_sql(fallback), &[]).await {
        return parse_backend_pid_row(&row);
    }
    0
}

fn pg_transaction_state_sql(dialect: PgCatalogDialect) -> String {
    format!(
        "SELECT state FROM {} WHERE pid::bigint = $1",
        dialect.table("stat_activity")
    )
}

fn pg_table_has_row_identity_sql(dialect: PgCatalogDialect, has_schema: bool) -> String {
    let cls = dialect.table("class");
    let ns = dialect.table("namespace");
    let attr = dialect.table("attribute");
    let ns_filter = if has_schema {
        "n.nspname = $1 AND c.relname = $2"
    } else {
        "n.nspname = current_schema() AND c.relname = $1"
    };
    format!(
        "SELECT EXISTS (\
           SELECT 1 FROM {cls} c \
           JOIN {ns} n ON n.oid = c.relnamespace \
           JOIN {attr} a ON a.attrelid = c.oid \
           WHERE {ns_filter} \
             AND c.relkind = 'r' \
             AND a.attname = 'ctid' \
             AND a.attnum < 0 \
             AND NOT EXISTS (\
               SELECT 1 FROM {attr} u \
               WHERE u.attrelid = c.oid AND u.attname = '__ctid' AND NOT u.attisdropped\
             )\
         )"
    )
}

fn pg_list_schemas_sql(dialect: PgCatalogDialect) -> String {
    let ns = dialect.table("namespace");
    match dialect {
        PgCatalogDialect::PgCatalog => format!(
            "SELECT n.nspname AS schema_name \
             FROM {ns} n \
             WHERE n.nspname NOT IN ('information_schema', 'pg_catalog', 'pg_toast') \
             AND n.nspname NOT LIKE 'pg_toast_temp_%' \
             AND n.nspname NOT LIKE 'pg_temp_%' \
             ORDER BY n.nspname"
        ),
        PgCatalogDialect::SysCatalog => format!(
            "SELECT n.nspname AS schema_name \
             FROM {ns} n \
             WHERE n.nspname NOT IN ('information_schema', 'pg_catalog', 'pg_toast', 'sys_catalog') \
             AND n.nspname NOT LIKE 'pg_toast_temp_%' \
             AND n.nspname NOT LIKE 'pg_temp_%' \
             AND n.nspname NOT LIKE 'sys_toast_temp_%' \
             AND n.nspname NOT LIKE 'sys_temp_%' \
             ORDER BY n.nspname"
        ),
    }
}

fn pg_list_tables_sql(dialect: PgCatalogDialect) -> String {
    let cls = dialect.table("class");
    let ns = dialect.table("namespace");
    format!(
        "SELECT c.relname AS table_name, \
         CASE c.relkind \
           WHEN 'v' THEN 'VIEW' WHEN 'm' THEN 'VIEW' \
           ELSE 'BASE TABLE' \
         END AS table_type, \
         c.reltuples::bigint AS rows_estimate \
         FROM {cls} c \
         JOIN {ns} n ON n.oid = c.relnamespace \
         WHERE n.nspname = $1 AND c.relkind IN ('r','v','m','f','p') \
         ORDER BY c.relname"
    )
}

fn pg_columns_sql_for(dialect: PgCatalogDialect) -> String {
    match dialect {
        PgCatalogDialect::PgCatalog => pg_columns_sql().to_string(),
        PgCatalogDialect::SysCatalog => {
            let attr = dialect.table("attribute");
            let cls = dialect.table("class");
            let ns = dialect.table("namespace");
            let attrdef = dialect.table("attrdef");
            let con = dialect.table("constraint");
            let get_expr = dialect.fn_call("get_expr");
            format!(
                "SELECT a.attname AS column_name, \
                 sys_catalog.format_type(a.atttypid, a.atttypmod) AS full_type, \
                 NOT a.attnotnull AS is_nullable, \
                 {get_expr}(d.adbin, d.adrelid) AS column_default, \
                 EXISTS ( \
                   SELECT 1 FROM {con} con \
                   WHERE con.conrelid = c.oid AND con.contype = 'p' AND a.attnum = ANY(con.conkey) \
                 ) AS is_pk, \
                 EXISTS ( \
                   SELECT 1 FROM {con} con \
                   WHERE con.conrelid = c.oid AND con.contype = 'f' AND a.attnum = ANY(con.conkey) \
                 ) AS is_fk, \
                 EXISTS ( \
                   SELECT 1 FROM {con} con \
                   WHERE con.conrelid = c.oid AND con.contype = 'u' AND a.attnum = ANY(con.conkey) \
                 ) AS is_uni, \
                 col_description(a.attrelid, a.attnum) AS column_comment \
                 FROM {attr} a \
                 JOIN {cls} c ON c.oid = a.attrelid \
                 JOIN {ns} n ON n.oid = c.relnamespace \
                 LEFT JOIN {attrdef} d ON d.adrelid = a.attrelid AND d.adnum = a.attnum \
                 WHERE n.nspname = $1 AND c.relname = $2 AND a.attnum > 0 AND NOT a.attisdropped \
                 ORDER BY a.attnum"
            )
        }
    }
}

fn pg_table_comment_sql_for(dialect: PgCatalogDialect) -> String {
    match dialect {
        PgCatalogDialect::PgCatalog => pg_table_comment_sql().to_string(),
        PgCatalogDialect::SysCatalog => {
            let cls = dialect.table("class");
            let ns = dialect.table("namespace");
            format!(
                "SELECT obj_description(c.oid, 'sys_class') \
                 FROM {cls} c \
                 JOIN {ns} n ON n.oid = c.relnamespace \
                 WHERE n.nspname = $1 AND c.relname = $2 \
                 LIMIT 1"
            )
        }
    }
}

fn pg_triggers_sql_for(dialect: PgCatalogDialect) -> String {
    match dialect {
        PgCatalogDialect::PgCatalog => pg_triggers_sql().to_string(),
        PgCatalogDialect::SysCatalog => {
            let trg = dialect.table("trigger");
            let cls = dialect.table("class");
            let ns = dialect.table("namespace");
            format!(
                "SELECT t.tgname, \
                 CASE \
                   WHEN (t.tgtype & 64) <> 0 THEN 'INSTEAD OF' \
                   WHEN (t.tgtype & 2) <> 0 THEN 'BEFORE' \
                   ELSE 'AFTER' \
                 END AS timing, \
                 array_to_string(ARRAY[ \
                   CASE WHEN (t.tgtype & 4)  <> 0 THEN 'INSERT' END, \
                   CASE WHEN (t.tgtype & 8)  <> 0 THEN 'DELETE' END, \
                   CASE WHEN (t.tgtype & 16) <> 0 THEN 'UPDATE' END \
                 ]::text[], ' OR ') AS events \
                 FROM {trg} t \
                 JOIN {cls} c ON c.oid = t.tgrelid \
                 JOIN {ns} n ON n.oid = c.relnamespace \
                 WHERE n.nspname = $1 AND c.relname = $2 AND NOT t.tgisinternal \
                 ORDER BY t.tgname"
            )
        }
    }
}

fn pg_table_attnums_sql(dialect: PgCatalogDialect) -> String {
    let attr = dialect.table("attribute");
    let cls = dialect.table("class");
    let ns = dialect.table("namespace");
    format!(
        "SELECT a.attnum::int, a.attname \
         FROM {attr} a \
         JOIN {cls} t ON t.oid = a.attrelid \
         JOIN {ns} n ON n.oid = t.relnamespace \
         WHERE n.nspname = $1 AND t.relname = $2 AND a.attnum > 0 AND NOT a.attisdropped \
         ORDER BY a.attnum"
    )
}

/// PG 9.2+ compatible index query (no `LATERAL`, no `WITH ORDINALITY`).
/// Column names and expressions are assembled in Rust from `indkey` + table attributes + `index_def`.
fn pg_indexes_sql(dialect: PgCatalogDialect) -> String {
    let idx = dialect.table("index");
    let cls = dialect.table("class");
    let ns = dialect.table("namespace");
    let am = dialect.table("am");
    let get_expr = dialect.fn_call("get_expr");
    let get_indexdef = dialect.fn_call("get_indexdef");
    format!(
        "SELECT i.relname AS index_name, \
         ix.indkey::text AS indkey, \
         ix.indisunique AS is_unique, \
         COALESCE(am.amname, 'btree') AS index_type, \
         {get_expr}(ix.indpred, ix.indrelid) AS predicate, \
         {get_indexdef}(ix.indexrelid) AS index_def \
         FROM {idx} ix \
         JOIN {cls} t ON t.oid = ix.indrelid \
         JOIN {cls} i ON i.oid = ix.indexrelid \
         JOIN {ns} n ON n.oid = t.relnamespace \
         LEFT JOIN {am} am ON am.oid = i.relam \
         WHERE n.nspname = $1 AND t.relname = $2 \
         ORDER BY i.relname"
    )
}

/// PG 9.2+ compatible FK constraint query for ER relations (no `LATERAL`, no `WITH ORDINALITY`, no `cardinality()`).
fn pg_er_constraints_sql(dialect: PgCatalogDialect) -> String {
    let con = dialect.table("constraint");
    let cls = dialect.table("class");
    let ns = dialect.table("namespace");
    format!(
        "SELECT ft.oid::text, ft.relname, pt.oid::text, pt.relname, fn.nspname, pn.nspname, \
         c.oid::text, c.conkey::text, c.confkey::text \
         FROM {con} c \
         JOIN {cls} ft ON ft.oid = c.conrelid \
         JOIN {ns} fn ON fn.oid = ft.relnamespace \
         JOIN {cls} pt ON pt.oid = c.confrelid \
         JOIN {ns} pn ON pn.oid = pt.relnamespace \
         WHERE c.contype = 'f' AND fn.nspname = $1 \
         ORDER BY ft.relname, c.oid"
    )
}

fn pg_er_attributes_sql(dialect: PgCatalogDialect) -> String {
    let attr = dialect.table("attribute");
    let con = dialect.table("constraint");
    let cls = dialect.table("class");
    let ns = dialect.table("namespace");
    format!(
        "SELECT a.attrelid::text, a.attnum::int, a.attname \
         FROM {attr} a \
         WHERE a.attnum > 0 AND NOT a.attisdropped \
           AND a.attrelid IN ( \
             SELECT c.conrelid FROM {con} c \
             JOIN {cls} ft ON ft.oid = c.conrelid \
             JOIN {ns} fn ON fn.oid = ft.relnamespace \
             WHERE c.contype = 'f' AND fn.nspname = $1 \
             UNION \
             SELECT c.confrelid FROM {con} c \
             JOIN {cls} ft ON ft.oid = c.conrelid \
             JOIN {ns} fn ON fn.oid = ft.relnamespace \
             WHERE c.contype = 'f' AND fn.nspname = $1 \
           )"
    )
}

fn pg_table_fk_constraints_sql(dialect: PgCatalogDialect) -> String {
    let con = dialect.table("constraint");
    let cls = dialect.table("class");
    let ns = dialect.table("namespace");
    format!(
        "SELECT c.conname, ft.oid::text, pt.oid::text, pn.nspname, pt.relname, \
         c.conkey::text, c.confkey::text, c.confdeltype::text, c.confupdtype::text \
         FROM {con} c \
         JOIN {cls} ft ON ft.oid = c.conrelid \
         JOIN {ns} fn ON fn.oid = ft.relnamespace \
         JOIN {cls} pt ON pt.oid = c.confrelid \
         JOIN {ns} pn ON pn.oid = pt.relnamespace \
         WHERE c.contype = 'f' AND fn.nspname = $1 AND ft.relname = $2 \
         ORDER BY c.conname"
    )
}

fn pg_fk_action_code(code: &str) -> &'static str {
    match code.trim() {
        "r" => "RESTRICT",
        "c" => "CASCADE",
        "n" => "SET NULL",
        "d" => "SET DEFAULT",
        _ => "NO ACTION",
    }
}

fn pg_list_functions_sql(dialect: PgCatalogDialect) -> String {
    let proc = dialect.table("proc");
    let ns = dialect.table("namespace");
    format!(
        "SELECT p.proname \
         FROM {proc} p \
         JOIN {ns} n ON n.oid = p.pronamespace \
         WHERE n.nspname = $1 AND p.prokind IN ('f','p') \
         ORDER BY p.proname"
    )
}

fn pg_list_functions_fallback_sql(dialect: PgCatalogDialect) -> String {
    let proc = dialect.table("proc");
    let ns = dialect.table("namespace");
    format!(
        "SELECT p.proname \
         FROM {proc} p \
         JOIN {ns} n ON n.oid = p.pronamespace \
         WHERE n.nspname = $1 AND NOT p.proisagg \
         ORDER BY p.proname"
    )
}

fn is_missing_prokind_error(err_msg: &str) -> bool {
    let lower = err_msg.to_ascii_lowercase();
    lower.contains("prokind")
        && (lower.contains("does not exist")
            || lower.contains("not found")
            || lower.contains("unknown column")
            || lower.contains("undefined column"))
}

fn pg_ddl_constraints_sql(dialect: PgCatalogDialect) -> String {
    let con = dialect.table("constraint");
    let cls = dialect.table("class");
    let ns = dialect.table("namespace");
    let get_condef = dialect.fn_call("get_constraintdef");
    format!(
        "SELECT con.conname, {get_condef}(con.oid, true) \
         FROM {con} con \
         JOIN {cls} c ON c.oid = con.conrelid \
         JOIN {ns} n ON n.oid = c.relnamespace \
         WHERE n.nspname = $1 AND c.relname = $2 \
         ORDER BY CASE con.contype WHEN 'p' THEN 0 WHEN 'u' THEN 1 WHEN 'f' THEN 2 ELSE 3 END, con.conname"
    )
}

fn pg_ddl_indexes_sql(dialect: PgCatalogDialect) -> String {
    let idx = dialect.table("index");
    let cls = dialect.table("class");
    let ns = dialect.table("namespace");
    let con = dialect.table("constraint");
    let get_indexdef = dialect.fn_call("get_indexdef");
    format!(
        "SELECT {get_indexdef}(ix.indexrelid) \
         FROM {idx} ix \
         JOIN {cls} t ON t.oid = ix.indrelid \
         JOIN {ns} n ON n.oid = t.relnamespace \
         LEFT JOIN {con} con ON con.conindid = ix.indexrelid \
         WHERE n.nspname = $1 AND t.relname = $2 AND con.oid IS NULL \
         ORDER BY ix.indexrelid"
    )
}

/// Parse PostgreSQL `int2vector` (`"3 1 0"`) or `int2[]` (`"{3,1,0}"`) text into attnums.
fn parse_pg_attnum_list(raw: &str) -> Vec<i16> {
    raw.trim()
        .trim_start_matches('{')
        .trim_end_matches('}')
        .split(|c: char| c.is_ascii_whitespace() || c == ',')
        .filter(|s| !s.is_empty())
        .filter_map(|s| s.parse::<i16>().ok())
        .collect()
}

/// Extract the top-level comma-separated column/expression items inside the first `(...)`
/// column list of `CREATE [UNIQUE] INDEX ... ON tbl [USING method] (<cols>) ...`.
fn extract_indexdef_column_exprs(index_def: &str) -> Vec<String> {
    let chars: Vec<char> = index_def.chars().collect();
    let mut in_single = false;
    let mut in_double = false;
    let mut depth = 0usize;
    let mut open_idx = None;
    let mut close_idx = None;
    let mut i = 0usize;
    while i < chars.len() {
        let ch = chars[i];
        if in_single {
            if ch == '\'' {
                if chars.get(i + 1) == Some(&'\'') {
                    i += 2;
                    continue;
                }
                in_single = false;
            }
        } else if in_double {
            if ch == '"' {
                if chars.get(i + 1) == Some(&'"') {
                    i += 2;
                    continue;
                }
                in_double = false;
            }
        } else {
            match ch {
                '\'' => in_single = true,
                '"' => in_double = true,
                '(' => {
                    if depth == 0 && open_idx.is_none() {
                        open_idx = Some(i);
                    }
                    depth += 1;
                }
                ')' => {
                    if depth > 0 {
                        depth -= 1;
                        if depth == 0 && open_idx.is_some() {
                            close_idx = Some(i);
                            break;
                        }
                    }
                }
                _ => {}
            }
        }
        i += 1;
    }
    let (Some(start), Some(end)) = (open_idx, close_idx) else {
        return Vec::new();
    };
    let inner = &chars[start + 1..end];
    let mut items = Vec::new();
    let mut cur = String::new();
    let mut item_depth = 0usize;
    let mut s_quote = false;
    let mut d_quote = false;
    let mut j = 0usize;
    while j < inner.len() {
        let ch = inner[j];
        if s_quote {
            cur.push(ch);
            if ch == '\'' {
                if inner.get(j + 1) == Some(&'\'') {
                    cur.push('\'');
                    j += 2;
                    continue;
                }
                s_quote = false;
            }
        } else if d_quote {
            cur.push(ch);
            if ch == '"' {
                if inner.get(j + 1) == Some(&'"') {
                    cur.push('"');
                    j += 2;
                    continue;
                }
                d_quote = false;
            }
        } else {
            match ch {
                '\'' => {
                    s_quote = true;
                    cur.push(ch);
                }
                '"' => {
                    d_quote = true;
                    cur.push(ch);
                }
                '(' => {
                    item_depth += 1;
                    cur.push(ch);
                }
                ')' => {
                    item_depth = item_depth.saturating_sub(1);
                    cur.push(ch);
                }
                ',' if item_depth == 0 => {
                    let trimmed = cur.trim().to_string();
                    if !trimmed.is_empty() {
                        items.push(trimmed);
                    }
                    cur.clear();
                }
                _ => cur.push(ch),
            }
        }
        j += 1;
    }
    let trimmed = cur.trim().to_string();
    if !trimmed.is_empty() {
        items.push(trimmed);
    }
    items
}

fn resolve_pg_index_columns(
    indkey_raw: &str,
    attnum_to_name: &std::collections::HashMap<i16, String>,
    index_def: Option<&str>,
) -> Vec<String> {
    let attnums = parse_pg_attnum_list(indkey_raw);
    let exprs = index_def.map(extract_indexdef_column_exprs).unwrap_or_default();
    if attnums.is_empty() {
        return exprs;
    }
    let mut cols = Vec::with_capacity(attnums.len());
    for (pos, attnum) in attnums.into_iter().enumerate() {
        if attnum > 0 {
            if let Some(name) = attnum_to_name.get(&attnum) {
                cols.push(name.clone());
                continue;
            }
        }
        if let Some(expr) = exprs.get(pos) {
            cols.push(expr.clone());
        }
    }
    cols
}

struct RawPgErConstraint {
    from_oid: String,
    from_table: String,
    to_oid: String,
    to_table: String,
    from_schema: String,
    to_schema: String,
    constraint_id: String,
    conkey_raw: String,
    confkey_raw: String,
}

fn build_pg_er_relations(
    constraints: Vec<RawPgErConstraint>,
    attr_map: &std::collections::HashMap<(String, i16), String>,
) -> Vec<ErRelation> {
    let mut out = Vec::new();
    for c in constraints {
        let from_keys = parse_pg_attnum_list(&c.conkey_raw);
        let to_keys = parse_pg_attnum_list(&c.confkey_raw);
        if from_keys.is_empty() || from_keys.len() != to_keys.len() {
            continue;
        }
        let col_count = from_keys.len() as u32;
        for (idx, (fk_att, pk_att)) in from_keys.into_iter().zip(to_keys.into_iter()).enumerate() {
            let (Some(from_col), Some(to_col)) = (
                attr_map.get(&(c.from_oid.clone(), fk_att)),
                attr_map.get(&(c.to_oid.clone(), pk_att)),
            ) else {
                continue;
            };
            out.push(ErRelation {
                from: c.from_table.clone(),
                from_col: from_col.clone(),
                to: c.to_table.clone(),
                to_col: to_col.clone(),
                from_schema: Some(c.from_schema.clone()),
                to_schema: Some(c.to_schema.clone()),
                constraint_id: Some(c.constraint_id.clone()),
                ordinal: Some((idx + 1) as u32),
                column_count: Some(col_count),
            });
        }
    }
    ErRelation::complete_groups(out)
}

#[cfg(test)]
mod compat_tests {
    use super::*;
    use std::collections::HashMap;

    #[test]
    fn decode_backend_pid_handles_i64_i32_negative_and_48bit_thread_ids() {
        // CockroachDB INT8
        assert_eq!(decode_backend_pid_candidate(Some(1_086_840), None), 1_086_840);
        // KWDB INT8 (-1)
        assert_eq!(decode_backend_pid_candidate(Some(-1), None), -1);
        // openGauss / Vastbase 48-bit thread ID (> i32::MAX)
        assert_eq!(
            decode_backend_pid_candidate(Some(140_425_734_125_120), None),
            140_425_734_125_120
        );
        // Standard PG INT4
        assert_eq!(decode_backend_pid_candidate(None, Some(42_310)), 42_310);
        // Fallback when query fails
        assert_eq!(decode_backend_pid_candidate(None, None), 0);

        assert_eq!(
            pg_backend_pid_sql(PgCatalogDialect::PgCatalog),
            "SELECT pg_catalog.pg_backend_pid()"
        );
        assert_eq!(
            pg_backend_pid_sql(PgCatalogDialect::SysCatalog),
            "SELECT sys_catalog.sys_backend_pid()"
        );
        assert!(
            pg_transaction_state_sql(PgCatalogDialect::PgCatalog).contains("pid::bigint"),
            "transaction_state SQL must cast pid to bigint to support both i32 and i64 backends"
        );
    }

    #[test]
    fn table_has_row_identity_sql_avoids_to_regclass_and_checks_ctid_attnum() {
        for dialect in [PgCatalogDialect::PgCatalog, PgCatalogDialect::SysCatalog] {
            for has_schema in [true, false] {
                let sql = pg_table_has_row_identity_sql(dialect, has_schema);
                let upper = sql.to_ascii_uppercase();
                assert!(!upper.contains("TO_REGCLASS"), "must not use to_regclass: {sql}");
                assert!(!upper.contains("::REGCLASS"), "must not use ::regclass: {sql}");
                assert!(sql.contains("attname = 'ctid'"), "must check ctid system column: {sql}");
                assert!(sql.contains("attnum < 0"), "must check attnum < 0: {sql}");
                assert!(sql.contains("__ctid"), "must preserve __ctid user-column guard: {sql}");
            }
        }
        let sys_sql = pg_table_has_row_identity_sql(PgCatalogDialect::SysCatalog, true);
        assert!(sys_sql.contains("sys_catalog.sys_class"), "{sys_sql}");
        assert!(sys_sql.contains("sys_catalog.sys_namespace"), "{sys_sql}");
        assert!(sys_sql.contains("sys_catalog.sys_attribute"), "{sys_sql}");
    }

    #[test]
    fn pg_index_and_er_sql_avoid_pg93_lateral_ordinality_and_regclass() {
        for sql in [
            pg_table_comment_sql().to_string(),
            pg_table_comment_sql_for(PgCatalogDialect::SysCatalog),
            pg_indexes_sql(PgCatalogDialect::PgCatalog),
            pg_indexes_sql(PgCatalogDialect::SysCatalog),
            pg_er_constraints_sql(PgCatalogDialect::PgCatalog),
            pg_er_constraints_sql(PgCatalogDialect::SysCatalog),
        ] {
            let upper = sql.to_ascii_uppercase();
            assert!(!upper.contains("LATERAL"), "must avoid PG 9.3+ LATERAL: {sql}");
            assert!(!upper.contains("WITH ORDINALITY"), "must avoid PG 9.4+ WITH ORDINALITY: {sql}");
            assert!(!upper.contains("TO_REGCLASS"), "must avoid to_regclass: {sql}");
            assert!(!upper.contains("::REGCLASS"), "must avoid ::regclass: {sql}");
            assert!(!upper.contains("CARDINALITY("), "must avoid PG 9.4+ cardinality(): {sql}");
        }
    }

    #[test]
    fn resolve_pg_index_columns_and_er_relations_assemble_without_lateral() {
        let mut attmap = HashMap::new();
        attmap.insert(1i16, "id".to_string());
        attmap.insert(2i16, "email".to_string());
        attmap.insert(3i16, "org_id".to_string());

        // Space-separated int2vector text
        assert_eq!(
            resolve_pg_index_columns("3 1", &attmap, None),
            vec!["org_id", "id"]
        );
        // Brace-formatted array text
        assert_eq!(
            resolve_pg_index_columns("{2,1}", &attmap, None),
            vec!["email", "id"]
        );
        // Expression index column (attnum = 0) resolved from index_def
        assert_eq!(
            resolve_pg_index_columns(
                "3 0",
                &attmap,
                Some("CREATE UNIQUE INDEX idx_org_lower ON public.users USING btree (org_id, lower(email)) WHERE (org_id > 0)")
            ),
            vec!["org_id", "lower(email)"]
        );

        let mut er_attrs = HashMap::new();
        er_attrs.insert(("100".to_string(), 1i16), "tenant_id".to_string());
        er_attrs.insert(("100".to_string(), 2i16), "user_id".to_string());
        er_attrs.insert(("200".to_string(), 1i16), "id".to_string());
        er_attrs.insert(("200".to_string(), 4i16), "tenant_id".to_string());
        let rels = build_pg_er_relations(
            vec![RawPgErConstraint {
                from_oid: "100".into(),
                from_table: "orders".into(),
                to_oid: "200".into(),
                to_table: "users".into(),
                from_schema: "app".into(),
                to_schema: "core".into(),
                constraint_id: "999".into(),
                conkey_raw: "{1,2}".into(),
                confkey_raw: "{4,1}".into(),
            }],
            &er_attrs,
        );
        assert_eq!(rels.len(), 2);
        assert_eq!(rels[0].from, "orders");
        assert_eq!(rels[0].from_col, "tenant_id");
        assert_eq!(rels[0].to, "users");
        assert_eq!(rels[0].to_col, "tenant_id");
        assert_eq!(rels[0].ordinal, Some(1));
        assert_eq!(rels[0].column_count, Some(2));
        assert_eq!(rels[1].from_col, "user_id");
        assert_eq!(rels[1].to_col, "id");
        assert_eq!(rels[1].ordinal, Some(2));
        assert_eq!(rels[1].column_count, Some(2));
    }

    #[test]
    fn list_functions_sql_supports_prokind_and_legacy_proisagg_fallback() {
        let primary = pg_list_functions_sql(PgCatalogDialect::PgCatalog);
        assert!(primary.contains("p.prokind"), "{primary}");
        let fallback = pg_list_functions_fallback_sql(PgCatalogDialect::PgCatalog);
        assert!(fallback.contains("NOT p.proisagg"), "{fallback}");
        assert!(!fallback.contains("prokind"), "{fallback}");

        let sys_fallback = pg_list_functions_fallback_sql(PgCatalogDialect::SysCatalog);
        assert!(sys_fallback.contains("sys_catalog.sys_proc"), "{sys_fallback}");
        assert!(sys_fallback.contains("NOT p.proisagg"), "{sys_fallback}");

        assert!(is_missing_prokind_error("column p.prokind does not exist"));
        assert!(is_missing_prokind_error("column \"prokind\" does not exist"));
        assert!(!is_missing_prokind_error("permission denied for schema public"));
    }

    #[test]
    fn sys_catalog_dialect_generates_sys_tables_across_all_metadata_queries() {
        let d = PgCatalogDialect::SysCatalog;
        let checks = [
            ("list_schemas", pg_list_schemas_sql(d), "sys_catalog.sys_namespace"),
            ("list_tables", pg_list_tables_sql(d), "sys_catalog.sys_class"),
            ("columns", pg_columns_sql_for(d), "sys_catalog.sys_attribute"),
            ("table_comment", pg_table_comment_sql_for(d), "sys_catalog.sys_class"),
            ("triggers", pg_triggers_sql_for(d), "sys_catalog.sys_trigger"),
            ("indexes", pg_indexes_sql(d), "sys_catalog.sys_index"),
            ("er_constraints", pg_er_constraints_sql(d), "sys_catalog.sys_constraint"),
            ("er_attributes", pg_er_attributes_sql(d), "sys_catalog.sys_attribute"),
            ("list_functions", pg_list_functions_sql(d), "sys_catalog.sys_proc"),
            ("ddl_constraints", pg_ddl_constraints_sql(d), "sys_catalog.sys_constraint"),
            ("ddl_indexes", pg_ddl_indexes_sql(d), "sys_catalog.sys_index"),
        ];
        for (name, sql, expected) in checks {
            assert!(sql.contains(expected), "{name} must query {expected}: {sql}");
            assert!(!sql.contains("pg_catalog."), "{name} must not query pg_catalog: {sql}");
        }
        assert!(pg_columns_sql_for(d).contains("sys_catalog.sys_attrdef"));
    }

    #[test]
    fn format_pg_db_error_surfaces_sqlstate_message_detail_and_hint() {
        let msg = format_pg_db_error(
            "3D000",
            r#"database "missing_db" does not exist"#,
            Some("Check catalog name"),
            Some("Use defaultdb on CockroachDB"),
        );
        assert!(msg.contains("3D000"), "{msg}");
        assert!(msg.contains(r#"database "missing_db" does not exist"#), "{msg}");
        assert!(msg.contains("Check catalog name"), "{msg}");
        assert!(msg.contains("Use defaultdb on CockroachDB"), "{msg}");
    }
}

#[cfg(test)]
mod tls_tests {
    use super::{pg_accepts_invalid_certs, pg_ssl_mode, pg_uses_tls, read_ca_certs};
    use crate::db::driver::ConnectArgs;
    use crate::db::DatabaseType;
    use tokio_postgres::config::SslMode;

    fn args() -> ConnectArgs {
        ConnectArgs {
            db_type: DatabaseType::Postgres,
            host: "h".into(),
            port: 5432,
            user: "u".into(),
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
    fn ssl_disabled_maps_to_disable() {
        let a = args();
        assert_eq!(pg_ssl_mode(&a), SslMode::Disable);
    }

    #[test]
    fn ssl_enabled_defaults_to_require() {
        let mut a = args();
        a.ssl = true;
        assert_eq!(pg_ssl_mode(&a), SslMode::Require);
    }

    #[test]
    fn ssl_mode_string_overrides() {
        let mut a = args();
        a.ssl = true;
        a.ssl_mode = Some("prefer".into());
        assert_eq!(pg_ssl_mode(&a), SslMode::Prefer);
        a.ssl_mode = Some("verify-full".into());
        // tokio-postgres has no verify-* SslMode; verification is enforced via the
        // rustls verifier, so verify-* still maps to Require at the protocol layer.
        assert_eq!(pg_ssl_mode(&a), SslMode::Require);
        // 显式 disable 即便 ssl=true 也尊重它。
        a.ssl_mode = Some("disable".into());
        assert_eq!(pg_ssl_mode(&a), SslMode::Disable);
    }

    #[test]
    fn tls_connector_used_for_every_mode_except_disable() {
        let mut a = args();
        // 默认(ssl=false)→ Disable → 不挂 TLS connector(纯 NoTls)。
        assert!(!pg_uses_tls(&a), "默认无 TLS 不应挂接 connector");
        // ssl=true 默认 Require → 挂接 connector。
        a.ssl = true;
        assert!(pg_uses_tls(&a));
        // Prefer 也挂接 connector;cfg.ssl_mode=Prefer 保证服务端拒绝时回退明文,
        // connector 只在服务端同意 SSL 时被调用,不破坏 Prefer 的降级语义。
        a.ssl_mode = Some("prefer".into());
        assert_eq!(pg_ssl_mode(&a), SslMode::Prefer);
        assert!(pg_uses_tls(&a), "Prefer 仍需挂接 connector 以便在服务端支持时升级到 TLS");
        // 显式 disable → 不挂接,回到纯明文路径。
        a.ssl_mode = Some("disable".into());
        assert!(!pg_uses_tls(&a));
    }

    #[test]
    fn accepts_invalid_certs_only_when_explicitly_rejecting_off() {
        let mut a = args();
        a.ssl = true;
        assert!(!pg_accepts_invalid_certs(&a), "默认必须校验证书");
        a.ssl_reject_unauthorized = Some(true);
        assert!(!pg_accepts_invalid_certs(&a));
        a.ssl_reject_unauthorized = Some(false);
        assert!(pg_accepts_invalid_certs(&a), "显式关闭校验时接受无效证书");
    }

    /// A real self-signed X.509 cert (RSA-2048, CN=catio-test-ca, openssl).
    /// Using a genuine DER body (not bogus base64) ensures rustls-pemfile 2.x's
    /// strict base64 decoding succeeds — the codex-flagged risk that fake
    /// base64 could yield a false pass / runtime failure no longer applies.
    const TEST_CA_PEM: &str = "\
-----BEGIN CERTIFICATE-----
MIIC4TCCAcmgAwIBAgIUFwX6DVBaM5oRsKWJLVQcW0wR7cQwDQYJKoZIhvcNAQEL
BQAwADAeFw0yNjA2MjIyMTQ4MzhaFw0zNjA2MTkyMTQ4MzhaMAAwggEiMA0GCSqG
SIb3DQEBAQUAA4IBDwAwggEKAoIBAQDSkDnBAdWNMxK9YQFuVt4O8Djd9uMyP+l9
Ri12B4eQgndsyMqTMUoGprcKNXpWadF6dDAKK6Kg4F7akmToSteUXjx24bMxPebo
NcjaJOhBDqYJRktTzH2e+kEE9w/1LNMdtNeajU97T7BtAFzzhcMxrXrJvJxpLFxo
NPQNbiFwcr9w3hiP+TNa4yT5uNvko17Q/Ic9ASOskXIJuDhPk28wTqA/lJMFRstO
hq6tmgf8sgU0wdbQAWj4wUAL59MptgR/l4cx1Uq6wmQ2bEN1iIYeCg6/znHxN881
03KG37sd0tik7WZ2qZdsdJ3pO+dkUfbhA4AGFkQDtCd4E7ba/r9zAgMBAAGjUzBR
MB0GA1UdDgQWBBQzwRlhYiKXO0tEphqsKDWKD0B0ZDAfBgNVHSMEGDAWgBQzwRlh
YiKXO0tEphqsKDWKD0B0ZDAPBgNVHRMBAf8EBTADAQH/MA0GCSqGSIb3DQEBCwUA
A4IBAQCJ9owczTJIQ07VTcw8HXh8TaXyHVOlkap7SoGj2KLeN/0UE3/aCtz25jvP
BWO972GFUBPHNlmk+F1/3++rk3Eh1IZzznty3L3aXNfW+/09n/bjMOwQ4YtxHz2N
c/92bIWpZIX5DxoHien02HzlzRvwjQjbPZdRqPLs1kaKgw4eEw6Lksu4EAA5k3aF
zwhEX7GxUI82mQXcFzw60cqKtih8ieSlL1SnhWDwmUOfXfFCoageXpuMogF/Tdhf
7siEPBLM5YnL1DqujsgiFSel8blUER7p3W5NSgg7jley6Enj8xxYRvWRkiNFcPed
KSL56AK8J0Mimlbt0k2itepUJtZe
-----END CERTIFICATE-----
";

    #[test]
    fn read_ca_certs_parses_pem() {
        let dir = std::env::temp_dir();
        let path = dir.join(format!("catio_test_ca_{}.pem", std::process::id()));
        std::fs::write(&path, TEST_CA_PEM).unwrap();
        let certs = read_ca_certs(path.to_str().unwrap()).expect("should parse one PEM cert");
        assert_eq!(certs.len(), 1, "应解析出一张 CA 证书");
        // The parsed DER must round-trip into the rustls trust store (proves it is
        // a real, structurally-valid cert, not just base64 that happened to decode).
        let mut store = rustls::RootCertStore::empty();
        store.add(certs[0].clone()).expect("real CA cert should add to the trust store");
        let _ = std::fs::remove_file(&path);
    }

    /// Garbage that is NOT valid base64 inside the PEM guards must surface an Err
    /// (rustls-pemfile 2.x rejects it) rather than silently yielding a bogus cert.
    #[test]
    fn read_ca_certs_rejects_invalid_base64() {
        let pem = "-----BEGIN CERTIFICATE-----\n!!!not-base64!!!\n-----END CERTIFICATE-----\n";
        let dir = std::env::temp_dir();
        let path = dir.join(format!("catio_test_bad_ca_{}.pem", std::process::id()));
        std::fs::write(&path, pem).unwrap();
        let res = read_ca_certs(path.to_str().unwrap());
        let _ = std::fs::remove_file(&path);
        assert!(res.is_err(), "非法 base64 的 PEM 应报错,而不是假装解析出证书");
    }

    #[test]
    fn read_ca_certs_missing_file_errors() {
        let err = read_ca_certs("/no/such/ca-file-xyz.pem");
        assert!(err.is_err(), "缺失文件应报错而不是 panic");
    }
}

#[cfg(test)]
mod default_db_tests {
    use super::default_database;
    #[test]
    fn family_default_databases() {
        assert_eq!(default_database(Some("cockroachdb")).as_deref(), Some("defaultdb"));
        assert_eq!(default_database(Some("kwdb")).as_deref(), Some("defaultdb"));
        assert_eq!(default_database(Some("redshift")).as_deref(), Some("dev"));
        assert_eq!(default_database(Some("highgo")).as_deref(), Some("highgo"));
        // openGauss / GaussDB / KingBase / Vastbase / plain Postgres → "postgres"
        assert_eq!(default_database(Some("opengauss")).as_deref(), Some("postgres"));
        assert_eq!(default_database(Some("kingbase")).as_deref(), Some("postgres"));
        assert_eq!(default_database(None).as_deref(), Some("postgres"));
    }
}

fn pg_base_type(ty: &tokio_postgres::types::Type) -> &tokio_postgres::types::Type {
    if let tokio_postgres::types::Kind::Domain(base) = ty.kind() { pg_base_type(base) } else { ty }
}

/// Map a single PG column value to serde_json::Value.
/// Type branches adapted from dbx crates/dbx-core/src/db/postgres.rs execute_query, Apache-2.0.
fn pg_text_value(text: Option<&str>, ty: &tokio_postgres::types::Type) -> Result<serde_json::Value,DbError> {
    use serde_json::Value;
    use tokio_postgres::types::Type;
    let Some(text) = text else { return Ok(Value::Null); };
    Ok(match *pg_base_type(ty) {
        Type::BOOL => Value::Bool(text == "t" || text == "true"),
        Type::INT2 | Type::INT4 | Type::INT8 | Type::OID => text.parse::<i64>()
            .map(crate::db::result::safe_i64_to_json).unwrap_or_else(|_| Value::String(text.into())),
        Type::FLOAT4 | Type::FLOAT8 => text.parse::<f64>().ok().and_then(serde_json::Number::from_f64)
            .map(Value::Number).unwrap_or_else(|| Value::String(text.into())),
        Type::BYTEA => crate::db::typed_value::pg_binary(text)?,
        // JSON is returned as lossless text too: JavaScript JSON.parse would silently
        // round nested big integers and decimals. Column metadata still identifies JSON.
        _ => Value::String(text.into()),
    })
}

fn push_pg_copy_escaped(out: &mut String, text: &str) -> Result<(), DbError> {
    for ch in text.chars() {
        match ch {
            '\0' => {
                return Err(DbError::QueryFailed(
                    "PostgreSQL COPY text values cannot contain NUL (0x00) bytes".into(),
                ));
            }
            '\\' => out.push_str(r"\\"),
            '\n' => out.push_str(r"\n"),
            '\r' => out.push_str(r"\r"),
            '\t' => out.push_str(r"\t"),
            '\x08' => out.push_str(r"\b"),
            '\x0c' => out.push_str(r"\f"),
            '\x0b' => out.push_str(r"\v"),
            other => out.push(other),
        }
    }
    Ok(())
}

/// Format rows into 64 KiB `bytes::Bytes` chunks using PostgreSQL COPY TEXT wire format:
/// `\N` = NULL, empty field = `""`, special control chars escaped, binary cells as `\\x<hex>`.
pub(crate) fn build_pg_copy_text_chunks(
    rows: &[Vec<serde_json::Value>],
    col_count: usize,
    binary_cells: &[[usize; 2]],
) -> Result<Vec<bytes::Bytes>, DbError> {
    use serde_json::Value;
    const CHUNK_TARGET: usize = 64 * 1024;
    if rows.is_empty() {
        return Ok(Vec::new());
    }
    let binary_set: std::collections::HashSet<[usize; 2]> = binary_cells.iter().copied().collect();
    let mut chunks = Vec::new();
    let mut buf = String::with_capacity(CHUNK_TARGET + 1024);

    for (r_idx, row) in rows.iter().enumerate() {
        for c_idx in 0..col_count {
            if c_idx > 0 {
                buf.push('\t');
            }
            let val = row.get(c_idx).unwrap_or(&Value::Null);
            let is_bin = binary_set.contains(&[r_idx, c_idx]);
            if val.is_null() {
                buf.push_str(r"\N");
            } else if is_bin {
                let hex = crate::db::typed_value::binary_hex(val)?;
                buf.push_str(r"\\x");
                buf.push_str(hex);
            } else {
                match val {
                    Value::Bool(b) => buf.push(if *b { 't' } else { 'f' }),
                    Value::Number(n) => buf.push_str(&n.to_string()),
                    Value::String(s) => push_pg_copy_escaped(&mut buf, s)?,
                    Value::Array(_) | Value::Object(_) => {
                        let serialized = serde_json::to_string(val)
                            .map_err(|e| DbError::QueryFailed(e.to_string()))?;
                        push_pg_copy_escaped(&mut buf, &serialized)?;
                    }
                    Value::Null => buf.push_str(r"\N"),
                }
            }
        }
        buf.push('\n');
        if buf.len() >= CHUNK_TARGET {
            chunks.push(bytes::Bytes::from(std::mem::take(&mut buf)));
            buf = String::with_capacity(CHUNK_TARGET + 1024);
        }
    }
    if !buf.is_empty() {
        chunks.push(bytes::Bytes::from(buf));
    }
    Ok(chunks)
}

#[cfg(test)]
mod copy_text_tests {
    use super::build_pg_copy_text_chunks;
    use serde_json::{json, Value};

    #[test]
    fn encodes_null_empty_escaped_and_binary_for_pg_copy() {
        let rows = vec![
            vec![json!(1), Value::Null, json!(""), json!("a\tb\nc\\d"), json!("0xdeadbeef")],
            vec![json!(2), json!(true), json!(false), json!({"k": "v"}), Value::Null],
        ];
        let chunks = build_pg_copy_text_chunks(&rows, 5, &[[0, 4]]).unwrap();
        let combined: String = chunks
            .iter()
            .map(|b| std::str::from_utf8(b).unwrap())
            .collect();
        assert_eq!(
            combined,
            "1\t\\N\t\ta\\tb\\nc\\\\d\t\\\\xdeadbeef\n2\tt\tf\t{\"k\":\"v\"}\t\\N\n"
        );
    }
}

#[async_trait]
impl Driver for PostgresDriver {
    fn db_type(&self) -> DatabaseType { DatabaseType::Postgres }

    fn driver_profile(&self) -> Option<&str> {
        self.profile.as_deref()
    }

    async fn test(&self) -> Result<String, DbError> {
        let client = self.pool.get().await.map_err(map_pool_error)?;
        let row = client.query_one("SELECT version()", &[]).await
            .map_err(|e| pg_query_err(&e))?;
        Ok(row.get::<_, String>(0))
    }

    async fn query(&self, sql: &str, max_rows: u32) -> Result<QueryResult, DbError> {
        if self.is_query_session { return self.query_cancellable(sql,max_rows,None,tokio_util::sync::CancellationToken::new()).await; }
        let client = self.pool.get().await.map_err(map_pool_error)?;
        pg_query_on_client(&client, sql, max_rows).await
    }

    fn close(&self) {
        self.console_poisoned.store(true, std::sync::atomic::Ordering::SeqCst);
        if !self.is_query_session { self.pool.close(); }
        if let Ok(mut console) = self.console.try_lock() { console.take(); }
    }
    fn supports_query_cancel(&self) -> bool { true }
    async fn fork_query_session(&self) -> Result<Arc<dyn Driver>,DbError> {
        if self.console_poisoned.load(std::sync::atomic::Ordering::SeqCst) {return Err(DbError::NotFound("closed connection".into()));}
        let child=Self {
            pool:self.pool.clone(),
            pg_config:self.pg_config.clone(),
            tls_server_name:self.tls_server_name.clone(),
            is_query_session:true,
            backend_pid:std::sync::atomic::AtomicI64::new(0),
            catalog:self.catalog,
            profile:self.profile.clone(),
            cancel_tls:self.cancel_tls.clone(),
            console:tokio::sync::Mutex::new(None),
            console_poisoned:Arc::new(std::sync::atomic::AtomicBool::new(false)),
        };
        child.query("SELECT 1",1).await?;
        Ok(Arc::new(child))
    }
    async fn transaction_state(&self) -> Result<crate::db::query_session::TransactionState,DbError> {
        use crate::db::query_session::TransactionState as T;
        if self.console_poisoned.load(std::sync::atomic::Ordering::SeqCst) {return Err(DbError::NotFound("closed SQL session".into()));}
        let pid = self.backend_pid.load(std::sync::atomic::Ordering::SeqCst);
        if pid > 0 {
            // Observe our own backend from another physical connection: a query on an
            // aborted transaction would itself fail and could not report the state.
            let client = self.pool.get().await.map_err(map_pool_error)?;
            let sql = pg_transaction_state_sql(self.catalog);
            let row = match client.query_opt(&sql, &[&pid]).await {
                Ok(r) => r,
                Err(_) if self.catalog == PgCatalogDialect::SysCatalog => {
                    let alt = format!(
                        "SELECT state FROM {} WHERE procpid::bigint = $1",
                        self.catalog.table("stat_activity")
                    );
                    client.query_opt(&alt, &[&pid]).await.ok().flatten()
                }
                Err(_) => None,
            };
            if let Some(state) = row.and_then(|r| r.try_get::<_, Option<String>>(0).ok().flatten()) {
                return Ok(match state.as_str() {
                    "idle in transaction (aborted)" => T::Failed,
                    "idle in transaction" => T::Active,
                    "idle" => T::Idle,
                    _ => T::Unknown,
                });
            }
        }
        // Fallback when pg_stat_activity lacks our pid (e.g. CockroachDB, KWDB where pid=-1,
        // or engines without pg_backend_pid): check if console is open and probe
        // CockroachDB/KWDB `SHOW TRANSACTION STATUS` (works even inside aborted tx).
        let console = self.console.lock().await;
        let Some(conn) = console.as_ref() else {
            return Ok(T::Idle);
        };
        if let Ok(msgs) = conn.client.simple_query("SHOW TRANSACTION STATUS").await {
            for msg in msgs {
                if let tokio_postgres::SimpleQueryMessage::Row(row) = msg {
                    if let Some(status) = row.get(0) {
                        return Ok(match status.trim().to_ascii_lowercase().as_str() {
                            "notxn" => T::Idle,
                            "open" | "autoretry" | "commitwait" => T::Active,
                            "aborted" => T::Failed,
                            _ => T::Unknown,
                        });
                    }
                }
            }
        }
        Ok(if pid == 0 { T::Idle } else { T::Unknown })
    }
    async fn close_query_session(&self) -> Result<(),DbError> {
        self.console_poisoned.store(true,std::sync::atomic::Ordering::SeqCst);
        if let Some(conn)=self.console.lock().await.take() { let _=conn.client.batch_execute("ROLLBACK").await; }
        if !self.is_query_session {self.pool.close();}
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
        let started_conn = std::time::Instant::now();
        if console.is_none() {
            let conn = tokio::select! {
                _ = cancel.cancelled() => return Err(DbError::Cancelled),
                c = self.connect_console() => c?,
            };
            let pid = fetch_backend_pid(&conn.client, self.catalog).await;
            self.backend_pid.store(pid, std::sync::atomic::Ordering::SeqCst);
            *console = Some(conn);
        }
        let connect_ms = started_conn.elapsed().as_millis() as u64;
        let conn = console.as_ref().expect("console owns its client");
        // Clear any prior notices before this statement starts.
        conn.notices.lock().clear();
        let client = &conn.client;
        let mut cleanup = PgCancelOnDrop { token: client.cancel_token(), tls: self.cancel_tls.clone(), armed: true, poisoned: self.console_poisoned.clone() };
        // In a failed manual transaction, SET would itself fail and block ROLLBACK.
        if !crate::db::pagination::transaction_control(DatabaseType::Postgres, sql) {
            if let Some(namespace) = namespace.filter(|s| !s.trim().is_empty()) {
                if let Err(error) = client.batch_execute(&format!("SET search_path TO {}", quote_ident(DatabaseType::Postgres, namespace))).await {
                    cleanup.armed = false;
                    return Err(pg_query_err(&error));
                }
            }
        }
        if cancel.is_cancelled() { cleanup.armed = false; return Err(DbError::Cancelled); }
        let mut operation = Box::pin(pg_query_on_client_timed(client, sql, max_rows, Some(connect_ms)));
        let result = tokio::select! {
            result = &mut operation => result,
            _ = cancel.cancelled() => {
                pg_interrupt(&cleanup.token, cleanup.tls.as_ref()).await?;
                match tokio::time::timeout(std::time::Duration::from_secs(5), &mut operation).await {
                    Ok(Ok(result)) => Ok(result), // cancel arrived after successful completion
                    Ok(Err(_)) => Err(DbError::Cancelled),
                    Err(_) => Err(DbError::QueryFailed("Cancellation could not be confirmed; query connection was closed".into())),
                }
            }
        };
        drop(operation);
        cleanup.armed = false;
        let captured = std::mem::take(&mut *conn.notices.lock());
        result.map(|mut qr| {
            if !captured.is_empty() {
                qr.messages.extend(captured);
            }
            qr
        })
    }

    async fn copy_in(
        &self,
        copy_sql: &str,
        chunks: Vec<bytes::Bytes>,
        cancel: tokio_util::sync::CancellationToken,
    ) -> Result<u64, DbError> {
        use futures_util::{pin_mut, SinkExt};
        if cancel.is_cancelled() {
            return Err(DbError::Cancelled);
        }
        let client = self
            .pool
            .get()
            .await
            .map_err(map_pool_error)?;
        let sink = client
            .copy_in::<_, bytes::Bytes>(copy_sql)
            .await
            .map_err(|e| pg_query_err(&e))?;
        pin_mut!(sink);
        for chunk in chunks {
            if cancel.is_cancelled() {
                drop(sink);
                return Err(DbError::Cancelled);
            }
            if let Err(e) = sink.send(chunk).await {
                return Err(pg_query_err(&e));
            }
        }
        if cancel.is_cancelled() {
            drop(sink);
            return Err(DbError::Cancelled);
        }
        sink.finish().await.map_err(|e| pg_query_err(&e))
    }

    async fn bulk_import(
        &self,
        req: &crate::db::driver::BulkImportRequest,
        cancel: tokio_util::sync::CancellationToken,
    ) -> Result<u64, DbError> {
        use futures_util::{pin_mut, SinkExt};
        if cancel.is_cancelled() {
            return Err(DbError::Cancelled);
        }
        if req.columns.is_empty() {
            return Err(DbError::QueryFailed("No target columns for bulk import".into()));
        }
        let tbl = crate::db::dialect::qualified_table(
            DatabaseType::Postgres,
            true,
            req.schema.as_deref(),
            &req.table,
        );
        let cols = req
            .columns
            .iter()
            .map(|c| quote_ident(DatabaseType::Postgres, c))
            .collect::<Vec<_>>()
            .join(", ");
        let copy_sql = format!("COPY {tbl} ({cols}) FROM STDIN");
        let chunks = build_pg_copy_text_chunks(&req.rows, req.columns.len(), &req.binary_cells)?;

        let mut client = self
            .pool
            .get()
            .await
            .map_err(map_pool_error)?;
        let tx = client.transaction().await.map_err(|e| pg_query_err(&e))?;
        if let Some(ref ddl) = req.create_table_ddl {
            tx.batch_execute(ddl).await.map_err(|e| pg_query_err(&e))?;
        } else if req.truncate_first {
            let del_sql = format!("DELETE FROM {tbl}");
            tx.execute(del_sql.as_str(), &[])
                .await
                .map_err(|e| pg_query_err(&e))?;
        }
        let copied = if chunks.is_empty() {
            0
        } else {
            let sink = tx
                .copy_in::<_, bytes::Bytes>(&copy_sql)
                .await
                .map_err(|e| pg_query_err(&e))?;
            pin_mut!(sink);
            for chunk in chunks {
                if cancel.is_cancelled() {
                    drop(sink);
                    let _ = tx.rollback().await;
                    return Err(DbError::Cancelled);
                }
                if let Err(e) = sink.send(chunk).await {
                    return Err(pg_query_err(&e));
                }
            }
            if cancel.is_cancelled() {
                drop(sink);
                let _ = tx.rollback().await;
                return Err(DbError::Cancelled);
            }
            sink.finish().await.map_err(|e| pg_query_err(&e))?
        };
        if cancel.is_cancelled() {
            let _ = tx.rollback().await;
            return Err(DbError::Cancelled);
        }
        tx.commit().await.map_err(|e| pg_query_err(&e))?;
        Ok(copied)
    }

    async fn exec_statement_batch(&self, statements: crate::db::driver::StatementBatch) -> Result<u64, DbError> {
        let mut client = self.pool.get().await.map_err(map_pool_error)?;
        // Dropping `tx` without commit() rolls back (tokio_postgres Transaction Drop).
        let tx = client.transaction().await.map_err(|e| pg_query_err(&e))?;
        let mut affected = 0u64;
        for s in statements {
            affected += tx.execute(s?.as_str(), &[]).await.map_err(|e| pg_query_err(&e))?;
        }
        tx.commit().await.map_err(|e| pg_query_err(&e))?;
        Ok(affected)
    }

    async fn exec_checked_dml_batch(
        &self,
        statements: &[crate::db::driver::CheckedStatement],
    ) -> Result<Vec<u64>, DbError> {
        let validated = crate::db::driver::validate_checked_dml_statements(DatabaseType::Postgres, statements)?;
        if validated.is_empty() {
            return Ok(Vec::new());
        }
        let mut client = self.pool.get().await.map_err(map_pool_error)?;
        let tx = client.transaction().await.map_err(|e| pg_query_err(&e))?;
        let mut counts = Vec::with_capacity(validated.len());
        for (idx, (sql, expected)) in validated.iter().enumerate() {
            let affected = tx.execute(sql.as_str(), &[]).await.map_err(|e| pg_query_err(&e))?;
            if let Err(err) = crate::db::driver::check_expected_rows(idx, affected, *expected) {
                let _ = tx.rollback().await;
                return Err(err);
            }
            counts.push(affected);
        }
        tx.commit().await.map_err(|e| pg_query_err(&e))?;
        Ok(counts)
    }

    async fn query_with_default_namespace(&self, sql: &str, max_rows: u32, default_namespace: Option<&str>)
        -> Result<QueryResult, DbError> {
        if self.is_query_session { return self.query_cancellable(sql,max_rows,default_namespace,tokio_util::sync::CancellationToken::new()).await; }
        let Some(schema) = default_namespace.map(str::trim).filter(|s| !s.is_empty()) else {
            return self.query(sql, max_rows).await;
        };
        let client = self.pool.get().await.map_err(map_pool_error)?;
        let set_sql = format!("SET search_path TO {}", quote_ident(DatabaseType::Postgres, schema));
        client.batch_execute(&set_sql).await.map_err(|e| pg_query_err(&e))?;
        let result = pg_query_on_client(&client, sql, max_rows).await;
        let _ = client.batch_execute("RESET search_path").await;
        result
    }
    async fn table_has_row_identity(&self, schema: Option<&str>, table: &str) -> Result<bool, DbError> {
        let Ok(client) = self.pool.get().await else {
            return Ok(false);
        };
        let eff_schema = schema.map(str::trim).filter(|s| !s.is_empty());
        let sql = pg_table_has_row_identity_sql(self.catalog, eff_schema.is_some());
        // ctid is absent on views, CockroachDB/KWDB tables, and not globally unique across
        // partition children. A real user column named __ctid must never be hidden as a locator.
        // Never fail table preview if the catalog probe errors on an exotic PG-wire engine.
        let row = match eff_schema {
            Some(s) => client.query_opt(&sql, &[&s, &table]).await,
            None => client.query_opt(&sql, &[&table]).await,
        };
        Ok(row
            .ok()
            .flatten()
            .and_then(|r| r.try_get::<_, bool>(0).ok())
            .unwrap_or(false))
    }

    // ---- A7: schema / structure / ER introspection ----
    // SQL adapted from dbx crates/dbx-core/src/db/postgres.rs, Apache-2.0

    async fn default_namespace(&self)->Result<Option<String>,DbError> {
        let result=self.query("SELECT current_schema()",1).await?;
        Ok(result.rows.first().and_then(|r|r.first()).and_then(|v|v.as_str()).filter(|s|!s.is_empty()).map(str::to_string))
    }
    async fn list_schemas(&self) -> Result<Vec<String>, DbError> {
        let client = self.pool.get().await.map_err(map_pool_error)?;
        // adapted from dbx list_schemas L1248
        let sql = pg_list_schemas_sql(self.catalog);
        let rows = client.query(&sql, &[]).await.map_err(|e| pg_query_err(&e))?;
        Ok(rows.iter().map(|r| r.get::<_, String>(0)).collect())
    }

    async fn list_tables(&self, schema: &str) -> Result<Vec<TableInfo>, DbError> {
        let client = self.pool.get().await.map_err(map_pool_error)?;
        // adapted from dbx list_tables / postgres_tables_sql L1112
        let sql = pg_list_tables_sql(self.catalog);
        let rows = client.query(&sql, &[&schema]).await.map_err(|e| pg_query_err(&e))?;
        Ok(rows.iter().map(|r| {
            let kind = if r.get::<_, String>(1) == "VIEW" { "view" } else { "table" };
            let est: Option<i64> = r.try_get::<_, Option<i64>>(2).ok().flatten()
                .filter(|&v| v >= 0);
            TableInfo { name: r.get::<_, String>(0), kind: kind.into(), rows_estimate: est }
        }).collect())
    }

    async fn table_structure(&self, schema: &str, table: &str) -> Result<TableStructure, DbError> {
        use crate::db::driver::{ColumnDef, IndexDef, ForeignKeyDef, TriggerDef};
        use std::collections::HashMap;
        let client = self.pool.get().await.map_err(map_pool_error)?;

        // ---- columns ----
        // adapted from dbx POSTGRES_COLUMNS_INFORMATION_SCHEMA_SQL L1321 (broadest compat),
        // with sys_catalog.sys_attribute query for KingbaseES V8R3 Oracle mode.
        let col_sql = pg_columns_sql_for(self.catalog);
        let col_rows = client.query(
            &col_sql,
            &[&schema, &table],
        ).await.map_err(|e| pg_query_err(&e))?;

        let columns: Vec<ColumnDef> = col_rows.iter().map(|r| {
            let is_pk: bool = r.try_get(4).unwrap_or(false);
            let is_fk: bool = r.try_get(5).unwrap_or(false);
            let is_uni: bool = r.try_get(6).unwrap_or(false);
            let key = if is_pk { "PK" } else if is_fk { "FK" } else if is_uni { "UNI" } else { "" };
            ColumnDef {
                name: r.get::<_, String>(0),
                type_name: r.try_get::<_, Option<String>>(1).ok().flatten().unwrap_or_default(),
                nullable: r.try_get::<_, bool>(2).unwrap_or(true),
                default: r.try_get::<_, Option<String>>(3).ok().flatten(),
                key: key.into(),
                comment: r.try_get::<_, Option<String>>(7).ok().flatten().unwrap_or_default(),
            }
        }).collect();

        // ---- indexes (PG 9.2+ / openGauss / Vastbase / CockroachDB / KWDB / Kingbase compat) ----
        let att_sql = pg_table_attnums_sql(self.catalog);
        let attnum_to_name: HashMap<i16, String> = client
            .query(&att_sql, &[&schema, &table])
            .await
            .map_err(|e| pg_query_err(&e))?
            .into_iter()
            .filter_map(|r| {
                let num: i32 = r.try_get(0).ok()?;
                let name: String = r.try_get(1).ok()?;
                i16::try_from(num).ok().map(|n| (n, name))
            })
            .collect();

        let idx_sql = pg_indexes_sql(self.catalog);
        let idx_rows = client
            .query(&idx_sql, &[&schema, &table])
            .await
            .map_err(|e| pg_query_err(&e))?;

        let indexes: Vec<IndexDef> = idx_rows.iter().map(|r| {
            let indkey_raw = r.try_get::<_, Option<String>>(1).ok().flatten().unwrap_or_default();
            let index_def = r.try_get::<_, Option<String>>(5).ok().flatten();
            let cols = resolve_pg_index_columns(&indkey_raw, &attnum_to_name, index_def.as_deref());
            let cols_csv = cols.join(", ");
            let column_defs = crate::db::native_ddl::build_index_column_defs(&cols_csv, &columns);
            let predicate = r.try_get::<_, Option<String>>(4).ok().flatten().filter(|s| !s.trim().is_empty());
            IndexDef {
                name: r.get::<_, String>(0),
                columns: cols_csv,
                unique: r.try_get::<_, bool>(2).unwrap_or(false),
                method: r.try_get::<_, String>(3).unwrap_or_else(|_| "btree".into()),
                column_defs,
                predicate,
            }
        }).collect();

        // ---- foreign keys ----
        let fks: Vec<ForeignKeyDef> = if self.catalog == PgCatalogDialect::SysCatalog {
            let fk_con_sql = pg_table_fk_constraints_sql(self.catalog);
            match client.query(&fk_con_sql, &[&schema, &table]).await {
                Ok(con_rows) if !con_rows.is_empty() => {
                    let er_att_sql = pg_er_attributes_sql(self.catalog);
                    let attr_map: HashMap<(String, i16), String> = client
                        .query(&er_att_sql, &[&schema])
                        .await
                        .unwrap_or_default()
                        .into_iter()
                        .filter_map(|r| {
                            let oid: String = r.try_get(0).ok()?;
                            let num: i32 = r.try_get(1).ok()?;
                            let name: String = r.try_get(2).ok()?;
                            i16::try_from(num).ok().map(|n| ((oid, n), name))
                        })
                        .collect();
                    let mut out = Vec::new();
                    for r in con_rows {
                        let con_name: Option<String> = r.try_get::<_, Option<String>>(0).ok().flatten();
                        let ft_oid: String = r.try_get(1).unwrap_or_default();
                        let pt_oid: String = r.try_get(2).unwrap_or_default();
                        let ref_schema: String = r.try_get(3).unwrap_or_default();
                        let ref_table: String = r.try_get(4).unwrap_or_default();
                        let conkey_raw: String = r.try_get(5).unwrap_or_default();
                        let confkey_raw: String = r.try_get(6).unwrap_or_default();
                        let del_code: String = r.try_get(7).unwrap_or_default();
                        let upd_code: String = r.try_get(8).unwrap_or_default();
                        let fk_keys = parse_pg_attnum_list(&conkey_raw);
                        let pk_keys = parse_pg_attnum_list(&confkey_raw);
                        for (fk_att, pk_att) in fk_keys.into_iter().zip(pk_keys.into_iter()) {
                            if let (Some(col), Some(ref_col)) = (
                                attr_map.get(&(ft_oid.clone(), fk_att)),
                                attr_map.get(&(pt_oid.clone(), pk_att)),
                            ) {
                                out.push(ForeignKeyDef {
                                    column: col.clone(),
                                    references: format!("{ref_schema}.{ref_table}.{ref_col}"),
                                    on_delete: pg_fk_action_code(&del_code).into(),
                                    on_update: pg_fk_action_code(&upd_code).into(),
                                    constraint_name: con_name.clone(),
                                });
                            }
                        }
                    }
                    out
                }
                _ => Vec::new(),
            }
        } else {
            let fk_rows = client.query(pg_fk_sql(), &[&schema, &table])
                .await.map_err(|e| pg_query_err(&e))?;
            fk_rows.iter().map(|r| {
                let ref_schema: String = r.get::<_, String>(1);
                let ref_table: String = r.get::<_, String>(2);
                let ref_col: String = r.get::<_, String>(3);
                ForeignKeyDef {
                    column: r.get::<_, String>(0),
                    references: format!("{}.{}.{}", ref_schema, ref_table, ref_col),
                    on_delete: r.try_get::<_, String>(4).unwrap_or_else(|_| "NO ACTION".into()),
                    on_update: r.try_get::<_, String>(5).unwrap_or_else(|_| "NO ACTION".into()),
                    constraint_name: r.try_get::<_, Option<String>>(6).ok().flatten(),
                }
            }).collect()
        };

        // ---- triggers ----
        let trg_sql = pg_triggers_sql_for(self.catalog);
        let trg_rows = client.query(&trg_sql, &[&schema, &table])
            .await.map_err(|e| pg_query_err(&e))?;
        let triggers: Vec<TriggerDef> = trg_rows.iter().map(|r| TriggerDef {
            name: r.get::<_, String>(0),
            timing: r.try_get::<_, Option<String>>(1).ok().flatten(),
            event: r.try_get::<_, Option<String>>(2).ok().flatten().filter(|s| !s.is_empty()),
        }).collect();

        // ---- table comment ----
        let comment_sql = pg_table_comment_sql_for(self.catalog);
        let comment = client.query_opt(&comment_sql, &[&schema, &table])
            .await
            .ok()
            .flatten()
            .and_then(|r| r.try_get::<_, Option<String>>(0).ok().flatten())
            .unwrap_or_default();

        // ---- constraints (CHECK / UNIQUE / PRIMARY KEY / EXCLUDE) ----
        let con_tbl = self.catalog.table("constraint");
        let cls_tbl = self.catalog.table("class");
        let ns_tbl = self.catalog.table("namespace");
        let get_condef = self.catalog.fn_call("get_constraintdef");
        let con_sql = format!(
            "SELECT con.conname, con.contype::text, {get_condef}(con.oid, true), con.convalidated \
             FROM {con_tbl} con \
             JOIN {cls_tbl} c ON c.oid = con.conrelid \
             JOIN {ns_tbl} n ON n.oid = c.relnamespace \
             WHERE n.nspname = $1 AND c.relname = $2 AND con.contype IN ('c', 'u', 'p', 'x') \
             ORDER BY con.conname"
        );
        let constraints: Vec<crate::db::driver::ConstraintDef> = match client
            .query(&con_sql, &[&schema, &table])
            .await
        {
            Ok(rows) => rows
                .iter()
                .map(|r| {
                    let contype: String = r.try_get(1).unwrap_or_default();
                    let kind = match contype.as_str() {
                        "c" => "CHECK",
                        "u" => "UNIQUE",
                        "p" => "PRIMARY KEY",
                        "x" => "EXCLUDE",
                        other => other,
                    };
                    crate::db::driver::ConstraintDef {
                        name: r.try_get::<_, String>(0).unwrap_or_default(),
                        kind: kind.to_string(),
                        expression: r.try_get::<_, String>(2).unwrap_or_default(),
                        columns: Vec::new(),
                        enforced: r.try_get::<_, bool>(3).ok(),
                    }
                })
                .collect(),
            Err(_) => Vec::new(),
        };

        // ---- partitions (declarative PG 10+ partitioning, gracefully empty on PG 9.2/openGauss/CRDB) ----
        let inh_tbl = self.catalog.table("inherits");
        let get_expr = self.catalog.fn_call("get_expr");
        let total_rel_size = self.catalog.fn_call("total_relation_size");
        let get_partkeydef = self.catalog.fn_call("get_partkeydef");
        let part_sql = format!(
            "SELECT child.relname, \
             {get_expr}(child.relpartbound, child.oid), \
             child.reltuples::bigint, \
             {total_rel_size}(child.oid)::bigint, \
             {get_partkeydef}(parent.oid) \
             FROM {inh_tbl} inh \
             JOIN {cls_tbl} parent ON parent.oid = inh.inhparent \
             JOIN {ns_tbl} pn ON pn.oid = parent.relnamespace \
             JOIN {cls_tbl} child ON child.oid = inh.inhrelid \
             WHERE pn.nspname = $1 AND parent.relname = $2 AND child.relispartition \
             ORDER BY child.relname"
        );
        let partitions: Vec<crate::db::driver::PartitionDef> = match client
            .query(&part_sql, &[&schema, &table])
            .await
        {
            Ok(rows) => rows
                .iter()
                .map(|r| {
                    let partkey: Option<String> = r.try_get::<_, Option<String>>(4).ok().flatten();
                    let strategy = partkey
                        .as_deref()
                        .and_then(|k| k.split('(').next())
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty());
                    crate::db::driver::PartitionDef {
                        name: r.try_get::<_, String>(0).unwrap_or_default(),
                        strategy,
                        expression: r.try_get::<_, Option<String>>(1).ok().flatten().unwrap_or_default(),
                        rows_estimate: r.try_get::<_, Option<i64>>(2).ok().flatten(),
                        size_bytes: r.try_get::<_, Option<i64>>(3).ok().flatten(),
                    }
                })
                .collect(),
            Err(_) => Vec::new(),
        };

        // ---- table options (partition key, reloptions, tablespace; falls back without pg_get_partkeydef on PG 9.2) ----
        let ts_tbl = self.catalog.table("tablespace");
        let opts_sql = format!(
            "SELECT {get_partkeydef}(c.oid), c.reloptions, ts.spcname \
             FROM {cls_tbl} c \
             JOIN {ns_tbl} n ON n.oid = c.relnamespace \
             LEFT JOIN {ts_tbl} ts ON ts.oid = c.reltablespace \
             WHERE n.nspname = $1 AND c.relname = $2"
        );
        let opts_row = match client.query_opt(&opts_sql, &[&schema, &table]).await {
            Ok(r) => r,
            Err(_) => {
                let fallback_opts_sql = format!(
                    "SELECT NULL::text, c.reloptions, ts.spcname \
                     FROM {cls_tbl} c \
                     JOIN {ns_tbl} n ON n.oid = c.relnamespace \
                     LEFT JOIN {ts_tbl} ts ON ts.oid = c.reltablespace \
                     WHERE n.nspname = $1 AND c.relname = $2"
                );
                client.query_opt(&fallback_opts_sql, &[&schema, &table]).await.ok().flatten()
            }
        };
        let options: Option<crate::db::driver::TableOptions> = opts_row.and_then(|r| {
            let partition_by = r.try_get::<_, Option<String>>(0).ok().flatten().filter(|s| !s.is_empty());
            let storage_parameters = r.try_get::<_, Option<Vec<String>>>(1).ok().flatten().unwrap_or_default();
            let tablespace = r.try_get::<_, Option<String>>(2).ok().flatten().filter(|s| !s.is_empty());
            if partition_by.is_some() || !storage_parameters.is_empty() || tablespace.is_some() {
                Some(crate::db::driver::TableOptions {
                    partition_by,
                    storage_parameters,
                    tablespace,
                    ..Default::default()
                })
            } else {
                None
            }
        });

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
        let client = self.pool.get().await.map_err(map_pool_error)?;
        let qtable = crate::db::dialect::qualified_table(DatabaseType::Postgres, true, Some(schema), table);

        let mut body: Vec<String> = Vec::new();
        for col in &st.columns {
            let mut line = format!("  {} {}", crate::db::dialect::quote_ident(DatabaseType::Postgres, &col.name), col.type_name);
            if !col.nullable {
                line.push_str(" NOT NULL");
            }
            if let Some(def) = col.default.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                line.push_str(&format!(" DEFAULT {def}"));
            }
            body.push(line);
        }
        // Native pg_get_constraintdef / sys_get_constraintdef rows for PK/UNIQUE/CHECK/EXCLUDE + FK
        let ddl_con_sql = pg_ddl_constraints_sql(self.catalog);
        if let Ok(con_rows) = client.query(&ddl_con_sql, &[&schema, &table]).await {
            for r in con_rows {
                let cname: String = r.try_get(0).unwrap_or_default();
                let cdef: String = r.try_get(1).unwrap_or_default();
                if !cdef.is_empty() {
                    body.push(format!(
                        "  CONSTRAINT {} {cdef}",
                        crate::db::dialect::quote_ident(DatabaseType::Postgres, &cname)
                    ));
                }
            }
        }

        let mut ddl = format!("CREATE TABLE {qtable} (\n{}\n)", body.join(",\n"));
        if let Some(opts) = &st.options {
            if let Some(part) = opts.partition_by.as_deref().filter(|s| !s.is_empty()) {
                ddl.push_str(&format!(" PARTITION BY {part}"));
            }
            if include_storage {
                if !opts.storage_parameters.is_empty() {
                    ddl.push_str(&format!("\nWITH ({})", opts.storage_parameters.join(", ")));
                }
                if let Some(ts) = opts.tablespace.as_deref().filter(|s| !s.is_empty()) {
                    ddl.push_str(&format!(
                        "\nTABLESPACE {}",
                        crate::db::dialect::quote_ident(DatabaseType::Postgres, ts)
                    ));
                }
            }
        }
        ddl.push(';');

        // Native index definitions (excluding constraint-backed indexes already emitted above)
        let ddl_idx_sql = pg_ddl_indexes_sql(self.catalog);
        if let Ok(idx_rows) = client.query(&ddl_idx_sql, &[&schema, &table]).await {
            for r in idx_rows {
                if let Ok(def) = r.try_get::<_, String>(0) {
                    ddl.push_str(&format!("\n{def};"));
                }
            }
        }

        // Partition child declarations
        for part in &st.partitions {
            let qpart = crate::db::dialect::qualified_table(DatabaseType::Postgres, true, Some(schema), &part.name);
            if !part.expression.is_empty() {
                ddl.push_str(&format!("\nCREATE TABLE {qpart} PARTITION OF {qtable} {};", part.expression));
            }
        }

        // Table & column comments
        if !st.comment.trim().is_empty() {
            ddl.push_str(&format!(
                "\nCOMMENT ON TABLE {qtable} IS {};",
                crate::db::dialect::quote_literal(st.comment.trim())
            ));
        }
        for col in &st.columns {
            if !col.comment.trim().is_empty() {
                ddl.push_str(&format!(
                    "\nCOMMENT ON COLUMN {qtable}.{} IS {};",
                    crate::db::dialect::quote_ident(DatabaseType::Postgres, &col.name),
                    crate::db::dialect::quote_literal(col.comment.trim())
                ));
            }
        }

        Ok(crate::db::driver::NativeDdlResult {
            source: "native".into(),
            ddl,
            warnings: Vec::new(),
            engine_detail: Some(self.catalog.schema().into()),
        })
    }

    async fn list_extended_objects(
        &self,
        schema: &str,
    ) -> Result<crate::db::driver::ExtendedObjects, DbError> {
        let client = self.pool.get().await.map_err(map_pool_error)?;
        let mut ext = crate::db::driver::ExtendedObjects::default();

        let matviews_tbl = self.catalog.table("matviews");
        let mv_sql = format!("SELECT matviewname, ispopulated FROM {matviews_tbl} WHERE schemaname = $1 ORDER BY matviewname");
        if let Ok(rows) = client.query(&mv_sql, &[&schema]).await {
            for r in rows {
                let name: String = r.try_get(0).unwrap_or_default();
                let populated: bool = r.try_get(1).unwrap_or(false);
                ext.materialized_views.push(crate::db::driver::ExtendedObjectItem {
                    name,
                    schema: Some(schema.to_string()),
                    detail: Some(if populated { "populated".into() } else { "unpopulated".into() }),
                    comment: None,
                });
            }
        }

        let seq_tbl = self.catalog.table("sequences");
        let seq_sql = format!("SELECT sequencename, data_type::text FROM {seq_tbl} WHERE schemaname = $1 ORDER BY sequencename");
        if let Ok(rows) = client.query(&seq_sql, &[&schema]).await {
            for r in rows {
                ext.sequences.push(crate::db::driver::ExtendedObjectItem {
                    name: r.try_get(0).unwrap_or_default(),
                    schema: Some(schema.to_string()),
                    detail: r.try_get::<_, Option<String>>(1).ok().flatten(),
                    comment: None,
                });
            }
        }

        let typ_tbl = self.catalog.table("type");
        let ns_tbl = self.catalog.table("namespace");
        let cls_tbl = self.catalog.table("class");
        let typ_sql = format!(
            "SELECT t.typname, CASE t.typtype WHEN 'e' THEN 'ENUM' WHEN 'c' THEN 'COMPOSITE' WHEN 'd' THEN 'DOMAIN' WHEN 'r' THEN 'RANGE' ELSE t.typtype::text END \
             FROM {typ_tbl} t \
             JOIN {ns_tbl} n ON n.oid = t.typnamespace \
             LEFT JOIN {cls_tbl} c ON c.oid = t.typrelid \
             WHERE n.nspname = $1 AND t.typtype IN ('e', 'c', 'd', 'r') \
               AND (c.relkind IS NULL OR c.relkind = 'c') \
             ORDER BY t.typname"
        );
        if let Ok(rows) = client.query(&typ_sql, &[&schema]).await {
            for r in rows {
                ext.custom_types.push(crate::db::driver::ExtendedObjectItem {
                    name: r.try_get(0).unwrap_or_default(),
                    schema: Some(schema.to_string()),
                    detail: r.try_get::<_, Option<String>>(1).ok().flatten(),
                    comment: None,
                });
            }
        }

        let ext_tbl = self.catalog.table("extension");
        let ext_sql = format!(
            "SELECT e.extname, e.extversion \
             FROM {ext_tbl} e \
             JOIN {ns_tbl} n ON n.oid = e.extnamespace \
             WHERE n.nspname = $1 ORDER BY e.extname"
        );
        if let Ok(rows) = client.query(&ext_sql, &[&schema]).await {
            for r in rows {
                ext.extensions.push(crate::db::driver::ExtendedObjectItem {
                    name: r.try_get(0).unwrap_or_default(),
                    schema: Some(schema.to_string()),
                    detail: r.try_get::<_, Option<String>>(1).ok().flatten(),
                    comment: None,
                });
            }
        }

        let rules_tbl = self.catalog.table("rules");
        let rules_sql = format!("SELECT rulename, tablename FROM {rules_tbl} WHERE schemaname = $1 ORDER BY tablename, rulename");
        if let Ok(rows) = client.query(&rules_sql, &[&schema]).await {
            for r in rows {
                ext.rules.push(crate::db::driver::ExtendedObjectItem {
                    name: r.try_get(0).unwrap_or_default(),
                    schema: Some(schema.to_string()),
                    detail: r.try_get::<_, Option<String>>(1).ok().flatten(),
                    comment: None,
                });
            }
        }

        Ok(ext)
    }

    async fn er_relations(&self, schema: &str) -> Result<Vec<ErRelation>, DbError> {
        use std::collections::HashMap;
        let client = self.pool.get().await.map_err(map_pool_error)?;
        // PG 9.2+ compatible FK catalog pairing (no LATERAL / WITH ORDINALITY / cardinality).
        let con_sql = pg_er_constraints_sql(self.catalog);
        let con_rows = client
            .query(&con_sql, &[&schema])
            .await
            .map_err(|e| pg_query_err(&e))?;
        if con_rows.is_empty() {
            return Ok(Vec::new());
        }
        let att_sql = pg_er_attributes_sql(self.catalog);
        let att_rows = client
            .query(&att_sql, &[&schema])
            .await
            .map_err(|e| pg_query_err(&e))?;
        let attr_map: HashMap<(String, i16), String> = att_rows
            .into_iter()
            .filter_map(|r| {
                let oid: String = r.try_get(0).ok()?;
                let num: i32 = r.try_get(1).ok()?;
                let name: String = r.try_get(2).ok()?;
                i16::try_from(num).ok().map(|n| ((oid, n), name))
            })
            .collect();

        let constraints = con_rows
            .into_iter()
            .map(|r| RawPgErConstraint {
                from_oid: r.try_get(0).unwrap_or_default(),
                from_table: r.try_get(1).unwrap_or_default(),
                to_oid: r.try_get(2).unwrap_or_default(),
                to_table: r.try_get(3).unwrap_or_default(),
                from_schema: r.try_get(4).unwrap_or_default(),
                to_schema: r.try_get(5).unwrap_or_default(),
                constraint_id: r.try_get(6).unwrap_or_default(),
                conkey_raw: r.try_get(7).unwrap_or_default(),
                confkey_raw: r.try_get(8).unwrap_or_default(),
            })
            .collect();
        Ok(build_pg_er_relations(constraints, &attr_map))
    }

    async fn list_functions(&self, schema: &str) -> Result<Vec<String>, DbError> {
        let client = self.pool.get().await.map_err(map_pool_error)?;
        // p.prokind 'f' = function, 'p' = procedure (PG 11+); fall back to NOT p.proisagg on PG < 11 / KWDB.
        let primary_sql = pg_list_functions_sql(self.catalog);
        let rows = match client.query(&primary_sql, &[&schema]).await {
            Ok(rows) => rows,
            Err(e)
                if e.code() == Some(&SqlState::UNDEFINED_COLUMN)
                    || is_missing_prokind_error(&format_pg_error(&e)) =>
            {
                let fallback_sql = pg_list_functions_fallback_sql(self.catalog);
                client
                    .query(&fallback_sql, &[&schema])
                    .await
                    .map_err(|err| pg_query_err(&err))?
            }
            Err(e) => return Err(pg_query_err(&e)),
        };
        Ok(rows.iter().map(|r| r.get::<_, String>(0)).collect())
    }

    async fn object_source(&self, schema: &str, name: &str, kind: &str) -> Result<String, DbError> {
        let client = self.pool.get().await.map_err(map_pool_error)?;
        let ns_tbl = self.catalog.table("namespace");
        if kind == "view" {
            // pg_get_viewdef / sys_get_viewdef returns just the SELECT body; prefix a CREATE header.
            let cls_tbl = self.catalog.table("class");
            let get_viewdef = self.catalog.fn_call("get_viewdef");
            let sql = format!(
                "SELECT {get_viewdef}(c.oid, 0) \
                 FROM {cls_tbl} c \
                 JOIN {ns_tbl} n ON n.oid = c.relnamespace \
                 WHERE n.nspname = $1 AND c.relname = $2 AND c.relkind IN ('v','m') \
                 ORDER BY c.oid LIMIT 1"
            );
            let rows = client.query(&sql, &[&schema, &name]).await.map_err(|e| pg_query_err(&e))?;
            match rows.first() {
                Some(r) => {
                    let body: String = r.try_get::<_, Option<String>>(0).ok().flatten().unwrap_or_default();
                    if body.is_empty() {
                        Ok(String::new())
                    } else {
                        Ok(format!("CREATE OR REPLACE VIEW {}.{} AS\n{}", schema, name, body))
                    }
                }
                None => Ok(String::new()),
            }
        } else {
            // function/procedure: pg_get_functiondef / sys_get_functiondef returns the full CREATE text.
            let proc_tbl = self.catalog.table("proc");
            let get_funcdef = self.catalog.fn_call("get_functiondef");
            let sql = format!(
                "SELECT {get_funcdef}(p.oid) \
                 FROM {proc_tbl} p \
                 JOIN {ns_tbl} n ON n.oid = p.pronamespace \
                 WHERE n.nspname = $1 AND p.proname = $2 \
                 ORDER BY p.oid LIMIT 1"
            );
            let rows = client.query(&sql, &[&schema, &name]).await.map_err(|e| pg_query_err(&e))?;
            match rows.first() {
                Some(r) => Ok(r.try_get::<_, Option<String>>(0).ok().flatten().unwrap_or_default()),
                None => Ok(String::new()),
            }
        }
    }
}
