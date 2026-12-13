use async_trait::async_trait;
use futures_util::{stream, StreamExt};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use crate::db::{DbError, DatabaseType, result::QueryResult, capabilities::Capabilities};

fn default_save_password() -> bool {
    true
}

#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConnectArgs {
    pub db_type: DatabaseType,
    pub host: String,
    pub port: u16,
    pub user: String,
    pub database: Option<String>,
    /// 协议族内变体（如 "cockroachdb"/"tidb"/"oceanbase-oracle"），照搬 dbx driver_profile。
    pub driver_profile: Option<String>,
    /// 高级连接参数：URL 查询串形式的 key=value（如
    /// "authSource=admin&directConnection=true"），由各驱动按其连接 URL 语义拼接。
    /// 非敏感，可入连接档案。
    #[serde(default)]
    pub options: Option<String>,
    /// 密码；仅内存，不落盘、不回前端。
    pub secret: Option<String>,
    /// 是否启用 SSL/TLS。默认 false（保留无 TLS 路径）。照搬 dbx connection.rs `ssl`。
    #[serde(default)]
    pub ssl: bool,
    /// SSL 模式细化（如 "require"/"prefer"/"verify-ca"/"verify-full"/"disable"）。
    /// 缺省时 ssl=true 视为 "require"。各驱动按其协议语义映射。
    #[serde(default)]
    pub ssl_mode: Option<String>,
    /// 自定义 CA 证书的 PEM 文件路径（用于校验自签名/私有 CA 颁发的服务器证书）。
    /// 非敏感，可入连接档案。照搬 dbx connection.rs `ca_cert_path`。
    #[serde(default)]
    pub ca_cert_path: Option<String>,
    /// 客户端证书 PEM 路径（mTLS，仅 Desktop 允许本机路径；Web Server 强制拒绝）。
    #[serde(default)]
    pub client_cert_path: Option<String>,
    /// 客户端私钥 PEM 路径（mTLS，仅 Desktop 允许本机路径；Web Server 强制拒绝）。
    #[serde(default)]
    pub client_key_path: Option<String>,
    /// 是否校验服务器证书。None/Some(true)=校验（默认）；Some(false)=接受无效证书
    /// （自签/过期/主机名不符），用于内网/测试环境。
    #[serde(default)]
    pub ssl_reject_unauthorized: Option<bool>,
    /// 可选传输层配置（SSH 隧道 / SOCKS5 / HTTP CONNECT）。内部凭据仅内存、Debug 全脱敏。
    #[serde(default)]
    pub transport: Option<crate::db::transport::DbTransportConfig>,
    /// 内部逻辑字段：隧道将 `host` 重写为 `127.0.0.1` 前保留原始目标主机名，
    /// 供 `verify-full` TLS SNI 与证书主机名校验使用。
    #[serde(default)]
    pub tls_server_name: Option<String>,
    /// 默认只读保护开关：开启后结构性拦截所有写操作直至显式限时解锁。
    #[serde(default)]
    pub read_only: bool,
    /// 生产环境标记（展示 PROD 徽标与可选防呆水印）。
    #[serde(default)]
    pub is_production: bool,
    /// 生产数据库白名单（命中该库名时强制只读保护）。
    #[serde(default)]
    pub production_databases: Vec<String>,
    /// 是否允许保存密码（false 时前端每次连接与解锁都必询密码、不写 Keychain）。
    #[serde(default = "default_save_password")]
    pub save_password: bool,
    /// 连接建立超时（秒）。
    #[serde(default)]
    pub connect_timeout_secs: Option<u64>,
    /// 默认只读查询超时（秒，仅透传给 supports_query_cancel()==true 的引擎）。
    #[serde(default)]
    pub query_timeout_secs: Option<u64>,
    /// 默认写操作超时（秒，超时返回 WriteTimeoutUnknownOutcome）。
    #[serde(default)]
    pub write_timeout_secs: Option<u64>,
    /// 手动事务超时（秒，默认 300s，不受 ping 刷新，超时自动 ROLLBACK）。
    #[serde(default)]
    pub manual_transaction_timeout_secs: Option<u64>,
    /// 空闲自动断连时间（秒，排除存在活跃查询会话/执行中的连接）。
    #[serde(default)]
    pub idle_disconnect_secs: Option<u64>,
    /// 连接保活探测周期（秒，经 EventSink 推送 db://connection-liveness）。
    #[serde(default)]
    pub keepalive_interval_secs: Option<u64>,
    /// 连接建立后自动执行的初始化 SQL 脚本。
    #[serde(default)]
    pub init_script: Option<String>,
    /// 连接级可见数据库/Schema 白名单正则。
    #[serde(default)]
    pub visible_database_patterns: Vec<String>,
    /// 自定义 JDBC URL（仅 Desktop 允许；Web Server 强制拒绝）。
    #[serde(default)]
    pub custom_jdbc_url: Option<String>,
    /// 自定义 JDBC 驱动类名（如 org.h2.Driver）。
    #[serde(default)]
    pub custom_jdbc_class: Option<String>,
    /// 自定义 JDBC 驱动 JAR 路径列表（仅 Desktop 允许；Web Server 强制拒绝）。
    #[serde(default)]
    pub custom_jdbc_jars: Vec<String>,
    /// 内部标记：仅由 Web Server 设置，禁止外部反序列化伪造。
    /// 为 true 时 DuckDB 强制执行 `SET enable_external_access = false`。
    #[serde(skip)]
    pub web_sandbox: bool,
}

impl Default for ConnectArgs {
    fn default() -> Self {
        Self {
            db_type: DatabaseType::Postgres,
            host: String::new(),
            port: 0,
            user: String::new(),
            database: None,
            driver_profile: None,
            options: None,
            secret: None,
            ssl: false,
            ssl_mode: None,
            ca_cert_path: None,
            client_cert_path: None,
            client_key_path: None,
            ssl_reject_unauthorized: None,
            transport: None,
            tls_server_name: None,
            read_only: false,
            is_production: false,
            production_databases: Vec::new(),
            save_password: true,
            connect_timeout_secs: None,
            query_timeout_secs: None,
            write_timeout_secs: None,
            manual_transaction_timeout_secs: None,
            idle_disconnect_secs: None,
            keepalive_interval_secs: None,
            init_script: None,
            visible_database_patterns: Vec::new(),
            custom_jdbc_url: None,
            custom_jdbc_class: None,
            custom_jdbc_jars: Vec::new(),
            web_sandbox: false,
        }
    }
}

impl ConnectArgs {
    /// True if either mTLS client certificate or client key path was specified.
    pub fn has_client_mtls(&self) -> bool {
        self.client_cert_path
            .as_deref()
            .map(str::trim)
            .is_some_and(|s| !s.is_empty())
            || self
                .client_key_path
                .as_deref()
                .map(str::trim)
                .is_some_and(|s| !s.is_empty())
    }

    /// Returns `Ok(Some((cert_path, key_path)))` when both mTLS paths are set, `Ok(None)` when
    /// neither is set, or `Err` if only one half of the pair was provided.
    pub fn client_mtls_paths(&self) -> Result<Option<(&str, &str)>, DbError> {
        let cert = self.client_cert_path.as_deref().map(str::trim).filter(|s| !s.is_empty());
        let key = self.client_key_path.as_deref().map(str::trim).filter(|s| !s.is_empty());
        match (cert, key) {
            (Some(c), Some(k)) => Ok(Some((c, k))),
            (None, None) => Ok(None),
            _ => Err(DbError::ConnectFailed(
                "mTLS requires both clientCertPath and clientKeyPath".into(),
            )),
        }
    }
}

