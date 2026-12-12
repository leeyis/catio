use std::collections::HashMap;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::Serialize;
use serde_json::json;
use tokio::sync::Mutex;

use crate::db::driver::{ConnectArgs, Driver};
use crate::db::large_value::{
    LargeValueAccessError, LargeValueChunk, LargeValueStore,
};
use crate::db::task_history::{
    ExportDownloadTicket, OperationAccessError, OperationRegistry, TaskHistoryEntry,
};
use crate::db::query_control::{QueryGuard, RunningQueries};
use crate::db::query_session::{QuerySessionInfo, TransactionAction, TransactionState};
use crate::db::query_session_registry::{QuerySessions, SESSION_LEASE_SECONDS};
use crate::db::result::QueryResult;
use crate::db::safety::{
    classify_operation_for_guard, ConnectionParameterItem, ConnectionParametersInfo,
    ConnectionSafetyConfig, ConnectionSafetyState, GuardedDriver, WriteUnlockState,
};
use crate::db::{DatabaseType, DbError};
use crate::events::EventSink;

static QUERY_IDS: crate::db::ids::IdGen = crate::db::ids::IdGen::new("query");

/// Non-secret connection descriptor retained for `db_connection_parameters`, keepalive, and idle teardown.
/// Also holds an in-memory-only SHA-256 verification digest of the connect-time password (never logged,
/// persisted, or serialized; zeroed on Drop / disconnect) for `db_unlock_writes` confirmation.
struct ConnectionMeta {
    db_type: DatabaseType,
    driver_profile: Option<String>,
    host: String,
    port: u16,
    user: String,
    database: Option<String>,
    ssl: bool,
    ssl_mode: Option<String>,
    password_sha256: Option<[u8; 32]>,
    require_password_on_unlock: bool,
    last_activity: Arc<parking_lot::Mutex<Instant>>,
    liveness_sink: Option<Arc<dyn EventSink>>,
    watchdog: Option<tokio::task::JoinHandle<()>>,
}

impl Drop for ConnectionMeta {
    fn drop(&mut self) {
        if let Some(ref mut digest) = self.password_sha256 {
            digest.fill(0);
        }
        if let Some(handle) = self.watchdog.take() {
            handle.abort();
        }
    }
}

/// Snapshot emitted on `db://connection-liveness` via `OwnedWsEventSink` / `TauriSink`.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LivenessProbeResult {
    pub conn_id: String,
    pub status: String,
    pub latency_ms: Option<u64>,
    pub error: Option<String>,
    pub checked_at: u64,
}

pub struct ConnManager {
    pub conns: Arc<Mutex<HashMap<String, Arc<dyn Driver>>>>,
    safety: Arc<parking_lot::Mutex<HashMap<String, Arc<ConnectionSafetyState>>>>,
    meta: Arc<parking_lot::Mutex<HashMap<String, ConnectionMeta>>>,
    large_values: Arc<LargeValueStore>,
    pub operations: Arc<OperationRegistry>,
    pub running: RunningQueries,
    pub sessions: QuerySessions,
    pub schema_diffs: Arc<crate::db::schema_diff_runner::SchemaDiffStore>,
}

impl Default for ConnManager {
    fn default() -> Self {
        let running = RunningQueries::default();
        Self {
            conns: Arc::new(Mutex::new(HashMap::new())),
            safety: Arc::new(parking_lot::Mutex::new(HashMap::new())),
            meta: Arc::new(parking_lot::Mutex::new(HashMap::new())),
            large_values: Arc::new(LargeValueStore::default()),
            operations: Arc::new(OperationRegistry::default()),
            sessions: QuerySessions::new(running.clone()),
            running,
            schema_diffs: Arc::new(crate::db::schema_diff_runner::SchemaDiffStore::default()),
        }
    }
}

struct Deadline(Option<tokio::task::JoinHandle<()>>);
impl Drop for Deadline {
    fn drop(&mut self) {
        if let Some(task) = self.0.take() {
            task.abort();
        }
    }
}

fn unix_ms_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

impl ConnManager {
    /// Insert a driver with default non-read-only safety state (wrapped in `GuardedDriver`).
    pub async fn insert(&self, id: String, driver: Arc<dyn Driver>) {
        self.insert_with_config(id, driver, ConnectionSafetyConfig::default(), None)
            .await;
    }

    /// Insert a driver with explicit `ConnectionSafetyConfig` and optional per-owner `EventSink`.
    pub async fn insert_with_config(
        &self,
        id: String,
        driver: Arc<dyn Driver>,
        config: ConnectionSafetyConfig,
        liveness_sink: Option<Arc<dyn EventSink>>,
    ) {
        let db_type = driver.db_type();
        let synthetic = ConnectArgs {
            db_type,
            database: config.default_database.clone(),
            read_only: config.read_only,
            is_production: config.is_production,
            production_databases: config.production_databases.clone(),
            connect_timeout_secs: config.connect_timeout_secs,
            query_timeout_secs: config.query_timeout_secs,
            write_timeout_secs: config.write_timeout_secs,
            manual_transaction_timeout_secs: config.manual_transaction_timeout_secs,
            idle_disconnect_secs: config.idle_disconnect_secs,
            keepalive_interval_secs: config.keepalive_interval_secs,
            visible_database_patterns: config.visible_database_patterns.clone(),
            ..Default::default()
        };
        self.insert_from_args(id, driver, &synthetic, liveness_sink)
            .await;
    }

