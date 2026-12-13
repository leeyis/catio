//! Full-path database read-only gate (`GuardedDriver`) & connection safety state (`WU-02`).
//!
//! Structural invariant:
//! - Every `Arc<dyn Driver>` inserted into `ConnManager` is wrapped in `GuardedDriver` sharing
//!   an `Arc<ConnectionSafetyState>`.
//! - `fork_query_session()` wraps the forked child driver with the SAME `Arc<ConnectionSafetyState>`,
//!   so unlocking, locking, expiry, or `ConnManager::remove` immediately propagates to all child
//!   query sessions.
//! - Unlock grants live strictly in memory (never persisted, never logged in secrets/profiles),
//!   are scoped to one `connId`, expire deterministically, and are revoked on disconnect.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use crate::db::capabilities::Capabilities;
use crate::db::driver::{
    ConnectArgs, Driver, ErRelation, ExtendedObjects, KeyspaceInfo, NativeDdlResult,
    StatementBatch, TableInfo, TableStructure,
};
use crate::db::drivers::es_query;
use crate::db::drivers::mongo_shell::{self, MongoCommand};
use crate::db::query_session::{TransactionAction, TransactionState};
use crate::db::result::QueryResult;
use crate::db::sql::risk::{classify_engine_operation, classify_sql_risk, SqlRiskAssessment};
use crate::db::{DatabaseType, DbError};

/// Maximum allowed single temporary unlock duration (24 hours).
pub const MAX_UNLOCK_DURATION_SECS: u64 = 24 * 60 * 60;

/// Per-connection safety & lifecycle configuration extracted from `ConnectArgs`.
/// Contains ZERO secrets.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConnectionSafetyConfig {
    pub read_only: bool,
    pub is_production: bool,
    #[serde(default)]
    pub default_database: Option<String>,
    pub production_databases: Vec<String>,
    pub connect_timeout_secs: Option<u64>,
    pub query_timeout_secs: Option<u64>,
    pub write_timeout_secs: Option<u64>,
    pub manual_transaction_timeout_secs: Option<u64>,
    pub idle_disconnect_secs: Option<u64>,
    pub keepalive_interval_secs: Option<u64>,
    pub visible_database_patterns: Vec<String>,
}

impl ConnectionSafetyConfig {
    pub fn from_connect_args(args: &ConnectArgs) -> Self {
        Self {
            read_only: args.read_only,
            is_production: args.is_production,
            default_database: args
                .database
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            production_databases: args
                .production_databases
                .iter()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect(),
            connect_timeout_secs: args.connect_timeout_secs,
            query_timeout_secs: args.query_timeout_secs,
            write_timeout_secs: args.write_timeout_secs,
            manual_transaction_timeout_secs: args.manual_transaction_timeout_secs,
            idle_disconnect_secs: args.idle_disconnect_secs,
            keepalive_interval_secs: args.keepalive_interval_secs,
            visible_database_patterns: args
                .visible_database_patterns
                .iter()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect(),
        }
    }
}

/// In-memory temporary write-unlock lease bound to one `connId`.
#[derive(Debug, Clone)]
pub struct WriteUnlockGrant {
    pub expires_at: Instant,
    pub expires_at_unix_ms: u64,
    pub reason: String,
    pub audit_id: String,
}

/// Serializable state returned by `db_unlock_writes`, `db_lock_writes`, and `db_write_unlock_state`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct WriteUnlockState {
    pub conn_id: String,
    pub read_only: bool,
    pub is_production: bool,
    pub unlocked: bool,
    pub remaining_secs: u64,
    pub expires_at_unix_ms: Option<u64>,
    pub reason: Option<String>,
    pub audit_id: Option<String>,
}