fn percent_decode_option(raw: &str) -> Result<String, DbError> {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'%' {
            if i + 2 >= bytes.len() {
                return Err(DbError::Unsupported(
                    "Malformed percent-encoding in connection options".into(),
                ));
            }
            let hi = (bytes[i + 1] as char).to_digit(16);
            let lo = (bytes[i + 2] as char).to_digit(16);
            match (hi, lo) {
                (Some(h), Some(l)) => {
                    let decoded = ((h << 4) | l) as u8;
                    if decoded == 0 || decoded == b'\r' || decoded == b'\n' {
                        return Err(DbError::Unsupported(
                            "Control characters are not allowed in connection options".into(),
                        ));
                    }
                    out.push(decoded);
                    i += 3;
                }
                _ => {
                    return Err(DbError::Unsupported(
                        "Malformed percent-encoding in connection options".into(),
                    ));
                }
            }
        } else {
            if b == 0 || b == b'\r' || b == b'\n' {
                return Err(DbError::Unsupported(
                    "Control characters are not allowed in connection options".into(),
                ));
            }
            out.push(b);
            i += 1;
        }
    }
    String::from_utf8(out)
        .map_err(|_| DbError::Unsupported("Invalid UTF-8 in connection options".into()))
}

/// Web sandbox guard for `ConnectArgs.options`: rejects host filesystem paths, TLS file keys,
/// local sockets, local_infile, init commands, and dangerous driver/JDBC parameters.
pub fn validate_web_sandbox_options(options: Option<&str>) -> Result<(), DbError> {
    let Some(raw) = options.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(());
    };
    if raw.contains('\0') || raw.contains('\r') || raw.contains('\n') {
        return Err(DbError::Unsupported(
            "Control characters are not allowed in connection options".into(),
        ));
    }
    const FORBIDDEN_NORMALIZED_KEYS: &[&str] = &[
        "tlscafile",
        "tlscertificatekeyfile",
        "tlscertificatefile",
        "tlscrlfile",
        "tlscapem",
        "tlscertificatekeyfilepassword",
        "sslca",
        "sslcert",
        "sslkey",
        "sslrootcert",
        "sslcrl",
        "sslcrldir",
        "sslcapath",
        "sslcafile",
        "sslcertfile",
        "sslkeyfile",
        "sslfactory",
        "sslfactoryarg",
        "sslpasswordcallback",
        "socket",
        "unixsocket",
        "localinfile",
        "allowloadlocalinfile",
        "allowurlinlocalinfile",
        "initcommand",
        "init",
        "runscript",
        "script",
        "socketfactory",
        "autodeserialize",
        "queryinterceptors",
        "statementinterceptors",
        "clientcertificatekeystoreurl",
        "trustcertificatekeystoreurl",
        "keystore",
        "truststore",
        "servicefile",
        "passfile",
        "pgpassfile",
        "loggerfile",
        "tracefile",
        "logfile",
        "loadextension",
        "allowunsignedextensions",
        "externalaccess",
    ];
    const FORBIDDEN_KEY_SUBSTRINGS: &[&str] = &[
        "keystore",
        "truststore",
        "keytab",
        "krb5",
        "kerberosconfig",
        "kerberoscredentialcache",
        "walletlocation",
        "tnsadmin",
        "privatekeyfile",
        "oauthpvtkey",
        "sqlhfile",
        "tracedirectory",
        "logpath",
        "configfile",
        "socketfactory",
        "sslfactory",
        "serverrsapublickeyfile",
        "authenticationplugin",
        "autodeserialize",
        "queryinterceptors",
        "statementinterceptors",
        "allowloadlocalinfile",
        "allowurlinlocalinfile",
        "loadextension",
    ];
    let body = raw.trim_start_matches(['?', '&', ';', ':']);
    for part in body.split(['&', ';']) {
        let trimmed = part.trim();
        if trimmed.is_empty() {
            continue;
        }
        let (raw_k, raw_v) = trimmed.split_once('=').unwrap_or((trimmed, ""));
        let decoded_k = percent_decode_option(raw_k)?;
        let decoded_v = percent_decode_option(raw_v)?;
        let trimmed_k = decoded_k.trim();
        if trimmed_k.contains(':') {
            return Err(DbError::Unsupported(format!(
                "Invalid ':' in connection option '{}' is disabled in web server mode",
                trimmed_k
            )));
        }
        let lower_k = trimmed_k.to_ascii_lowercase();
        let norm_k: String = lower_k
            .chars()
            .filter(|c| *c != '_' && *c != '-' && *c != '.' && !c.is_whitespace())
            .collect();
        if FORBIDDEN_NORMALIZED_KEYS.contains(&norm_k.as_str())
            || FORBIDDEN_KEY_SUBSTRINGS
                .iter()
                .any(|needle| norm_k.contains(needle))
        {
            return Err(DbError::Unsupported(format!(
                "Connection option '{}' is disabled in web server mode",
                trimmed_k
            )));
        }
        // Reject percent-decoded parameter/RCE smuggling inside option values.
        let lower_v = decoded_v.to_ascii_lowercase();
        if lower_v.contains("init=")
            || lower_v.contains("runscript")
            || lower_v.contains("jndi:")
            || lower_v.contains("ldap:")
            || lower_v.contains("rmi:")
            || lower_v.contains("file:")
            || lower_v.contains("socketfactory")
            || lower_v.contains("autodeserialize")
            || lower_v.contains("queryinterceptors")
            || lower_v.contains("statementinterceptors")
            || lower_v.contains("allowloadlocalinfile")
        {
            return Err(DbError::Unsupported(format!(
                "Unsafe value in connection option '{}' is disabled in web server mode",
                decoded_k.trim()
            )));
        }
        if norm_k == "authmechanismproperties" {
            let lv = decoded_v.to_ascii_lowercase();
            let has_drive = decoded_v.as_bytes().windows(2).any(|w| {
                w[0].is_ascii_alphabetic() && w[1] == b':'
            });
            if decoded_v.contains('/')
                || decoded_v.contains('\\')
                || decoded_v.contains("..")
                || lv.contains("file:")
                || lv.contains("keytab")
                || lv.contains("path")
                || has_drive
            {
                return Err(DbError::Unsupported(
                    "Host filesystem paths in authMechanismProperties are disabled in web server mode"
                        .into(),
                ));
            }
        }
    }
    Ok(())
}

