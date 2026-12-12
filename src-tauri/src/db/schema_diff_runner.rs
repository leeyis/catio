//! Stateful server-side Schema Diff runner, CSPRNG plan cache, live schema introspector,
//! real-time TOCTOU target-fingerprint verification, and `fork_query_session()` DDL deployer (`WU-11`).
//!
//! P0 Security & Integrity Red Lines:
//! - Both `diff_id` and `plan_id` are generated with 128-bit OS CSPRNG entropy (`ring::rand::SystemRandom`)
//!   and bound to `(owner_id, source_conn_id, target_conn_id)`.
//! - `deploy_schema_sync` NEVER accepts SQL from the client; it ONLY executes statements stored in
//!   the server-side `CachedPlan`, after enforcing the `WU-02` read-only gate and recomputing the
//!   live target schema fingerprint (returning `DbError::FingerprintMismatch` on drift).
//! - DDL execution ALWAYS uses an isolated `driver.fork_query_session()` (NEVER `exec_batch`),
//!   rolling back on error for transactional-DDL dialects and deterministically closing the session.
//! - Cache entries are deterministically purged in `ConnManager::remove` and `server.rs::user_delete`.

use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use crate::db::driver::Driver;
use crate::db::manager::ConnManager;
use crate::db::query_session::TransactionAction;
use crate::db::sql::identifiers::{quote_ident, quote_literal};
use crate::db::sql::schema_diff::{
    build_sync_plan, compute_schema_fingerprint, diff_schemas, BuiltSyncPlan,
    MissingRollbackObject, RoutineModel, SchemaDiffImpactReport, SchemaDiffObject,
    SchemaDiffOptions, SchemaDiffResult, SchemaDiffSummary, SchemaModel, SequenceModel,
    TableModel, ViewModel,
};
use crate::db::sql::splitter::split_sql_statements_for_database;
use crate::db::{DatabaseType, DbError};

/// Default TTL for cached diffs and sync plans (30 minutes).
pub const DEFAULT_SCHEMA_DIFF_TTL: Duration = Duration::from_secs(30 * 60);
/// Hard cap on simultaneous cached diffs / plans per `ConnManager`.
pub const MAX_CACHED_DIFFS: usize = 64;
pub const MAX_CACHED_PLANS: usize = 64;

/// DTO returned by `db_prepare_schema_diff`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SchemaDiffSnapshot {
    pub diff_id: String,
    pub source_conn_id: String,
    pub source_schema: String,
    pub source_dialect: DatabaseType,
    pub target_conn_id: String,
    pub target_schema: String,
    pub target_dialect: DatabaseType,
    pub target_fingerprint: String,
    pub objects: Vec<SchemaDiffObject>,
    pub summary: SchemaDiffSummary,
    pub impact_report: SchemaDiffImpactReport,
    pub warnings: Vec<String>,
}

/// DTO returned by `db_build_schema_sync_plan`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SchemaSyncPlan {
    pub plan_id: String,
    pub diff_id: String,
    pub ordered_statements: Vec<String>,
    pub rollback_statements: Vec<String>,
    pub missing_rollback_objects: Vec<MissingRollbackObject>,
    pub impact_report: SchemaDiffImpactReport,
    pub target_fingerprint: String,
    pub transactional_ddl: bool,
    pub warnings: Vec<String>,
}

/// DTO returned by `db_deploy_schema_sync`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SchemaSyncDeployResult {
    pub diff_id: String,
    pub plan_id: String,
    pub executed_statements: usize,
    pub transactional_ddl: bool,
    pub new_target_fingerprint: String,
    pub warnings: Vec<String>,
}

#[derive(Clone)]
struct CachedDiff {
    owner_id: Option<i64>,
    source_conn_id: String,
    target_conn_id: String,
    target_schema: String,
    options: SchemaDiffOptions,
    source_model: SchemaModel,
    target_model: SchemaModel,
    diff: SchemaDiffResult,
    created_at: Instant,
    expires_at: Instant,
}

#[derive(Clone)]
struct CachedPlan {
    diff_id: String,
    owner_id: Option<i64>,
    source_conn_id: String,
    target_conn_id: String,
    target_schema: String,
    options: SchemaDiffOptions,
    plan: BuiltSyncPlan,
    created_at: Instant,
    expires_at: Instant,
}

