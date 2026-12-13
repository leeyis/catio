//! DB transport layer: DB-over-SSH tunnel, SOCKS5 (RFC 1928/1929), and HTTP CONNECT
//! local forwarders + `ManagedTransport` / `ManagedDriver` lifecycle management.
//!
//! Security & resource invariants:
//! - Manual `Debug` redacts every secret (`secret`, `second_factor`, `private_key`, `password`).
//! - SSH tunnels ALWAYS call `crate::ssh::conn::connect_checked` (NEVER `connect_authenticated`)
//!   so `known_hosts` TOFU and mismatch checks are enforced on both jump and target hops.
//! - `ManagedTransport` binds an ephemeral local TCP listener (`127.0.0.1:<port>`) and drives
//!   both the accept loop and active bridge tasks with a `CancellationToken`. On `Drop`, the
//!   token cancels, the accept loop aborts, SSH handles disconnect, and any `ProxyCommand` child
//!   is killed — releasing the local port deterministically.
//! - `ManagedDriver` wraps `Arc<dyn Driver>` + `Option<Arc<ManagedTransport>>`, forwards ALL
//!   `Driver` trait methods, and `fork_query_session()` wraps the child driver with the SAME
//!   `Arc<ManagedTransport>` so forked sessions stay alive until the last handle drops.
//! - Rewriting `ConnectArgs.host` to `127.0.0.1:<local_port>` preserves the original hostname in
//!   `ConnectArgs.tls_server_name` for `verify-full` TLS SNI & certificate validation.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::Stdio;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::AbortHandle;
use tokio_util::sync::CancellationToken;

use crate::db::capabilities::Capabilities;
use crate::db::driver::{
    ConnectArgs, Driver, ErRelation, ExtendedObjects, KeyspaceInfo, NativeDdlResult,
    StatementBatch, TableInfo, TableStructure,
};
use crate::db::query_session::{TransactionAction, TransactionState};
use crate::db::result::QueryResult;
use crate::db::{DatabaseType, DbError};
use crate::ssh::conn::{
    connect_checked, connect_over_stream_checked, take_mismatch_detail, take_untrusted_jump,
    AuthMethod as SshAuthMethod, ClientHandler, ConnectArgs as SshConnectArgs, JumpSpec,
};
use crate::ssh::import::parse_and_validate_proxy_command;
use crate::ssh::tunnel::open_local_forward_on_handle;
use crate::ssh::SshError;

const PROXY_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_HTTP_CONNECT_HEADER_BYTES: usize = 8192;

fn default_ssh_port() -> u16 {
    22
}

/// SSH authentication method for DB-over-SSH transport.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(tag = "method", rename_all = "camelCase")]
pub enum SshTunnelAuth {
    Password,
    KeyFile { path: String },
}

impl Default for SshTunnelAuth {
    fn default() -> Self {
        Self::Password
    }
}

impl SshTunnelAuth {
    fn to_ssh_auth(&self) -> SshAuthMethod {
        match self {
            SshTunnelAuth::Password => SshAuthMethod::Password,
            SshTunnelAuth::KeyFile { path } => SshAuthMethod::KeyFile { path: path.clone() },
        }
    }
}

/// Optional ProxyJump bastion hop for a DB-over-SSH tunnel.
#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SshTunnelJumpConfig {
    pub host: String,
    #[serde(default = "default_ssh_port")]
    pub port: u16,
    pub user: String,
    #[serde(default)]
    pub auth: SshTunnelAuth,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secret: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub second_factor: Option<String>,
}

impl std::fmt::Debug for SshTunnelJumpConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SshTunnelJumpConfig")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("user", &self.user)
            .field("auth", &self.auth)
            .field("secret", &self.secret.as_ref().map(|_| "<redacted>"))
            .field(
                "second_factor",
                &self.second_factor.as_ref().map(|_| "<redacted>"),
            )
            .finish()
    }
}

/// SSH tunnel transport parameters. Secrets stay in memory only and are redacted in `Debug`.
#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SshTunnelConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ssh_host_id: Option<String>,
    pub host: String,
    #[serde(default = "default_ssh_port")]
    pub port: u16,
    pub user: String,
    #[serde(default)]
    pub auth: SshTunnelAuth,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secret: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub second_factor: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub private_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jump: Option<SshTunnelJumpConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proxy_command: Option<String>,
    #[serde(default)]
    pub local_port: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trust_host_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trust_jump_host_key: Option<String>,
}

impl std::fmt::Debug for SshTunnelConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SshTunnelConfig")
            .field("ssh_host_id", &self.ssh_host_id)
            .field("host", &self.host)
            .field("port", &self.port)
            .field("user", &self.user)
            .field("auth", &self.auth)
            .field("secret", &self.secret.as_ref().map(|_| "<redacted>"))
            .field(
                "second_factor",
                &self.second_factor.as_ref().map(|_| "<redacted>"),
            )
            .field(
                "private_key",
                &self.private_key.as_ref().map(|_| "<redacted>"),
            )
            .field("jump", &self.jump)
            .field("proxy_command", &self.proxy_command)
            .field("local_port", &self.local_port)
            .field("trust_host_key", &self.trust_host_key)
            .field("trust_jump_host_key", &self.trust_jump_host_key)
            .finish()
    }
}

/// SOCKS5 or HTTP CONNECT proxy transport parameters. Password is redacted in `Debug`.
#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProxyTransportConfig {
    pub host: String,
    pub port: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub username: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub password: Option<String>,
    #[serde(default)]
    pub local_port: u16,
}

impl std::fmt::Debug for ProxyTransportConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProxyTransportConfig")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("username", &self.username)
            .field("password", &self.password.as_ref().map(|_| "<redacted>"))
            .field("local_port", &self.local_port)
            .finish()
    }
}

/// Transport layer configuration attached to `ConnectArgs`.
#[derive(Clone, Deserialize, Serialize)]
#[serde(tag = "mode", rename_all = "camelCase")]
pub enum DbTransportConfig {
    Direct,
    SshTunnel(SshTunnelConfig),
    Socks5(ProxyTransportConfig),
    HttpProxy(ProxyTransportConfig),
}

impl std::fmt::Debug for DbTransportConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DbTransportConfig::Direct => f.write_str("DbTransportConfig::Direct"),
            DbTransportConfig::SshTunnel(cfg) => {
                f.debug_tuple("DbTransportConfig::SshTunnel").field(cfg).finish()
            }
            DbTransportConfig::Socks5(cfg) => {
                f.debug_tuple("DbTransportConfig::Socks5").field(cfg).finish()
            }
            DbTransportConfig::HttpProxy(cfg) => {
                f.debug_tuple("DbTransportConfig::HttpProxy").field(cfg).finish()
            }
        }
    }
}

impl DbTransportConfig {
    pub fn mode_name(&self) -> &'static str {
        match self {
            DbTransportConfig::Direct => "direct",
            DbTransportConfig::SshTunnel(_) => "sshTunnel",
            DbTransportConfig::Socks5(_) => "socks5",
            DbTransportConfig::HttpProxy(_) => "httpProxy",
        }
    }
}

