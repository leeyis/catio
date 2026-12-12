//! Stateful multi-object transfer runner, CSPRNG plan cache bound to `owner_id`,
//! real-time TOCTOU target-fingerprint verification, `fork_query_session()` DDL execution,
//! same-instance fast path (`INSERT INTO ... SELECT`), streaming typed batch transfer,
//! and query-result direct-to-table transfer (`WU-15`).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, OnceLock, Weak};
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::db::dialect::{qualified_table, quote_ident};
use crate::db::driver::Driver;
use crate::db::manager::ConnManager;
use crate::db::pagination::{build_page_plan, finish_page};
use crate::db::safety::ConnectionSafetyState;
use crate::db::schema_diff_runner::introspect_schema;
use crate::db::sql::schema_diff::{compute_schema_fingerprint, SchemaDiffOptions};
use crate::db::task_history::{
    generate_csprng_hex_128, RegisterOperation, TaskKind, TaskStatus,
};
use crate::db::transfer::{
    build_create_table_from_result_sql, build_overwrite_pre_sql,
    build_same_instance_insert_select_sql, build_transfer_write_sql_typed,
    check_transfer_preconditions, infer_column_sql_type, resolve_transfer_mapping,
    TransferColumnMapping, TransferMode, DEFAULT_TRANSFER_BATCH_SIZE,
};
use crate::db::transfer_structure_plan::{
    build_transfer_plan, use_schema_prefix, validate_transfer_where_filter,
    MultiObjectTransferPlanRequest, SourceObjectSnapshot, TransferObjectKind,
    TransferObjectStrategy, TransferPlanSummary,
};
use crate::db::{DatabaseType, DbError};
use crate::events::EventSink;