#[derive(Default)]
struct SchemaDiffStoreInner {
    diffs: HashMap<String, CachedDiff>,
    plans: HashMap<String, CachedPlan>,
}

/// Thread-safe, owner-scoped, CSPRNG-keyed store for Schema Diff snapshots and reviewed sync plans.
pub struct SchemaDiffStore {
    ttl: Duration,
    inner: Mutex<SchemaDiffStoreInner>,
}

impl Default for SchemaDiffStore {
    fn default() -> Self {
        Self::with_ttl(DEFAULT_SCHEMA_DIFF_TTL)
    }
}

fn generate_csprng_id(prefix: &str) -> String {
    let rng = SystemRandom::new();
    let mut bytes = [0u8; 16];
    rng.fill(&mut bytes).expect("OS CSPRNG unavailable");
    let mut out = String::with_capacity(prefix.len() + 32);
    out.push_str(prefix);
    for b in bytes {
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

fn owner_matches(entry_owner: Option<i64>, requester_owner: Option<i64>, is_admin: bool) -> bool {
    is_admin || entry_owner == requester_owner
}

impl SchemaDiffStore {
    pub fn with_ttl(ttl: Duration) -> Self {
        Self {
            ttl,
            inner: Mutex::new(SchemaDiffStoreInner::default()),
        }
    }

    fn prune_expired(inner: &mut SchemaDiffStoreInner, now: Instant) {
        inner.diffs.retain(|_, d| d.expires_at > now);
        inner.plans.retain(|_, p| p.expires_at > now);
    }

    fn insert_diff(&self, entry: CachedDiff) -> String {
        let mut inner = self.inner.lock();
        let now = Instant::now();
        Self::prune_expired(&mut inner, now);
        while inner.diffs.len() >= MAX_CACHED_DIFFS {
            if let Some(oldest_key) = inner
                .diffs
                .iter()
                .min_by_key(|(_, v)| v.created_at)
                .map(|(k, _)| k.clone())
            {
                inner.diffs.remove(&oldest_key);
                inner.plans.retain(|_, p| p.diff_id != oldest_key);
            } else {
                break;
            }
        }
        let id = generate_csprng_id("sdiff_");
        inner.diffs.insert(id.clone(), entry);
        id
    }

    fn insert_plan(&self, entry: CachedPlan) -> String {
        let mut inner = self.inner.lock();
        let now = Instant::now();
        Self::prune_expired(&mut inner, now);
        while inner.plans.len() >= MAX_CACHED_PLANS {
            if let Some(oldest_key) = inner
                .plans
                .iter()
                .min_by_key(|(_, v)| v.created_at)
                .map(|(k, _)| k.clone())
            {
                inner.plans.remove(&oldest_key);
            } else {
                break;
            }
        }
        let id = generate_csprng_id("splan_");
        inner.plans.insert(id.clone(), entry);
        id
    }

    fn get_diff(
        &self,
        diff_id: &str,
        requester_owner: Option<i64>,
        is_admin: bool,
    ) -> Result<CachedDiff, DbError> {
        let mut inner = self.inner.lock();
        Self::prune_expired(&mut inner, Instant::now());
        let entry = inner
            .diffs
            .get(diff_id)
            .ok_or_else(|| DbError::NotFound(format!("schema diff session not found: {diff_id}")))?;
        if !owner_matches(entry.owner_id, requester_owner, is_admin) {
            return Err(DbError::NotFound(format!(
                "schema diff session not found: {diff_id}"
            )));
        }
        Ok(entry.clone())
    }

    fn get_plan(
        &self,
        diff_id: &str,
        plan_id: &str,
        requester_owner: Option<i64>,
        is_admin: bool,
    ) -> Result<CachedPlan, DbError> {
        let mut inner = self.inner.lock();
        Self::prune_expired(&mut inner, Instant::now());
        let entry = inner
            .plans
            .get(plan_id)
            .ok_or_else(|| DbError::NotFound(format!("schema sync plan not found: {plan_id}")))?;
        if entry.diff_id != diff_id || !owner_matches(entry.owner_id, requester_owner, is_admin) {
            return Err(DbError::NotFound(format!(
                "schema sync plan not found: {plan_id}"
            )));
        }
        Ok(entry.clone())
    }

    fn consume_plan(&self, plan_id: &str) {
        self.inner.lock().plans.remove(plan_id);
    }

    /// Inspect `(source_conn_id, target_conn_id)` bound to `diff_id` (enforcing owner check).
    pub fn diff_connections(
        &self,
        diff_id: &str,
        requester_owner: Option<i64>,
        is_admin: bool,
    ) -> Result<(String, String), DbError> {
        let d = self.get_diff(diff_id, requester_owner, is_admin)?;
        Ok((d.source_conn_id, d.target_conn_id))
    }

    /// Inspect `(source_conn_id, target_conn_id)` bound to `(diff_id, plan_id)` (enforcing owner check).
    pub fn plan_connections(
        &self,
        diff_id: &str,
        plan_id: &str,
        requester_owner: Option<i64>,
        is_admin: bool,
    ) -> Result<(String, String), DbError> {
        let p = self.get_plan(diff_id, plan_id, requester_owner, is_admin)?;
        Ok((p.source_conn_id, p.target_conn_id))
    }

    /// Purge all cached diffs & plans referencing `conn_id` as source or target.
    pub fn remove_for_connection(&self, conn_id: &str) -> usize {
        let mut inner = self.inner.lock();
        let before = inner.diffs.len() + inner.plans.len();
        inner
            .diffs
            .retain(|_, d| d.source_conn_id != conn_id && d.target_conn_id != conn_id);
        inner
            .plans
            .retain(|_, p| p.source_conn_id != conn_id && p.target_conn_id != conn_id);
        before - (inner.diffs.len() + inner.plans.len())
    }

    /// Purge all cached diffs & plans owned by `owner_id` (called by `server.rs::user_delete`).
    pub fn remove_for_owner(&self, owner_id: i64) -> usize {
        let mut inner = self.inner.lock();
        let before = inner.diffs.len() + inner.plans.len();
        inner.diffs.retain(|_, d| d.owner_id != Some(owner_id));
        inner.plans.retain(|_, p| p.owner_id != Some(owner_id));
        before - (inner.diffs.len() + inner.plans.len())
    }

    pub fn counts(&self) -> (usize, usize) {
        let mut inner = self.inner.lock();
        Self::prune_expired(&mut inner, Instant::now());
        (inner.diffs.len(), inner.plans.len())
    }
}

// ── Live schema introspection ───────────────────────────────────────────────

async fn resolve_schema_name(driver: &dyn Driver, requested: &str) -> String {
    let trimmed = requested.trim();
    if !trimmed.is_empty() {
        return trimmed.to_string();
    }
    if let Ok(Some(def)) = driver.default_namespace().await {
        if !def.trim().is_empty() {
            return def;
        }
    }
    match driver.db_type() {
        DatabaseType::Sqlite | DatabaseType::Duckdb | DatabaseType::Rqlite => "main".into(),
        DatabaseType::Postgres => "public".into(),
        DatabaseType::Sqlserver => "dbo".into(),
        DatabaseType::Clickhouse => "default".into(),
        _ => String::new(),
    }
}

fn extract_create_table_only(db: DatabaseType, raw_ddl: &str) -> String {
    let stmts = split_sql_statements_for_database(raw_ddl, db);
    for stmt in stmts {
        let trimmed = stmt.trim();
        if trimmed.to_ascii_uppercase().starts_with("CREATE") {
            let up = trimmed.to_ascii_uppercase();
            if up.contains("TABLE") {
                return if trimmed.ends_with(';') {
                    trimmed.to_string()
                } else {
                    format!("{trimmed};")
                };
            }
        }
    }
    String::new()
}

async fn introspect_trigger_ddls(
    driver: &dyn Driver,
    schema: &str,
) -> HashMap<(String, String), String> {
    let mut out = HashMap::new();
    match driver.db_type() {
        DatabaseType::Sqlite | DatabaseType::Rqlite => {
            let ns = if schema.is_empty() { "main" } else { schema };
            let qns = quote_ident(DatabaseType::Sqlite, ns);
            let sql = format!(
                "SELECT tbl_name, name, sql FROM {qns}.sqlite_master \
                 WHERE type = 'trigger' AND sql IS NOT NULL ORDER BY tbl_name, name"
            );
            if let Ok(res) = driver.query(&sql, 2000).await {
                for row in res.rows {
                    if let (Some(tbl), Some(name), Some(ddl)) = (
                        row.first().and_then(|v| v.as_str()),
                        row.get(1).and_then(|v| v.as_str()),
                        row.get(2).and_then(|v| v.as_str()),
                    ) {
                        out.insert((tbl.to_string(), name.to_string()), ddl.to_string());
                    }
                }
            }
        }
        DatabaseType::Postgres => {
            let s_lit = quote_literal(schema);
            let sql = format!(
                "SELECT c.relname, t.tgname, pg_get_triggerdef(t.oid, true) \
                 FROM pg_trigger t \
                 JOIN pg_class c ON c.oid = t.tgrelid \
                 JOIN pg_namespace n ON n.oid = c.relnamespace \
                 WHERE n.nspname = {s_lit} AND NOT t.tgisinternal \
                 ORDER BY c.relname, t.tgname"
            );
            if let Ok(res) = driver.query(&sql, 2000).await {
                for row in res.rows {
                    if let (Some(tbl), Some(name), Some(ddl)) = (
                        row.first().and_then(|v| v.as_str()),
                        row.get(1).and_then(|v| v.as_str()),
                        row.get(2).and_then(|v| v.as_str()),
                    ) {
                        out.insert((tbl.to_string(), name.to_string()), ddl.to_string());
                    }
                }
            }
        }
        DatabaseType::Mysql => {
            let s_lit = quote_literal(schema);
            let sql = format!(
                "SELECT EVENT_OBJECT_TABLE, TRIGGER_NAME, ACTION_TIMING, EVENT_MANIPULATION, ACTION_STATEMENT \
                 FROM information_schema.TRIGGERS \
                 WHERE TRIGGER_SCHEMA = {s_lit} ORDER BY EVENT_OBJECT_TABLE, TRIGGER_NAME"
            );
            if let Ok(res) = driver.query(&sql, 2000).await {
                for row in res.rows {
                    if let (Some(tbl), Some(name), Some(timing), Some(event), Some(body)) = (
                        row.first().and_then(|v| v.as_str()),
                        row.get(1).and_then(|v| v.as_str()),
                        row.get(2).and_then(|v| v.as_str()),
                        row.get(3).and_then(|v| v.as_str()),
                        row.get(4).and_then(|v| v.as_str()),
                    ) {
                        let ddl = format!(
                            "CREATE TRIGGER {} {timing} {event} ON {}.{} FOR EACH ROW {body}",
                            quote_ident(DatabaseType::Mysql, name),
                            quote_ident(DatabaseType::Mysql, schema),
                            quote_ident(DatabaseType::Mysql, tbl)
                        );
                        out.insert((tbl.to_string(), name.to_string()), ddl);
                    }
                }
            }
        }
        _ => {}
    }
    out
}

/// Introspect a full `SchemaModel` from a live `Driver` for diffing & target-fingerprint verification.
pub async fn introspect_schema(
    driver: &dyn Driver,
    schema: &str,
    options: &SchemaDiffOptions,
) -> Result<SchemaModel, DbError> {
    let db = driver.db_type();
    if matches!(
        db,
        DatabaseType::Mongodb | DatabaseType::Redis | DatabaseType::Elasticsearch
    ) {
        return Err(DbError::Unsupported(
            "Schema Diff is only supported for SQL database engines".into(),
        ));
    }

    let eff_schema = resolve_schema_name(driver, schema).await;
    let mut model = SchemaModel::new(db, eff_schema.clone());

    let trigger_ddls = if options.include_triggers {
        introspect_trigger_ddls(driver, &eff_schema).await
    } else {
        HashMap::new()
    };

    let objects = driver.list_tables(&eff_schema).await?;
    for item in objects {
        if item.kind.eq_ignore_ascii_case("view") {
            if !options.include_views {
                continue;
            }
            let mut ddl = driver
                .object_source(&eff_schema, &item.name, "view")
                .await
                .unwrap_or_default();
            if ddl.trim().is_empty() {
                if let Ok(native) = driver.table_ddl(&eff_schema, &item.name, false).await {
                    ddl = native.ddl;
                }
            }
            if !ddl.trim().is_empty() {
                model.views.insert(
                    item.name.clone(),
                    ViewModel {
                        name: item.name,
                        ddl: ddl.trim().to_string(),
                    },
                );
            }
            continue;
        }

        let structure = driver.table_structure(&eff_schema, &item.name).await?;
        let table_ddl = driver
            .table_ddl(&eff_schema, &item.name, false)
            .await
            .ok()
            .map(|r| extract_create_table_only(db, &r.ddl))
            .unwrap_or_default();

        let mut per_table_triggers = BTreeMap::new();
        for trg in &structure.triggers {
            if let Some(ddl) = trigger_ddls.get(&(item.name.clone(), trg.name.clone())) {
                per_table_triggers.insert(trg.name.clone(), ddl.clone());
            }
        }

        model.tables.insert(
            item.name.clone(),
            TableModel {
                name: item.name,
                structure,
                ddl: table_ddl,
                trigger_ddls: per_table_triggers,
                index_ddls: BTreeMap::new(),
            },
        );
    }

    if options.include_sequences {
        if let Ok(ext) = driver.list_extended_objects(&eff_schema).await {
            for seq in ext.sequences {
                let qseq = if matches!(db, DatabaseType::Sqlite | DatabaseType::Rqlite)
                    && eff_schema.eq_ignore_ascii_case("main")
                {
                    quote_ident(db, &seq.name)
                } else if !eff_schema.is_empty() {
                    format!("{}.{}", quote_ident(db, &eff_schema), quote_ident(db, &seq.name))
                } else {
                    quote_ident(db, &seq.name)
                };
                model.sequences.insert(
                    seq.name.clone(),
                    SequenceModel {
                        name: seq.name,
                        detail: seq.detail,
                        ddl: format!("CREATE SEQUENCE {qseq};"),
                    },
                );
            }
        }
    }

    if options.include_functions {
        if let Ok(fns) = driver.list_functions(&eff_schema).await {
            for fname in fns {
                let ddl = driver
                    .object_source(&eff_schema, &fname, "function")
                    .await
                    .unwrap_or_default();
                if !ddl.trim().is_empty() {
                    model.functions.insert(
                        fname.clone(),
                        RoutineModel {
                            name: fname,
                            kind: "function".into(),
                            ddl: ddl.trim().to_string(),
                        },
                    );
                }
            }
        }
    }

    Ok(model)
}

// ── Public Core Commands (shared by Tauri commands.rs and Web server.rs) ────

#[allow(clippy::too_many_arguments)]
pub async fn prepare_schema_diff_core(
    mgr: &ConnManager,
    owner_id: Option<i64>,
    source_conn_id: &str,
    source_schema: &str,
    target_conn_id: &str,
    target_schema: &str,
    options: Option<SchemaDiffOptions>,
) -> Result<SchemaDiffSnapshot, DbError> {
    let mut opts = options.unwrap_or_default();
    let (eff_src_conn, eff_src_schema, eff_tgt_conn, eff_tgt_schema) = if opts.swap_direction {
        opts.swap_direction = false;
        opts.table_mappings = opts
            .table_mappings
            .iter()
            .map(|(k, v)| (v.clone(), k.clone()))
            .collect();
        (target_conn_id, target_schema, source_conn_id, source_schema)
    } else {
        (source_conn_id, source_schema, target_conn_id, target_schema)
    };

    let src_drv = mgr
        .get(eff_src_conn)
        .await
        .ok_or_else(|| DbError::NotFound(eff_src_conn.to_string()))?;
    let tgt_drv = mgr
        .get(eff_tgt_conn)
        .await
        .ok_or_else(|| DbError::NotFound(eff_tgt_conn.to_string()))?;

    let source_model = introspect_schema(src_drv.as_ref(), eff_src_schema, &opts).await?;
    let target_model = introspect_schema(tgt_drv.as_ref(), eff_tgt_schema, &opts).await?;
    let diff = diff_schemas(&source_model, &target_model, &opts)?;

    let now = Instant::now();
    let src_schema_resolved = source_model.schema_name.clone();
    let tgt_schema_resolved = target_model.schema_name.clone();
    let source_dialect = source_model.dialect;
    let target_dialect = target_model.dialect;

    let cached = CachedDiff {
        owner_id,
        source_conn_id: eff_src_conn.to_string(),
        target_conn_id: eff_tgt_conn.to_string(),
        target_schema: tgt_schema_resolved.clone(),
        options: opts,
        source_model,
        target_model,
        diff: diff.clone(),
        created_at: now,
        expires_at: now + mgr.schema_diffs.ttl,
    };
    let diff_id = mgr.schema_diffs.insert_diff(cached);

    Ok(SchemaDiffSnapshot {
        diff_id,
        source_conn_id: eff_src_conn.to_string(),
        source_schema: src_schema_resolved,
        source_dialect,
        target_conn_id: eff_tgt_conn.to_string(),
        target_schema: tgt_schema_resolved,
        target_dialect,
        target_fingerprint: diff.target_fingerprint,
        objects: diff.objects,
        summary: diff.summary,
        impact_report: diff.impact_report,
        warnings: diff.warnings,
    })
}

pub async fn build_schema_sync_plan_core(
    mgr: &ConnManager,
    owner_id: Option<i64>,
    is_admin: bool,
    diff_id: &str,
    selected_object_ids: Vec<String>,
    enable_rollback: bool,
) -> Result<SchemaSyncPlan, DbError> {
    let cached_diff = mgr.schema_diffs.get_diff(diff_id, owner_id, is_admin)?;
    let built = build_sync_plan(
        &cached_diff.source_model,
        &cached_diff.target_model,
        &cached_diff.diff,
        &selected_object_ids,
        enable_rollback,
        &cached_diff.options,
    )?;

    let now = Instant::now();
    let cached_plan = CachedPlan {
        diff_id: diff_id.to_string(),
        owner_id: cached_diff.owner_id,
        source_conn_id: cached_diff.source_conn_id.clone(),
        target_conn_id: cached_diff.target_conn_id.clone(),
        target_schema: cached_diff.target_schema.clone(),
        options: cached_diff.options.clone(),
        plan: built.clone(),
        created_at: now,
        expires_at: now + mgr.schema_diffs.ttl,
    };
    let plan_id = mgr.schema_diffs.insert_plan(cached_plan);

    Ok(SchemaSyncPlan {
        plan_id,
        diff_id: diff_id.to_string(),
        ordered_statements: built.ordered_statements,
        rollback_statements: built.rollback_statements,
        missing_rollback_objects: built.missing_rollback_objects,
        impact_report: built.impact_report,
        target_fingerprint: built.target_fingerprint,
        transactional_ddl: built.transactional_ddl,
        warnings: built.warnings,
    })
}

/// Tamper-proof DDL deployment:
/// - Reads statements ONLY from the server-side cached plan bound to `(diff_id, plan_id, owner_id)`.
/// - Enforces `WU-02` read-only gate on `target_conn_id`.
/// - Recomputes live target fingerprint right before executing (`DbError::FingerprintMismatch` on drift).
/// - Executes DDL exclusively on an isolated `driver.fork_query_session()` (NEVER `exec_batch`).
pub async fn deploy_schema_sync_core(
    mgr: &ConnManager,
    owner_id: Option<i64>,
    is_admin: bool,
    diff_id: &str,
    plan_id: &str,
    expected_target_fingerprint: &str,
) -> Result<SchemaSyncDeployResult, DbError> {
    let cached_plan = mgr
        .schema_diffs
        .get_plan(diff_id, plan_id, owner_id, is_admin)?;

    // 1. WU-02 Read-Only Gate (command-level + GuardedDriver structural enforcement).
    mgr.assert_write_allowed(
        &cached_plan.target_conn_id,
        "deploy schema diff sync plan",
        Some(&cached_plan.target_schema),
    )
    .await?;

    let target_drv = mgr
        .get(&cached_plan.target_conn_id)
        .await
        .ok_or_else(|| DbError::NotFound(cached_plan.target_conn_id.clone()))?;

    // 2. Real-time target fingerprint recomputation (TOCTOU protection).
    let live_target = introspect_schema(
        target_drv.as_ref(),
        &cached_plan.target_schema,
        &cached_plan.options,
    )
    .await?;
    let actual_fp = compute_schema_fingerprint(&live_target);
    if expected_target_fingerprint.trim() != actual_fp {
        return Err(DbError::FingerprintMismatch {
            expected: expected_target_fingerprint.to_string(),
            actual: actual_fp,
        });
    }
    if cached_plan.plan.target_fingerprint != actual_fp {
        return Err(DbError::FingerprintMismatch {
            expected: cached_plan.plan.target_fingerprint.clone(),
            actual: actual_fp,
        });
    }

    let statements = &cached_plan.plan.ordered_statements;
    let use_tx = cached_plan.plan.transactional_ddl && target_drv.capabilities().transactions;

    // 3. Execute DDL strictly via `fork_query_session()` (NEVER `exec_batch`).
    if !statements.is_empty() {
        let session = target_drv.fork_query_session().await?;
        let cancel = CancellationToken::new();
        if use_tx {
            if let Err(err) = session
                .transaction_command(TransactionAction::Begin, cancel.clone())
                .await
            {
                let _ = session.close_query_session().await;
                return Err(err);
            }
        }

        let ns_opt = if cached_plan.target_schema.is_empty() {
            None
        } else {
            Some(cached_plan.target_schema.as_str())
        };

        for stmt in statements {
            let trimmed = stmt.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Err(err) = session
                .query_with_default_namespace(trimmed, 0, ns_opt)
                .await
            {
                if use_tx {
                    let _ = session
                        .transaction_command(TransactionAction::Rollback, cancel.clone())
                        .await;
                }
                let _ = session.close_query_session().await;
                return Err(err);
            }
        }

        if use_tx {
            if let Err(err) = session
                .transaction_command(TransactionAction::Commit, cancel.clone())
                .await
            {
                let _ = session
                    .transaction_command(TransactionAction::Rollback, cancel)
                    .await;
                let _ = session.close_query_session().await;
                return Err(err);
            }
        }
        let _ = session.close_query_session().await;
    }

    // Invalidate deployed plan to prevent accidental replay against now-stale fingerprint.
    mgr.schema_diffs.consume_plan(plan_id);

    let after_target = introspect_schema(
        target_drv.as_ref(),
        &cached_plan.target_schema,
        &cached_plan.options,
    )
    .await?;
    let new_target_fingerprint = compute_schema_fingerprint(&after_target);

    Ok(SchemaSyncDeployResult {
        diff_id: diff_id.to_string(),
        plan_id: plan_id.to_string(),
        executed_statements: statements.len(),
        transactional_ddl: use_tx,
        new_target_fingerprint,
        warnings: cached_plan.plan.warnings,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::driver::{connect, ConnectArgs};

    fn mem_sqlite() -> ConnectArgs {
        ConnectArgs {
            db_type: DatabaseType::Sqlite,
            host: ":memory:".into(),
            port: 0,
            user: String::new(),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn csprng_handles_bind_owner_and_purge_on_connection_or_owner_removal() {
        let mgr = ConnManager::default();
        let d1 = connect(&mem_sqlite()).await.unwrap();
        let d2 = connect(&mem_sqlite()).await.unwrap();
        d1.query("CREATE TABLE t1 (id INTEGER PRIMARY KEY)", 0).await.unwrap();
        mgr.insert("c-src".into(), d1).await;
        mgr.insert("c-tgt".into(), d2).await;

        let snap = prepare_schema_diff_core(&mgr, Some(42), "c-src", "main", "c-tgt", "main", None)
            .await
            .unwrap();
        assert!(snap.diff_id.starts_with("sdiff_") && snap.diff_id.len() == 38);

        // Wrong non-admin owner cannot build plan or inspect connections
        let err = build_schema_sync_plan_core(&mgr, Some(99), false, &snap.diff_id, vec!["table:t1".into()], true)
            .await
            .expect_err("other user must not access owner 42's diff_id");
        assert!(matches!(err, DbError::NotFound(_)));

        // Right owner builds plan
        let plan = build_schema_sync_plan_core(&mgr, Some(42), false, &snap.diff_id, vec!["table:t1".into()], true)
            .await
            .unwrap();
        assert!(plan.plan_id.starts_with("splan_") && plan.plan_id.len() == 38);
        assert_eq!(mgr.schema_diffs.counts(), (1, 1));

        // Removing connection purges both cached diff & plan deterministically
        mgr.remove("c-tgt").await;
        assert_eq!(mgr.schema_diffs.counts(), (0, 0));
    }
}