/// Web sandbox guard for JDBC connections: blocks custom JDBC URLs/JARs, blocks embedded/local
/// profiles (`h2`, `access`, `ucanaccess`, `sqlite`, `duckdb`, `derby`, `hsqldb`, etc.), and
/// blocks URL parameter injection in `host` / `database` for allowed remote JDBC profiles.
pub fn validate_web_sandbox_jdbc(args: &ConnectArgs) -> Result<(), DbError> {
    if !args.custom_jdbc_jars.is_empty()
        || args.custom_jdbc_url.as_deref().map(str::trim).is_some_and(|s| !s.is_empty())
        || args.custom_jdbc_class.as_deref().map(str::trim).is_some_and(|s| !s.is_empty())
        || args
            .driver_profile
            .as_deref()
            .is_some_and(|p| p.trim().eq_ignore_ascii_case("custom_jdbc"))
    {
        return Err(DbError::Unsupported(
            "Custom JDBC URLs and server JAR paths are disabled in web server mode".into(),
        ));
    }
    if args.db_type != DatabaseType::Jdbc {
        return Ok(());
    }
    let profile = args
        .driver_profile
        .as_deref()
        .map(str::trim)
        .unwrap_or("");
    let lower_profile = profile.to_ascii_lowercase();
    const FORBIDDEN_JDBC_PROFILES: &[&str] = &[
        "",
        "h2",
        "access",
        "ucanaccess",
        "sqlite",
        "duckdb",
        "derby",
        "hsqldb",
        "hsql",
        "custom_jdbc",
    ];
    if FORBIDDEN_JDBC_PROFILES.contains(&lower_profile.as_str())
        || lower_profile.contains(':')
        || lower_profile.contains('/')
        || lower_profile.contains('\\')
    {
        return Err(DbError::Unsupported(format!(
            "Embedded or local JDBC profile '{}' is disabled in web server mode",
            if profile.is_empty() { "<empty>" } else { profile }
        )));
    }
    let check_jdbc_field = |label: &str, val: &str, forbid_slash: bool| -> Result<(), DbError> {
        let lower = val.to_ascii_lowercase();
        let bad_char = val.contains(';')
            || val.contains('?')
            || val.contains('&')
            || val.contains('\0')
            || val.contains('\r')
            || val.contains('\n')
            || val.contains("..")
            || val.contains("//")
            || (forbid_slash && (val.contains('/') || val.contains('\\') || val.chars().any(char::is_whitespace)));
        let bad_token = lower.contains("init=")
            || lower.contains("runscript")
            || lower.contains("file:")
            || lower.contains("jndi:")
            || lower.contains("ldap:")
            || lower.contains("rmi:")
            || lower.contains("socketfactory")
            || lower.contains("allowloadlocalinfile")
            || lower.contains("autodeserialize")
            || lower.contains("queryinterceptors")
            || lower.contains("statementinterceptors");
        if bad_char || bad_token {
            return Err(DbError::Unsupported(format!(
                "Unsafe JDBC parameter injection in '{label}' is blocked in web server mode"
            )));
        }
        Ok(())
    };
    check_jdbc_field("host", &args.host, true)?;
    if let Some(db) = args.database.as_deref() {
        check_jdbc_field("database", db, false)?;
    }
    Ok(())
}

// Hand-written Debug that redacts secrets (mirrors ssh/conn.rs ConnectArgs),
// so a password or client key can never leak via {:?} / trace / panic payloads.
impl std::fmt::Debug for ConnectArgs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConnectArgs")
            .field("db_type", &self.db_type)
            .field("host", &self.host)
            .field("port", &self.port)
            .field("user", &self.user)
            .field("database", &self.database)
            .field("driver_profile", &self.driver_profile)
            .field("options", &self.options)
            .field("secret", &self.secret.as_ref().map(|_| "<redacted>"))
            .field("ssl", &self.ssl)
            .field("ssl_mode", &self.ssl_mode)
            .field("ca_cert_path", &self.ca_cert_path)
            .field("client_cert_path", &self.client_cert_path)
            .field("client_key_path", &self.client_key_path.as_ref().map(|_| "<redacted>"))
            .field("ssl_reject_unauthorized", &self.ssl_reject_unauthorized)
            .field("transport", &self.transport)
            .field("tls_server_name", &self.tls_server_name)
            .field("read_only", &self.read_only)
            .field("is_production", &self.is_production)
            .field("production_databases", &self.production_databases)
            .field("save_password", &self.save_password)
            .field("connect_timeout_secs", &self.connect_timeout_secs)
            .field("query_timeout_secs", &self.query_timeout_secs)
            .field("write_timeout_secs", &self.write_timeout_secs)
            .field("manual_transaction_timeout_secs", &self.manual_transaction_timeout_secs)
            .field("idle_disconnect_secs", &self.idle_disconnect_secs)
            .field("keepalive_interval_secs", &self.keepalive_interval_secs)
            .field("init_script", &self.init_script.as_ref().map(|s| format!("<{} bytes>", s.len())))
            .field("visible_database_patterns", &self.visible_database_patterns)
            .field("custom_jdbc_url", &self.custom_jdbc_url.as_ref().map(|_| "<custom_jdbc_url>"))
            .field("custom_jdbc_class", &self.custom_jdbc_class)
            .field("custom_jdbc_jars", &self.custom_jdbc_jars)
            .field("web_sandbox", &self.web_sandbox)
            .finish()
    }
}

/// schema 浏览：一张表的轻量信息。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TableInfo {
    pub name: String,
    pub kind: String, // "table" | "view"
    pub rows_estimate: Option<i64>,
}

/// KV 引擎(Redis)的 key 元信息:替代"表结构"展示。`types` 为采样得到的
/// 键类型分布(string/hash/list/set/zset/stream…),`total_keys` 为 DBSIZE。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct KeyspaceInfo {
    pub total_keys: u64,
    /// 实际采样统计的键数(可能小于 total_keys —— 大库只采样前若干个)。
    pub sampled: u64,
    pub types: Vec<KeyspaceType>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct KeyspaceType {
    pub name: String,
    pub count: u64,
}

/// 表结构：一列。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ColumnDef {
    pub name: String,
    pub type_name: String,
    pub nullable: bool,
    pub default: Option<String>,
    pub key: String, // "PK" | "FK" | "UNI" | ""
    pub comment: String,
}

/// Structured column item inside an index (used by WU-09 metadata and WU-12 unique-key checks).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "camelCase")]
pub struct IndexColumnDef {
    pub name: String,
    #[serde(default)]
    pub order: Option<String>, // "ASC" | "DESC"
    #[serde(default)]
    pub nullable: Option<bool>,
    #[serde(default)]
    pub expression: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct IndexDef {
    pub name: String,
    pub columns: String,
    pub unique: bool,
    pub method: String,
    #[serde(default)]
    pub column_defs: Vec<IndexColumnDef>,
    /// Optional partial-index filter predicate (`WHERE ...`). Present => partial index (unsafe as full unique row key).
    #[serde(default)]
    pub predicate: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "camelCase")]
pub struct ConstraintDef {
    pub name: String,
    /// "CHECK" | "UNIQUE" | "PRIMARY KEY" | "EXCLUDE" | "DEFAULT" | ...
    pub kind: String,
    pub expression: String,
    #[serde(default)]
    pub columns: Vec<String>,
    #[serde(default)]
    pub enforced: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "camelCase")]
pub struct PartitionDef {
    pub name: String,
    #[serde(default)]
    pub strategy: Option<String>,
    pub expression: String,
    #[serde(default)]
    pub rows_estimate: Option<i64>,
    #[serde(default)]
    pub size_bytes: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "camelCase")]