/// Non-secret connection parameter summary returned by `db_connection_parameters`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConnectionParameterItem {
    pub name: String,
    pub value: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConnectionParametersInfo {
    pub conn_id: String,
    pub db_type: DatabaseType,
    pub driver_profile: Option<String>,
    pub host: String,
    pub port: u16,
    pub user: String,
    pub database: Option<String>,
    pub ssl: bool,
    pub ssl_mode: Option<String>,
    pub read_only: bool,
    pub is_production: bool,
    pub production_databases: Vec<String>,
    pub connect_timeout_secs: Option<u64>,
    pub query_timeout_secs: Option<u64>,
    pub write_timeout_secs: Option<u64>,
    pub manual_transaction_timeout_secs: Option<u64>,
    pub idle_disconnect_secs: Option<u64>,
    pub keepalive_interval_secs: Option<u64>,
    pub visible_database_patterns: Vec<String>,
    pub server_parameters: Vec<ConnectionParameterItem>,
}

/// Shared safety state for one live connection (`connId`) and all its forked query sessions.
pub struct ConnectionSafetyState {
    conn_id: String,
    config: ConnectionSafetyConfig,
    grant: Mutex<Option<WriteUnlockGrant>>,
    revoked: AtomicBool,
}

impl ConnectionSafetyState {
    pub fn new(conn_id: String, config: ConnectionSafetyConfig) -> Arc<Self> {
        Arc::new(Self {
            conn_id,
            config,
            grant: Mutex::new(None),
            revoked: AtomicBool::new(false),
        })
    }

    pub fn conn_id(&self) -> &str {
        &self.conn_id
    }

    pub fn config(&self) -> &ConnectionSafetyConfig {
        &self.config
    }