/// Result returned by `db_test_transport`. Contains zero secrets.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TransportTestResult {
    pub ok: bool,
    pub latency_ms: u64,
    pub mode: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub local_endpoint: Option<String>,
    pub target_endpoint: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host_key_fingerprint: Option<String>,
}

/// RAII owner of an established DB tunnel/proxy local forwarder.
///
/// Dropping the last `Arc<ManagedTransport>` deterministically cancels the
/// `CancellationToken`, aborts the accept task, kills any `ProxyCommand` child,
/// disconnects target + jump SSH handles, and runs any registered `on_drop` hook.
pub struct ManagedTransport {
    local_addr: SocketAddr,
    cancel: CancellationToken,
    accept_abort: AbortHandle,
    ssh_handles: std::sync::Mutex<Vec<Arc<russh::client::Handle<ClientHandler>>>>,
    proxy_child: std::sync::Mutex<Option<tokio::process::Child>>,
    host_key_fingerprint: Option<String>,
    on_drop: std::sync::Mutex<Option<Box<dyn FnOnce() + Send + Sync>>>,
}

impl ManagedTransport {
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    pub fn local_port(&self) -> u16 {
        self.local_addr.port()
    }

    pub fn host_key_fingerprint(&self) -> Option<&str> {
        self.host_key_fingerprint.as_deref()
    }

    /// Register a cleanup hook invoked once when this transport drops (e.g., to
    /// unregister a loopback port in Web Server isolation maps).
    pub fn set_on_drop(&self, hook: Box<dyn FnOnce() + Send + Sync>) {
        if let Ok(mut slot) = self.on_drop.lock() {
            *slot = Some(hook);
        }
    }
}

impl Drop for ManagedTransport {
    fn drop(&mut self) {
        self.cancel.cancel();
        self.accept_abort.abort();

        if let Ok(mut child_slot) = self.proxy_child.lock() {
            if let Some(mut child) = child_slot.take() {
                let _ = child.start_kill();
            }
        }

        if let Ok(mut handles) = self.ssh_handles.lock() {
            let drained: Vec<_> = handles.drain(..).collect();
            if !drained.is_empty() {
                if let Ok(rt) = tokio::runtime::Handle::try_current() {
                    rt.spawn(async move {
                        for h in drained {
                            let _ = h
                                .disconnect(russh::Disconnect::ByApplication, "", "en")
                                .await;
                        }
                    });
                }
            }
        }

        if let Ok(mut hook_slot) = self.on_drop.lock() {
            if let Some(hook) = hook_slot.take() {
                hook();
            }
        }
    }
}

/// Wrapper around any `Arc<dyn Driver>` that keeps its `Arc<ManagedTransport>` alive for
/// the full lifetime of the driver AND every forked query session.
pub struct ManagedDriver {
    inner: Arc<dyn Driver>,
    transport: Option<Arc<ManagedTransport>>,
}

impl ManagedDriver {
    pub fn new(inner: Arc<dyn Driver>, transport: Option<Arc<ManagedTransport>>) -> Self {
        Self { inner, transport }
    }

    pub fn transport(&self) -> Option<&Arc<ManagedTransport>> {
        self.transport.as_ref()
    }
}

#[async_trait]
impl Driver for ManagedDriver {
    fn db_type(&self) -> DatabaseType {
        self.inner.db_type()
    }
    fn driver_profile(&self) -> Option<&str> {
        self.inner.driver_profile()
    }
    fn has_schemas(&self) -> bool {
        self.inner.has_schemas()
    }
    fn capabilities(&self) -> Capabilities {
        self.inner.capabilities()
    }
    async fn test(&self) -> Result<String, DbError> {
        self.inner.test().await
    }
    async fn query(&self, sql: &str, max_rows: u32) -> Result<QueryResult, DbError> {
        self.inner.query(sql, max_rows).await
    }
    async fn ensure_atomic_table(&self, schema: Option<&str>, table: &str) -> Result<(), DbError> {
        self.inner.ensure_atomic_table(schema, table).await
    }
    fn close(&self) {
        self.inner.close()
    }
    async fn fork_query_session(&self) -> Result<Arc<dyn Driver>, DbError> {
        let child = self.inner.fork_query_session().await?;
        Ok(Arc::new(ManagedDriver::new(child, self.transport.clone())))
    }
    async fn transaction_state(&self) -> Result<TransactionState, DbError> {
        self.inner.transaction_state().await
    }
    async fn close_query_session(&self) -> Result<(), DbError> {
        self.inner.close_query_session().await
    }
    async fn transaction_command(
        &self,
        action: TransactionAction,
        cancel: CancellationToken,
    ) -> Result<(), DbError> {
        self.inner.transaction_command(action, cancel).await
    }
    fn supports_query_cancel(&self) -> bool {
        self.inner.supports_query_cancel()
    }
    async fn query_cancellable(
        &self,
        sql: &str,
        max_rows: u32,
        namespace: Option<&str>,
        cancel: CancellationToken,
    ) -> Result<QueryResult, DbError> {
        self.inner
            .query_cancellable(sql, max_rows, namespace, cancel)
            .await
    }
    async fn query_with_default_namespace(
        &self,
        sql: &str,
        max_rows: u32,
        default_namespace: Option<&str>,
    ) -> Result<QueryResult, DbError> {
        self.inner
            .query_with_default_namespace(sql, max_rows, default_namespace)
            .await
    }
    async fn exec_batch(&self, statements: &[String]) -> Result<u64, DbError> {
        self.inner.exec_batch(statements).await
    }
    async fn exec_statement_batch(&self, statements: StatementBatch) -> Result<u64, DbError> {
        self.inner.exec_statement_batch(statements).await
    }
    async fn exec_checked_dml_batch(
        &self,
        statements: &[crate::db::driver::CheckedStatement],
    ) -> Result<Vec<u64>, DbError> {
        self.inner.exec_checked_dml_batch(statements).await
    }
    async fn validate_virtual_row_key(
        &self,
        schema: Option<&str>,
        table: &str,
        pk_columns: &[&str],
    ) -> Result<(), DbError> {
        self.inner
            .validate_virtual_row_key(schema, table, pk_columns)
            .await
    }
    async fn paginated_query(
        &self,
        sql: &str,
        limit: u32,
        offset: u32,
    ) -> Result<QueryResult, DbError> {
        self.inner.paginated_query(sql, limit, offset).await
    }
    async fn paginated_query_with_default_namespace(
        &self,
        sql: &str,
        limit: u32,
        offset: u32,
        default_namespace: Option<&str>,
    ) -> Result<QueryResult, DbError> {
        self.inner
            .paginated_query_with_default_namespace(sql, limit, offset, default_namespace)
            .await
    }
    async fn paginated_query_cancellable(
        &self,
        sql: &str,
        limit: u32,
        offset: u32,
        namespace: Option<&str>,
        cancel: CancellationToken,
    ) -> Result<QueryResult, DbError> {
        self.inner
            .paginated_query_cancellable(sql, limit, offset, namespace, cancel)
            .await
    }
    async fn table_data(
        &self,
        schema: Option<&str>,
        table: &str,
        limit: u32,
        offset: u32,
    ) -> Result<QueryResult, DbError> {
        self.inner.table_data(schema, table, limit, offset).await
    }
    async fn table_has_row_identity(
        &self,
        schema: Option<&str>,
        table: &str,
    ) -> Result<bool, DbError> {
        self.inner.table_has_row_identity(schema, table).await
    }
    async fn table_query(
        &self,
        schema: Option<&str>,
        table: &str,
        where_clause: Option<&str>,
        order_by: Option<&str>,
        limit: u32,
        offset: u32,
    ) -> Result<QueryResult, DbError> {
        self.inner
            .table_query(schema, table, where_clause, order_by, limit, offset)
            .await
    }
    async fn list_schemas(&self) -> Result<Vec<String>, DbError> {
        self.inner.list_schemas().await
    }
    async fn default_namespace(&self) -> Result<Option<String>, DbError> {
        self.inner.default_namespace().await
    }
    async fn list_tables(&self, schema: &str) -> Result<Vec<TableInfo>, DbError> {
        self.inner.list_tables(schema).await
    }
    async fn table_structure(&self, schema: &str, table: &str) -> Result<TableStructure, DbError> {
        self.inner.table_structure(schema, table).await
    }
    async fn er_relations(&self, schema: &str) -> Result<Vec<ErRelation>, DbError> {
        self.inner.er_relations(schema).await
    }
    async fn column_names(&self, schema: &str, table: &str) -> Result<Vec<String>, DbError> {
        self.inner.column_names(schema, table).await
    }
    async fn schema_columns(&self, schema: &str) -> Result<Vec<(String, Vec<String>)>, DbError> {
        self.inner.schema_columns(schema).await
    }
    async fn list_functions(&self, schema: &str) -> Result<Vec<String>, DbError> {
        self.inner.list_functions(schema).await
    }
    async fn object_source(
        &self,
        schema: &str,
        name: &str,
        kind: &str,
    ) -> Result<String, DbError> {
        self.inner.object_source(schema, name, kind).await
    }
    async fn keyspace_info(&self, schema: &str) -> Result<KeyspaceInfo, DbError> {
        self.inner.keyspace_info(schema).await
    }
    async fn table_ddl(
        &self,
        schema: &str,
        table: &str,
        include_storage: bool,
    ) -> Result<NativeDdlResult, DbError> {
        self.inner.table_ddl(schema, table, include_storage).await
    }
    async fn list_extended_objects(&self, schema: &str) -> Result<ExtendedObjects, DbError> {
        self.inner.list_extended_objects(schema).await
    }
    async fn copy_in(
        &self,
        copy_sql: &str,
        chunks: Vec<bytes::Bytes>,
        cancel: CancellationToken,
    ) -> Result<u64, DbError> {
        self.inner.copy_in(copy_sql, chunks, cancel).await
    }
    async fn bulk_import(
        &self,
        req: &crate::db::driver::BulkImportRequest,
        cancel: CancellationToken,
    ) -> Result<u64, DbError> {
        self.inner.bulk_import(req, cancel).await
    }
    async fn begin_read_only_snapshot(
        &self,
        cancel: CancellationToken,
    ) -> Result<(), DbError> {
        self.inner.begin_read_only_snapshot(cancel).await
    }
}