pub struct TableOptions {
    #[serde(default)]
    pub engine: Option<String>,
    #[serde(default)]
    pub charset: Option<String>,
    #[serde(default)]
    pub collation: Option<String>,
    #[serde(default)]
    pub tablespace: Option<String>,
    #[serde(default)]
    pub auto_increment: Option<String>,
    #[serde(default)]
    pub partition_by: Option<String>,
    #[serde(default)]
    pub storage_parameters: Vec<String>,
}

/// Native vs reconstructed table DDL introspection result.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct NativeDdlResult {
    /// "native" | "reconstructed"
    pub source: String,
    pub ddl: String,
    #[serde(default)]
    pub warnings: Vec<String>,
    #[serde(default)]
    pub engine_detail: Option<String>,
}

/// One extended schema object (materialized view, sequence, custom type, extension, rule, event, synonym).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "camelCase")]
pub struct ExtendedObjectItem {
    pub name: String,
    #[serde(default)]
    pub schema: Option<String>,
    #[serde(default)]
    pub detail: Option<String>,
    #[serde(default)]
    pub comment: Option<String>,
}

/// Extended schema objects beyond base tables/views/functions.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "camelCase")]
pub struct ExtendedObjects {
    #[serde(default)]
    pub materialized_views: Vec<ExtendedObjectItem>,
    #[serde(default)]
    pub sequences: Vec<ExtendedObjectItem>,
    #[serde(default)]
    pub custom_types: Vec<ExtendedObjectItem>,
    #[serde(default)]
    pub extensions: Vec<ExtendedObjectItem>,
    #[serde(default)]
    pub rules: Vec<ExtendedObjectItem>,
    #[serde(default)]
    pub events: Vec<ExtendedObjectItem>,
    #[serde(default)]
    pub synonyms: Vec<ExtendedObjectItem>,
}

/// Directional dependency entry between database objects.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ObjectDependency {
    /// "depends_on" | "referenced_by"
    pub direction: String,
    pub schema: String,
    pub name: String,
    pub object_type: String,
    #[serde(default)]
    pub detail: Option<String>,
}

/// Table storage & row statistics summary.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "camelCase")]
pub struct TableStats {
    pub schema: String,
    pub table: String,
    #[serde(default)]
    pub row_count_estimate: Option<i64>,
    #[serde(default)]
    pub table_size_bytes: Option<i64>,
    #[serde(default)]
    pub index_size_bytes: Option<i64>,
    #[serde(default)]
    pub total_size_bytes: Option<i64>,
    #[serde(default)]
    pub engine: Option<String>,
    #[serde(default)]
    pub comment: Option<String>,
    #[serde(default)]
    pub extra: Vec<(String, String)>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ForeignKeyDef {
    pub column: String,
    pub references: String, // "schema.table.col"
    pub on_delete: String,
    pub on_update: String,
    /// 约束名（DROP FOREIGN KEY / DROP CONSTRAINT 所需）。SQLite/rqlite 等无命名约束的
    /// 引擎留 None；前端据此决定是否提供「删除外键」入口。
    pub constraint_name: Option<String>,
}

/// 表上的一个触发器（结构内省）。`timing`/`event` 仅用于展示，可空（部分引擎/查询取不到）。
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TriggerDef {
    pub name: String,
    pub timing: Option<String>, // BEFORE | AFTER | INSTEAD OF
    pub event: Option<String>,  // INSERT | UPDATE | DELETE（可为组合串）
}

#[derive(Debug, Clone, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct TableStructure {
    pub comment: String,
    pub columns: Vec<ColumnDef>,
    pub indexes: Vec<IndexDef>,
    pub fks: Vec<ForeignKeyDef>,
    /// 该表的触发器列表。不支持触发器的引擎留空。
    pub triggers: Vec<TriggerDef>,
    #[serde(default)]
    pub constraints: Vec<ConstraintDef>,
    #[serde(default)]
    pub partitions: Vec<PartitionDef>,
    #[serde(default)]
    pub options: Option<TableOptions>,
}

/// ER 关系（表布局坐标由前端算，后端只给关系）。
#[derive(Debug, Clone, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct ErRelation {
    pub from: String,
    pub from_col: String,
    pub to: String,
    pub to_col: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub from_schema: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub to_schema: Option<String>,
    /// Provider identity, scoped to the source namespace/table (not necessarily a DDL name).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub constraint_id: Option<String>,
    /// One-based pair order and total width. Missing identity must not become a guessed JOIN.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ordinal: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub column_count: Option<u32>,
}
impl ErRelation {
    /// Complete providers read every pair in a constraint before calling this. Invalid or
    /// unnamed groups remain visible as relations but are not advertised as complete JOINs.
    pub(crate) fn complete_groups(mut rows: Vec<Self>) -> Vec<Self> {
        let mut groups = std::collections::BTreeMap::<(String, String, String), Vec<usize>>::new();
        for (index, row) in rows.iter().enumerate() {
            if let (Some(schema), Some(id)) = (&row.from_schema, &row.constraint_id) {
                if !id.is_empty() { groups.entry((schema.clone(), row.from.clone(), id.clone())).or_default().push(index); }
            }
        }
        for indices in groups.values() {
            let first = &rows[indices[0]];
            let n = indices.len() as u32;
            let mut ordinals: Vec<_> = indices.iter().filter_map(|&i| rows[i].ordinal).collect();
            ordinals.sort_unstable();
            let complete = ordinals == (1..=n).collect::<Vec<_>>() && indices.iter().all(|&i| {
                let r = &rows[i];
                !r.from_col.is_empty() && !r.to_col.is_empty() && r.to_schema.is_some()
                    && r.to_schema == first.to_schema && r.to == first.to
                    && r.column_count.is_none_or(|expected| expected == n)
            });
            for &index in indices { rows[index].column_count = complete.then_some(n); }
        }
        rows.sort_by(|a, b| (&a.from_schema, &a.from, &a.constraint_id, a.ordinal).cmp(&(&b.from_schema, &b.from, &b.constraint_id, b.ordinal)));
        rows
    }
}

/// 前端传来的单行编辑请求。
#[derive(Debug, Clone, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct EditRequest {
    pub schema: Option<String>,
    pub table: String,
    pub kind: String, // "update" | "insert" | "delete"
    pub pk: Vec<(String, serde_json::Value)>,
    pub cells: Vec<(String, serde_json::Value)>,
    #[serde(default)]
    pub binary_columns: Vec<String>,
    /// None is a legacy request; Some(empty) explicitly identifies text/numeric keys.
    #[serde(default)]
    pub binary_pk_columns: Option<Vec<String>>,
    /// Original cell values captured before editing, used to construct optimistic-locking
    /// WHERE predicates (NULL / float / BLOB safe) verified before transaction COMMIT.
    #[serde(default)]
    pub original_cells: Vec<(String, serde_json::Value)>,
    /// Column names in `original_cells` whose values are binary (0x-hex).
    #[serde(default)]
    pub binary_original_columns: Vec<String>,
}

/// One DML statement with an optional exact affected-row expectation asserted BEFORE `COMMIT`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckedStatement {
    pub sql: String,
    pub expected_rows: Option<u64>,
}