pub const DEFAULT_TRANSFER_PLAN_TTL: Duration = Duration::from_secs(30 * 60);
pub const MAX_CACHED_TRANSFER_PLANS: usize = 64;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TransferObjectReceipt {
    pub source_name: String,
    pub target_name: String,
    pub kind: TransferObjectKind,
    pub ddl_executed: usize,
    pub rows_transferred: u64,
    pub used_fast_path: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MultiObjectTransferResult {
    pub operation_id: String,
    pub plan_id: String,
    pub status: TaskStatus,
    pub objects_completed: usize,
    pub total_objects: usize,
    pub rows_transferred: u64,
    pub used_same_instance_fast_path: bool,
    pub per_object: Vec<TransferObjectReceipt>,
    pub duration_ms: u64,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QueryResultTransferColumn {
    pub name: String,
    #[serde(default)]
    pub type_name: Option<String>,
    #[serde(default)]
    pub nullable: Option<bool>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QueryResultTransferRequest {
    pub target_conn_id: String,
    #[serde(default)]
    pub target_schema: Option<String>,
    pub target_table: String,
    #[serde(default)]
    pub create_table: bool,
    #[serde(default)]
    pub mode: TransferMode,
    #[serde(default)]
    pub upsert_keys: Vec<String>,
    #[serde(default)]
    pub allow_destructive: bool,
    #[serde(default)]
    pub columns: Vec<QueryResultTransferColumn>,
    #[serde(default)]
    pub rows: Vec<Vec<Value>>,
    #[serde(default)]
    pub binary_cells: Vec<[usize; 2]>,
    #[serde(default)]
    pub batch_size: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QueryResultTransferReceipt {
    pub operation_id: String,
    pub target_schema: String,
    pub target_table: String,
    pub table_created: bool,
    pub rows_transferred: u64,
    pub ddl_executed: usize,
    pub duration_ms: u64,
}

// ── CSPRNG Server-Side Transfer Plan Cache (Owner-Bound + Disconnect-Auto-Invalidating) ──

#[derive(Clone)]
struct CachedTransferPlan {
    owner_id: Option<i64>,
    source_conn_id: String,
    target_conn_id: String,
    source_safety: Weak<ConnectionSafetyState>,
    target_safety: Weak<ConnectionSafetyState>,
    source_schema: String,
    target_schema: String,
    summary: TransferPlanSummary,
    request: MultiObjectTransferPlanRequest,
    created_at: Instant,
    expires_at: Instant,
}

impl CachedTransferPlan {
    fn connections_alive(&self) -> bool {
        self.source_safety.upgrade().is_some() && self.target_safety.upgrade().is_some()
    }
}

pub struct TransferPlanStore {
    ttl: Duration,
    inner: Mutex<HashMap<String, CachedTransferPlan>>,
}

impl Default for TransferPlanStore {
    fn default() -> Self {
        Self {
            ttl: DEFAULT_TRANSFER_PLAN_TTL,
            inner: Mutex::new(HashMap::new()),
        }
    }
}

static GLOBAL_TRANSFER_PLANS: OnceLock<TransferPlanStore> = OnceLock::new();

pub fn transfer_plans() -> &'static TransferPlanStore {
    GLOBAL_TRANSFER_PLANS.get_or_init(TransferPlanStore::default)
}

fn owner_matches(entry_owner: Option<i64>, requester_owner: Option<i64>, is_admin: bool) -> bool {
    is_admin || entry_owner == requester_owner
}

impl TransferPlanStore {
    fn prune_locked(map: &mut HashMap<String, CachedTransferPlan>, now: Instant) {
        map.retain(|_, p| p.expires_at > now && p.connections_alive());
    }

    fn insert(&self, plan_id: String, entry: CachedTransferPlan) {
        let mut map = self.inner.lock();
        let now = Instant::now();
        Self::prune_locked(&mut map, now);
        while map.len() >= MAX_CACHED_TRANSFER_PLANS {
            if let Some(oldest) = map
                .iter()
                .min_by_key(|(_, v)| v.created_at)
                .map(|(k, _)| k.clone())
            {
                map.remove(&oldest);
            } else {
                break;
            }
        }
        map.insert(plan_id, entry);
    }

    fn get(
        &self,
        plan_id: &str,
        requester_owner: Option<i64>,
        is_admin: bool,
    ) -> Result<CachedTransferPlan, DbError> {
        let mut map = self.inner.lock();
        Self::prune_locked(&mut map, Instant::now());
        let entry = map
            .get(plan_id)
            .ok_or_else(|| DbError::NotFound(format!("transfer plan not found: {plan_id}")))?;
        if !owner_matches(entry.owner_id, requester_owner, is_admin) {
            return Err(DbError::NotFound(format!(
                "transfer plan not found: {plan_id}"
            )));
        }
        Ok(entry.clone())
    }

    fn consume(&self, plan_id: &str) {
        self.inner.lock().remove(plan_id);
    }

    pub fn plan_connections(
        &self,
        plan_id: &str,
        requester_owner: Option<i64>,
        is_admin: bool,
    ) -> Result<(String, String), DbError> {
        let p = self.get(plan_id, requester_owner, is_admin)?;
        Ok((p.source_conn_id, p.target_conn_id))
    }

    pub fn remove_for_connection(&self, conn_id: &str) -> usize {
        let mut map = self.inner.lock();
        let before = map.len();
        map.retain(|_, p| p.source_conn_id != conn_id && p.target_conn_id != conn_id);
        before - map.len()
    }

    pub fn remove_for_owner(&self, owner_id: i64) -> usize {
        let mut map = self.inner.lock();
        let before = map.len();
        map.retain(|_, p| p.owner_id != Some(owner_id));
        before - map.len()
    }
}

// ── Schema & Session Helpers ────────────────────────────────────────────────

fn ensure_sql_engine(db: DatabaseType, role: &str) -> Result<(), DbError> {
    if matches!(
        db,
        DatabaseType::Mongodb | DatabaseType::Redis | DatabaseType::Elasticsearch
    ) {
        return Err(DbError::Unsupported(format!(
            "Multi-object SQL transfer does not support {db:?} as {role}"
        )));
    }
    Ok(())
}

async fn resolve_schema(driver: &dyn Driver, requested: Option<&str>) -> String {
    if let Some(s) = requested.map(str::trim).filter(|s| !s.is_empty()) {
        return s.to_string();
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

fn target_fingerprint_options() -> SchemaDiffOptions {
    SchemaDiffOptions {
        include_views: true,
        include_triggers: false,
        include_sequences: false,
        include_functions: false,
        ..Default::default()
    }
}

async fn estimate_table_rows(
    driver: &dyn Driver,
    schema: &str,
    table: &str,
    where_clause: Option<&str>,
) -> Option<u64> {
    let db = driver.db_type();
    let has_schemas = use_schema_prefix(db, schema);
    let qtbl = qualified_table(db, has_schemas, Some(schema), table);
    let sql = match where_clause.map(str::trim).filter(|s| !s.is_empty()) {
        Some(w) => format!("SELECT COUNT(*) FROM {qtbl} WHERE ({w})"),
        None => format!("SELECT COUNT(*) FROM {qtbl}"),
    };
    let qr = driver.query(&sql, 1).await.ok()?;
    qr.rows.first().and_then(|r| r.first()).and_then(|v| {
        v.as_u64()
            .or_else(|| v.as_i64().and_then(|n| u64::try_from(n).ok()))
            .or_else(|| v.as_str().and_then(|s| s.parse::<u64>().ok()))
    })
}

/// Execute DDL statements on an isolated `fork_query_session()` (with `Unsupported` fallback
/// only for stateless HTTP/embedded drivers without separate sessions). Deterministically closes session.
async fn execute_ddl_on_fork(
    driver: &dyn Driver,
    target_schema: &str,
    statements: &[String],
) -> Result<usize, DbError> {
    if statements.is_empty() {
        return Ok(0);
    }
    let (session, owns_session) = match driver.fork_query_session().await {
        Ok(s) => (Some(s), true),
        Err(DbError::Unsupported(_)) => (None, false),
        Err(err) => return Err(err),
    };
    let runner: &dyn Driver = session.as_deref().unwrap_or(driver);
    let ns_opt = if target_schema.trim().is_empty() {
        None
    } else {
        Some(target_schema.trim())
    };
    let mut executed = 0usize;
    for stmt in statements {
        let trimmed = stmt.trim();
        if trimmed.is_empty() || trimmed.starts_with("--") {
            continue;
        }
        let res = runner.query_with_default_namespace(trimmed, 0, ns_opt).await;
        if let Err(err) = res {
            if owns_session {
                if let Some(s) = &session {
                    let _ = s.close_query_session().await;
                }
            }
            return Err(err);
        }
        executed += 1;
    }
    if owns_session {
        if let Some(s) = &session {
            let _ = s.close_query_session().await;
        }
    }
    Ok(executed)
}

// ── Core Command 1: `db_plan_transfer` ──────────────────────────────────────

pub async fn plan_transfer_core(
    mgr: &ConnManager,
    owner_id: Option<i64>,
    req: MultiObjectTransferPlanRequest,
) -> Result<TransferPlanSummary, DbError> {
    let src_drv = mgr
        .get(&req.source_conn_id)
        .await
        .ok_or_else(|| DbError::NotFound(req.source_conn_id.clone()))?;
    let tgt_drv = mgr
        .get(&req.target_conn_id)
        .await
        .ok_or_else(|| DbError::NotFound(req.target_conn_id.clone()))?;
    let src_safety = mgr
        .safety_state(&req.source_conn_id)
        .await
        .ok_or_else(|| DbError::NotFound(req.source_conn_id.clone()))?;
    let tgt_safety = mgr
        .safety_state(&req.target_conn_id)
        .await
        .ok_or_else(|| DbError::NotFound(req.target_conn_id.clone()))?;

    let src_db = src_drv.db_type();
    let tgt_db = tgt_drv.db_type();
    ensure_sql_engine(src_db, "source")?;
    ensure_sql_engine(tgt_db, "target")?;

    let src_schema = resolve_schema(src_drv.as_ref(), req.source_schema.as_deref()).await;
    let tgt_schema = resolve_schema(tgt_drv.as_ref(), req.target_schema.as_deref()).await;

    // Introspect target schema & compute real-time TOCTOU fingerprint
    let target_model = introspect_schema(
        tgt_drv.as_ref(),
        &tgt_schema,
        &target_fingerprint_options(),
    )
    .await?;
    let target_fingerprint = compute_schema_fingerprint(&target_model);
    let mut existing_targets: HashSet<String> = target_model.tables.keys().cloned().collect();
    existing_targets.extend(target_model.views.keys().cloned());

    // Introspect source catalog to distinguish views vs tables accurately
    let src_list = src_drv.list_tables(&src_schema).await.unwrap_or_default();
    let kind_by_name: HashMap<String, TransferObjectKind> = src_list
        .iter()
        .map(|item| {
            let k = if item.kind.eq_ignore_ascii_case("view") {
                TransferObjectKind::View
            } else {
                TransferObjectKind::Table
            };
            (item.name.clone(), k)
        })
        .collect();

    let mut source_objects: BTreeMap<String, SourceObjectSnapshot> = BTreeMap::new();
    for sel in &req.objects {
        let name = sel.name.trim();
        if name.is_empty() || source_objects.contains_key(name) {
            continue;
        }
        let kind = kind_by_name.get(name).copied().unwrap_or(sel.kind);
        if kind == TransferObjectKind::View {
            let mut ddl = src_drv
                .object_source(&src_schema, name, "view")
                .await
                .unwrap_or_default();
            if ddl.trim().is_empty() {
                if let Ok(native) = src_drv.table_ddl(&src_schema, name, false).await {
                    ddl = native.ddl;
                }
            }
            source_objects.insert(
                name.to_string(),
                SourceObjectSnapshot {
                    name: name.to_string(),
                    kind: TransferObjectKind::View,
                    structure: None,
                    view_ddl: Some(ddl),
                    estimated_rows: None,
                },
            );
        } else {
            let structure = src_drv.table_structure(&src_schema, name).await?;
            // Validate WHERE before estimating row count so unsafe WHERE is never executed
            let raw_where = sel
                .where_clause
                .as_deref()
                .or_else(|| req.table_filters.get(name).map(String::as_str))
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let valid_where = match raw_where {
                Some(w) => Some(validate_transfer_where_filter(
                    src_db,
                    if src_schema.is_empty() { None } else { Some(src_schema.as_str()) },
                    name,
                    w,
                )?),
                None => None,
            };
            let estimated_rows = estimate_table_rows(
                src_drv.as_ref(),
                &src_schema,
                name,
                valid_where.as_deref(),
            )
            .await;
            source_objects.insert(
                name.to_string(),
                SourceObjectSnapshot {
                    name: name.to_string(),
                    kind: TransferObjectKind::Table,
                    structure: Some(structure),
                    view_ddl: None,
                    estimated_rows,
                },
            );
        }
    }

    let plan_id = format!("tplan_{}", generate_csprng_hex_128());
    let summary = build_transfer_plan(
        plan_id.clone(),
        &req,
        src_db,
        &src_schema,
        tgt_db,
        &tgt_schema,
        &source_objects,
        &existing_targets,
        target_fingerprint,
    )?;

    let now = Instant::now();
    let store = transfer_plans();
    store.insert(
        plan_id,
        CachedTransferPlan {
            owner_id,
            source_conn_id: req.source_conn_id.clone(),
            target_conn_id: req.target_conn_id.clone(),
            source_safety: Arc::downgrade(&src_safety),
            target_safety: Arc::downgrade(&tgt_safety),
            source_schema: src_schema,
            target_schema: tgt_schema,
            summary: summary.clone(),
            request: req,
            created_at: now,
            expires_at: now + store.ttl,
        },
    );

    Ok(summary)
}

// ── Core Command 2: `db_start_transfer` ─────────────────────────────────────

#[allow(clippy::too_many_arguments)]
pub async fn start_transfer_core(
    mgr: &ConnManager,
    owner_id: Option<i64>,
    is_admin: bool,
    plan_id: &str,
    expected_target_fingerprint: &str,
    operation_id: Option<String>,
    history_dir: Option<PathBuf>,
    sink: Option<Arc<dyn EventSink>>,
) -> Result<MultiObjectTransferResult, DbError> {
    let started = Instant::now();
    let cached = transfer_plans().get(plan_id, owner_id, is_admin)?;

    // Ensure both source & target connections still exist and match the exact connection instances
    let src_drv = mgr
        .get(&cached.source_conn_id)
        .await
        .ok_or_else(|| DbError::NotFound(cached.source_conn_id.clone()))?;
    let tgt_drv = mgr
        .get(&cached.target_conn_id)
        .await
        .ok_or_else(|| DbError::NotFound(cached.target_conn_id.clone()))?;

    let live_src_safety = mgr
        .safety_state(&cached.source_conn_id)
        .await
        .ok_or_else(|| DbError::NotFound(cached.source_conn_id.clone()))?;
    let live_tgt_safety = mgr
        .safety_state(&cached.target_conn_id)
        .await
        .ok_or_else(|| DbError::NotFound(cached.target_conn_id.clone()))?;
    let src_same_instance = cached
        .source_safety
        .upgrade()
        .is_some_and(|s| Arc::ptr_eq(&s, &live_src_safety));
    let tgt_same_instance = cached
        .target_safety
        .upgrade()
        .is_some_and(|s| Arc::ptr_eq(&s, &live_tgt_safety));
    if !src_same_instance || !tgt_same_instance {
        transfer_plans().consume(plan_id);
        return Err(DbError::NotFound(format!(
            "transfer plan invalidated because connection was reconnected: {plan_id}"
        )));
    }

    // 1. WU-02 Read-Only Gate on target connection!
    mgr.assert_write_allowed(
        &cached.target_conn_id,
        "multi-object database transfer",
        if cached.target_schema.is_empty() {
            None
        } else {
            Some(cached.target_schema.as_str())
        },
    )
    .await?;

    // 2. Real-time TOCTOU target fingerprint recomputation
    let live_target = introspect_schema(
        tgt_drv.as_ref(),
        &cached.target_schema,
        &target_fingerprint_options(),
    )
    .await?;
    let actual_fp = compute_schema_fingerprint(&live_target);
    if expected_target_fingerprint.trim() != actual_fp {
        return Err(DbError::FingerprintMismatch {
            expected: expected_target_fingerprint.trim().to_string(),
            actual: actual_fp,
        });
    }
    if cached.summary.target_fingerprint != actual_fp {
        return Err(DbError::FingerprintMismatch {
            expected: cached.summary.target_fingerprint.clone(),
            actual: actual_fp,
        });
    }

    // 3. Register cancellable job in WU-13 OperationRegistry
    let total_estimated: Option<u64> = {
        let mut sum = 0u64;
        let mut any = false;
        for obj in &cached.summary.ordered_objects {
            if let Some(est) = obj.estimated_rows {
                sum = sum.saturating_add(est);
                any = true;
            }
        }
        any.then_some(sum)
    };
    let job_title = format!(
        "Transfer {} -> {} ({} objects)",
        if cached.source_schema.is_empty() {
            cached.source_conn_id.as_str()
        } else {
            cached.source_schema.as_str()
        },
        if cached.target_schema.is_empty() {
            cached.target_conn_id.as_str()
        } else {
            cached.target_schema.as_str()
        },
        cached.summary.ordered_objects.len()
    );
    let op = mgr.operations.register(RegisterOperation {
        operation_id,
        kind: TaskKind::Transfer,
        title: job_title,
        conn_id: Some(cached.target_conn_id.clone()),
        owner_id,
        history_dir,
        sink,
    })?;
    let resolved_op_id = op.operation_id().to_string();

    let src_db = src_drv.db_type();
    let tgt_db = tgt_drv.db_type();
    let src_has_schemas = use_schema_prefix(src_db, &cached.source_schema);
    let tgt_has_schemas = use_schema_prefix(tgt_db, &cached.target_schema);
    let src_schema_opt = if cached.source_schema.is_empty() {
        None
    } else {
        Some(cached.source_schema.as_str())
    };
    let tgt_schema_opt = if cached.target_schema.is_empty() {
        None
    } else {
        Some(cached.target_schema.as_str())
    };
    let batch_size = cached
        .request
        .batch_size
        .unwrap_or(DEFAULT_TRANSFER_BATCH_SIZE)
        .clamp(1, 10_000);

    let mut total_rows_transferred = 0u64;
    let mut used_any_fast_path = false;
    let mut receipts: Vec<TransferObjectReceipt> = Vec::new();
    let mut deferred_indexes: Vec<(String, Vec<String>)> = Vec::new();

    // 4. Phase A: Create Tables in topological order via `fork_query_session()`
    op.report_phase("ddl", 0, total_estimated, None);
    for obj in &cached.summary.ordered_objects {
        if op.is_cancelled() {
            op.cancel_and_finish(Some("ddl".into()), total_rows_transferred, total_estimated);
            return Err(DbError::Cancelled);
        }
        if obj.kind != TransferObjectKind::Table {
            continue;
        }
        let ddl_executed = if !obj.ddl_statements.is_empty() {
            match execute_ddl_on_fork(tgt_drv.as_ref(), &cached.target_schema, &obj.ddl_statements)
                .await
            {
                Ok(n) => n,
                Err(err) => {
                    op.fail(
                        Some(format!("ddl:{}", obj.target_name)),
                        total_rows_transferred,
                        total_estimated,
                        err.to_string(),
                    );
                    return Err(err);
                }
            }
        } else {
            0
        };
        if !obj.index_statements.is_empty() {
            deferred_indexes.push((obj.target_name.clone(), obj.index_statements.clone()));
        }
        receipts.push(TransferObjectReceipt {
            source_name: obj.source_name.clone(),
            target_name: obj.target_name.clone(),
            kind: TransferObjectKind::Table,
            ddl_executed,
            rows_transferred: 0,
            used_fast_path: false,
        });
    }

    // 5. Phase B: Transfer Table Data (in topological order so parent rows exist before child rows!)
    for obj in &cached.summary.ordered_objects {
        if obj.kind != TransferObjectKind::Table
            || obj.strategy == TransferObjectStrategy::StructureOnly
        {
            continue;
        }
        if op.is_cancelled() {
            op.cancel_and_finish(
                Some(format!("transferring:{}", obj.source_name)),
                total_rows_transferred,
                total_estimated,
            );
            return Err(DbError::Cancelled);
        }

        let phase = format!("transferring:{}", obj.source_name);
        op.report_phase(phase.clone(), total_rows_transferred, total_estimated, None);

        // Overwrite pre-truncate (re-checks allow_destructive)
        if cached.summary.mode == TransferMode::Overwrite {
            if !cached.request.allow_destructive {
                let err = DbError::QueryFailed(
                    "Overwrite transfer requires explicit destructive confirmation".into(),
                );
                op.fail(Some(phase), total_rows_transferred, total_estimated, err.to_string());
                return Err(err);
            }
            let pre_sql = build_overwrite_pre_sql(
                tgt_db,
                tgt_has_schemas,
                tgt_schema_opt,
                &obj.target_name,
            );
            if let Err(err) = tgt_drv.query(&pre_sql, 0).await {
                op.fail(Some(phase), total_rows_transferred, total_estimated, err.to_string());
                return Err(err);
            }
        }

        let mut table_rows = 0u64;
        let mut used_fast = false;

        if obj.same_instance_fast_path {
            let insert_select_sql = match build_same_instance_insert_select_sql(
                tgt_db,
                tgt_has_schemas,
                src_schema_opt,
                &obj.source_name,
                tgt_schema_opt,
                &obj.target_name,
                &obj.column_mappings,
                obj.where_clause.as_deref(),
            ) {
                Ok(s) => s,
                Err(err) => {
                    op.fail(Some(phase), total_rows_transferred, total_estimated, err.to_string());
                    return Err(err);
                }
            };
            match tgt_drv.query(&insert_select_sql, 0).await {
                Ok(res) => {
                    table_rows = match res.rows_affected {
                        Some(n) => n,
                        None => estimate_table_rows(
                            tgt_drv.as_ref(),
                            &cached.target_schema,
                            &obj.target_name,
                            None,
                        )
                        .await
                        .unwrap_or(0),
                    };
                    used_fast = true;
                    used_any_fast_path = true;
                    total_rows_transferred = total_rows_transferred.saturating_add(table_rows);
                    op.report_progress(phase.clone(), total_rows_transferred, total_estimated, None);
                }
                Err(err) => {
                    op.fail(Some(phase), total_rows_transferred, total_estimated, err.to_string());
                    return Err(err);
                }
            }
        } else {
            // Cross-engine streaming batch path with binary/JSON fidelity and per-batch cancellation
            let active_mappings: Vec<&TransferColumnMapping> = obj
                .column_mappings
                .iter()
                .filter(|m| !m.target_column.trim().is_empty())
                .collect();
            let select_cols = active_mappings
                .iter()
                .map(|m| quote_ident(src_db, &m.source_column))
                .collect::<Vec<_>>()
                .join(", ");
            let qsrc = qualified_table(src_db, src_has_schemas, src_schema_opt, &obj.source_name);
            let mut base_select = format!("SELECT {select_cols} FROM {qsrc}");
            if let Some(w) = obj.where_clause.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                let safe_w = match validate_transfer_where_filter(
                    src_db,
                    src_schema_opt,
                    &obj.source_name,
                    w,
                ) {
                    Ok(v) => v,
                    Err(err) => {
                        op.fail(Some(phase), total_rows_transferred, total_estimated, err.to_string());
                        return Err(err);
                    }
                };
                base_select.push_str(&format!(" WHERE ({safe_w})"));
            }

            let mapped_indexes: Vec<(usize, String)> = active_mappings
                .iter()
                .enumerate()
                .map(|(i, m)| (i, m.target_column.clone()))
                .collect();

            let mut offset: u32 = 0;
            loop {
                if op.is_cancelled() {
                    op.cancel_and_finish(
                        Some(phase.clone()),
                        total_rows_transferred,
                        total_estimated,
                    );
                    return Err(DbError::Cancelled);
                }
                let page_plan = match build_page_plan(src_db, &base_select, batch_size as u32, offset)
                {
                    Ok(p) => p,
                    Err(err) => {
                        op.fail(Some(phase), total_rows_transferred, total_estimated, err.to_string());
                        return Err(err);
                    }
                };
                let raw_res = match src_drv.query(&page_plan.sql, page_plan.fetch_rows).await {
                    Ok(r) => r,
                    Err(err) => {
                        op.fail(Some(phase), total_rows_transferred, total_estimated, err.to_string());
                        return Err(err);
                    }
                };
                let page = finish_page(raw_res, &page_plan, batch_size as u32);
                if page.rows.is_empty() {
                    break;
                }
                if op.is_cancelled() {
                    op.cancel_and_finish(
                        Some(phase.clone()),
                        total_rows_transferred,
                        total_estimated,
                    );
                    return Err(DbError::Cancelled);
                }

                let write_sql = match build_transfer_write_sql_typed(
                    cached.summary.mode,
                    tgt_db,
                    tgt_has_schemas,
                    tgt_schema_opt,
                    &obj.target_name,
                    &mapped_indexes,
                    &page.rows,
                    &obj.upsert_keys,
                    &page.binary_cells,
                ) {
                    Ok(s) => s,
                    Err(err) => {
                        op.fail(Some(phase), total_rows_transferred, total_estimated, err.to_string());
                        return Err(err);
                    }
                };

                if !write_sql.is_empty() {
                    if let Err(err) = tgt_drv.query(&write_sql, 0).await {
                        op.fail(Some(phase), total_rows_transferred, total_estimated, err.to_string());
                        return Err(err);
                    }
                }

                let batch_count = page.rows.len() as u64;
                table_rows = table_rows.saturating_add(batch_count);
                total_rows_transferred = total_rows_transferred.saturating_add(batch_count);
                op.report_progress(phase.clone(), total_rows_transferred, total_estimated, None);

                if !page.truncated {
                    break;
                }
                offset = offset.saturating_add(batch_size as u32);
            }
        }

        if let Some(rec) = receipts
            .iter_mut()
            .find(|r| r.kind == TransferObjectKind::Table && r.source_name == obj.source_name)
        {
            rec.rows_transferred = table_rows;
            rec.used_fast_path = used_fast;
        }
    }

    // 6. Phase C: Secondary Indexes & Views via `fork_query_session()`
    op.report_phase("finalizing", total_rows_transferred, total_estimated, None);
    for (tbl_name, idx_stmts) in deferred_indexes {
        if op.is_cancelled() {
            op.cancel_and_finish(
                Some("finalizing".into()),
                total_rows_transferred,
                total_estimated,
            );
            return Err(DbError::Cancelled);
        }
        let n = match execute_ddl_on_fork(tgt_drv.as_ref(), &cached.target_schema, &idx_stmts).await
        {
            Ok(n) => n,
            Err(err) => {
                op.fail(
                    Some(format!("index:{tbl_name}")),
                    total_rows_transferred,
                    total_estimated,
                    err.to_string(),
                );
                return Err(err);
            }
        };
        if let Some(rec) = receipts.iter_mut().find(|r| r.target_name == tbl_name) {
            rec.ddl_executed += n;
        }
    }

    for obj in &cached.summary.ordered_objects {
        if obj.kind != TransferObjectKind::View {
            continue;
        }
        if op.is_cancelled() {
            op.cancel_and_finish(
                Some("finalizing".into()),
                total_rows_transferred,
                total_estimated,
            );
            return Err(DbError::Cancelled);
        }
        let ddl_executed =
            match execute_ddl_on_fork(tgt_drv.as_ref(), &cached.target_schema, &obj.ddl_statements)
                .await
            {
                Ok(n) => n,
                Err(err) => {
                    op.fail(
                        Some(format!("view:{}", obj.target_name)),
                        total_rows_transferred,
                        total_estimated,
                        err.to_string(),
                    );
                    return Err(err);
                }
            };
        receipts.push(TransferObjectReceipt {
            source_name: obj.source_name.clone(),
            target_name: obj.target_name.clone(),
            kind: TransferObjectKind::View,
            ddl_executed,
            rows_transferred: 0,
            used_fast_path: false,
        });
    }

    transfer_plans().consume(plan_id);
    op.complete(
        total_rows_transferred,
        total_estimated.or(Some(total_rows_transferred)),
        None,
        None,
        None,
        None,
    );

    Ok(MultiObjectTransferResult {
        operation_id: resolved_op_id,
        plan_id: plan_id.to_string(),
        status: TaskStatus::Done,
        objects_completed: receipts.len(),
        total_objects: cached.summary.ordered_objects.len(),
        rows_transferred: total_rows_transferred,
        used_same_instance_fast_path: used_any_fast_path,
        per_object: receipts,
        duration_ms: started.elapsed().as_millis() as u64,
        warnings: cached.summary.warnings,
    })
}

// ── Core Command 3: `db_transfer_query_result` ──────────────────────────────

pub async fn transfer_query_result_core(
    mgr: &ConnManager,
    owner_id: Option<i64>,
    req: QueryResultTransferRequest,
    operation_id: Option<String>,
    history_dir: Option<PathBuf>,
    sink: Option<Arc<dyn EventSink>>,
) -> Result<QueryResultTransferReceipt, DbError> {
    let started = Instant::now();
    if req.target_table.trim().is_empty() {
        return Err(DbError::QueryFailed(
            "Target table name must not be empty".into(),
        ));
    }
    if req.columns.is_empty() {
        return Err(DbError::QueryFailed(
            "Query result has no columns to transfer".into(),
        ));
    }

    // 1. WU-02 Read-Only Gate on target connection
    mgr.assert_write_allowed(
        &req.target_conn_id,
        "transfer query result to target table",
        req.target_schema.as_deref(),
    )
    .await?;

    let tgt_drv = mgr
        .get(&req.target_conn_id)
        .await
        .ok_or_else(|| DbError::NotFound(req.target_conn_id.clone()))?;
    let tgt_db = tgt_drv.db_type();
    ensure_sql_engine(tgt_db, "target")?;

    let tgt_schema = resolve_schema(tgt_drv.as_ref(), req.target_schema.as_deref()).await;
    let tgt_has_schemas = use_schema_prefix(tgt_db, &tgt_schema);
    let tgt_schema_opt = if tgt_schema.is_empty() {
        None
    } else {
        Some(tgt_schema.as_str())
    };
    let target_table = req.target_table.trim().to_string();

    let col_names: Vec<String> = req.columns.iter().map(|c| c.name.trim().to_string()).collect();
    let mappings: Vec<TransferColumnMapping> = col_names
        .iter()
        .map(|n| TransferColumnMapping {
            source_column: n.clone(),
            target_column: n.clone(),
        })
        .collect();
    let mapped = resolve_transfer_mapping(&col_names, &mappings).map_err(DbError::QueryFailed)?;

    check_transfer_preconditions(
        req.mode,
        tgt_db,
        &col_names,
        &req.upsert_keys,
        req.allow_destructive,
    )
    .map_err(DbError::QueryFailed)?;

    let total_rows = req.rows.len() as u64;
    let op = mgr.operations.register(RegisterOperation {
        operation_id,
        kind: TaskKind::Transfer,
        title: format!("Result -> {target_table}"),
        conn_id: Some(req.target_conn_id.clone()),
        owner_id,
        history_dir,
        sink,
    })?;
    let resolved_op_id = op.operation_id().to_string();

    let mut ddl_executed = 0usize;
    let mut table_created = false;

    if req.create_table {
        op.report_phase("ddl", 0, Some(total_rows), None);
        let inferred_cols: Vec<(String, String, bool)> = req
            .columns
            .iter()
            .enumerate()
            .map(|(idx, col)| {
                let ty = infer_column_sql_type(
                    tgt_db,
                    col.type_name.as_deref(),
                    idx,
                    &req.rows,
                    &req.binary_cells,
                );
                (col.name.trim().to_string(), ty, col.nullable.unwrap_or(true))
            })
            .collect();
        let ddl = match build_create_table_from_result_sql(
            tgt_db,
            tgt_has_schemas,
            tgt_schema_opt,
            &target_table,
            &inferred_cols,
        ) {
            Ok(s) => s,
            Err(err) => {
                op.fail(Some("ddl".into()), 0, Some(total_rows), err.to_string());
                return Err(err);
            }
        };
        match execute_ddl_on_fork(tgt_drv.as_ref(), &tgt_schema, &[ddl]).await {
            Ok(n) => {
                ddl_executed = n;
                table_created = true;
            }
            Err(err) => {
                op.fail(Some("ddl".into()), 0, Some(total_rows), err.to_string());
                return Err(err);
            }
        }
    } else if req.mode == TransferMode::Overwrite {
        let pre_sql =
            build_overwrite_pre_sql(tgt_db, tgt_has_schemas, tgt_schema_opt, &target_table);
        if let Err(err) = tgt_drv.query(&pre_sql, 0).await {
            op.fail(Some("overwrite".into()), 0, Some(total_rows), err.to_string());
            return Err(err);
        }
    }

    let batch_size = req
        .batch_size
        .unwrap_or(DEFAULT_TRANSFER_BATCH_SIZE)
        .clamp(1, 10_000);
    let mut transferred = 0u64;
    let phase = format!("transferring:{target_table}");
    op.report_phase(phase.clone(), 0, Some(total_rows), None);

    for (chunk_idx, chunk) in req.rows.chunks(batch_size).enumerate() {
        if op.is_cancelled() {
            op.cancel_and_finish(Some(phase), transferred, Some(total_rows));
            return Err(DbError::Cancelled);
        }
        let start_row = chunk_idx * batch_size;
        let end_row = start_row + chunk.len();
        let chunk_binary: Vec<[usize; 2]> = req
            .binary_cells
            .iter()
            .filter_map(|&[r, c]| (r >= start_row && r < end_row).then_some([r - start_row, c]))
            .collect();

        let sql = match build_transfer_write_sql_typed(
            req.mode,
            tgt_db,
            tgt_has_schemas,
            tgt_schema_opt,
            &target_table,
            &mapped,
            chunk,
            &req.upsert_keys,
            &chunk_binary,
        ) {
            Ok(s) => s,
            Err(err) => {
                op.fail(Some(phase), transferred, Some(total_rows), err.to_string());
                return Err(err);
            }
        };
        if !sql.is_empty() {
            if let Err(err) = tgt_drv.query(&sql, 0).await {
                op.fail(Some(phase), transferred, Some(total_rows), err.to_string());
                return Err(err);
            }
        }
        transferred = transferred.saturating_add(chunk.len() as u64);
        op.report_progress(phase.clone(), transferred, Some(total_rows), None);
    }

    op.complete(transferred, Some(total_rows), None, None, None, None);

    Ok(QueryResultTransferReceipt {
        operation_id: resolved_op_id,
        target_schema: tgt_schema,
        target_table,
        table_created,
        rows_transferred: transferred,
        ddl_executed,
        duration_ms: started.elapsed().as_millis() as u64,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::driver::{connect, ConnectArgs};
    use crate::db::transfer_structure_plan::{
        CaseConversion, TransferObjectSelection, TransferObjectStrategy,
    };
    use crate::db::DatabaseType;
    use serde_json::json;

    fn mem_sqlite() -> ConnectArgs {
        ConnectArgs {
            db_type: DatabaseType::Sqlite,
            host: ":memory:".into(),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn csprng_plan_id_binds_owner_and_auto_invalidates_on_disconnect() {
        let mgr = ConnManager::default();
        let src = connect(&mem_sqlite()).await.unwrap();
        let tgt = connect(&mem_sqlite()).await.unwrap();
        src.query("CREATE TABLE items (id INTEGER PRIMARY KEY, label TEXT)", 0)
            .await
            .unwrap();
        mgr.insert("tr-src-own".into(), src).await;
        mgr.insert("tr-tgt-own".into(), tgt).await;

        let summary = plan_transfer_core(
            &mgr,
            Some(42),
            MultiObjectTransferPlanRequest {
                source_conn_id: "tr-src-own".into(),
                source_schema: Some("main".into()),
                target_conn_id: "tr-tgt-own".into(),
                target_schema: Some("main".into()),
                objects: vec![TransferObjectSelection {
                    name: "items".into(),
                    kind: TransferObjectKind::Table,
                    target_name: None,
                    strategy: TransferObjectStrategy::StructureAndData,
                    where_clause: None,
                    column_mappings: None,
                }],
                ..Default::default()
            },
        )
        .await
        .expect("plan must succeed");

        assert!(summary.plan_id.starts_with("tplan_") && summary.plan_id.len() == 38);

        let err = start_transfer_core(
            &mgr,
            Some(99),
            false,
            &summary.plan_id,
            &summary.target_fingerprint,
            None,
            None,
            None,
        )
        .await
        .expect_err("other non-admin user must be denied");
        assert!(matches!(err, DbError::NotFound(_)), "got {err:?}");

        mgr.remove("tr-tgt-own").await;
        let stale = start_transfer_core(
            &mgr,
            Some(42),
            false,
            &summary.plan_id,
            &summary.target_fingerprint,
            None,
            None,
            None,
        )
        .await
        .expect_err("plan must be invalidated after disconnect");
        assert!(matches!(stale, DbError::NotFound(_)), "got {stale:?}");
    }

    #[tokio::test]
    async fn same_instance_fast_path_and_query_result_transfer_work_end_to_end() {
        let mgr = ConnManager::default();
        let drv = connect(&mem_sqlite()).await.unwrap();
        drv.query(
            "CREATE TABLE src_orders (id INTEGER PRIMARY KEY, status TEXT, amount REAL)",
            0,
        )
        .await
        .unwrap();
        drv.query(
            "INSERT INTO src_orders VALUES (1, 'paid', 12.5), (2, 'pending', 99.0), (3, 'paid', 45.0)",
            0,
        )
        .await
        .unwrap();
        mgr.insert("same-inst".into(), drv.clone()).await;

        let plan = plan_transfer_core(
            &mgr,
            None,
            MultiObjectTransferPlanRequest {
                source_conn_id: "same-inst".into(),
                source_schema: Some("main".into()),
                target_conn_id: "same-inst".into(),
                target_schema: Some("main".into()),
                objects: vec![TransferObjectSelection {
                    name: "src_orders".into(),
                    kind: TransferObjectKind::Table,
                    target_name: Some("paid_orders".into()),
                    strategy: TransferObjectStrategy::StructureAndData,
                    where_clause: Some("status = 'paid'".into()),
                    column_mappings: None,
                }],
                case_conversion: CaseConversion::Upper,
                ..Default::default()
            },
        )
        .await
        .expect("plan same-instance transfer");
        assert!(plan.same_instance_fast_path);

        let res = start_transfer_core(
            &mgr,
            None,
            true,
            &plan.plan_id,
            &plan.target_fingerprint,
            Some("op-same-inst-1".into()),
            None,
            None,
        )
        .await
        .expect("execute same-instance transfer");
        assert!(res.used_same_instance_fast_path);
        assert_eq!(res.rows_transferred, 2);

        let rows = drv
            .query("SELECT ID, STATUS, AMOUNT FROM PAID_ORDERS ORDER BY ID", 10)
            .await
            .unwrap();
        assert_eq!(rows.rows.len(), 2);
        assert_eq!(rows.rows[0][0], json!(1));
        assert_eq!(rows.rows[1][0], json!(3));

        let qr_receipt = transfer_query_result_core(
            &mgr,
            None,
            QueryResultTransferRequest {
                target_conn_id: "same-inst".into(),
                target_schema: Some("main".into()),
                target_table: "query_snapshot".into(),
                create_table: true,
                mode: TransferMode::Append,
                columns: vec![
                    QueryResultTransferColumn {
                        name: "id".into(),
                        type_name: Some("integer".into()),
                        nullable: Some(false),
                    },
                    QueryResultTransferColumn {
                        name: "payload".into(),
                        type_name: Some("blob".into()),
                        nullable: Some(true),
                    },
                ],
                rows: vec![vec![json!(1), json!("0xdeadbeef")]],
                binary_cells: vec![[0, 1]],
                ..Default::default()
            },
            Some("op-qr-1".into()),
            None,
            None,
        )
        .await
        .expect("query result transfer");
        assert!(qr_receipt.table_created);
        assert_eq!(qr_receipt.rows_transferred, 1);

        let verify = drv
            .query("SELECT id, hex(payload) FROM query_snapshot", 10)
            .await
            .unwrap();
        assert_eq!(verify.rows[0][1], json!("DEADBEEF"));
    }
}