/// Rewrite a DB `ConnectArgs` to dial the local tunnel loopback endpoint while
/// preserving the original hostname in `tls_server_name` for `verify-full` SNI.
pub fn prepare_effective_args(args: &ConnectArgs, local_port: u16) -> ConnectArgs {
    let mut effective = args.clone();
    let original_host = args.host.trim();
    if effective.tls_server_name.is_none() && !original_host.is_empty() {
        effective.tls_server_name = Some(original_host.to_string());
    }
    effective.host = "127.0.0.1".to_string();
    effective.port = local_port;
    effective.transport = None;

    // For JDBC H2 TCP URLs (`database = "tcp://orig:9092/..."`), rewrite host:port to 127.0.0.1:<local_port>.
    if effective.db_type == DatabaseType::Jdbc
        && effective.driver_profile.as_deref() == Some("h2")
    {
        if let Some(ref db) = effective.database {
            if let Some(rest) = db.strip_prefix("tcp://") {
                if let Some(slash) = rest.find('/') {
                    effective.database = Some(format!("tcp://127.0.0.1:{local_port}{}", &rest[slash..]));
                }
            }
        }
    }
    effective
}

/// Establish any configured transport layer for `args`, returning the rewritten
/// `ConnectArgs` pointing at `127.0.0.1:<local_port>` and the `Arc<ManagedTransport>`.
pub async fn establish_for_args(
    args: &ConnectArgs,
    known_hosts_dir: Option<&Path>,
) -> Result<(ConnectArgs, Option<Arc<ManagedTransport>>), DbError> {
    let Some(ref transport_cfg) = args.transport else {
        return Ok((args.clone(), None));
    };
    if matches!(transport_cfg, DbTransportConfig::Direct) {
        return Ok((args.clone(), None));
    }
    if matches!(args.db_type, DatabaseType::Sqlite | DatabaseType::Duckdb) {
        return Err(DbError::Unsupported(
            "File-based databases do not support SSH or proxy transports".into(),
        ));
    }
    let target_host = args.host.trim();
    if target_host.is_empty() || args.port == 0 {
        return Err(DbError::ConnectFailed(
            "Tunnel target host and port must be specified".into(),
        ));
    }
    let managed = establish_transport(transport_cfg, target_host, args.port, known_hosts_dir).await?;
    let effective = prepare_effective_args(args, managed.local_port());
    Ok((effective, Some(managed)))
}

/// Default `known_hosts` directory fallback so SSH tunnels NEVER silently skip host-key verification.
fn fallback_known_hosts_dir() -> PathBuf {
    dirs::data_local_dir()
        .or_else(dirs::home_dir)
        .unwrap_or_else(std::env::temp_dir)
        .join("catio")
}

fn persist_known_host(dir: &Path, host_port: &str, fingerprint: &str) -> Result<(), DbError> {
    std::fs::create_dir_all(dir).map_err(|e| DbError::Io(e.to_string()))?;
    let path = dir.join("known_hosts");
    let mut map = std::fs::read_to_string(&path)
        .map(|s| crate::ssh::knownhosts::parse(&s))
        .unwrap_or_default();
    map.insert(host_port.to_string(), fingerprint.to_string());
    std::fs::write(&path, crate::ssh::knownhosts::serialize(&map))
        .map_err(|e| DbError::Io(e.to_string()))
}