pub(crate) fn validate_checked_dml_statements(
    db: DatabaseType,
    statements: &[CheckedStatement],
) -> Result<Vec<(String, Option<u64>)>, DbError> {
    statements
        .iter()
        .map(|s| {
            Ok((
                crate::db::pagination::batch_statement(db, &s.sql)?,
                s.expected_rows,
            ))
        })
        .collect()
}

pub(crate) fn check_expected_rows(
    row_index: usize,
    affected: u64,
    expected: Option<u64>,
) -> Result<(), DbError> {
    if let Some(exp) = expected {
        if affected != exp {
            let detail = if affected == 0 {
                format!(
                    "concurrent modification or deletion detected (expected {exp} affected row(s), got 0)"
                )
            } else {
                format!(
                    "key matched {affected} rows (expected {exp}); rolled back to prevent unintended multi-row modification"
                )
            };
            return Err(DbError::ConcurrencyConflict { row_index, detail });
        }
    }
    Ok(())
}

/// A lazy, fallible statement source. Allows disk-spooled transfers to hold one physical
/// transaction without buffering the full dataset or fetching source rows under a target lock.
pub type StatementBatch = Box<dyn Iterator<Item = Result<String, DbError>> + Send>;

/// Engine-native bulk row import payload (e.g. PostgreSQL `COPY ... FROM STDIN`).
#[derive(Debug, Clone)]
pub struct BulkImportRequest {
    pub schema: Option<String>,
    pub table: String,
    pub columns: Vec<String>,
    pub truncate_first: bool,
    pub create_table_ddl: Option<String>,
    pub rows: Vec<Vec<serde_json::Value>>,
    pub binary_cells: Vec<[usize; 2]>,
}

/// 所有引擎统一抽象。把 dbx 各模块自由函数的函数体搬进这些方法。
#[async_trait]
pub trait Driver: Send + Sync {
    fn db_type(&self) -> DatabaseType;
    fn driver_profile(&self) -> Option<&str> { None }
    /// Whether this driver qualifies table names with a schema/namespace prefix (`schema.table`).
    /// Defaults to `true` (MySQL still qualifies `db`.`table`); schemaless JDBC engines
    /// (`firebird`, `access`) return `false`.
    fn has_schemas(&self) -> bool {
        !(self.db_type() == DatabaseType::Jdbc
            && crate::db::drivers::jdbc_config::is_schemaless_profile(self.driver_profile()))
    }
    fn capabilities(&self) -> Capabilities {
        crate::db::capabilities::capabilities_for(self.db_type())
    }
    /// 测连：成功返回服务器版本串。
    async fn test(&self) -> Result<String, DbError>;
    /// 执行任意 SQL（读+写）。max_rows 触达即 truncated。
    async fn query(&self, sql: &str, max_rows: u32) -> Result<QueryResult, DbError>;
    /// Engine transaction support does not imply every table is transactional
    /// (notably MySQL MyISAM/Aria). Atomic high-level writes check their targets.
    async fn ensure_atomic_table(&self, _schema: Option<&str>, _table: &str) -> Result<(), DbError> { Ok(()) }
    fn close(&self) {}
    /// Separate physical session on the SAME database, never a shared transaction handle.
    async fn fork_query_session(&self) -> Result<Arc<dyn Driver>,DbError> {
        Err(DbError::Unsupported("Independent query sessions are unavailable for this engine".into()))
    }
    async fn transaction_state(&self) -> Result<crate::db::query_session::TransactionState,DbError> {
        Ok(crate::db::query_session::TransactionState::Unknown)
    }
    /// Called after active executions are cancelled; always release the physical session.
    async fn close_query_session(&self) -> Result<(),DbError> { self.close(); Ok(()) }
    async fn transaction_command(&self, action: crate::db::query_session::TransactionAction,
        cancel: tokio_util::sync::CancellationToken) -> Result<(),DbError> {
        use crate::db::query_session::TransactionAction as A;
        if !self.capabilities().transactions {return Err(DbError::Unsupported("Transactions unavailable".into()));}
        let sql=match action {
            A::Begin if self.db_type()==DatabaseType::Sqlserver=>"BEGIN TRANSACTION",
            A::Begin=>"BEGIN",A::Commit=>"COMMIT",A::Rollback=>"ROLLBACK",
        };
        self.query_cancellable(sql,0,None,cancel).await?;Ok(())
    }
    fn supports_query_cancel(&self) -> bool { false }
    async fn query_cancellable(&self, sql: &str, max_rows: u32, namespace: Option<&str>,
        cancel: tokio_util::sync::CancellationToken) -> Result<QueryResult, DbError> {
        if cancel.is_cancelled() { return Err(DbError::Cancelled); }
        self.query_with_default_namespace(sql, max_rows, namespace).await
    }
    /// Execute SQL with an optional default namespace selected by the UI.
    ///
    /// Engines that can reliably scope a single query/session override this
    /// (e.g. Postgres search_path, MySQL/ClickHouse/MongoDB database, JDBC
    /// setCatalog/setSchema). Others keep the plain query path rather than
    /// rewriting user SQL.
    async fn query_with_default_namespace(&self, sql: &str, max_rows: u32, _default_namespace: Option<&str>)
        -> Result<QueryResult, DbError> {
        self.query(sql, max_rows).await
    }
    /// Execute multiple statements as ONE transaction; rolls back on the first error and
    /// returns total rows affected. Default: unsupported — overridden by transaction-capable
    /// SQL engines. Used by Data Compare's "execute sync SQL".
    async fn exec_batch(&self, statements: &[String]) -> Result<u64, DbError> {
        let statements = statements.iter().map(|sql| crate::db::pagination::batch_statement(self.db_type(), sql))
            .collect::<Result<Vec<_>, _>>()?;
        self.exec_statement_batch(Box::new(statements.into_iter().map(Ok))).await
    }
    /// Implementations must keep one physical connection until commit, and roll back
    /// on SQL errors AND statement-source errors. Do not emulate using self.query().
    async fn exec_statement_batch(&self, _statements: StatementBatch) -> Result<u64, DbError> {
        Err(DbError::Unsupported("transactional batch execution is not supported for this engine".into()))
    }
    /// Execute DML statements inside ONE transaction, asserting `rows_affected == expected_rows`
    /// BEFORE `COMMIT` for every statement specifying `expected_rows`. Any mismatch (`0` or `>1`)
    /// or SQL error immediately rolls back the entire transaction and returns
    /// `DbError::ConcurrencyConflict { row_index, detail }` (or the underlying SQL error).
    async fn exec_checked_dml_batch(&self, statements: &[CheckedStatement]) -> Result<Vec<u64>, DbError> {
        if !self.capabilities().transactions {
            return Err(DbError::Unsupported(
                "transactional optimistic-lock batch execution is not supported for this engine".into(),
            ));
        }
        let validated = validate_checked_dml_statements(self.db_type(), statements)?;
        if validated.is_empty() {
            return Ok(Vec::new());
        }
        let session = self.fork_query_session().await.map_err(|_| {
            DbError::Unsupported(
                "transactional optimistic-lock batch execution is not supported for this engine".into(),
            )
        })?;
        let cancel = tokio_util::sync::CancellationToken::new();
        session
            .transaction_command(crate::db::query_session::TransactionAction::Begin, cancel.clone())
            .await?;
        let mut counts = Vec::with_capacity(validated.len());
        for (idx, (sql, expected)) in validated.iter().enumerate() {
            let res = session.query(sql, 0).await;
            let affected = match res {
                Ok(r) => r.rows_affected.unwrap_or(0),
                Err(err) => {
                    let _ = session
                        .transaction_command(
                            crate::db::query_session::TransactionAction::Rollback,
                            cancel.clone(),
                        )
                        .await;
                    let _ = session.close_query_session().await;
                    return Err(err);
                }
            };
            if let Err(conflict) = check_expected_rows(idx, affected, *expected) {
                let _ = session
                    .transaction_command(
                        crate::db::query_session::TransactionAction::Rollback,
                        cancel.clone(),
                    )
                    .await;
                let _ = session.close_query_session().await;
                return Err(conflict);
            }
            counts.push(affected);
        }
        if let Err(err) = session
            .transaction_command(crate::db::query_session::TransactionAction::Commit, cancel.clone())
            .await
        {
            let _ = session
                .transaction_command(
                    crate::db::query_session::TransactionAction::Rollback,
                    cancel,
                )
                .await;
            let _ = session.close_query_session().await;
            return Err(err);
        }
        let _ = session.close_query_session().await;
        Ok(counts)
    }
    /// Validate engine-specific virtual row key constraints before executing row writes
    /// (e.g. explicitly rejecting `_rowid_` writes against SQLite `WITHOUT ROWID` tables).
    async fn validate_virtual_row_key(
        &self,
        _schema: Option<&str>,
        _table: &str,
        _pk_columns: &[&str],
    ) -> Result<(), DbError> {
        Ok(())
    }
    /// Query paging uses one lookahead row and preserves the user's own limit.
    async fn paginated_query(&self, sql: &str, limit: u32, offset: u32) -> Result<QueryResult, DbError> {
        self.paginated_query_with_default_namespace(sql, limit, offset, None).await
    }
    /// 分页查询，同时沿用查询控制台选择的默认命名空间。
    async fn paginated_query_with_default_namespace(
        &self,
        sql: &str,
        limit: u32,
        offset: u32,
        default_namespace: Option<&str>,
    ) -> Result<QueryResult, DbError> {
        let plan = crate::db::pagination::build_page_plan(self.db_type(), sql, limit, offset)?;
        let result = self.query_with_default_namespace(&plan.sql, plan.fetch_rows, default_namespace).await?;
        Ok(crate::db::pagination::finish_page(result, &plan, limit))
    }