    /// Insert a driver using full non-secret `ConnectArgs` metadata + `GuardedDriver` wrapping.
    pub async fn insert_from_args(
        &self,
        id: String,
        driver: Arc<dyn Driver>,
        args: &ConnectArgs,
        liveness_sink: Option<Arc<dyn EventSink>>,
    ) {
        let config = ConnectionSafetyConfig::from_connect_args(args);
        let safety_state = ConnectionSafetyState::new(id.clone(), config.clone());
        let guarded: Arc<dyn Driver> = Arc::new(GuardedDriver::new(driver, safety_state.clone()));
        let last_activity = Arc::new(parking_lot::Mutex::new(Instant::now()));

        let keepalive_secs = config.keepalive_interval_secs.filter(|s| *s > 0);
        let idle_secs = config.idle_disconnect_secs.filter(|s| *s > 0);
        let watchdog = if keepalive_secs.is_some() || idle_secs.is_some() {
            let weak_conns = Arc::downgrade(&self.conns);
            let weak_safety = Arc::downgrade(&self.safety);
            let weak_meta = Arc::downgrade(&self.meta);
            let weak_large_values = Arc::downgrade(&self.large_values);
            let weak_schema_diffs = Arc::downgrade(&self.schema_diffs);
            let weak_operations = Arc::downgrade(&self.operations);
            let running = self.running.clone();
            let sessions = self.sessions.clone();
            let activity = last_activity.clone();
            let sink = liveness_sink.clone();
            let conn_id = id.clone();
            Some(tokio::spawn(async move {
                let tick_secs = match (keepalive_secs, idle_secs) {
                    (Some(k), Some(i)) => k.min(i).max(1),
                    (Some(k), None) => k.max(1),
                    (None, Some(i)) => i.min(5).max(1),
                    (None, None) => return,
                };
                let mut last_probe = Instant::now();
                loop {
                    tokio::time::sleep(Duration::from_secs(tick_secs)).await;
                    let (Some(conns_arc), Some(safety_arc), Some(meta_arc)) = (
                        weak_conns.upgrade(),
                        weak_safety.upgrade(),
                        weak_meta.upgrade(),
                    ) else {
                        break;
                    };
                    let driver_opt = conns_arc.lock().await.get(&conn_id).cloned();
                    let Some(drv) = driver_opt else {
                        break;
                    };

                    // 1. Idle disconnect check (explicitly excluding active query sessions & running queries)
                    if let Some(idle_limit) = idle_secs {
                        let idle_for = activity.lock().elapsed();
                        let has_busy_work = sessions.has_active_sessions(&conn_id)
                            || running.has_active(&conn_id)
                            || running.has_active(&format!("metadata:{conn_id}"))
                            || weak_operations
                                .upgrade()
                                .is_some_and(|ops| ops.has_active_for_connection(&conn_id));
                        if !has_busy_work && idle_for >= Duration::from_secs(idle_limit) {
                            if let Some(ref s) = sink {
                                s.emit(
                                    "db://connection-liveness",
                                    json!({
                                        "connId": conn_id,
                                        "status": "idle_disconnected",
                                        "checkedAt": unix_ms_now(),
                                    }),
                                );
                            }
                            if let Some(st) = safety_arc.lock().remove(&conn_id) {
                                st.revoke();
                            }
                            if let Some(lv) = weak_large_values.upgrade() {
                                lv.remove_for_connection(&conn_id);
                            }
                            if let Some(sd) = weak_schema_diffs.upgrade() {
                                sd.remove_for_connection(&conn_id);
                            }
                            if let Some(ops) = weak_operations.upgrade() {
                                ops.cancel_for_connection(&conn_id);
                            }
                            crate::db::data_compare::global_store().remove_for_connection(&conn_id);
                            crate::db::transfer_runner::transfer_plans()
                                .remove_for_connection(&conn_id);
                            let removed = conns_arc.lock().await.remove(&conn_id);
                            running.cancel_connection(&conn_id);
                            running.cancel_connection(&format!("metadata:{conn_id}"));
                            sessions.close_parent(&conn_id).await;
                            if let Some(d) = removed {
                                d.close();
                            }
                            // Remove meta entry last (detach handle first so dropping doesn't abort self mid-cleanup).
                            if let Some(mut m) = meta_arc.lock().remove(&conn_id) {
                                m.watchdog = None;
                            }
                            break;
                        }
                    }

                    // 2. Keepalive probe (emits db://connection-liveness via OwnedWsEventSink / TauriSink)
                    if let Some(interval) = keepalive_secs {
                        if last_probe.elapsed() >= Duration::from_secs(interval) {
                            last_probe = Instant::now();
                            let started = Instant::now();
                            let probe = tokio::time::timeout(Duration::from_secs(10), drv.test()).await;
                            let payload = match probe {
                                Ok(Ok(_)) => json!({
                                    "connId": conn_id,
                                    "status": "healthy",
                                    "latencyMs": started.elapsed().as_millis() as u64,
                                    "checkedAt": unix_ms_now(),
                                }),
                                Ok(Err(e)) => json!({
                                    "connId": conn_id,
                                    "status": "degraded",
                                    "latencyMs": started.elapsed().as_millis() as u64,
                                    "error": e.to_string(),
                                    "checkedAt": unix_ms_now(),
                                }),
                                Err(_) => json!({
                                    "connId": conn_id,
                                    "status": "disconnected",
                                    "error": "keepalive probe timed out",
                                    "checkedAt": unix_ms_now(),
                                }),
                            };
                            if let Some(ref s) = sink {
                                s.emit("db://connection-liveness", payload);
                            }
                        }
                    }
                }
            }))
        } else {
            None
        };

        let password_sha256 = args
            .secret
            .as_deref()
            .filter(|s| !s.is_empty())
            .map(|pw| {
                let d = ring::digest::digest(&ring::digest::SHA256, pw.as_bytes());
                let mut out = [0u8; 32];
                out.copy_from_slice(d.as_ref());
                out
            });
        let require_password_on_unlock = !args.save_password && password_sha256.is_some();

        let meta = ConnectionMeta {
            db_type: args.db_type,
            driver_profile: args.driver_profile.clone(),
            host: args.host.clone(),
            port: args.port,
            user: args.user.clone(),
            database: args.database.clone(),
            ssl: args.ssl,
            ssl_mode: args.ssl_mode.clone(),
            password_sha256,
            require_password_on_unlock,
            last_activity,
            liveness_sink,
            watchdog,
        };

        self.conns.lock().await.insert(id.clone(), guarded);
        self.safety.lock().insert(id.clone(), safety_state);
        self.meta.lock().insert(id, meta);
    }