fn map_ssh_error(
    err: SshError,
    cfg: &SshTunnelConfig,
    known_hosts_dir: &Path,
) -> DbError {
    match err {
        SshError::HostKeyMismatch => {
            // Check jump host mismatch first, then primary SSH host.
            if let Some(ref jump) = cfg.jump {
                let jump_hp = format!("{}:{}", jump.host, jump.port);
                if let Some((expected, actual)) = take_mismatch_detail(&jump_hp) {
                    return DbError::HostKeyMismatch {
                        host_port: jump_hp,
                        expected,
                        actual,
                    };
                }
            }
            let hp = format!("{}:{}", cfg.host, cfg.port);
            if let Some((expected, actual)) = take_mismatch_detail(&hp) {
                return DbError::HostKeyMismatch {
                    host_port: hp,
                    expected,
                    actual,
                };
            }
            let expected = std::fs::read_to_string(known_hosts_dir.join("known_hosts"))
                .map(|s| crate::ssh::knownhosts::parse(&s))
                .ok()
                .and_then(|m| m.get(&hp).cloned())
                .unwrap_or_default();
            DbError::HostKeyMismatch {
                host_port: hp,
                expected,
                actual: String::new(),
            }
        }
        SshError::AuthFailed | SshError::PassphraseRequired | SshError::AdditionalAuthRequired => {
            DbError::AuthFailed
        }
        other => DbError::ConnectFailed(format!("SSH tunnel: {other}")),
    }
}

/// Duplex `AsyncRead + AsyncWrite` wrapper over a Desktop `ProxyCommand` child's stdout/stdin.
struct ProxyCommandStream {
    stdout: tokio::process::ChildStdout,
    stdin: tokio::process::ChildStdin,
}

impl AsyncRead for ProxyCommandStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.stdout).poll_read(cx, buf)
    }
}

impl AsyncWrite for ProxyCommandStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.stdin).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.stdin).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.stdin).poll_shutdown(cx)
    }
}

async fn establish_ssh_tunnel(
    cfg: &SshTunnelConfig,
    target_host: &str,
    target_port: u16,
    known_hosts_dir: Option<&Path>,
) -> Result<Arc<ManagedTransport>, DbError> {
    if cfg.host.trim().is_empty() || cfg.port == 0 {
        return Err(DbError::ConnectFailed(
            "SSH tunnel host and port must be non-empty".into(),
        ));
    }
    if cfg.user.trim().is_empty() {
        return Err(DbError::ConnectFailed(
            "SSH tunnel user must be non-empty".into(),
        ));
    }

    let kh_owned: PathBuf;
    let kh_dir: &Path = match known_hosts_dir {
        Some(p) => p,
        None => {
            kh_owned = fallback_known_hosts_dir();
            kh_owned.as_path()
        }
    };

    let ssh_args = SshConnectArgs {
        host: cfg.host.clone(),
        port: cfg.port,
        user: cfg.user.clone(),
        auth: cfg.auth.to_ssh_auth(),
        secret: cfg.secret.clone(),
        second_factor: cfg.second_factor.clone(),
        jump: cfg.jump.as_ref().map(|j| JumpSpec {
            host: j.host.clone(),
            port: j.port,
            user: j.user.clone(),
            auth: j.auth.to_ssh_auth(),
            secret: j.secret.clone(),
            second_factor: j.second_factor.clone(),
        }),
    };

    let (handle, fingerprint, jump_handle, trusted, proxy_child) =
        if let Some(ref raw_cmd) = cfg.proxy_command.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            let (program, argv) = parse_and_validate_proxy_command(raw_cmd, &cfg.host, cfg.port)
                .map_err(|e| DbError::ConnectFailed(format!("Invalid ProxyCommand: {e}")))?;
            let mut cmd = tokio::process::Command::new(&program);
            cmd.args(&argv)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .kill_on_drop(true);
            let mut child = cmd
                .spawn()
                .map_err(|e| DbError::ConnectFailed(format!("Failed to spawn ProxyCommand '{program}': {e}")))?;
            let stdin = child
                .stdin
                .take()
                .ok_or_else(|| DbError::ConnectFailed("ProxyCommand stdin unavailable".into()))?;
            let stdout = child
                .stdout
                .take()
                .ok_or_else(|| DbError::ConnectFailed("ProxyCommand stdout unavailable".into()))?;
            let stream = ProxyCommandStream { stdout, stdin };
            let (handle, fp, trusted) = connect_over_stream_checked(&ssh_args, stream, Some(kh_dir))
                .await
                .map_err(|e| map_ssh_error(e, cfg, kh_dir))?;
            (handle, fp, None, trusted, Some(child))
        } else {
            // MANDATORY: call connect_checked (NEVER connect_authenticated).
            let (handle, fp, _forwarded, jump, trusted) =
                connect_checked(&ssh_args, Some(kh_dir))
                    .await
                    .map_err(|e| map_ssh_error(e, cfg, kh_dir))?;
            (handle, fp, jump, trusted, None)
        };

    // Enforce TOFU when trusted == false.
    if !trusted {
        // 1. Check if jump host itself was unknown.
        if let Some(ref jump) = cfg.jump {
            let jump_hp = format!("{}:{}", jump.host, jump.port);
            if let Some(jump_fp) = take_untrusted_jump(&jump_hp) {
                let approved = cfg
                    .trust_jump_host_key
                    .as_deref()
                    .map(str::trim)
                    .is_some_and(|t| !t.is_empty() && t == jump_fp);
                if !approved {
                    let _ = handle
                        .disconnect(russh::Disconnect::ByApplication, "", "en")
                        .await;
                    if let Some(jh) = jump_handle {
                        let _ = jh
                            .disconnect(russh::Disconnect::ByApplication, "", "en")
                            .await;
                    }
                    return Err(DbError::HostKeyUnknown {
                        host_port: jump_hp,
                        fingerprint: jump_fp,
                    });
                }
                let _ = persist_known_host(kh_dir, &jump_hp, &jump_fp);
            }
        }

        // 2. Check primary SSH host against known_hosts / explicit trust_host_key.
        let host_port = format!("{}:{}", cfg.host, cfg.port);
        let kh_map = std::fs::read_to_string(kh_dir.join("known_hosts"))
            .map(|s| crate::ssh::knownhosts::parse(&s))
            .unwrap_or_default();
        let primary_already_trusted = matches!(
            crate::ssh::knownhosts::verify(&kh_map, &host_port, &fingerprint),
            crate::ssh::knownhosts::Verdict::Trusted
        );
        if !primary_already_trusted {
            let approved = cfg
                .trust_host_key
                .as_deref()
                .map(str::trim)
                .is_some_and(|t| !t.is_empty() && t == fingerprint);
            if !approved {
                let _ = handle
                    .disconnect(russh::Disconnect::ByApplication, "", "en")
                    .await;
                if let Some(jh) = jump_handle {
                    let _ = jh
                        .disconnect(russh::Disconnect::ByApplication, "", "en")
                        .await;
                }
                return Err(DbError::HostKeyUnknown {
                    host_port,
                    fingerprint,
                });
            }
            let _ = persist_known_host(kh_dir, &host_port, &fingerprint);
        }
    }

    let handle_arc = Arc::new(handle);
    let mut ssh_handles = vec![handle_arc.clone()];
    if let Some(jh) = jump_handle {
        ssh_handles.push(Arc::new(jh));
    }

    let cancel = CancellationToken::new();
    let bind = format!("127.0.0.1:{}", cfg.local_port);
    let target = format!("{target_host}:{target_port}");
    let fwd = open_local_forward_on_handle(handle_arc, &bind, &target, cancel.clone())
        .await
        .map_err(|e| DbError::ConnectFailed(format!("SSH local forward: {e}")))?;

    Ok(Arc::new(ManagedTransport {
        local_addr: fwd.bind_addr,
        cancel,
        accept_abort: fwd.abort,
        ssh_handles: std::sync::Mutex::new(ssh_handles),
        proxy_child: std::sync::Mutex::new(proxy_child),
        host_key_fingerprint: Some(fingerprint),
        on_drop: std::sync::Mutex::new(None),
    }))
}