    /// True if read-only protection applies to the connection or the targeted namespace/database.
    /// When `namespace` is `None`/empty, falls back to `default_database` so `production_databases`
    /// cannot be silently bypassed by calls omitting an explicit namespace.
    pub fn is_read_only_effective(&self, namespace: Option<&str>) -> bool {
        if self.config.read_only {
            return true;
        }
        let target_ns = namespace
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                self.config
                    .default_database
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            });
        if let Some(ns) = target_ns {
            if self
                .config
                .production_databases
                .iter()
                .any(|db| db.eq_ignore_ascii_case(ns))
            {
                return true;
            }
        }
        false
    }

    /// True iff an unrevoked, non-expired temporary unlock grant is active right now.
    pub fn has_active_unlock(&self) -> bool {
        if self.revoked.load(Ordering::SeqCst) {
            self.grant.lock().take();
            return false;
        }
        let mut slot = self.grant.lock();
        match slot.as_ref() {
            Some(g) if Instant::now() < g.expires_at => true,
            Some(_) => {
                slot.take();
                false
            }
            None => false,
        }
    }

    /// Grant a temporary write unlock for `duration_secs` (in-memory only, scoped to this `connId`).
    pub fn unlock(&self, duration_secs: u64, reason: Option<String>) -> Result<WriteUnlockState, DbError> {
        if self.revoked.load(Ordering::SeqCst) {
            return Err(DbError::NotFound(self.conn_id.clone()));
        }
        if duration_secs == 0 || duration_secs > MAX_UNLOCK_DURATION_SECS {
            return Err(DbError::QueryFailed(format!(
                "unlock duration must be between 1 and {MAX_UNLOCK_DURATION_SECS} seconds"
            )));
        }
        let now_instant = Instant::now();
        let expires_at = now_instant + Duration::from_secs(duration_secs);
        let now_unix_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        let expires_at_unix_ms = now_unix_ms.saturating_add(duration_secs.saturating_mul(1000));
        let audit_id = format!("unlock-{:032x}", rand::random::<u128>());
        let cleaned_reason = reason
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("temporary write unlock")
            .to_string();

        *self.grant.lock() = Some(WriteUnlockGrant {
            expires_at,
            expires_at_unix_ms,
            reason: cleaned_reason,
            audit_id,
        });
        Ok(self.state())
    }

    /// Immediately re-lock writes by clearing any active unlock grant.
    pub fn lock(&self) -> WriteUnlockState {
        self.grant.lock().take();
        self.state()
    }

    /// Permanently revoke on disconnect (`ConnManager::remove`), preventing any stale holder from unlocking.
    pub fn revoke(&self) {
        self.revoked.store(true, Ordering::SeqCst);
        self.grant.lock().take();
    }

    /// Snapshot of current read-only / unlock countdown state.
    pub fn state(&self) -> WriteUnlockState {
        if self.revoked.load(Ordering::SeqCst) {
            self.grant.lock().take();
            return WriteUnlockState {
                conn_id: self.conn_id.clone(),
                read_only: self.config.read_only,
                is_production: self.config.is_production,
                unlocked: false,
                remaining_secs: 0,
                expires_at_unix_ms: None,
                reason: None,
                audit_id: None,
            };
        }
        let mut slot = self.grant.lock();
        let now = Instant::now();
        match slot.as_ref() {
            Some(g) if now < g.expires_at => {
                let remaining = g.expires_at.saturating_duration_since(now);
                let remaining_secs = remaining.as_secs().max(1);
                WriteUnlockState {
                    conn_id: self.conn_id.clone(),
                    read_only: self.config.read_only,
                    is_production: self.config.is_production,
                    unlocked: true,
                    remaining_secs,
                    expires_at_unix_ms: Some(g.expires_at_unix_ms),
                    reason: Some(g.reason.clone()),
                    audit_id: Some(g.audit_id.clone()),
                }
            }
            Some(_) => {
                slot.take();
                WriteUnlockState {
                    conn_id: self.conn_id.clone(),
                    read_only: self.config.read_only,
                    is_production: self.config.is_production,
                    unlocked: false,
                    remaining_secs: 0,
                    expires_at_unix_ms: None,
                    reason: None,
                    audit_id: None,
                }
            }
            None => WriteUnlockState {
                conn_id: self.conn_id.clone(),
                read_only: self.config.read_only,
                is_production: self.config.is_production,
                unlocked: false,
                remaining_secs: 0,
                expires_at_unix_ms: None,
                reason: None,
                audit_id: None,
            },
        }
    }

    /// Enforce read-only gate for an explicit write command/operation.
    pub fn assert_write_allowed(&self, action: &str, namespace: Option<&str>) -> Result<(), DbError> {
        if !self.is_read_only_effective(namespace) {
            return Ok(());
        }
        if self.has_active_unlock() {
            return Ok(());
        }
        Err(DbError::ReadOnlyBlocked {
            conn_id: self.conn_id.clone(),
            reason: action.to_string(),
        })
    }

    /// Enforce read-only gate for an engine query/command string by dispatching fail-closed per `DatabaseType`.
    pub fn assert_operation_allowed(
        &self,
        db: DatabaseType,
        input: &str,
        namespace: Option<&str>,
    ) -> Result<(), DbError> {
        if !self.is_read_only_effective(namespace) {
            return Ok(());
        }
        if self.has_active_unlock() {
            return Ok(());
        }
        let assessment = classify_operation_for_guard(db, input);
        if assessment.is_read_only {
            Ok(())
        } else {
            Err(DbError::ReadOnlyBlocked {
                conn_id: self.conn_id.clone(),
                reason: assessment.reason,
            })
        }
    }
}

/// Recursively inspects a JSON value for MongoDB `$out` or `$merge` write stages.
fn json_contains_mongo_write_stage(val: &serde_json::Value) -> bool {
    match val {
        serde_json::Value::Object(map) => map.iter().any(|(k, v)| {
            k.eq_ignore_ascii_case("$out")
                || k.eq_ignore_ascii_case("$merge")
                || json_contains_mongo_write_stage(v)
        }),
        serde_json::Value::Array(arr) => arr.iter().any(json_contains_mongo_write_stage),
        _ => false,
    }
}