    pub fn touch_activity(&self, id: &str) {
        if let Some(meta) = self.meta.lock().get(id) {
            *meta.last_activity.lock() = Instant::now();
        }
    }

    pub async fn get(&self, id: &str) -> Option<Arc<dyn Driver>> {
        self.touch_activity(id);
        self.conns.lock().await.get(id).cloned()
    }

    pub async fn safety_state(&self, id: &str) -> Option<Arc<ConnectionSafetyState>> {
        self.safety.lock().get(id).cloned()
    }

    pub async fn assert_write_allowed(
        &self,
        id: &str,
        action: &str,
        namespace: Option<&str>,
    ) -> Result<(), DbError> {
        let state = self
            .safety
            .lock()
            .get(id)
            .cloned()
            .ok_or_else(|| DbError::NotFound(id.to_string()))?;
        state.assert_write_allowed(action, namespace)
    }

    pub async fn unlock_writes(
        &self,
        id: &str,
        duration_secs: u64,
        reason: Option<String>,
    ) -> Result<WriteUnlockState, DbError> {
        self.unlock_writes_with_password(id, duration_secs, reason, None)
            .await
    }

    /// Grant a temporary write unlock, verifying `password` in constant time against the
    /// in-memory SHA-256 digest captured at connect time whenever a password is supplied or
    /// required (`save_password == false` with a non-empty connect password).
    pub async fn unlock_writes_with_password(
        &self,
        id: &str,
        duration_secs: u64,
        reason: Option<String>,
        password: Option<String>,
    ) -> Result<WriteUnlockState, DbError> {
        let state = self
            .safety
            .lock()
            .get(id)
            .cloned()
            .ok_or_else(|| DbError::NotFound(id.to_string()))?;
        let (expected_digest, require_pw) = {
            let metas = self.meta.lock();
            match metas.get(id) {
                Some(m) => (m.password_sha256, m.require_password_on_unlock),
                None => (None, false),
            }
        };
        if let Some(expected) = expected_digest {
            if let Some(pw) = password.as_deref() {
                let actual = ring::digest::digest(&ring::digest::SHA256, pw.as_bytes());
                #[allow(deprecated)]
                let eq = ring::constant_time::verify_slices_are_equal(actual.as_ref(), &expected);
                if eq.is_err() {
                    return Err(DbError::AuthFailed);
                }
            } else if require_pw {
                return Err(DbError::AuthFailed);
            }
        }
        state.unlock(duration_secs, reason)
    }

    pub async fn lock_writes(&self, id: &str) -> Result<WriteUnlockState, DbError> {
        let state = self
            .safety
            .lock()
            .get(id)
            .cloned()
            .ok_or_else(|| DbError::NotFound(id.to_string()))?;
        Ok(state.lock())
    }

    pub async fn write_unlock_state(&self, id: &str) -> Result<WriteUnlockState, DbError> {
        let state = self
            .safety
            .lock()
            .get(id)
            .cloned()
            .ok_or_else(|| DbError::NotFound(id.to_string()))?;
        Ok(state.state())
    }