    async fn paginated_query_cancellable(&self, sql:&str, limit:u32, offset:u32, namespace:Option<&str>,
        cancel:tokio_util::sync::CancellationToken)->Result<QueryResult,DbError> {
        let plan=crate::db::pagination::build_page_plan(self.db_type(),sql,limit,offset)?;
        let result=self.query_cancellable(&plan.sql,plan.fetch_rows,namespace,cancel).await?;
        Ok(crate::db::pagination::finish_page(result,&plan,limit))
    }

    /// 表格数据预览：取一张表（或集合 / index / key 空间）的分页行。
    ///
    /// 默认走关系型 SQL 路径：`SELECT * FROM <qualified>` + 方言分页。非 SQL 引擎
    /// （MongoDB/Redis/Elasticsearch）覆盖此方法，用各自原生协议取数（find/scan/
    /// _search），因为它们不能执行 SQL。这样数据网格无需关心引擎差异。
    async fn table_data(&self, schema: Option<&str>, table: &str, limit: u32, offset: u32)
        -> Result<QueryResult, DbError> {
        self.table_query(schema, table, None, None, limit, offset).await
    }

    /// Only an engine that proves a safe physical row locator may expose one.
    async fn table_has_row_identity(&self, _schema: Option<&str>, _table: &str) -> Result<bool, DbError> {
        Ok(false)
    }

    /// A transport-neutral filtered table preview. Namespace selection is independent
    /// of the schemas capability: MySQL databases still need qualification.
    async fn table_query(&self, schema: Option<&str>, table: &str, where_clause: Option<&str>,
        order_by: Option<&str>, limit: u32, offset: u32) -> Result<QueryResult, DbError> {
        if matches!(self.db_type(), DatabaseType::Mongodb | DatabaseType::Redis | DatabaseType::Elasticsearch) {
            return Err(DbError::Unsupported("SQL filters are not supported for this engine".into()));
        }
        let with_row_id = self.table_has_row_identity(schema, table).await?;
        let sql = crate::db::dialect::build_table_select_sql_for_profile(
            self.db_type(),
            self.driver_profile(),
            self.has_schemas(),
            schema,
            table,
            where_clause,
            order_by,
            with_row_id,
        );
        self.paginated_query(&sql, limit, offset).await
    }
    /// schema 浏览：库下的 schema 名（无 schema 概念的引擎返回单元素如 ["default"]）。
    async fn list_schemas(&self) -> Result<Vec<String>, DbError>;
    /// The engine's actual current/default namespace, not the first alphabetic system schema.
    async fn default_namespace(&self) -> Result<Option<String>,DbError> { Ok(None) }
    async fn list_tables(&self, schema: &str) -> Result<Vec<TableInfo>, DbError>;
    async fn table_structure(&self, schema: &str, table: &str) -> Result<TableStructure, DbError>;
    /// ER：该 schema 下所有 FK 关系。不支持的引擎返回 Unsupported。
    async fn er_relations(&self, schema: &str) -> Result<Vec<ErRelation>, DbError>;

    /// Lightweight column metadata; drivers with native catalogs avoid loading indexes/FKs.
    async fn column_names(&self, schema: &str, table: &str) -> Result<Vec<String>, DbError> {
        Ok(self.table_structure(schema, table).await?.columns.into_iter().map(|c| c.name).collect())
    }

    /// 批量列名：为 schema 下每张表收集列名，供编辑器补全用。
    ///
    /// Default is engine-agnostic and best-effort: it reuses `list_tables` +
    /// `table_structure` with bounded concurrency, so all drivers get it for free.
    /// Relational drivers MAY override later with a single information_schema query.
    /// Per-table failures (e.g. Redis `table_structure` → Unsupported) degrade to
    /// an empty column list rather than failing the whole call. Capped at the
    /// first 200 tables to avoid pathological stalls on huge schemas (this is a
    /// completion aid, so a silent cap is acceptable).
    async fn schema_columns(&self, schema: &str) -> Result<Vec<(String, Vec<String>)>, DbError> {
        const MAX_TABLES: usize = 200;
        const CONCURRENCY: usize = 8;
        let tables = self.list_tables(schema).await?;
        Ok(stream::iter(tables.into_iter().take(MAX_TABLES))
            .map(|table| async move {
                let name = table.name;
                let columns = self.table_structure(schema, &name).await
                    .map(|st| st.columns.into_iter().map(|column| column.name).collect())
                    .unwrap_or_default();
                (name, columns)
            })
            .buffered(CONCURRENCY)
            .collect()
            .await)
    }

    /// List stored functions/procedures in a schema. Default is empty so engines
    /// without routine support (or that haven't overridden) still compile.
    async fn list_functions(&self, _schema: &str) -> Result<Vec<String>, DbError> {
        Ok(vec![])
    }