/// Fail-closed engine operation classifier combining AST/parser checks with `db::sql::risk`.
pub fn classify_operation_for_guard(db: DatabaseType, input: &str) -> SqlRiskAssessment {
    match db {
        DatabaseType::Mongodb => {
            if input.trim().is_empty() {
                return classify_engine_operation(db, input);
            }
            if let Ok(cmd) = mongo_shell::parse(input) {
                match cmd {
                    MongoCommand::Find { .. }
                    | MongoCommand::Count { .. }
                    | MongoCommand::GetIndexes { .. } => SqlRiskAssessment {
                        level: crate::db::sql::risk::SqlRiskLevel::ReadOnly,
                        is_read_only: true,
                        is_ddl: false,
                        is_destructive: false,
                        statement_count: 1,
                        reason: "read-only MongoDB shell command".into(),
                    },
                    MongoCommand::Aggregate { pipeline, .. } => {
                        if json_contains_mongo_write_stage(&pipeline) {
                            SqlRiskAssessment {
                                level: crate::db::sql::risk::SqlRiskLevel::HighRiskWrite,
                                is_read_only: false,
                                is_ddl: false,
                                is_destructive: true,
                                statement_count: 1,
                                reason: "MongoDB aggregate pipeline contains $out or $merge write stage".into(),
                            }
                        } else {
                            SqlRiskAssessment {
                                level: crate::db::sql::risk::SqlRiskLevel::ReadOnly,
                                is_read_only: true,
                                is_ddl: false,
                                is_destructive: false,
                                statement_count: 1,
                                reason: "read-only MongoDB aggregate pipeline".into(),
                            }
                        }
                    }
                    MongoCommand::InsertOne { .. }
                    | MongoCommand::InsertMany { .. }
                    | MongoCommand::UpdateOne { .. }
                    | MongoCommand::UpdateMany { .. } => SqlRiskAssessment {
                        level: crate::db::sql::risk::SqlRiskLevel::SafeWrite,
                        is_read_only: false,
                        is_ddl: false,
                        is_destructive: false,
                        statement_count: 1,
                        reason: "mutating MongoDB write command".into(),
                    },
                    MongoCommand::DeleteOne { .. } | MongoCommand::DeleteMany { .. } => SqlRiskAssessment {
                        level: crate::db::sql::risk::SqlRiskLevel::HighRiskWrite,
                        is_read_only: false,
                        is_ddl: false,
                        is_destructive: true,
                        statement_count: 1,
                        reason: "destructive MongoDB delete command".into(),
                    },
                }
            } else {
                // Fallback to fail-closed lexical Mongo classifier (handles JSON/runCommand/unknown).
                classify_engine_operation(db, input)
            }
        }
        DatabaseType::Elasticsearch => {
            // Also validate `POST /_sql` JSON body `"query"` fail-closed so a non-read-only SQL
            // cannot sneak inside an ES `_sql` POST body.
            let base = classify_engine_operation(db, input);
            if !base.is_read_only {
                return base;
            }
            if let Some(Ok(rest)) = es_query::parse_rest(input) {
                if rest.method.eq_ignore_ascii_case("POST") {
                    let norm = rest.path.split('?').next().unwrap_or("").trim_end_matches('/');
                    if norm == "/_sql" || norm.ends_with("/_sql") {
                        if let Some(q) = rest
                            .body
                            .as_ref()
                            .and_then(|b| b.get("query"))
                            .and_then(|v| v.as_str())
                        {
                            let inner = classify_sql_risk(DatabaseType::Postgres, q);
                            if !inner.is_read_only {
                                return inner;
                            }
                        }
                    }
                }
            }
            base
        }
        _ => classify_engine_operation(db, input),
    }
}

/// Structural read-only decorator wrapping every `Arc<dyn Driver>` managed by `ConnManager`.
pub struct GuardedDriver {
    inner: Arc<dyn Driver>,
    safety: Arc<ConnectionSafetyState>,
}

impl GuardedDriver {
    pub fn new(inner: Arc<dyn Driver>, safety: Arc<ConnectionSafetyState>) -> Self {
        Self { inner, safety }
    }

    pub fn safety(&self) -> &Arc<ConnectionSafetyState> {
        &self.safety
    }
}