    /// Run a one-shot liveness probe for `id` and emit `db://connection-liveness` through
    /// the connection's owner-scoped `EventSink` (or `override_sink`).
    pub async fn probe_connection_liveness(
        &self,
        id: &str,
        override_sink: Option<Arc<dyn EventSink>>,
    ) -> Result<LivenessProbeResult, DbError> {
        let drv = self
            .conns
            .lock()
            .await
            .get(id)
            .cloned()
            .ok_or_else(|| DbError::NotFound(id.to_string()))?;
        let sink = override_sink.or_else(|| {
            self.meta
                .lock()
                .get(id)
                .and_then(|m| m.liveness_sink.clone())
        });
        let started = Instant::now();
        let probe = tokio::time::timeout(Duration::from_secs(10), drv.test()).await;
        let checked_at = unix_ms_now();
        let result = match probe {
            Ok(Ok(_)) => LivenessProbeResult {
                conn_id: id.to_string(),
                status: "healthy".into(),
                latency_ms: Some(started.elapsed().as_millis() as u64),
                error: None,
                checked_at,
            },
            Ok(Err(e)) => LivenessProbeResult {
                conn_id: id.to_string(),
                status: "degraded".into(),
                latency_ms: Some(started.elapsed().as_millis() as u64),
                error: Some(e.to_string()),
                checked_at,
            },
            Err(_) => LivenessProbeResult {
                conn_id: id.to_string(),
                status: "disconnected".into(),
                latency_ms: None,
                error: Some("liveness probe timed out".into()),
                checked_at,
            },
        };
        if let Some(s) = sink {
            if let Ok(payload) = serde_json::to_value(&result) {
                s.emit("db://connection-liveness", payload);
            }
        }
        Ok(result)
    }

    /// Return non-secret connection parameters and best-effort read-only engine session settings.
    pub async fn connection_parameters(&self, id: &str) -> Result<ConnectionParametersInfo, DbError> {
        let drv = self
            .get(id)
            .await
            .ok_or_else(|| DbError::NotFound(id.to_string()))?;
        let safety_cfg = self
            .safety
            .lock()
            .get(id)
            .map(|s| s.config().clone())
            .unwrap_or_default();
        let (db_type, driver_profile, host, port, user, database, ssl, ssl_mode) = {
            let metas = self.meta.lock();
            if let Some(m) = metas.get(id) {
                (
                    m.db_type,
                    m.driver_profile.clone(),
                    m.host.clone(),
                    m.port,
                    m.user.clone(),
                    m.database.clone(),
                    m.ssl,
                    m.ssl_mode.clone(),
                )
            } else {
                (drv.db_type(), None, String::new(), 0, String::new(), None, false, None)
            }
        };

        let mut server_parameters = Vec::new();
        if let Ok(version) = tokio::time::timeout(Duration::from_secs(3), drv.test()).await {
            if let Ok(v) = version {
                server_parameters.push(ConnectionParameterItem {
                    name: "server_version".into(),
                    value: v,
                });
            }
        }
        // Best-effort read-only server session parameters (never fails the RPC).
        let probe_sql = match db_type {
            DatabaseType::Postgres => Some("SELECT name, setting FROM pg_settings WHERE name IN ('statement_timeout', 'idle_in_transaction_session_timeout', 'default_transaction_read_only', 'TimeZone') ORDER BY name"),
            DatabaseType::Mysql => Some("SELECT @@version AS version, @@time_zone AS time_zone, @@read_only AS read_only"),
            DatabaseType::Sqlite => Some("PRAGMA journal_mode"),
            _ => None,
        };
        if let Some(sql) = probe_sql {
            if let Ok(Ok(qr)) = tokio::time::timeout(Duration::from_secs(3), drv.query(sql, 20)).await {
                if qr.columns.len() == 2 && db_type == DatabaseType::Postgres {
                    for row in qr.rows {
                        if let (Some(k), Some(v)) = (row.first(), row.get(1)) {
                            server_parameters.push(ConnectionParameterItem {
                                name: k.as_str().map(str::to_string).unwrap_or_else(|| k.to_string()),
                                value: v.as_str().map(str::to_string).unwrap_or_else(|| v.to_string()),
                            });
                        }
                    }
                } else if let Some(first_row) = qr.rows.first() {
                    for (col, val) in qr.columns.iter().zip(first_row.iter()) {
                        server_parameters.push(ConnectionParameterItem {
                            name: col.name.clone(),
                            value: val.as_str().map(str::to_string).unwrap_or_else(|| val.to_string()),
                        });
                    }
                }
            }
        }

        Ok(ConnectionParametersInfo {
            conn_id: id.to_string(),
            db_type,
            driver_profile,
            host,
            port,
            user,
            database,
            ssl,
            ssl_mode,
            read_only: safety_cfg.read_only,
            is_production: safety_cfg.is_production,
            production_databases: safety_cfg.production_databases,
            connect_timeout_secs: safety_cfg.connect_timeout_secs,
            query_timeout_secs: safety_cfg.query_timeout_secs,
            write_timeout_secs: safety_cfg.write_timeout_secs,
            manual_transaction_timeout_secs: safety_cfg.manual_transaction_timeout_secs,
            idle_disconnect_secs: safety_cfg.idle_disconnect_secs,
            keepalive_interval_secs: safety_cfg.keepalive_interval_secs,
            visible_database_patterns: safety_cfg.visible_database_patterns,
            server_parameters,
        })
    }