fn validate_proxy_config(cfg: &ProxyTransportConfig, target_host: &str, target_port: u16) -> Result<(), DbError> {
    if cfg.host.trim().is_empty() || cfg.port == 0 {
        return Err(DbError::ConnectFailed(
            "Proxy host and port must be specified".into(),
        ));
    }
    if target_host.trim().is_empty() || target_port == 0 {
        return Err(DbError::ConnectFailed(
            "Target database host and port must be specified".into(),
        ));
    }
    if target_host.chars().any(|c| matches!(c, '\r' | '\n' | '\0') || c.is_whitespace()) {
        return Err(DbError::ConnectFailed(
            "Target host contains invalid control or whitespace characters".into(),
        ));
    }
    if let Some(ref u) = cfg.username {
        if u.chars().any(|c| matches!(c, '\r' | '\n' | '\0')) {
            return Err(DbError::ConnectFailed(
                "Proxy username contains invalid control characters".into(),
            ));
        }
    }
    if let Some(ref p) = cfg.password {
        if p.chars().any(|c| matches!(c, '\r' | '\n' | '\0')) {
            return Err(DbError::ConnectFailed(
                "Proxy password contains invalid control characters".into(),
            ));
        }
    }
    Ok(())
}

/// Dial `(target_host, target_port)` through a SOCKS5 proxy (RFC 1928 + RFC 1929).
pub(crate) async fn dial_via_socks5(
    cfg: &ProxyTransportConfig,
    target_host: &str,
    target_port: u16,
) -> Result<TcpStream, DbError> {
    validate_proxy_config(cfg, target_host, target_port)?;

    let mut stream = tokio::time::timeout(
        PROXY_CONNECT_TIMEOUT,
        TcpStream::connect((cfg.host.as_str(), cfg.port)),
    )
    .await
    .map_err(|_| DbError::ConnectFailed("SOCKS5 proxy connection timed out".into()))?
    .map_err(|e| DbError::ConnectFailed(format!("SOCKS5 proxy connect failed: {e}")))?;

    let has_creds = cfg
        .username
        .as_deref()
        .is_some_and(|u| !u.is_empty());

    // RFC 1928 greeting
    let greeting: &[u8] = if has_creds {
        &[0x05, 0x02, 0x00, 0x02]
    } else {
        &[0x05, 0x01, 0x00]
    };
    stream
        .write_all(greeting)
        .await
        .map_err(|e| DbError::ConnectFailed(format!("SOCKS5 greeting write failed: {e}")))?;

    let mut choice = [0u8; 2];
    tokio::time::timeout(PROXY_CONNECT_TIMEOUT, stream.read_exact(&mut choice))
        .await
        .map_err(|_| DbError::ConnectFailed("SOCKS5 handshake timed out".into()))?
        .map_err(|e| DbError::ConnectFailed(format!("SOCKS5 greeting read failed: {e}")))?;

    if choice[0] != 0x05 {
        return Err(DbError::ConnectFailed(format!(
            "SOCKS5 proxy returned unsupported version {}",
            choice[0]
        )));
    }
    match choice[1] {
        0x00 => {}
        0x02 => {
            // RFC 1929 username/password subnegotiation
            let user = cfg.username.as_deref().unwrap_or("");
            let pass = cfg.password.as_deref().unwrap_or("");
            if user.len() > 255 || pass.len() > 255 {
                return Err(DbError::ConnectFailed(
                    "SOCKS5 username/password exceeds 255 bytes".into(),
                ));
            }
            let mut auth_req = Vec::with_capacity(3 + user.len() + pass.len());
            auth_req.push(0x01);
            auth_req.push(user.len() as u8);
            auth_req.extend_from_slice(user.as_bytes());
            auth_req.push(pass.len() as u8);
            auth_req.extend_from_slice(pass.as_bytes());
            stream
                .write_all(&auth_req)
                .await
                .map_err(|e| DbError::ConnectFailed(format!("SOCKS5 auth write failed: {e}")))?;

            let mut auth_resp = [0u8; 2];
            tokio::time::timeout(PROXY_CONNECT_TIMEOUT, stream.read_exact(&mut auth_resp))
                .await
                .map_err(|_| DbError::ConnectFailed("SOCKS5 auth timed out".into()))?
                .map_err(|e| DbError::ConnectFailed(format!("SOCKS5 auth read failed: {e}")))?;
            if auth_resp[0] != 0x01 || auth_resp[1] != 0x00 {
                return Err(DbError::AuthFailed);
            }
        }
        0xFF => {
            return Err(DbError::ConnectFailed(
                "SOCKS5 proxy rejected all authentication methods".into(),
            ));
        }
        other => {
            return Err(DbError::ConnectFailed(format!(
                "SOCKS5 proxy selected unsupported auth method 0x{other:02x}"
            )));
        }
    }

    // RFC 1928 CONNECT request
    let mut req = Vec::with_capacity(7 + target_host.len());
    req.extend_from_slice(&[0x05, 0x01, 0x00]);
    if let Ok(ip4) = target_host.parse::<Ipv4Addr>() {
        req.push(0x01);
        req.extend_from_slice(&ip4.octets());
    } else if let Ok(ip6) = target_host.parse::<Ipv6Addr>() {
        req.push(0x04);
        req.extend_from_slice(&ip6.octets());
    } else {
        if target_host.len() > 255 {
            return Err(DbError::ConnectFailed(
                "SOCKS5 target hostname exceeds 255 bytes".into(),
            ));
        }
        req.push(0x03);
        req.push(target_host.len() as u8);
        req.extend_from_slice(target_host.as_bytes());
    }
    req.extend_from_slice(&target_port.to_be_bytes());
    stream
        .write_all(&req)
        .await
        .map_err(|e| DbError::ConnectFailed(format!("SOCKS5 CONNECT write failed: {e}")))?;

    let mut rep = [0u8; 4];
    tokio::time::timeout(PROXY_CONNECT_TIMEOUT, stream.read_exact(&mut rep))
        .await
        .map_err(|_| DbError::ConnectFailed("SOCKS5 CONNECT response timed out".into()))?
        .map_err(|e| DbError::ConnectFailed(format!("SOCKS5 CONNECT read failed: {e}")))?;

    if rep[0] != 0x05 {
        return Err(DbError::ConnectFailed(format!(
            "SOCKS5 CONNECT invalid reply version {}",
            rep[0]
        )));
    }
    if rep[1] != 0x00 {
        let reason = match rep[1] {
            0x01 => "general SOCKS server failure",
            0x02 => "connection not allowed by ruleset",
            0x03 => "network unreachable",
            0x04 => "host unreachable",
            0x05 => "connection refused",
            0x06 => "TTL expired",
            0x07 => "command not supported",
            0x08 => "address type not supported",
            _ => "unknown error",
        };
        return Err(DbError::ConnectFailed(format!(
            "SOCKS5 CONNECT failed ({}): {reason}",
            rep[1]
        )));
    }

    // Drain BND.ADDR + BND.PORT cleanly so the stream sits at byte 0 of DB traffic.
    let drain_len = match rep[3] {
        0x01 => 4 + 2,
        0x04 => 16 + 2,
        0x03 => {
            let mut l = [0u8; 1];
            stream
                .read_exact(&mut l)
                .await
                .map_err(|e| DbError::ConnectFailed(format!("SOCKS5 reply addr len failed: {e}")))?;
            l[0] as usize + 2
        }
        other => {
            return Err(DbError::ConnectFailed(format!(
                "SOCKS5 reply unknown address type 0x{other:02x}"
            )));
        }
    };
    let mut discard = vec![0u8; drain_len];
    stream
        .read_exact(&mut discard)
        .await
        .map_err(|e| DbError::ConnectFailed(format!("SOCKS5 reply addr read failed: {e}")))?;

    Ok(stream)
}