    /// Source/DDL of a view, function, or procedure. `kind` is one of
    /// "view" | "function" | "procedure". Default returns an empty string so
    /// engines without DDL introspection (or that haven't overridden) still
    /// compile and degrade to a "no definition" state in the UI.
    async fn object_source(&self, _schema: &str, _name: &str, _kind: &str) -> Result<String, DbError> {
        Ok(String::new())
    }

    /// KV 引擎(Redis)的 key 元信息,用于结构面板的 keyspace 概览。默认 Unsupported:
    /// 关系型/文档型引擎有真正的表结构,不走这条路径。
    async fn keyspace_info(&self, _schema: &str) -> Result<KeyspaceInfo, DbError> {
        Err(DbError::Unsupported("engine has no keyspace info".into()))
    }

    /// Native (or clearly-labelled reconstructed fallback) DDL for a table, respecting `include_storage`.
    async fn table_ddl(
        &self,
        schema: &str,
        table: &str,
        include_storage: bool,
    ) -> Result<NativeDdlResult, DbError> {
        match self.table_structure(schema, table).await {
            Ok(st) => Ok(crate::db::native_ddl::reconstruct_table_ddl(
                self.db_type(),
                if schema.is_empty() { None } else { Some(schema) },
                table,
                &st,
                include_storage,
            )),
            Err(DbError::Unsupported(reason)) => Ok(NativeDdlResult {
                source: "reconstructed".into(),
                ddl: format!("-- DDL unavailable: {reason}"),
                warnings: vec![reason],
                engine_detail: None,
            }),
            Err(e) => Err(e),
        }
    }

    /// List extended schema objects (materialized views, sequences, custom types, extensions, rules, events, synonyms).
    async fn list_extended_objects(&self, _schema: &str) -> Result<ExtendedObjects, DbError> {
        Ok(ExtendedObjects::default())
    }

    /// Execute a raw `COPY ... FROM STDIN` streaming write using `bytes::Bytes` chunks.
    /// Implemented natively by PostgreSQL; other engines return `DbError::Unsupported`.
    async fn copy_in(
        &self,
        _copy_sql: &str,
        _chunks: Vec<bytes::Bytes>,
        _cancel: tokio_util::sync::CancellationToken,
    ) -> Result<u64, DbError> {
        Err(DbError::Unsupported(
            "COPY FROM STDIN is not supported for this engine".into(),
        ))
    }

    /// High-speed engine-native bulk row import fast path (e.g. PostgreSQL `COPY FROM STDIN`
    /// inside a single transaction with optional `CREATE TABLE` / atomic `DELETE`).
    /// Default returns `DbError::Unsupported` so callers fall back to batched SQL.
    async fn bulk_import(
        &self,
        _req: &BulkImportRequest,
        _cancel: tokio_util::sync::CancellationToken,
    ) -> Result<u64, DbError> {
        Err(DbError::Unsupported(
            "Native bulk import is not supported for this engine".into(),
        ))
    }