    pub async fn remove(&self, id: &str) -> bool {
        // Revoke active write unlock grant immediately so no in-flight holder can reuse it.
        if let Some(state) = self.safety.lock().remove(id) {
            state.revoke();
        }
        // Deterministically purge all large-value handles & download tokens bound to this connection.
        self.large_values.remove_for_connection(id);
        // Deterministically purge all cached Schema Diff snapshots & plans referencing this connection.
        self.schema_diffs.remove_for_connection(id);
        // Deterministically cancel all active data jobs bound to this connection (WU-13).
        self.operations.cancel_for_connection(id);
        // Deterministically purge cached Data Compare snapshots & Transfer plans referencing this connection.
        crate::db::data_compare::global_store().remove_for_connection(id);
        crate::db::transfer_runner::transfer_plans().remove_for_connection(id);
        // Dropping ConnectionMeta aborts any keepalive/idle watchdog and zeroes password digest immediately.
        self.meta.lock().remove(id);

        let driver = {
            let mut connections = self.conns.lock().await;
            let driver = connections.remove(id);
            self.running.cancel_connection(id);
            self.running.cancel_connection(&format!("metadata:{id}"));
            driver
        };
        self.sessions.close_parent(id).await;
        if let Some(driver) = driver {
            driver.close();
            drop(driver);
            // Allow cancelled ManagedTransport accept loops to drop their TcpListener before returning.
            tokio::task::yield_now().await;
            true
        } else {
            false
        }
    }

    /// Lock order is connections -> session registry -> execution registry. No I/O under these locks.
    pub async fn open_query_session(&self, connection: &str) -> Result<QuerySessionInfo, DbError> {
        self.touch_activity(connection);
        let tx_timeout = self
            .safety
            .lock()
            .get(connection)
            .and_then(|s| s.config().manual_transaction_timeout_secs);
        let (driver, mut ticket) = {
            let connections = self.conns.lock().await;
            let driver = connections
                .get(connection)
                .cloned()
                .ok_or_else(|| DbError::NotFound(connection.into()))?;
            (driver, self.sessions.reserve_with_tx_timeout(connection, tx_timeout)?)
        };
        let cancel = ticket.cancel.clone();
        let child = tokio::select! {
            _ = cancel.cancelled() => return Err(DbError::Cancelled),
            created = tokio::time::timeout(Duration::from_secs(30), driver.fork_query_session()) =>
                created.map_err(|_| DbError::ConnectFailed("Opening a SQL session timed out".into()))??,
        };
        self.sessions.activate(&mut ticket, child)?;
        self.query_session_status(connection, &ticket.id).await
    }

    pub async fn close_query_session(&self, connection: &str, session: &str) -> Result<(), DbError> {
        if self.get(connection).await.is_none() {
            return Err(DbError::NotFound(connection.into()));
        }
        self.sessions.close(connection, session).await
    }

    pub async fn touch_query_session(&self, connection: &str, session: &str) -> Result<(), DbError> {
        let connections = self.conns.lock().await;
        if !connections.contains_key(connection) {
            return Err(DbError::NotFound(connection.into()));
        }
        self.sessions.touch(connection, session)
    }

    async fn session_driver(&self, connection: &str, session: &str) -> Result<Arc<dyn Driver>, DbError> {
        let connections = self.conns.lock().await;
        if !connections.contains_key(connection) {
            return Err(DbError::NotFound(connection.into()));
        }
        self.sessions.driver(connection, session)
    }

    pub async fn query_session_status(
        &self,
        connection: &str,
        session: &str,
    ) -> Result<QuerySessionInfo, DbError> {
        let driver = self.session_driver(connection, session).await?;
        let busy = self.running.has_active(session);
        let transaction_state = if self.sessions.is_auto_rolled_back(connection, session) {
            TransactionState::AutoRolledBack
        } else if busy {
            TransactionState::Unknown
        } else {
            tokio::time::timeout(Duration::from_secs(5), driver.transaction_state())
                .await
                .ok()
                .and_then(Result::ok)
                .unwrap_or(TransactionState::Unknown)
        };
        Ok(QuerySessionInfo {
            id: session.into(),
            transaction_state,
            busy,
            can_cancel: driver.supports_query_cancel(),
            supports_transactions: driver.capabilities().transactions,
            lease_seconds: SESSION_LEASE_SECONDS,
        })
    }

    async fn acquire(
        &self,
        connection: &str,
        session: Option<&str>,
        execution: &str,
    ) -> Result<(Arc<dyn Driver>, Option<Arc<Mutex<()>>>, QueryGuard), DbError> {
        self.touch_activity(connection);
        let connections = self.conns.lock().await;
        let main = connections
            .get(connection)
            .cloned()
            .ok_or_else(|| DbError::NotFound(connection.into()))?;
        if let Some(session) = session {
            let (driver, operation, guard) = self.sessions.acquire(connection, session, execution)?;
            Ok((driver, Some(operation), guard))
        } else {
            Ok((main, None, self.running.register(connection, execution)?))
        }
    }

    pub async fn cancel_query(&self, connection: &str, execution: &str) -> Result<(), DbError> {
        self.cancel_query_in_session(connection, execution, None).await
    }