/// Dial `(target_host, target_port)` through an HTTP CONNECT proxy.
pub(crate) async fn dial_via_http_connect(
    cfg: &ProxyTransportConfig,
    target_host: &str,
    target_port: u16,
) -> Result<TcpStream, DbError> {
    validate_proxy_config(cfg, target_host, target_port)?;

    let mut stream = tokio::time::timeout(
        PROXY_CONNECT_TIMEOUT,
        TcpStream::connect((cfg.host.as_str(), cfg.port)),
    )
    .await
    .map_err(|_| DbError::ConnectFailed("HTTP proxy connection timed out".into()))?
    .map_err(|e| DbError::ConnectFailed(format!("HTTP proxy connect failed: {e}")))?;

    let authority = if target_host.contains(':') && !target_host.starts_with('[') {
        format!("[{target_host}]:{target_port}")
    } else {
        format!("{target_host}:{target_port}")
    };

    let mut req = format!(
        "CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\nProxy-Connection: Keep-Alive\r\n"
    );
    if let Some(ref user) = cfg.username.as_deref().filter(|u| !u.is_empty()) {
        let pass = cfg.password.as_deref().unwrap_or("");
        let encoded =
            base64::engine::general_purpose::STANDARD.encode(format!("{user}:{pass}").as_bytes());
        req.push_str(&format!("Proxy-Authorization: Basic {encoded}\r\n"));
    }
    req.push_str("\r\n");

    stream
        .write_all(req.as_bytes())
        .await
        .map_err(|e| DbError::ConnectFailed(format!("HTTP CONNECT write failed: {e}")))?;

    // Read byte-by-byte until `\r\n\r\n` so zero bytes of the tunneled DB banner are consumed.
    let mut header_buf = Vec::with_capacity(256);
    tokio::time::timeout(PROXY_CONNECT_TIMEOUT, async {
        let mut b = [0u8; 1];
        loop {
            stream
                .read_exact(&mut b)
                .await
                .map_err(|e| DbError::ConnectFailed(format!("HTTP CONNECT response read failed: {e}")))?;
            header_buf.push(b[0]);
            if header_buf.ends_with(b"\r\n\r\n") {
                return Ok(());
            }
            if header_buf.len() >= MAX_HTTP_CONNECT_HEADER_BYTES {
                return Err(DbError::ConnectFailed(
                    "HTTP CONNECT response header exceeded 8 KiB limit".into(),
                ));
            }
        }
    })
    .await
    .map_err(|_| DbError::ConnectFailed("HTTP CONNECT response timed out".into()))??;

    let header_str = String::from_utf8_lossy(&header_buf);
    let status_line = header_str.lines().next().unwrap_or("").trim();
    let status_code = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(0);

    if status_code == 407 {
        return Err(DbError::AuthFailed);
    }
    if !(200..300).contains(&status_code) {
        return Err(DbError::ConnectFailed(format!(
            "HTTP CONNECT proxy rejected tunnel: {status_line}"
        )));
    }

    Ok(stream)
}

#[derive(Clone, Copy)]
enum ProxyKind {
    Socks5,
    HttpConnect,
}

async fn establish_proxy_forward(
    kind: ProxyKind,
    cfg: &ProxyTransportConfig,
    target_host: &str,
    target_port: u16,
) -> Result<Arc<ManagedTransport>, DbError> {
    // Eager fail-closed dial: proves the proxy + credentials + target are reachable
    // BEFORE returning a local listener, and stashes this verified stream for the first client.
    let first_upstream = match kind {
        ProxyKind::Socks5 => dial_via_socks5(cfg, target_host, target_port).await?,
        ProxyKind::HttpConnect => dial_via_http_connect(cfg, target_host, target_port).await?,
    };

    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, cfg.local_port))
        .await
        .map_err(|e| DbError::ConnectFailed(format!("bind proxy forwarder: {e}")))?;
    let local_addr = listener
        .local_addr()
        .map_err(|e| DbError::ConnectFailed(e.to_string()))?;

    let cancel = CancellationToken::new();
    let cancel_loop = cancel.clone();
    let cfg_owned = cfg.clone();
    let target_host_owned = target_host.to_string();

    let task = tokio::spawn(async move {
        let mut stashed = Some(first_upstream);
        loop {
            let (mut inbound, _peer) = tokio::select! {
                biased;
                _ = cancel_loop.cancelled() => break,
                res = listener.accept() => match res {
                    Ok(v) => v,
                    Err(_) => break,
                },
            };
            let pre_dialed = stashed.take();
            let cfg_clone = cfg_owned.clone();
            let host_clone = target_host_owned.clone();
            let conn_cancel = cancel_loop.clone();
            tokio::spawn(async move {
                let mut upstream = match pre_dialed {
                    Some(s) => s,
                    None => {
                        let dial = async {
                            match kind {
                                ProxyKind::Socks5 => {
                                    dial_via_socks5(&cfg_clone, &host_clone, target_port).await
                                }
                                ProxyKind::HttpConnect => {
                                    dial_via_http_connect(&cfg_clone, &host_clone, target_port).await
                                }
                            }
                        };
                        tokio::select! {
                            biased;
                            _ = conn_cancel.cancelled() => return,
                            res = dial => match res {
                                Ok(s) => s,
                                Err(_) => return,
                            },
                        }
                    }
                };
                tokio::select! {
                    biased;
                    _ = conn_cancel.cancelled() => {}
                    _ = tokio::io::copy_bidirectional(&mut inbound, &mut upstream) => {}
                }
            });
        }
    });

    Ok(Arc::new(ManagedTransport {
        local_addr,
        cancel,
        accept_abort: task.abort_handle(),
        ssh_handles: std::sync::Mutex::new(Vec::new()),
        proxy_child: std::sync::Mutex::new(None),
        host_key_fingerprint: None,
        on_drop: std::sync::Mutex::new(None),
    }))
}