#[async_trait]
impl Driver for GuardedDriver {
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
        self.safety
            .assert_operation_allowed(self.db_type(), sql, None)?;
        self.inner.query(sql, max_rows).await
    }

    async fn ensure_atomic_table(&self, schema: Option<&str>, table: &str) -> Result<(), DbError> {
        self.inner.ensure_atomic_table(schema, table).await
    }

    fn close(&self) {
        self.inner.close();
    }

    async fn fork_query_session(&self) -> Result<Arc<dyn Driver>, DbError> {
        let child = self.inner.fork_query_session().await?;
        Ok(Arc::new(GuardedDriver::new(child, self.safety.clone())))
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
        // ROLLBACK is always permitted so stalled or expired transactions can always unwind safely.
        if action != TransactionAction::Rollback {
            self.safety.assert_write_allowed(
                match action {
                    TransactionAction::Begin => "transaction BEGIN",
                    TransactionAction::Commit => "transaction COMMIT",
                    TransactionAction::Rollback => unreachable!(),
                },
                None,
            )?;
        }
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
        self.safety
            .assert_operation_allowed(self.db_type(), sql, namespace)?;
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
        self.safety
            .assert_operation_allowed(self.db_type(), sql, default_namespace)?;
        self.inner
            .query_with_default_namespace(sql, max_rows, default_namespace)
            .await
    }

    async fn exec_batch(&self, statements: &[String]) -> Result<u64, DbError> {
        self.safety
            .assert_write_allowed("transactional batch execution", None)?;
        if let Some(secs) = self.safety.config().write_timeout_secs.filter(|s| *s > 0) {
            tokio::time::timeout(Duration::from_secs(secs), self.inner.exec_batch(statements))
                .await
                .map_err(|_| {
                    DbError::WriteTimeoutUnknownOutcome(format!(
                        "batch write timed out after {secs}s; outcome is unknown — verify database state before retrying"
                    ))
                })?
        } else {
            self.inner.exec_batch(statements).await
        }
    }

    async fn exec_statement_batch(&self, statements: StatementBatch) -> Result<u64, DbError> {
        self.safety
            .assert_write_allowed("transactional batch execution", None)?;
        if let Some(secs) = self.safety.config().write_timeout_secs.filter(|s| *s > 0) {
            tokio::time::timeout(
                Duration::from_secs(secs),
                self.inner.exec_statement_batch(statements),
            )
            .await
            .map_err(|_| {
                DbError::WriteTimeoutUnknownOutcome(format!(
                    "batch write timed out after {secs}s; outcome is unknown — verify database state before retrying"
                ))
            })?
        } else {
            self.inner.exec_statement_batch(statements).await
        }
    }

    async fn exec_checked_dml_batch(
        &self,
        statements: &[crate::db::driver::CheckedStatement],
    ) -> Result<Vec<u64>, DbError> {
        self.safety
            .assert_write_allowed("transactional optimistic-lock batch execution", None)?;
        if let Some(secs) = self.safety.config().write_timeout_secs.filter(|s| *s > 0) {
            tokio::time::timeout(
                Duration::from_secs(secs),
                self.inner.exec_checked_dml_batch(statements),
            )
            .await
            .map_err(|_| {
                DbError::WriteTimeoutUnknownOutcome(format!(
                    "optimistic-lock batch write timed out after {secs}s; outcome is unknown — verify database state before retrying"
                ))
            })?
        } else {
            self.inner.exec_checked_dml_batch(statements).await
        }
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
        self.safety
            .assert_operation_allowed(self.db_type(), sql, None)?;
        self.inner.paginated_query(sql, limit, offset).await
    }

    async fn paginated_query_with_default_namespace(
        &self,
        sql: &str,
        limit: u32,
        offset: u32,
        default_namespace: Option<&str>,
    ) -> Result<QueryResult, DbError> {
        self.safety
            .assert_operation_allowed(self.db_type(), sql, default_namespace)?;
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
        self.safety
            .assert_operation_allowed(self.db_type(), sql, namespace)?;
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
        if (where_clause.is_some() || order_by.is_some())
            && !matches!(
                self.db_type(),
                DatabaseType::Mongodb | DatabaseType::Redis | DatabaseType::Elasticsearch
            )
        {
            let probe_sql = crate::db::dialect::build_table_select_sql(
                self.db_type(),
                true,
                schema,
                table,
                where_clause,
                order_by,
                false,
            );
            self.safety
                .assert_operation_allowed(self.db_type(), &probe_sql, schema)?;
        }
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
        self.safety
            .assert_write_allowed("COPY FROM STDIN", None)?;
        if let Some(secs) = self.safety.config().write_timeout_secs.filter(|s| *s > 0) {
            tokio::time::timeout(
                Duration::from_secs(secs),
                self.inner.copy_in(copy_sql, chunks, cancel),
            )
            .await
            .map_err(|_| {
                DbError::WriteTimeoutUnknownOutcome(format!(
                    "COPY FROM STDIN timed out after {secs}s; outcome is unknown — verify database state before retrying"
                ))
            })?
        } else {
            self.inner.copy_in(copy_sql, chunks, cancel).await
        }
    }

    async fn bulk_import(
        &self,
        req: &crate::db::driver::BulkImportRequest,
        cancel: CancellationToken,
    ) -> Result<u64, DbError> {
        self.safety
            .assert_write_allowed("bulk import", req.schema.as_deref())?;
        if let Some(secs) = self.safety.config().write_timeout_secs.filter(|s| *s > 0) {
            tokio::time::timeout(
                Duration::from_secs(secs),
                self.inner.bulk_import(req, cancel),
            )
            .await
            .map_err(|_| {
                DbError::WriteTimeoutUnknownOutcome(format!(
                    "bulk import timed out after {secs}s; outcome is unknown — verify database state before retrying"
                ))
            })?
        } else {
            self.inner.bulk_import(req, cancel).await
        }
    }

    async fn begin_read_only_snapshot(
        &self,
        cancel: CancellationToken,
    ) -> Result<(), DbError> {
        // Strictly read-only snapshot transaction on a forked export session; all subsequent
        // statements on this GuardedDriver still pass through full read-only enforcement.
        self.inner.begin_read_only_snapshot(cancel).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ro_state() -> Arc<ConnectionSafetyState> {
        ConnectionSafetyState::new(
            "conn-prod".into(),
            ConnectionSafetyConfig {
                read_only: true,
                is_production: true,
                ..Default::default()
            },
        )
    }

    #[test]
    fn blocks_sql_writable_cte_multi_statement_and_comments() {
        let s = ro_state();
        assert!(s
            .assert_operation_allowed(DatabaseType::Postgres, "SELECT * FROM orders", None)
            .is_ok());

        for sql in [
            "WITH d AS (DELETE FROM orders RETURNING *) SELECT * FROM d",
            "SELECT 1; DELETE FROM orders",
            "/* SELECT 1 */ UPDATE orders SET amount = 0",
            "SELECT 1 /*!50000 ; DROP TABLE orders */",
            "INSERT INTO orders VALUES (1)",
        ] {
            let err = s
                .assert_operation_allowed(DatabaseType::Postgres, sql, None)
                .expect_err(&format!("must block {sql}"));
            assert!(matches!(err, DbError::ReadOnlyBlocked { .. }));
        }
    }

    #[test]
    fn blocks_redis_mongo_and_elasticsearch_writes() {
        let s = ro_state();
        // Redis
        assert!(s.assert_operation_allowed(DatabaseType::Redis, "GET foo", None).is_ok());
        assert!(matches!(
            s.assert_operation_allowed(DatabaseType::Redis, "SET foo bar", None),
            Err(DbError::ReadOnlyBlocked { .. })
        ));
        assert!(matches!(
            s.assert_operation_allowed(DatabaseType::Redis, "DEL foo", None),
            Err(DbError::ReadOnlyBlocked { .. })
        ));

        // MongoDB
        assert!(s
            .assert_operation_allowed(DatabaseType::Mongodb, "db.orders.find({status: 'ok'})", None)
            .is_ok());
        assert!(matches!(
            s.assert_operation_allowed(
                DatabaseType::Mongodb,
                "db.orders.aggregate([{$out: 'copy'}])",
                None
            ),
            Err(DbError::ReadOnlyBlocked { .. })
        ));
        assert!(matches!(
            s.assert_operation_allowed(
                DatabaseType::Mongodb,
                "db.orders.aggregate([{$merge: {into: 'copy'}}])",
                None
            ),
            Err(DbError::ReadOnlyBlocked { .. })
        ));
        assert!(matches!(
            s.assert_operation_allowed(DatabaseType::Mongodb, "db.orders.insertOne({a: 1})", None),
            Err(DbError::ReadOnlyBlocked { .. })
        ));

        // Elasticsearch
        assert!(s
            .assert_operation_allowed(DatabaseType::Elasticsearch, "GET /orders/_search", None)
            .is_ok());
        assert!(s
            .assert_operation_allowed(DatabaseType::Elasticsearch, "POST /orders/_search\n{}", None)
            .is_ok());
        assert!(s
            .assert_operation_allowed(
                DatabaseType::Elasticsearch,
                "POST /_sql\n{\"query\":\"SELECT * FROM orders\"}",
                None
            )
            .is_ok());
        assert!(matches!(
            s.assert_operation_allowed(DatabaseType::Elasticsearch, "POST /_bulk\n{}", None),
            Err(DbError::ReadOnlyBlocked { .. })
        ));
        assert!(matches!(
            s.assert_operation_allowed(DatabaseType::Elasticsearch, "DELETE /orders", None),
            Err(DbError::ReadOnlyBlocked { .. })
        ));
    }

    #[test]
    fn unlock_grant_expires_and_revokes_cleanly() {
        let s = ro_state();
        assert!(!s.has_active_unlock());
        let st = s.unlock(1, Some("hotfix".into())).unwrap();
        assert!(st.unlocked);
        assert!(st.audit_id.as_deref().unwrap().starts_with("unlock-"));
        assert!(s.assert_write_allowed("update", None).is_ok());

        // Manual lock clears immediately
        let locked = s.lock();
        assert!(!locked.unlocked);
        assert!(matches!(
            s.assert_write_allowed("update", None),
            Err(DbError::ReadOnlyBlocked { .. })
        ));

        // Expiry auto-relocks
        s.unlock(1, None).unwrap();
        std::thread::sleep(Duration::from_millis(1100));
        assert!(!s.has_active_unlock());
        assert!(matches!(
            s.assert_write_allowed("update", None),
            Err(DbError::ReadOnlyBlocked { .. })
        ));

        // Revoke permanently invalidates on disconnect
        s.unlock(60, None).unwrap();
        s.revoke();
        assert!(!s.has_active_unlock());
        assert!(s.unlock(10, None).is_err());
    }

    #[test]
    fn production_databases_enforce_per_namespace_read_only() {
        let s = ConnectionSafetyState::new(
            "conn-mixed".into(),
            ConnectionSafetyConfig {
                read_only: false,
                is_production: true,
                production_databases: vec!["prod_orders".into()],
                ..Default::default()
            },
        );
        assert!(s.assert_write_allowed("update", Some("staging_orders")).is_ok());
        assert!(matches!(
            s.assert_write_allowed("update", Some("prod_orders")),
            Err(DbError::ReadOnlyBlocked { .. })
        ));
    }

    #[test]
    fn sqlserver_mtls_capability_is_false_and_driver_fails_closed() {
        let caps = crate::db::capabilities::capabilities_for(DatabaseType::Sqlserver);
        assert!(!caps.mtls, "SQL Server capabilities.mtls must be false");
        let args = ConnectArgs {
            db_type: DatabaseType::Sqlserver,
            host: "127.0.0.1".into(),
            port: 1433,
            user: "sa".into(),
            ssl: true,
            client_cert_path: Some("/tmp/c.crt".into()),
            client_key_path: Some("/tmp/c.key".into()),
            ..Default::default()
        };
        let err = crate::db::drivers::sqlserver::validate_sqlserver_mtls(&args)
            .expect_err("SQL Server mTLS must fail closed");
        assert!(matches!(err, DbError::Unsupported(_)));
    }

    #[test]
    fn guarded_driver_forwards_has_schemas_for_custom_jdbc_schemaless() {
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
        let guarded = GuardedDriver::new(inner, ro_state());
        assert!(
            !guarded.has_schemas(),
            "GuardedDriver must forward inner.has_schemas() instead of falling back to trait default"
        );
    }
}