    pub async fn cancel_query_in_session(
        &self,
        connection: &str,
        execution: &str,
        session: Option<&str>,
    ) -> Result<(), DbError> {
        let connections = self.conns.lock().await;
        let driver = connections
            .get(connection)
            .ok_or_else(|| DbError::NotFound(connection.into()))?;
        if let Some(session) = session {
            return self.sessions.cancel(connection, session, execution);
        }
        if !driver.supports_query_cancel() {
            return Err(DbError::Unsupported(
                "This engine cannot interrupt a running query; it is still executing".into(),
            ));
        }
        self.running.cancel(connection, execution)
    }

    pub async fn query(
        &self,
        connection: &str,
        sql: &str,
        max_rows: u32,
        namespace: Option<&str>,
        execution_id: Option<&str>,
        timeout_ms: Option<u64>,
    ) -> Result<QueryResult, DbError> {
        self.query_in_session(connection, sql, max_rows, namespace, execution_id, timeout_ms, None)
            .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn query_in_session(
        &self,
        connection: &str,
        sql: &str,
        max_rows: u32,
        namespace: Option<&str>,
        execution_id: Option<&str>,
        timeout_ms: Option<u64>,
        session: Option<&str>,
    ) -> Result<QueryResult, DbError> {
        let id = execution_id
            .map(str::to_string)
            .unwrap_or_else(|| QUERY_IDS.next());
        let (driver, operation, guard) = self.acquire(connection, session, &id).await?;
        let safety_cfg = self
            .safety
            .lock()
            .get(connection)
            .map(|s| s.config().clone())
            .unwrap_or_default();
        let is_write = !classify_operation_for_guard(driver.db_type(), sql).is_read_only;

        // Only pass connection-level client timeouts to engines where `supports_query_cancel() == true`
        // (avoids breaking the 7 non-cancellable engines with `Unsupported` when a default timeout is configured).
        let effective_timeout_ms = match timeout_ms {
            Some(explicit) => Some(explicit),
            None if driver.supports_query_cancel() => {
                if is_write {
                    safety_cfg
                        .write_timeout_secs
                        .or(safety_cfg.query_timeout_secs)
                        .filter(|s| *s > 0)
                        .map(|s| s.saturating_mul(1000))
                } else {
                    safety_cfg
                        .query_timeout_secs
                        .filter(|s| *s > 0)
                        .map(|s| s.saturating_mul(1000))
                }
            }
            None => None,
        };

        let res = Self::execute(
            driver.clone(),
            operation,
            guard,
            sql,
            max_rows.min(100_000),
            namespace,
            effective_timeout_ms,
            is_write,
        )
        .await;

        // Keep manual transaction timer in sync when SQL executes BEGIN/COMMIT/ROLLBACK inside a session.
        if let Some(sess_id) = session {
            if res.is_ok() {
                if let Ok(state) = tokio::time::timeout(Duration::from_secs(2), driver.transaction_state()).await {
                    match state {
                        Ok(TransactionState::Active | TransactionState::Manual) => {
                            self.sessions.mark_transaction_started(connection, sess_id);
                        }
                        Ok(TransactionState::Idle) => {
                            self.sessions.mark_transaction_ended(connection, sess_id);
                        }
                        _ => {}
                    }
                }
            }
        }
        res
    }

    pub async fn query_page_in_session(
        &self,
        connection: &str,
        session: &str,
        sql: &str,
        limit: u32,
        offset: u32,
        namespace: Option<&str>,
    ) -> Result<QueryResult, DbError> {
        let (driver, operation, guard) = self
            .acquire(connection, Some(session), &QUERY_IDS.next())
            .await?;
        let _operation = tokio::select! {
            _ = guard.token.cancelled() => return Err(DbError::Cancelled),
            lock = operation.expect("session operation lock").lock_owned() => lock
        };
        driver
            .paginated_query_cancellable(sql, limit, offset, namespace, guard.token.clone())
            .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn execute(
        driver: Arc<dyn Driver>,
        operation: Option<Arc<Mutex<()>>>,
        guard: QueryGuard,
        sql: &str,
        max_rows: u32,
        namespace: Option<&str>,
        timeout_ms: Option<u64>,
        is_write: bool,
    ) -> Result<QueryResult, DbError> {
        let timeout = timeout_ms.unwrap_or(0);
        if timeout > 86_400_000 {
            return Err(DbError::QueryFailed("Query timeout exceeds 24 hours".into()));
        }
        if timeout > 0 && !driver.supports_query_cancel() {
            return Err(DbError::Unsupported(
                "Query timeout requires native cancellation support".into(),
            ));
        }
        let timed_out = Arc::new(AtomicBool::new(false));
        let _deadline = Deadline(if timeout > 0 {
            let token = guard.token.clone();
            let expired = timed_out.clone();
            Some(tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(timeout)).await;
                expired.store(true, Ordering::SeqCst);
                token.cancel();
            }))
        } else {
            None
        });
        let result = async {
            if guard.token.is_cancelled() {
                return Err(DbError::Cancelled);
            }
            let _operation = if let Some(operation) = operation {
                Some(tokio::select! {
                    biased;
                    _ = guard.token.cancelled() => return Err(DbError::Cancelled),
                    lock = operation.lock_owned() => lock,
                })
            } else {
                None
            };
            if guard.token.is_cancelled() {
                return Err(DbError::Cancelled);
            }
            let started = Instant::now();
            let mut qr = driver
                .query_cancellable(sql, max_rows, namespace, guard.token.clone())
                .await?;
            if qr.timing.is_none() {
                let total_ms = started.elapsed().as_millis() as u64;
                qr.timing = Some(crate::db::result::QueryTiming {
                    total_ms,
                    execute_ms: Some(total_ms),
                    ..Default::default()
                });
            }
            Ok(qr)
        }
        .await;
        let normalized = match result {
            Err(DbError::NotFound(_)) if guard.token.is_cancelled() => Err(DbError::Cancelled),
            other => other,
        };
        match normalized {
            Err(DbError::Cancelled) if timed_out.load(Ordering::SeqCst) => {
                if is_write {
                    Err(DbError::WriteTimeoutUnknownOutcome(format!(
                        "write operation timed out after {timeout}ms; outcome is unknown — verify database state before retrying"
                    )))
                } else {
                    Err(DbError::TimedOut)
                }
            }
            other => other,
        }
    }

    pub async fn query_session_transaction(
        &self,
        connection: &str,
        session: &str,
        action: TransactionAction,
    ) -> Result<QuerySessionInfo, DbError> {
        if action != TransactionAction::Rollback {
            self.assert_write_allowed(
                connection,
                match action {
                    TransactionAction::Begin => "transaction BEGIN",
                    TransactionAction::Commit => "transaction COMMIT",
                    TransactionAction::Rollback => unreachable!(),
                },
                None,
            )
            .await?;
        }
        let (driver, operation, guard) = self
            .acquire(connection, Some(session), &QUERY_IDS.next())
            .await?;
        let _operation = tokio::select! {
            _ = guard.token.cancelled() => return Err(DbError::Cancelled),
            lock = operation.expect("session operation lock").lock_owned() => lock
        };
        let before = driver.transaction_state().await?;
        if action == TransactionAction::Begin && before != TransactionState::Idle {
            return Err(DbError::QueryFailed(
                "Cannot start another transaction: current state is active, failed, or unknown"
                    .into(),
            ));
        }
        if action == TransactionAction::Commit
            && !matches!(before, TransactionState::Active | TransactionState::Manual)
        {
            return Err(DbError::QueryFailed(
                "Commit requires a healthy active transaction; roll back a failed transaction"
                    .into(),
            ));
        }
        if before != TransactionState::Idle || action == TransactionAction::Begin {
            driver.transaction_command(action, guard.token.clone()).await?;
        }
        match action {
            TransactionAction::Begin => self.sessions.mark_transaction_started(connection, session),
            TransactionAction::Commit | TransactionAction::Rollback => {
                self.sessions.mark_transaction_ended(connection, session)
            }
        }
        let state = driver
            .transaction_state()
            .await
            .unwrap_or(TransactionState::Unknown);
        Ok(QuerySessionInfo {
            id: session.into(),
            transaction_state: state,
            busy: false,
            can_cancel: driver.supports_query_cancel(),
            supports_transactions: driver.capabilities().transactions,
            lease_seconds: SESSION_LEASE_SECONDS,
        })
    }

    pub async fn search_metadata(
        &self,
        connection: &str,
        pattern: &str,
        limit: usize,
        execution: &str,
    ) -> Result<crate::db::metadata::ObjectSearch, DbError> {
        self.touch_activity(connection);
        let (driver, guard) = {
            let connections = self.conns.lock().await;
            let driver = connections
                .get(connection)
                .cloned()
                .ok_or_else(|| DbError::NotFound(connection.into()))?;
            (
                driver,
                self.running
                    .register(&format!("metadata:{connection}"), execution)?,
            )
        };
        crate::db::metadata::search(driver, pattern, limit, guard.token.clone()).await
    }

    pub async fn cancel_metadata(&self, connection: &str, execution: &str) -> Result<(), DbError> {
        let connections = self.conns.lock().await;
        if !connections.contains_key(connection) {
            return Err(DbError::NotFound(connection.into()));
        }
        self.running.cancel(&format!("metadata:{connection}"), execution)
    }

    // ── Large-value externalization & streaming (WU-04) ──────────────────────

    /// Externalize oversized cells (`> threshold_bytes`) at UI display RPC exits only.
    pub fn externalize_large_values(
        &self,
        conn_id: &str,
        owner_id: Option<i64>,
        result: &mut QueryResult,
        threshold_bytes: usize,
    ) {
        self.large_values
            .externalize_query_result(conn_id, owner_id, result, threshold_bytes);
    }

    pub fn read_large_value_chunk(
        &self,
        conn_id: &str,
        owner_id: Option<i64>,
        handle_id: &str,
        offset: u64,
        length: u64,
    ) -> Result<LargeValueChunk, DbError> {
        self.large_values
            .read_chunk(conn_id, owner_id, handle_id, offset, length)
            .map_err(DbError::from)
    }

    pub fn read_large_value_chunk_checked(
        &self,
        conn_id: &str,
        owner_id: Option<i64>,
        handle_id: &str,
        offset: u64,
        length: u64,
    ) -> Result<LargeValueChunk, LargeValueAccessError> {
        self.large_values
            .read_chunk(conn_id, owner_id, handle_id, offset, length)
    }

    pub fn read_large_value_all(
        &self,
        conn_id: &str,
        owner_id: Option<i64>,
        handle_id: &str,
    ) -> Result<(Arc<Vec<u8>>, String, bool), DbError> {
        self.large_values
            .read_all(conn_id, owner_id, handle_id)
            .map_err(DbError::from)
    }

    pub fn issue_large_value_download_token_checked(
        &self,
        conn_id: &str,
        owner_id: Option<i64>,
        handle_id: &str,
    ) -> Result<(String, u64, String), LargeValueAccessError> {
        self.large_values
            .issue_download_token(conn_id, owner_id, handle_id)
    }

    pub fn consume_large_value_download_token(
        &self,
        token: &str,
        requester_owner_id: Option<i64>,
    ) -> Result<(Arc<Vec<u8>>, String, bool), LargeValueAccessError> {
        self.large_values
            .consume_download_token(token, requester_owner_id)
    }

    pub fn release_large_value(
        &self,
        conn_id: &str,
        owner_id: Option<i64>,
        handle_id: &str,
    ) -> Result<(), DbError> {
        self.large_values
            .release(conn_id, owner_id, handle_id)
            .map_err(DbError::from)
    }

    pub fn release_large_value_checked(
        &self,
        conn_id: &str,
        owner_id: Option<i64>,
        handle_id: &str,
    ) -> Result<(), LargeValueAccessError> {
        self.large_values.release(conn_id, owner_id, handle_id)
    }

    pub fn remove_large_values_for_owner(&self, owner_id: i64) -> usize {
        self.large_values.remove_for_owner(owner_id)
    }

    // ── WU-08: Dual-mode full-DB search (cancelable via `db_cancel_metadata`) ──

    pub async fn search_data(
        &self,
        connection: &str,
        schema: Option<&str>,
        keyword: &str,
        tables: Option<&[String]>,
        limit_per_table: u32,
        execution_id: Option<&str>,
    ) -> Result<crate::db::db_search::DbDataSearchResult, DbError> {
        self.touch_activity(connection);
        let (driver, guard) = {
            let connections = self.conns.lock().await;
            let driver = connections
                .get(connection)
                .cloned()
                .ok_or_else(|| DbError::NotFound(connection.into()))?;
            let guard = match execution_id.map(str::trim).filter(|s| !s.is_empty()) {
                Some(exec_id) => Some(
                    self.running
                        .register(&format!("metadata:{connection}"), exec_id)?,
                ),
                None => None,
            };
            (driver, guard)
        };
        let cancel = guard
            .as_ref()
            .map(|g| g.token.clone())
            .unwrap_or_else(tokio_util::sync::CancellationToken::new);
        crate::db::db_search::search_data(driver, schema, keyword, tables, limit_per_table, cancel)
            .await
    }

    pub async fn search_structure(
        &self,
        connection: &str,
        schema: Option<&str>,
        keyword: &str,
        execution_id: Option<&str>,
    ) -> Result<crate::db::db_search::DbStructureSearchResult, DbError> {
        self.touch_activity(connection);
        let (driver, guard) = {
            let connections = self.conns.lock().await;
            let driver = connections
                .get(connection)
                .cloned()
                .ok_or_else(|| DbError::NotFound(connection.into()))?;
            let guard = match execution_id.map(str::trim).filter(|s| !s.is_empty()) {
                Some(exec_id) => Some(
                    self.running
                        .register(&format!("metadata:{connection}"), exec_id)?,
                ),
                None => None,
            };
            (driver, guard)
        };
        let cancel = guard
            .as_ref()
            .map(|g| g.token.clone())
            .unwrap_or_else(tokio_util::sync::CancellationToken::new);
        crate::db::db_search::search_structure(driver, schema, keyword, cancel).await
    }

    // ── WU-11: Schema Diff owner purge hook (called by `server.rs::user_delete`) ──

    pub fn remove_schema_diffs_for_owner(&self, owner_id: i64) -> usize {
        self.schema_diffs.remove_for_owner(owner_id)
    }

    // ── WU-13: Unified OperationRegistry & Export Download Tokens ────────────

    pub fn operations(&self) -> Arc<OperationRegistry> {
        self.operations.clone()
    }

    pub fn cancel_operation_checked(
        &self,
        operation_id: &str,
        owner_id: Option<i64>,
    ) -> Result<bool, OperationAccessError> {
        self.operations.cancel(operation_id, owner_id)
    }

    pub fn list_task_history(
        &self,
        dir: &std::path::Path,
        owner_id: Option<i64>,
        limit: Option<usize>,
    ) -> Vec<TaskHistoryEntry> {
        self.operations.list_history(dir, owner_id, limit)
    }

    pub fn consume_export_download_token(
        &self,
        token: &str,
        requester_owner_id: Option<i64>,
    ) -> Result<ExportDownloadTicket, OperationAccessError> {
        self.operations
            .consume_export_download_token(token, requester_owner_id)
    }

    pub fn remove_operations_for_owner(&self, owner_id: i64) -> usize {
        self.operations.remove_for_owner(owner_id)
    }
}