pub async fn establish_transport(
    cfg: &DbTransportConfig,
    target_host: &str,
    target_port: u16,
    known_hosts_dir: Option<&Path>,
) -> Result<Arc<ManagedTransport>, DbError> {
    match cfg {
        DbTransportConfig::Direct => Err(DbError::Unsupported(
            "Direct transport does not open a local forwarder".into(),
        )),
        DbTransportConfig::SshTunnel(ssh) => {
            establish_ssh_tunnel(ssh, target_host, target_port, known_hosts_dir).await
        }
        DbTransportConfig::Socks5(proxy) => {
            establish_proxy_forward(ProxyKind::Socks5, proxy, target_host, target_port).await
        }
        DbTransportConfig::HttpProxy(proxy) => {
            establish_proxy_forward(ProxyKind::HttpConnect, proxy, target_host, target_port).await
        }
    }
}

/// Ephemeral transport connectivity test (`db_test_transport`). Establishes the transport,
/// verifies end-to-end TCP reachability to `(target_host, target_port)`, and immediately
/// drops the tunnel + releases its local port before returning.
pub async fn test_transport(
    transport: &DbTransportConfig,
    target_host: &str,
    target_port: u16,
    known_hosts_dir: Option<&Path>,
) -> Result<TransportTestResult, DbError> {
    let target_host = target_host.trim();
    if target_host.is_empty() || target_port == 0 {
        return Err(DbError::ConnectFailed(
            "Target host and port must be specified".into(),
        ));
    }
    let started = Instant::now();
    let target_endpoint = format!("{target_host}:{target_port}");

    match transport {
        DbTransportConfig::Direct => {
            tokio::time::timeout(
                PROXY_CONNECT_TIMEOUT,
                TcpStream::connect((target_host, target_port)),
            )
            .await
            .map_err(|_| DbError::ConnectFailed("Direct target connection timed out".into()))?
            .map_err(|e| DbError::ConnectFailed(format!("Direct target unreachable: {e}")))?;
            Ok(TransportTestResult {
                ok: true,
                latency_ms: started.elapsed().as_millis() as u64,
                mode: "direct".into(),
                local_endpoint: None,
                target_endpoint,
                host_key_fingerprint: None,
            })
        }
        DbTransportConfig::SshTunnel(ssh) => {
            let managed =
                establish_ssh_tunnel(ssh, target_host, target_port, known_hosts_dir).await?;
            let local_ep = managed.local_addr().to_string();
            let fp = managed.host_key_fingerprint().map(str::to_string);

            // Prove real SSH direct-tcpip reachability to target_host:target_port!
            let handle = managed
                .ssh_handles
                .lock()
                .ok()
                .and_then(|g| g.first().cloned())
                .ok_or_else(|| DbError::ConnectFailed("SSH tunnel handle unavailable".into()))?;
            let probe = tokio::time::timeout(
                PROXY_CONNECT_TIMEOUT,
                handle.channel_open_direct_tcpip(
                    target_host.to_string(),
                    target_port as u32,
                    "127.0.0.1",
                    0,
                ),
            )
            .await
            .map_err(|_| DbError::ConnectFailed("SSH direct-tcpip probe timed out".into()))?
            .map_err(|e| {
                DbError::ConnectFailed(format!(
                    "SSH bastion reachable, but target {target_endpoint} failed: {e}"
                ))
            })?;
            drop(probe);
            drop(handle);
            drop(managed);
            tokio::task::yield_now().await;

            Ok(TransportTestResult {
                ok: true,
                latency_ms: started.elapsed().as_millis() as u64,
                mode: "sshTunnel".into(),
                local_endpoint: Some(local_ep),
                target_endpoint,
                host_key_fingerprint: fp,
            })
        }
        DbTransportConfig::Socks5(proxy) => {
            let stream = dial_via_socks5(proxy, target_host, target_port).await?;
            drop(stream);
            Ok(TransportTestResult {
                ok: true,
                latency_ms: started.elapsed().as_millis() as u64,
                mode: "socks5".into(),
                local_endpoint: None,
                target_endpoint,
                host_key_fingerprint: None,
            })
        }
        DbTransportConfig::HttpProxy(proxy) => {
            let stream = dial_via_http_connect(proxy, target_host, target_port).await?;
            drop(stream);
            Ok(TransportTestResult {
                ok: true,
                latency_ms: started.elapsed().as_millis() as u64,
                mode: "httpProxy".into(),
                local_endpoint: None,
                target_endpoint,
                host_key_fingerprint: None,
            })
        }
    }
}