    /// Begin a strictly READ-ONLY consistent snapshot transaction on this dedicated forked session.
    /// Permitted even on `read_only = true` connections because it never permits writes (`GuardedDriver`
    /// continues enforcing read-only rules on every statement executed inside the session).
    async fn begin_read_only_snapshot(
        &self,
        cancel: tokio_util::sync::CancellationToken,
    ) -> Result<(), DbError> {
        if !self.capabilities().transactions {
            return Err(DbError::Unsupported(
                "Consistent snapshot export requires a transactional engine".into(),
            ));
        }
        match self.db_type() {
            DatabaseType::Postgres => {
                self.query_cancellable(
                    "BEGIN TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY",
                    0,
                    None,
                    cancel,
                )
                .await?;
            }
            DatabaseType::Mysql => {
                if self
                    .query_cancellable(
                        "START TRANSACTION WITH CONSISTENT SNAPSHOT, READ ONLY",
                        0,
                        None,
                        cancel.clone(),
                    )
                    .await
                    .is_err()
                {
                    if cancel.is_cancelled() {
                        return Err(DbError::Cancelled);
                    }
                    self.query_cancellable(
                        "START TRANSACTION WITH CONSISTENT SNAPSHOT",
                        0,
                        None,
                        cancel,
                    )
                    .await?;
                }
            }
            DatabaseType::Sqlite => {
                self.query_cancellable("BEGIN DEFERRED TRANSACTION", 0, None, cancel)
                    .await?;
            }
            DatabaseType::Duckdb => {
                if self
                    .query_cancellable("BEGIN TRANSACTION READ ONLY", 0, None, cancel.clone())
                    .await
                    .is_err()
                {
                    if cancel.is_cancelled() {
                        return Err(DbError::Cancelled);
                    }
                    self.query_cancellable("BEGIN TRANSACTION", 0, None, cancel)
                        .await?;
                }
            }
            DatabaseType::Sqlserver => {
                self.query_cancellable("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ", 0, None, cancel.clone())
                    .await?;
                self.query_cancellable("BEGIN TRANSACTION", 0, None, cancel)
                    .await?;
            }
            _ => {
                self.transaction_command(
                    crate::db::query_session::TransactionAction::Begin,
                    cancel,
                )
                .await?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{ColumnDef, ConnectArgs, Driver, ErRelation, TableInfo, TableStructure};
    use crate::db::{DatabaseType, DbError, result::QueryResult};
    use std::{sync::atomic::{AtomicUsize, Ordering}, time::Duration};

    fn relation(schema: &str, table: &str, ordinal: u32) -> ErRelation {
        ErRelation { from: table.into(), from_col: format!("x{ordinal}"), to: "parent".into(), to_col: format!("p{ordinal}"),
            from_schema: Some(schema.into()), to_schema: Some("target".into()), constraint_id: Some("same-name".into()),
            ordinal: Some(ordinal), column_count: None }
    }
    #[test]
    fn fk_groups_are_scoped_to_source_schema_and_table() {
        let rows = ErRelation::complete_groups(vec![relation("app", "a", 1), relation("other", "a", 1), relation("app", "b", 1)]);
        assert!(rows.iter().all(|r| r.column_count == Some(1)));
    }
    #[test]
    fn fk_groups_reject_missing_and_duplicate_ordinals() {
        for rows in [vec![relation("app", "a", 2)], vec![relation("app", "a", 1), relation("app", "a", 1)]] {
            assert!(ErRelation::complete_groups(rows).iter().all(|r| r.column_count.is_none()));
        }
    }
    #[test]
    fn fk_groups_reject_missing_pairs_and_conflicting_targets() {
        let mut first = relation("app", "a", 1); first.column_count = Some(2);
        assert!(ErRelation::complete_groups(vec![first]).iter().all(|r| r.column_count.is_none()));
        let mut second = relation("app", "a", 2); second.to_schema = Some("wrong".into());
        assert!(ErRelation::complete_groups(vec![relation("app", "a", 1), second]).iter().all(|r| r.column_count.is_none()));
    }
    #[test]
    fn unnamed_fk_groups_are_not_invented() {
        let mut row = relation("app", "a", 1); row.constraint_id = None;
        assert!(ErRelation::complete_groups(vec![row])[0].column_count.is_none());
    }

    struct SchemaColumnsDriver {
        active: AtomicUsize,
        max_active: AtomicUsize,
    }

    #[async_trait::async_trait]
    impl Driver for SchemaColumnsDriver {
        fn db_type(&self) -> DatabaseType { DatabaseType::Sqlite }
        async fn test(&self) -> Result<String, DbError> { unimplemented!() }
        async fn query(&self, _sql: &str, _max_rows: u32) -> Result<QueryResult, DbError> { unimplemented!() }
        async fn list_schemas(&self) -> Result<Vec<String>, DbError> { unimplemented!() }
        async fn list_tables(&self, _schema: &str) -> Result<Vec<TableInfo>, DbError> {
            Ok((0..20).map(|i| TableInfo { name: format!("table_{i}"), kind: "table".into(), rows_estimate: None }).collect())
        }
        async fn table_structure(&self, _schema: &str, table: &str) -> Result<TableStructure, DbError> {
            let active = self.active.fetch_add(1, Ordering::SeqCst) + 1;
            self.max_active.fetch_max(active, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(5)).await;
            self.active.fetch_sub(1, Ordering::SeqCst);
            Ok(TableStructure {
                comment: String::new(),
                columns: vec![ColumnDef { name: format!("{table}_id"), type_name: "int".into(), nullable: false, default: None, key: String::new(), comment: String::new() }],
                indexes: vec![],
                fks: vec![],
                triggers: vec![],
                ..Default::default()
            })
        }
        async fn er_relations(&self, _schema: &str) -> Result<Vec<ErRelation>, DbError> { unimplemented!() }
    }

    #[tokio::test]
    async fn schema_columns_is_bounded_and_keeps_table_order() {
        let driver = SchemaColumnsDriver { active: AtomicUsize::new(0), max_active: AtomicUsize::new(0) };
        let columns = driver.schema_columns("main").await.unwrap();

        assert_eq!(columns.len(), 20);
        assert_eq!(columns[0], ("table_0".into(), vec!["table_0_id".into()]));
        assert_eq!(columns[19], ("table_19".into(), vec!["table_19_id".into()]));
        assert!((2..=8).contains(&driver.max_active.load(Ordering::SeqCst)));
    }

    /// 不带任何 ssl 字段的旧 payload 必须仍可反序列化，且 ssl 全部回落默认（关闭、不指定 mode/ca）。
    #[test]
    fn ssl_fields_default_when_absent() {
        let args: ConnectArgs = serde_json::from_value(serde_json::json!({
            "dbType": "postgres",
            "host": "127.0.0.1",
            "port": 5432,
            "user": "postgres",
        }))
        .expect("legacy payload without ssl must still deserialize");
        assert!(!args.ssl, "ssl 默认应为 false");
        assert_eq!(args.ssl_mode, None);
        assert_eq!(args.ca_cert_path, None);
        assert_eq!(args.ssl_reject_unauthorized, None);
    }

    /// camelCase 的 ssl 字段必须按前端约定正确反序列化。
    #[test]
    fn ssl_fields_deserialize_camel_case() {
        let args: ConnectArgs = serde_json::from_value(serde_json::json!({
            "dbType": "postgres",
            "host": "127.0.0.1",
            "port": 5432,
            "user": "postgres",
            "ssl": true,
            "sslMode": "verify-full",
            "caCertPath": "/etc/ssl/ca.pem",
            "sslRejectUnauthorized": false,
        }))
        .expect("ssl payload must deserialize");
        assert!(args.ssl);
        assert_eq!(args.ssl_mode.as_deref(), Some("verify-full"));
        assert_eq!(args.ca_cert_path.as_deref(), Some("/etc/ssl/ca.pem"));
        assert_eq!(args.ssl_reject_unauthorized, Some(false));
    }

    /// Debug 实现仍然隐藏 secret，但可以打印 ssl 相关字段（非敏感）。
    #[test]
    fn debug_redacts_secret_but_shows_ssl() {
        let args = ConnectArgs {
            db_type: crate::db::DatabaseType::Postgres,
            host: "h".into(),
            port: 5432,
            user: "u".into(),
            secret: Some("topsecret".into()),
            ssl: true,
            ssl_mode: Some("require".into()),
            client_key_path: Some("/secret/client.key".into()),
            ..Default::default()
        };
        let dbg = format!("{:?}", args);
        assert!(!dbg.contains("topsecret"), "secret 不得泄漏到 Debug");
        assert!(!dbg.contains("/secret/client.key"), "client_key_path 应脱敏");
        assert!(dbg.contains("ssl"), "ssl 字段应出现在 Debug");
    }
}

/// 内部直连驱动构建（不建传输层；由 `connect_managed` 在重写 `host:port` 后调用）。
async fn connect_raw(args: &ConnectArgs) -> Result<Arc<dyn Driver>, DbError> {
    match args.db_type {
        DatabaseType::Postgres =>
            Ok(Arc::new(crate::db::drivers::postgres::PostgresDriver::connect(args).await?)),
        DatabaseType::Mysql =>
            Ok(Arc::new(crate::db::drivers::mysql::MySqlDriver::connect(args).await?)),
        DatabaseType::Sqlite =>
            Ok(Arc::new(crate::db::drivers::sqlite::SqliteDriver::connect(args).await?)),
        DatabaseType::Duckdb =>
            Ok(Arc::new(crate::db::drivers::duckdb::DuckDbDriver::connect(args).await?)),
        DatabaseType::Sqlserver =>
            Ok(Arc::new(crate::db::drivers::sqlserver::SqlServerDriver::connect(args).await?)),
        DatabaseType::Clickhouse =>
            Ok(Arc::new(crate::db::drivers::clickhouse::ClickhouseDriver::connect(args).await?)),
        DatabaseType::Rqlite =>
            Ok(Arc::new(crate::db::drivers::rqlite::RqliteDriver::connect(args).await?)),
        DatabaseType::Elasticsearch =>
            Ok(Arc::new(crate::db::drivers::elasticsearch::ElasticsearchDriver::connect(args).await?)),
        DatabaseType::Mongodb =>
            Ok(Arc::new(crate::db::drivers::mongo::MongoDriver::connect(args).await?)),
        DatabaseType::Redis =>
            Ok(Arc::new(crate::db::drivers::redis::RedisDriver::connect(args).await?)),
        DatabaseType::Jdbc =>
            Ok(Arc::new(crate::db::drivers::jdbc::JdbcDriver::connect(args).await?)),
    }
}

/// 按 `db_type` 与可选 `transport` 建立托管驱动（隧道生命周期与驱动及所有 forked query session 绑定）。
pub async fn connect_managed(
    args: &ConnectArgs,
    known_hosts_dir: Option<&std::path::Path>,
) -> Result<crate::db::transport::ManagedDriver, DbError> {
    let (effective, transport) =
        crate::db::transport::establish_for_args(args, known_hosts_dir).await?;
    let inner = connect_raw(&effective).await?;
    Ok(crate::db::transport::ManagedDriver::new(inner, transport))
}

/// 按 db_type 建立驱动。后续每加一个引擎在此加一臂。
pub async fn connect(args: &ConnectArgs) -> Result<Arc<dyn Driver>, DbError> {
    if args
        .transport
        .as_ref()
        .is_some_and(|t| !matches!(t, crate::db::transport::DbTransportConfig::Direct))
    {
        return Ok(Arc::new(connect_managed(args, None).await?));
    }
    connect_raw(args).await
}