/// Returns true if `host` refers to loopback or an unspecified local interface
/// (`127.0.0.0/8`, `::1`, `localhost`, `*.localhost`, `0.0.0.0`, `::`).
pub fn is_loopback_or_unspecified_host(host: &str) -> bool {
    let h = host
        .trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_ascii_lowercase();
    if h == "localhost" || h.ends_with(".localhost") || h == "0.0.0.0" || h == "::" {
        return true;
    }
    if let Ok(ip) = h.parse::<IpAddr>() {
        return ip.is_loopback() || ip.is_unspecified();
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_redacts_all_transport_secrets() {
        let ssh_cfg = DbTransportConfig::SshTunnel(SshTunnelConfig {
            ssh_host_id: Some("host-1".into()),
            host: "bastion.example.com".into(),
            port: 22,
            user: "ops".into(),
            auth: SshTunnelAuth::Password,
            secret: Some("SSH_SUPER_SECRET_1".into()),
            second_factor: Some("MFA_SECRET_2".into()),
            private_key: Some("-----BEGIN OPENSSH PRIVATE KEY-----SECRET3".into()),
            jump: Some(SshTunnelJumpConfig {
                host: "jump.example.com".into(),
                port: 2222,
                user: "jumpuser".into(),
                auth: SshTunnelAuth::Password,
                secret: Some("JUMP_SECRET_4".into()),
                second_factor: Some("JUMP_MFA_5".into()),
            }),
            proxy_command: None,
            local_port: 0,
            trust_host_key: None,
            trust_jump_host_key: None,
        });
        let dbg_ssh = format!("{ssh_cfg:?}");
        for needle in [
            "SSH_SUPER_SECRET_1",
            "MFA_SECRET_2",
            "SECRET3",
            "JUMP_SECRET_4",
            "JUMP_MFA_5",
        ] {
            assert!(
                !dbg_ssh.contains(needle),
                "Debug leaked secret '{needle}': {dbg_ssh}"
            );
        }
        assert!(dbg_ssh.contains("<redacted>"));
        assert!(dbg_ssh.contains("bastion.example.com"));

        let proxy_cfg = DbTransportConfig::Socks5(ProxyTransportConfig {
            host: "proxy.corp".into(),
            port: 1080,
            username: Some("alice".into()),
            password: Some("PROXY_PASSWORD_6".into()),
            local_port: 0,
        });
        let dbg_proxy = format!("{proxy_cfg:?}");
        assert!(!dbg_proxy.contains("PROXY_PASSWORD_6"));
        assert!(dbg_proxy.contains("<redacted>"));
        assert!(dbg_proxy.contains("proxy.corp"));
    }

    #[tokio::test]
    async fn invalid_proxy_fails_closed() {
        // 1. Empty proxy host / port 0
        let empty_proxy = DbTransportConfig::Socks5(ProxyTransportConfig {
            host: "".into(),
            port: 1080,
            username: None,
            password: None,
            local_port: 0,
        });
        assert!(matches!(
            establish_transport(&empty_proxy, "10.0.0.1", 5432, None).await,
            Err(DbError::ConnectFailed(_))
        ));

        // 2. CRLF injection in HTTP CONNECT target host is rejected before dialing
        let crlf_proxy = ProxyTransportConfig {
            host: "127.0.0.1".into(),
            port: 1,
            username: None,
            password: None,
            local_port: 0,
        };
        assert!(matches!(
            dial_via_http_connect(&crlf_proxy, "evil.com\r\nX-Injected: 1", 5432).await,
            Err(DbError::ConnectFailed(_))
        ));

        // 3. Proxy returning non-200 HTTP CONNECT fails closed
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            if let Ok((mut s, _)) = listener.accept().await {
                let mut buf = [0u8; 512];
                let _ = s.read(&mut buf).await;
                let _ = s.write_all(b"HTTP/1.1 403 Forbidden\r\n\r\n").await;
            }
        });
        let denied = DbTransportConfig::HttpProxy(ProxyTransportConfig {
            host: "127.0.0.1".into(),
            port: addr.port(),
            username: None,
            password: None,
            local_port: 0,
        });
        assert!(matches!(
            establish_transport(&denied, "10.0.0.1", 5432, None).await,
            Err(DbError::ConnectFailed(_))
        ));

        // 4. SOCKS5 auth rejection (RFC 1929 status != 0) fails closed with AuthFailed
        let s5_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let s5_addr = s5_listener.local_addr().unwrap();
        tokio::spawn(async move {
            if let Ok((mut s, _)) = s5_listener.accept().await {
                let mut buf = [0u8; 4];
                let _ = s.read_exact(&mut buf).await;
                let _ = s.write_all(&[0x05, 0x02]).await;
                let mut auth_buf = [0u8; 64];
                let _ = s.read(&mut auth_buf).await;
                let _ = s.write_all(&[0x01, 0x01]).await; // auth failure
            }
        });
        let bad_auth = DbTransportConfig::Socks5(ProxyTransportConfig {
            host: "127.0.0.1".into(),
            port: s5_addr.port(),
            username: Some("user".into()),
            password: Some("wrong".into()),
            local_port: 0,
        });
        assert!(matches!(
            establish_transport(&bad_auth, "10.0.0.1", 5432, None).await,
            Err(DbError::AuthFailed)
        ));
    }

    #[tokio::test]
    async fn proxy_command_rejects_shell_metacharacters_and_sh_c() {
        for (host, cmd) in [
            ("db;touch /tmp/pwn", "nc %h %p"),
            ("db|id", "nc %h %p"),
            ("10.0.0.1", "sh -c 'nc %h %p'"),
            ("10.0.0.1", "nc %h %p && id"),
        ] {
            let cfg = DbTransportConfig::SshTunnel(SshTunnelConfig {
                ssh_host_id: None,
                host: host.into(),
                port: 22,
                user: "ops".into(),
                auth: SshTunnelAuth::Password,
                secret: Some("pw".into()),
                second_factor: None,
                private_key: None,
                jump: None,
                proxy_command: Some(cmd.into()),
                local_port: 0,
                trust_host_key: None,
                trust_jump_host_key: None,
            });
            let err = establish_transport(&cfg, "10.0.0.2", 5432, None).await;
            assert!(
                matches!(err, Err(DbError::ConnectFailed(_))),
                "must reject dangerous proxy_command ({host}, {cmd}), got: {:?}",
                err.err()
            );
        }
    }

    #[test]
    fn prepare_effective_args_preserves_tls_sni_and_rewrites_h2_tcp() {
        let base = ConnectArgs {
            db_type: DatabaseType::Postgres,
            host: "pg.internal.corp".into(),
            port: 5432,
            user: "app".into(),
            database: Some("orders".into()),
            driver_profile: None,
            options: None,
            secret: None,
            ssl: true,
            ssl_mode: Some("verify-full".into()),
            ca_cert_path: None,
            ssl_reject_unauthorized: Some(true),
            transport: None,
            tls_server_name: None,
            ..Default::default()
        };
        let eff = prepare_effective_args(&base, 44444);
        assert_eq!(eff.host, "127.0.0.1");
        assert_eq!(eff.port, 44444);
        assert_eq!(eff.tls_server_name.as_deref(), Some("pg.internal.corp"));

        let h2 = ConnectArgs {
            db_type: DatabaseType::Jdbc,
            driver_profile: Some("h2".into()),
            database: Some("tcp://h2.internal:9092/mem:test".into()),
            ..base
        };
        let eff_h2 = prepare_effective_args(&h2, 45555);
        assert_eq!(
            eff_h2.database.as_deref(),
            Some("tcp://127.0.0.1:45555/mem:test")
        );
    }

    #[test]
    fn loopback_host_classifier_catches_aliases() {
        for h in ["127.0.0.1", "127.0.0.2", "::1", "[::1]", "localhost", "foo.localhost", "0.0.0.0", "::"] {
            assert!(is_loopback_or_unspecified_host(h), "should classify {h} as loopback/unspecified");
        }
        for h in ["10.0.0.1", "192.168.1.5", "db.example.com"] {
            assert!(!is_loopback_or_unspecified_host(h), "should NOT classify {h} as loopback");
        }
    }

    #[test]
    fn managed_driver_forwards_has_schemas_for_custom_jdbc_schemaless() {
        struct CustomSchemalessJdbcStub;
        #[async_trait]
        impl Driver for CustomSchemalessJdbcStub {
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
            async fn query(&self, _sql: &str, _max_rows: u32) -> Result<QueryResult, DbError> {
                Ok(QueryResult::default())
            }
            async fn list_schemas(&self) -> Result<Vec<String>, DbError> {
                Ok(vec!["default".into()])
            }
            async fn list_tables(&self, _schema: &str) -> Result<Vec<TableInfo>, DbError> {
                Ok(vec![])
            }
            async fn table_structure(
                &self,
                _schema: &str,
                _table: &str,
            ) -> Result<TableStructure, DbError> {
                Ok(TableStructure::default())
            }
            async fn er_relations(&self, _schema: &str) -> Result<Vec<ErRelation>, DbError> {
                Ok(vec![])
            }
        }

        let inner: Arc<dyn Driver> = Arc::new(CustomSchemalessJdbcStub);
        assert!(!inner.has_schemas());
        let managed = ManagedDriver::new(inner, None);
        assert!(
            !managed.has_schemas(),
            "ManagedDriver must forward inner.has_schemas() instead of falling back to trait default"
        );
    }
}
