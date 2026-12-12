//! Batch multi-table streaming Data Compare with ignored columns, field mappings,
//! binary vs hex-text fidelity, `OperationRegistry` progress/cancellation, CSPRNG
//! owner-bound compare cache, and hard truncation safety fuse (`WU-12`).
//!
//! P0 Integrity & Security Invariants:
//! - Every `compare_id` uses 128-bit OS CSPRNG entropy (`generate_csprng_hex_128`) and is
//!   bound to `(owner_id, source_conn_id, target_conn_id)`.
//! - Binary cells (`QueryResult.binary_cells`) are tracked out-of-band and NEVER confused
//!   with identical-looking `"0xdeadbeef"` text literals in keys, diffs, or generated SQL.
//! - Hard Truncation Fuse: whenever `source_truncated || target_truncated` for a table,
//!   `sync_eligible` is unconditionally forced to `false`, and both
//!   `build_data_compare_sync_sql_core` and `apply_data_compare_sync_core` unconditionally
//!   refuse with `DbError::SyncRefusedTruncated(...)` without generating or executing ANY SQL.
//! - Unique-key verification consumes `WU-09` structured `IndexDef` metadata: only complete
//!   primary keys OR non-partial (`predicate == None`), non-expression unique indexes whose
//!   every column is `nullable == false` are accepted as writeback keys.
//! - `apply_data_compare_sync_core` enforces the `WU-02` read-only gate (`assert_write_allowed`
//!   + `GuardedDriver`), never trusts client SQL, and executes inside a transactional
//!   `exec_statement_batch` with `OperationRegistry` cancellation support.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::db::dialect::{paginate, qualified_table, quote_ident};
use crate::db::dml::value_to_sql_for;
use crate::db::driver::{Driver, TableStructure};
use crate::db::manager::ConnManager;
use crate::db::pagination::batch_statement;
use crate::db::task_history::{
    generate_csprng_hex_128, RegisterOperation, TaskKind,
};
use crate::db::typed_value::{binary_hex, sql_value};
use crate::db::{DatabaseType, DbError};
use crate::events::EventSink;

/// Default per-table per-side row budget before triggering the truncation safety fuse.
pub const DEFAULT_ROW_BUDGET: u64 = 50_000;
/// Hard maximum row budget per table side.
pub const MAX_ROW_BUDGET: u64 = 500_000;
/// Default streaming keyset batch size.
pub const DEFAULT_BATCH_SIZE: u32 = 1_000;
/// Default max diff rows returned to UI per table (full diff stays cached server-side).
pub const DEFAULT_MAX_DIFF_PREVIEW_ROWS: usize = 5_000;
/// Default TTL for cached compare sessions (30 minutes).
pub const DEFAULT_DATA_COMPARE_TTL: Duration = Duration::from_secs(30 * 60);
/// Hard cap on simultaneous cached compare sessions.
pub const MAX_CACHED_COMPARES: usize = 64;

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BatchCompareTableSpec {
    pub source_table: String,
    #[serde(default)]
    pub target_table: Option<String>,
    #[serde(default)]
    pub key_columns: Option<Vec<String>>,
    #[serde(default)]
    pub ignored_columns: Vec<String>,
    #[serde(default)]
    pub column_mappings: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BatchCompareRequest {
    pub source_conn_id: String,
    #[serde(default)]
    pub source_schema: String,
    pub target_conn_id: String,
    #[serde(default)]
    pub target_schema: String,
    pub tables: Vec<BatchCompareTableSpec>,
    #[serde(default)]
    pub ignored_columns: Vec<String>,
    #[serde(default)]
    pub row_budget: Option<u64>,
    #[serde(default)]
    pub batch_size: Option<u32>,
    #[serde(default)]
    pub max_diff_preview_rows: Option<usize>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RowDiffKind {
    Insert,
    Update,
    Delete,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RowDiffItem {
    pub id: String,
    pub kind: RowDiffKind,
    pub key_values: Vec<Value>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub key_binary_indices: Vec<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_row: Option<Vec<Value>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_row: Option<Vec<Value>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub source_binary_cols: Vec<usize>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub target_binary_cols: Vec<usize>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub changed_columns: Vec<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TableCompareSummary {
    pub table_id: String,
    pub source_table: String,
    pub target_table: String,
    pub key_columns: Vec<String>,
    pub target_key_columns: Vec<String>,
    pub key_kind: String,
    pub compared_columns: Vec<String>,
    pub target_columns: Vec<String>,
    pub ignored_columns: Vec<String>,
    pub unmatched_ignored_columns: Vec<String>,
    pub source_rows_read: u64,
    pub target_rows_read: u64,
    pub source_truncated: bool,
    pub target_truncated: bool,
    pub sync_eligible: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub truncation_reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sync_ineligible_reason: Option<String>,
    pub insert_count: usize,
    pub update_count: usize,
    pub delete_count: usize,
    pub unchanged_count: u64,
    pub rows: Vec<RowDiffItem>,
    pub preview_rows_truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BatchCompareResult {
    pub compare_id: String,
    pub operation_id: String,
    pub source_conn_id: String,
    pub source_schema: String,
    pub source_dialect: DatabaseType,
    pub target_conn_id: String,
    pub target_schema: String,
    pub target_dialect: DatabaseType,
    pub row_budget: u64,
    pub tables: Vec<TableCompareSummary>,
    pub unmatched_ignored_columns: Vec<String>,
    pub total_inserts: usize,
    pub total_updates: usize,
    pub total_deletes: usize,
    pub any_truncated: bool,
    pub duration_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TableSyncSelection {
    pub table_id: String,
    #[serde(default)]
    pub row_ids: Option<Vec<String>>,
    #[serde(default = "default_true")]
    pub include_inserts: bool,
    #[serde(default = "default_true")]
    pub include_updates: bool,
    #[serde(default = "default_true")]
    pub include_deletes: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DataCompareSyncSelection {
    #[serde(default)]
    pub tables: Vec<TableSyncSelection>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DataCompareSyncSqlResult {
    pub compare_id: String,
    pub target_conn_id: String,
    pub target_schema: String,
    pub statements: Vec<String>,
    pub sql: String,
    pub insert_count: usize,
    pub update_count: usize,
    pub delete_count: usize,
    pub selected_tables: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DataCompareSyncApplyResult {
    pub compare_id: String,
    pub operation_id: String,
    pub target_conn_id: String,
    pub target_schema: String,
    pub executed_statements: usize,
    pub affected_rows: u64,
    pub insert_count: usize,
    pub update_count: usize,
    pub delete_count: usize,
    pub selected_tables: Vec<String>,
    pub duration_ms: u64,
}

// ── Owner-scoped CSPRNG compare cache ────────────────────────────────────────

#[derive(Clone)]
struct CachedTableCompare {
    table_id: String,
    source_table: String,
    target_table: String,
    key_indices: Vec<usize>,
    target_key_columns: Vec<String>,
    target_columns: Vec<String>,
    source_truncated: bool,
    target_truncated: bool,
    sync_eligible: bool,
    truncation_reason: Option<String>,
    sync_ineligible_reason: Option<String>,
    all_diffs: Vec<RowDiffItem>,
}

#[derive(Clone)]
struct CachedCompare {
    owner_id: Option<i64>,
    source_conn_id: String,
    target_conn_id: String,
    target_schema: String,
    target_dialect: DatabaseType,
    tables: Vec<CachedTableCompare>,
    created_at: Instant,
    expires_at: Instant,
}

#[derive(Default)]
struct StoreInner {
    compares: HashMap<String, CachedCompare>,
}

/// Thread-safe, owner-scoped, 128-bit CSPRNG-keyed store for Data Compare results.
pub struct DataCompareStore {
    ttl: Duration,
    inner: Mutex<StoreInner>,
}

impl Default for DataCompareStore {
    fn default() -> Self {
        Self::with_ttl(DEFAULT_DATA_COMPARE_TTL)
    }
}

static GLOBAL_STORE: OnceLock<DataCompareStore> = OnceLock::new();

pub fn global_store() -> &'static DataCompareStore {
    GLOBAL_STORE.get_or_init(DataCompareStore::default)
}

fn owner_matches(entry_owner: Option<i64>, requester_owner: Option<i64>, is_admin: bool) -> bool {
    is_admin || entry_owner == requester_owner
}

impl DataCompareStore {
    pub fn with_ttl(ttl: Duration) -> Self {
        Self {
            ttl,
            inner: Mutex::new(StoreInner::default()),
        }
    }

    fn prune_expired(inner: &mut StoreInner, now: Instant) {
        inner.compares.retain(|_, v| v.expires_at > now);
    }

    fn insert(&self, entry: CachedCompare) -> String {
        let mut inner = self.inner.lock();
        let now = Instant::now();
        Self::prune_expired(&mut inner, now);
        while inner.compares.len() >= MAX_CACHED_COMPARES {
            if let Some(oldest) = inner
                .compares
                .iter()
                .min_by_key(|(_, v)| v.created_at)
                .map(|(k, _)| k.clone())
            {
                inner.compares.remove(&oldest);
            } else {
                break;
            }
        }
        let id = format!("dcmp_{}", generate_csprng_hex_128());
        inner.compares.insert(id.clone(), entry);
        id
    }

    fn get(
        &self,
        compare_id: &str,
        requester_owner: Option<i64>,
        is_admin: bool,
    ) -> Result<CachedCompare, DbError> {
        let mut inner = self.inner.lock();
        Self::prune_expired(&mut inner, Instant::now());
        let entry = inner
            .compares
            .get(compare_id)
            .ok_or_else(|| DbError::NotFound(format!("data compare session not found: {compare_id}")))?;
        if !owner_matches(entry.owner_id, requester_owner, is_admin) {
            return Err(DbError::NotFound(format!(
                "data compare session not found: {compare_id}"
            )));
        }
        Ok(entry.clone())
    }

    fn remove(&self, compare_id: &str) {
        self.inner.lock().compares.remove(compare_id);
    }

    pub fn remove_for_connection(&self, conn_id: &str) {
        self.inner
            .lock()
            .compares
            .retain(|_, v| v.source_conn_id != conn_id && v.target_conn_id != conn_id);
    }

    pub fn remove_for_owner(&self, owner_id: i64) {
        self.inner
            .lock()
            .compares
            .retain(|_, v| v.owner_id != Some(owner_id));
    }

    /// Inspect `(source_conn_id, target_conn_id, target_schema)` bound to `compare_id`
    /// while strictly enforcing owner isolation.
    pub fn compare_connections(
        &self,
        compare_id: &str,
        requester_owner: Option<i64>,
        is_admin: bool,
    ) -> Result<(String, String, String), DbError> {
        let entry = self.get(compare_id, requester_owner, is_admin)?;
        Ok((entry.source_conn_id, entry.target_conn_id, entry.target_schema))
    }
}

// ── WU-09 structured unique key verification ─────────────────────────────────

/// Extract verified unique-index column tuples using WU-09 structured `IndexDef` metadata:
/// - `idx.unique == true`
/// - non-partial (`idx.predicate` is `None` or blank)
/// - structured `idx.column_defs` present & non-empty (NEVER parses legacy comma strings)
/// - every `cd` has NO `expression`, has `nullable != Some(true)`, and matches a `nullable == false` table column.
fn structured_verified_unique_indexes(structure: &TableStructure) -> Vec<Vec<String>> {
    let col_by_name: HashMap<&str, &crate::db::driver::ColumnDef> = structure
        .columns
        .iter()
        .map(|c| (c.name.as_str(), c))
        .collect();
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for idx in &structure.indexes {
        if !idx.unique {
            continue;
        }
        if idx.predicate.as_deref().is_some_and(|p| !p.trim().is_empty()) {
            continue;
        }
        if idx.column_defs.is_empty() {
            continue;
        }
        let mut names = Vec::with_capacity(idx.column_defs.len());
        let mut valid = true;
        for cd in &idx.column_defs {
            let trimmed = cd.name.trim();
            if trimmed.is_empty()
                || cd.expression.as_deref().is_some_and(|e| !e.trim().is_empty())
                || cd.nullable == Some(true)
            {
                valid = false;
                break;
            }
            let Some(col) = col_by_name.get(trimmed) else {
                valid = false;
                break;
            };
            if col.nullable {
                valid = false;
                break;
            }
            names.push(trimmed.to_string());
        }
        if valid && !names.is_empty() {
            let sig = names.join("\u{1f}");
            if seen.insert(sig) {
                out.push(names);
            }
        }
    }
    out
}

/// Check if `key_cols` proves whole-table uniqueness on `structure`, returning
/// `Some("primary_key")` or `Some("unique_index")`, or `None` if unverified.
fn verify_unique_key_kind(
    structure: &TableStructure,
    key_cols: &[String],
) -> Option<&'static str> {
    if key_cols.is_empty() {
        return None;
    }
    let key_set: HashSet<&str> = key_cols.iter().map(String::as_str).collect();
    if key_set.len() != key_cols.len() {
        return None;
    }
    let all_exist = key_cols
        .iter()
        .all(|k| structure.columns.iter().any(|c| c.name == *k));
    if !all_exist {
        return None;
    }

    let pk_cols: Vec<&str> = structure
        .columns
        .iter()
        .filter(|c| c.key == "PK")
        .map(|c| c.name.as_str())
        .collect();
    if !pk_cols.is_empty() && pk_cols.iter().all(|pk| key_set.contains(pk)) {
        return Some("primary_key");
    }

    let unique_candidates = structured_verified_unique_indexes(structure);
    if unique_candidates
        .iter()
        .any(|cols| !cols.is_empty() && cols.iter().all(|c| key_set.contains(c.as_str())))
    {
        return Some("unique_index");
    }

    None
}

// ── Type-aware canonical keys & value comparison ─────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
enum KeyPart {
    Binary(String),
    Scalar(String),
}

fn canonical_numeric(raw: &str) -> Option<String> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    let bytes = s.as_bytes();
    let mut i = 0;
    let negative = if bytes[i] == b'-' {
        i += 1;
        true
    } else if bytes[i] == b'+' {
        i += 1;
        false
    } else {
        false
    };
    let int_start = i;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    let int_part = &s[int_start..i];
    if int_part.is_empty() {
        return None;
    }
    let frac_part = if i < bytes.len() && bytes[i] == b'.' {
        i += 1;
        let frac_start = i;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        &s[frac_start..i]
    } else {
        ""
    };
    let exp_part: i64 = if i < bytes.len() && matches!(bytes[i], b'e' | b'E') {
        i += 1;
        let exp_str = &s[i..];
        if exp_str.is_empty() {
            return None;
        }
        exp_str.parse::<i64>().ok()?
    } else if i == bytes.len() {
        0
    } else {
        return None;
    };

    let combined = format!("{int_part}{frac_part}");
    let trimmed_leading = combined.trim_start_matches('0');
    if trimmed_leading.is_empty() {
        return Some("0".to_string());
    }
    let trimmed = trimmed_leading.trim_end_matches('0');
    let trailing_zeros = (trimmed_leading.len() - trimmed.len()) as i64;
    let exponent = exp_part
        .checked_sub(frac_part.len() as i64)?
        .checked_add(trailing_zeros)?;
    let sign = if negative { "-" } else { "" };
    Some(format!("{sign}{trimmed}e{exponent}"))
}

fn stable_json(value: &Value) -> String {
    match value {
        Value::Array(arr) => {
            let items: Vec<String> = arr.iter().map(stable_json).collect();
            format!("[{}]", items.join(","))
        }
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let pairs: Vec<String> = keys
                .into_iter()
                .map(|k| {
                    let k_json = serde_json::to_string(k).unwrap_or_default();
                    format!("{k_json}:{}", stable_json(&map[k]))
                })
                .collect();
            format!("{{{}}}", pairs.join(","))
        }
        other => serde_json::to_string(other).unwrap_or_else(|_| "null".to_string()),
    }
}

fn value_as_string(v: &Value) -> String {
    match v {
        Value::Null => "null".into(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => s.clone(),
        other => stable_json(other),
    }
}

/// Binary-aware value equality: a binary cell NEVER matches a non-binary cell,
/// even when both render as `"0xdeadbeef"`.
pub fn cells_equal(a: &Value, a_bin: bool, b: &Value, b_bin: bool) -> bool {
    if a_bin != b_bin {
        return false;
    }
    if a.is_null() || b.is_null() {
        return a.is_null() && b.is_null();
    }
    if a_bin {
        return a
            .as_str()
            .zip(b.as_str())
            .is_some_and(|(x, y)| x.eq_ignore_ascii_case(y));
    }
    if a == b {
        return true;
    }
    if matches!(a, Value::Number(_)) || matches!(b, Value::Number(_)) {
        let left = match a {
            Value::Number(n) => canonical_numeric(&n.to_string()),
            Value::String(s) => canonical_numeric(s),
            _ => None,
        };
        let right = match b {
            Value::Number(n) => canonical_numeric(&n.to_string()),
            Value::String(s) => canonical_numeric(s),
            _ => None,
        };
        return left.is_some() && left == right;
    }
    if matches!(a, Value::Object(_) | Value::Array(_))
        || matches!(b, Value::Object(_) | Value::Array(_))
    {
        return stable_json(a) == stable_json(b);
    }
    value_as_string(a) == value_as_string(b)
}

fn build_row_key(
    row: &[Value],
    key_indices: &[usize],
    binary_cols: &HashSet<usize>,
) -> Result<Vec<KeyPart>, DbError> {
    let mut parts = Vec::with_capacity(key_indices.len());
    for &idx in key_indices {
        let val = row
            .get(idx)
            .ok_or_else(|| DbError::QueryFailed("Row missing key column".into()))?;
        if val.is_null() || matches!(val, Value::Object(_) | Value::Array(_)) {
            return Err(DbError::QueryFailed(
                "NULL or complex key value cannot safely identify a row".into(),
            ));
        }
        if let Value::Number(n) = val {
            if n.as_f64().is_some_and(|f| !f.is_finite()) {
                return Err(DbError::QueryFailed(
                    "Non-finite numeric key value cannot safely identify a row".into(),
                ));
            }
        }
        if binary_cols.contains(&idx) {
            let hex = binary_hex(val)?;
            parts.push(KeyPart::Binary(hex.to_ascii_lowercase()));
        } else {
            parts.push(KeyPart::Scalar(value_as_string(val)));
        }
    }
    Ok(parts)
}

/// True if every key value in `row` is a deterministic, lossless keyset cursor scalar
/// (integer or non-binary string), avoiding float rounding or binary collation pitfalls.
fn extract_safe_keyset_cursor(
    row: &[Value],
    key_indices: &[usize],
    binary_cols: &HashSet<usize>,
) -> Option<Vec<Value>> {
    let mut out = Vec::with_capacity(key_indices.len());
    for &idx in key_indices {
        if binary_cols.contains(&idx) {
            return None;
        }
        let val = row.get(idx)?;
        match val {
            Value::Number(n) if n.is_i64() || n.is_u64() => out.push(val.clone()),
            Value::String(_) => out.push(val.clone()),
            _ => return None,
        }
    }
    Some(out)
}

/// Build lexicographic tuple `>` predicate for composite keyset pagination:
/// `(k0 > v0) OR (k0 = v0 AND k1 > v1) OR ...`
fn build_keyset_predicate(
    db: DatabaseType,
    key_col_names: &[String],
    cursor_values: &[Value],
) -> String {
    let mut branches = Vec::with_capacity(key_col_names.len());
    for i in 0..key_col_names.len() {
        let mut conj = Vec::with_capacity(i + 1);
        for j in 0..i {
            conj.push(format!(
                "{} = {}",
                quote_ident(db, &key_col_names[j]),
                value_to_sql_for(db, &cursor_values[j])
            ));
        }
        conj.push(format!(
            "{} > {}",
            quote_ident(db, &key_col_names[i]),
            value_to_sql_for(db, &cursor_values[i])
        ));
        branches.push(format!("({})", conj.join(" AND ")));
    }
    branches.join(" OR ")
}

/// Stream rows of one table side in bounded batches ordered by key columns,
/// using keyset cursor pagination when safe and falling back to OFFSET otherwise.
/// Stops immediately once `row_budget` is exceeded (`truncated = true`) or `cancel` fires.
#[allow(clippy::too_many_arguments)]
async fn stream_table_side<F>(
    driver: &dyn Driver,
    schema: &str,
    table: &str,
    select_cols: &[String],
    key_indices: &[usize],
    key_col_names: &[String],
    key_is_unique: bool,
    row_budget: u64,
    batch_size: u32,
    cancel: &CancellationToken,
    mut on_row: F,
) -> Result<(u64, bool), DbError>
where
    F: FnMut(Vec<Value>, HashSet<usize>) -> Result<(), DbError>,
{
    let db = driver.db_type();
    if matches!(
        db,
        DatabaseType::Redis | DatabaseType::Mongodb | DatabaseType::Elasticsearch
    ) {
        return Err(DbError::Unsupported(
            "Batch SQL data compare is not supported for this engine".into(),
        ));
    }

    let table_ref = qualified_table(
        db,
        true,
        (!schema.trim().is_empty()).then_some(schema),
        table,
    );
    let cols_sql = select_cols
        .iter()
        .map(|c| quote_ident(db, c))
        .collect::<Vec<_>>()
        .join(", ");
    let order_sql = key_col_names
        .iter()
        .map(|c| format!("{} ASC", quote_ident(db, c)))
        .collect::<Vec<_>>()
        .join(", ");

    let mut rows_read: u64 = 0;
    let mut offset: u32 = 0;
    let mut last_cursor: Option<Vec<Value>> = None;
    let mut truncated = false;

    loop {
        if cancel.is_cancelled() {
            return Err(DbError::Cancelled);
        }

        let remaining = row_budget.saturating_sub(rows_read);
        let want_u64 = (batch_size as u64).min(remaining.saturating_add(1)).max(1);
        let want = want_u64.min(u32::MAX as u64) as u32;

        let sql = if key_is_unique {
            if let Some(ref cursor) = last_cursor {
                let pred = build_keyset_predicate(db, key_col_names, cursor);
                let base = format!("SELECT {cols_sql} FROM {table_ref} WHERE ({pred}) ORDER BY {order_sql}");
                paginate(db, &base, want, 0)
            } else {
                let base = format!("SELECT {cols_sql} FROM {table_ref} ORDER BY {order_sql}");
                paginate(db, &base, want, offset)
            }
        } else {
            let base = format!("SELECT {cols_sql} FROM {table_ref} ORDER BY {order_sql}");
            paginate(db, &base, want, offset)
        };

        let qr = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(DbError::Cancelled),
            res = driver.query(&sql, want) => res?,
        };

        if cancel.is_cancelled() {
            return Err(DbError::Cancelled);
        }

        let fetched = qr.rows.len();
        if fetched == 0 {
            break;
        }

        // Index page-local binary coordinates by row.
        let mut bin_by_row: HashMap<usize, HashSet<usize>> = HashMap::new();
        for &[r, c] in &qr.binary_cells {
            if r < fetched && c < select_cols.len() {
                if !qr.rows[r][c].is_null() {
                    let _ = binary_hex(&qr.rows[r][c])?;
                    bin_by_row.entry(r).or_default().insert(c);
                }
            }
        }

        let hit_budget = (fetched as u64) > remaining || (remaining == 0 && fetched > 0);
        let take_count = if hit_budget {
            remaining as usize
        } else {
            fetched
        };

        let mut next_cursor: Option<Vec<Value>> = None;
        for (idx, row) in qr.rows.into_iter().take(take_count).enumerate() {
            let bin = bin_by_row.remove(&idx).unwrap_or_default();
            if idx + 1 == take_count && key_is_unique {
                next_cursor = extract_safe_keyset_cursor(&row, key_indices, &bin);
            }
            on_row(row, bin)?;
        }

        rows_read = rows_read.saturating_add(take_count as u64);
        offset = offset.saturating_add(take_count as u32);

        if hit_budget {
            truncated = true;
            break;
        }
        if (fetched as u32) < want && !qr.truncated {
            break;
        }

        last_cursor = next_cursor;
        // Yield between batches so concurrent cancellation requests are observed promptly.
        tokio::task::yield_now().await;
    }

    Ok((rows_read, truncated))
}

// ── Table column mapping, ignored columns & key resolution ───────────────────

struct ResolvedTablePlan {
    table_id: String,
    source_table: String,
    target_table: String,
    compared_columns: Vec<String>,
    target_columns: Vec<String>,
    key_columns: Vec<String>,
    target_key_columns: Vec<String>,
    key_indices: Vec<usize>,
    key_kind: String,
    key_is_proven_unique: bool,
    applied_ignored_columns: Vec<String>,
    unmatched_ignored_columns: Vec<String>,
}

fn resolve_table_plan(
    spec: &BatchCompareTableSpec,
    source_struct: &TableStructure,
    target_struct: &TableStructure,
    global_ignored: &[String],
) -> Result<ResolvedTablePlan, DbError> {
    let source_table = spec.source_table.trim().to_string();
    let target_table = spec
        .target_table
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&source_table)
        .to_string();
    let table_id = if target_table == source_table {
        source_table.clone()
    } else {
        format!("{source_table}->{target_table}")
    };

    let src_col_set: HashSet<&str> = source_struct.columns.iter().map(|c| c.name.as_str()).collect();
    let tgt_col_set: HashSet<&str> = target_struct.columns.iter().map(|c| c.name.as_str()).collect();

    // Validate explicit column mappings (`source_col -> target_col`).
    let mut used_targets_explicit = HashSet::new();
    for (src_col, tgt_col) in &spec.column_mappings {
        if !src_col_set.contains(src_col.as_str()) {
            return Err(DbError::QueryFailed(format!(
                "Mapped source column '{src_col}' does not exist on table '{source_table}'"
            )));
        }
        if !tgt_col_set.contains(tgt_col.as_str()) {
            return Err(DbError::QueryFailed(format!(
                "Mapped target column '{tgt_col}' does not exist on table '{target_table}'"
            )));
        }
        if !used_targets_explicit.insert(tgt_col.as_str()) {
            return Err(DbError::QueryFailed(format!(
                "Multiple source columns map to target column '{tgt_col}' on '{target_table}'"
            )));
        }
    }

    // Build full source -> target pairing (explicit mappings + auto-paired identical names).
    let mut paired_cols: Vec<(String, String)> = Vec::new();
    let mut paired_targets: HashSet<String> = HashSet::new();
    for col in &source_struct.columns {
        if let Some(mapped_tgt) = spec.column_mappings.get(&col.name) {
            paired_targets.insert(mapped_tgt.clone());
            paired_cols.push((col.name.clone(), mapped_tgt.clone()));
        } else if tgt_col_set.contains(col.name.as_str())
            && !used_targets_explicit.contains(col.name.as_str())
            && !paired_targets.contains(&col.name)
        {
            paired_targets.insert(col.name.clone());
            paired_cols.push((col.name.clone(), col.name.clone()));
        }
    }

    let pair_map: HashMap<&str, &str> = paired_cols
        .iter()
        .map(|(s, t)| (s.as_str(), t.as_str()))
        .collect();

    // Determine matching keys BEFORE applying ignored_columns so key columns are never dropped.
    let (key_columns, target_key_columns, key_kind, key_is_proven_unique) =
        if let Some(explicit_keys) = spec.key_columns.as_ref().filter(|k| !k.is_empty()) {
            let mut src_keys = Vec::with_capacity(explicit_keys.len());
            let mut tgt_keys = Vec::with_capacity(explicit_keys.len());
            let mut seen = HashSet::new();
            for raw_k in explicit_keys {
                let k = raw_k.trim();
                if k.is_empty() || !seen.insert(k) {
                    return Err(DbError::QueryFailed(format!(
                        "Duplicate or empty matching key column on '{source_table}'"
                    )));
                }
                let Some(&mapped_t) = pair_map.get(k) else {
                    return Err(DbError::QueryFailed(format!(
                        "Matching key column '{k}' is missing on source or target table"
                    )));
                };
                src_keys.push(k.to_string());
                tgt_keys.push(mapped_t.to_string());
            }
            let src_kind = verify_unique_key_kind(source_struct, &src_keys);
            let tgt_kind = verify_unique_key_kind(target_struct, &tgt_keys);
            match (src_kind, tgt_kind) {
                (Some("primary_key"), Some("primary_key")) => {
                    (src_keys, tgt_keys, "primary_key".to_string(), true)
                }
                (Some(_), Some(_)) => (src_keys, tgt_keys, "unique_index".to_string(), true),
                _ => (src_keys, tgt_keys, "custom_unverified".to_string(), false),
            }
        } else {
            // Auto-detect PK first, then verified WU-09 unique index.
            let src_pk: Vec<String> = source_struct
                .columns
                .iter()
                .filter(|c| c.key == "PK")
                .map(|c| c.name.clone())
                .collect();
            let auto_pk = if !src_pk.is_empty()
                && src_pk.iter().all(|k| pair_map.contains_key(k.as_str()))
            {
                let tgt_pk: Vec<String> = src_pk
                    .iter()
                    .map(|k| pair_map[k.as_str()].to_string())
                    .collect();
                verify_unique_key_kind(target_struct, &tgt_pk).map(|tgt_k| {
                    let kind = if tgt_k == "primary_key" {
                        "primary_key"
                    } else {
                        "unique_index"
                    };
                    (src_pk, tgt_pk, kind.to_string(), true)
                })
            } else {
                None
            };

            if let Some(found) = auto_pk {
                found
            } else {
                let mut found_uq = None;
                for cand in structured_verified_unique_indexes(source_struct) {
                    if cand.iter().all(|k| pair_map.contains_key(k.as_str())) {
                        let tgt_cand: Vec<String> = cand
                            .iter()
                            .map(|k| pair_map[k.as_str()].to_string())
                            .collect();
                        if verify_unique_key_kind(target_struct, &tgt_cand).is_some() {
                            found_uq = Some((cand, tgt_cand, "unique_index".to_string(), true));
                            break;
                        }
                    }
                }
                match found_uq {
                    Some(f) => f,
                    None => {
                        return Err(DbError::QueryFailed(format!(
                            "No matching primary key or non-null unique index found for table '{source_table}' -> '{target_table}'"
                        )));
                    }
                }
            }
        };

    // Resolve global + per-table ignored columns and track unmatched names.
    let key_src_set: HashSet<&str> = key_columns.iter().map(String::as_str).collect();
    let key_tgt_set: HashSet<&str> = target_key_columns.iter().map(String::as_str).collect();

    let mut combined_ignored: Vec<String> = Vec::new();
    let mut seen_ignored = HashSet::new();
    for name in global_ignored.iter().chain(spec.ignored_columns.iter()) {
        let trimmed = name.trim();
        if !trimmed.is_empty() && seen_ignored.insert(trimmed.to_string()) {
            combined_ignored.push(trimmed.to_string());
        }
    }

    let mut applied_ignored_set = HashSet::new();
    let mut applied_ignored_columns = Vec::new();
    let mut unmatched_ignored_columns = Vec::new();
    for col in combined_ignored {
        let exists = src_col_set.contains(col.as_str()) || tgt_col_set.contains(col.as_str());
        if !exists {
            unmatched_ignored_columns.push(col);
        } else if !key_src_set.contains(col.as_str()) && !key_tgt_set.contains(col.as_str()) {
            applied_ignored_set.insert(col.clone());
            applied_ignored_columns.push(col);
        }
    }

    let mut compared_columns = Vec::new();
    let mut target_columns = Vec::new();
    for (s, t) in paired_cols {
        let is_key = key_src_set.contains(s.as_str()) || key_tgt_set.contains(t.as_str());
        if !is_key && (applied_ignored_set.contains(&s) || applied_ignored_set.contains(&t)) {
            continue;
        }
        compared_columns.push(s);
        target_columns.push(t);
    }

    let key_indices: Vec<usize> = key_columns
        .iter()
        .map(|k| {
            compared_columns
                .iter()
                .position(|c| c == k)
                .ok_or_else(|| DbError::QueryFailed(format!("Key column '{k}' missing from projection")))
        })
        .collect::<Result<Vec<_>, _>>()?;

    Ok(ResolvedTablePlan {
        table_id,
        source_table,
        target_table,
        compared_columns,
        target_columns,
        key_columns,
        target_key_columns,
        key_indices,
        key_kind,
        key_is_proven_unique,
        applied_ignored_columns,
        unmatched_ignored_columns,
    })
}

// ── Core RPC 1: Batch multi-table streaming Data Compare ─────────────────────

pub async fn run_batch_compare_core(
    mgr: &ConnManager,
    owner_id: Option<i64>,
    req: BatchCompareRequest,
    operation_id: Option<String>,
    history_dir: Option<PathBuf>,
    sink: Option<Arc<dyn EventSink>>,
) -> Result<BatchCompareResult, DbError> {
    let started = Instant::now();
    if req.tables.is_empty() {
        return Err(DbError::QueryFailed(
            "Select at least one table to compare".into(),
        ));
    }

    let src_drv = mgr
        .get(&req.source_conn_id)
        .await
        .ok_or_else(|| DbError::NotFound(req.source_conn_id.clone()))?;
    let tgt_drv = mgr
        .get(&req.target_conn_id)
        .await
        .ok_or_else(|| DbError::NotFound(req.target_conn_id.clone()))?;

    let row_budget = req
        .row_budget
        .unwrap_or(DEFAULT_ROW_BUDGET)
        .clamp(1, MAX_ROW_BUDGET);
    let batch_size = req
        .batch_size
        .unwrap_or(DEFAULT_BATCH_SIZE)
        .clamp(10, 10_000);
    let max_preview = req
        .max_diff_preview_rows
        .unwrap_or(DEFAULT_MAX_DIFF_PREVIEW_ROWS)
        .min(50_000);

    let title = format!("Data Compare ({} table(s))", req.tables.len());
    let op = mgr.operations.register(RegisterOperation {
        operation_id,
        kind: TaskKind::Compare,
        title,
        conn_id: Some(req.source_conn_id.clone()),
        owner_id,
        history_dir,
        sink,
    })?;
    let op_id = op.operation_id().to_string();
    let cancel = op.token();

    let result = run_batch_compare_inner(
        src_drv.as_ref(),
        tgt_drv.as_ref(),
        &req,
        row_budget,
        batch_size,
        max_preview,
        &op,
        &cancel,
        owner_id,
        &op_id,
        started,
    )
    .await;

    match result {
        Ok((batch_res, total_rows_read)) => {
            op.complete(total_rows_read, None, None, None, None, None);
            Ok(batch_res)
        }
        Err(DbError::Cancelled) => {
            op.cancel_and_finish(Some("cancelled".into()), 0, None);
            Err(DbError::Cancelled)
        }
        Err(err) => {
            op.fail(Some("failed".into()), 0, None, err.to_string());
            Err(err)
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_batch_compare_inner(
    src_drv: &dyn Driver,
    tgt_drv: &dyn Driver,
    req: &BatchCompareRequest,
    row_budget: u64,
    batch_size: u32,
    max_preview: usize,
    op: &crate::db::task_history::OperationHandle,
    cancel: &CancellationToken,
    owner_id: Option<i64>,
    op_id: &str,
    started: Instant,
) -> Result<(BatchCompareResult, u64), DbError> {
    let mut table_summaries: Vec<TableCompareSummary> = Vec::with_capacity(req.tables.len());
    let mut cached_tables: Vec<CachedTableCompare> = Vec::with_capacity(req.tables.len());
    let mut global_matched_anywhere: HashSet<String> = HashSet::new();
    let mut total_rows_scanned: u64 = 0;

    let clean_global_ignored: Vec<String> = {
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        for col in &req.ignored_columns {
            let trimmed = col.trim();
            if !trimmed.is_empty() && seen.insert(trimmed.to_string()) {
                out.push(trimmed.to_string());
            }
        }
        out
    };

    for (t_idx, spec) in req.tables.iter().enumerate() {
        if cancel.is_cancelled() {
            return Err(DbError::Cancelled);
        }
        let src_table = spec.source_table.trim();
        let tgt_table = spec
            .target_table
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(src_table);

        op.report_phase(
            format!("comparing {src_table} ({}/{})", t_idx + 1, req.tables.len()),
            total_rows_scanned,
            None,
            None,
        );

        let src_struct = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(DbError::Cancelled),
            res = src_drv.table_structure(&req.source_schema, src_table) => res,
        };
        let tgt_struct = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(DbError::Cancelled),
            res = tgt_drv.table_structure(&req.target_schema, tgt_table) => res,
        };

        let (src_st, tgt_st) = match (src_struct, tgt_struct) {
            (Ok(s), Ok(t)) => (s, t),
            (Err(e), _) | (_, Err(e)) => {
                let table_id = if tgt_table == src_table {
                    src_table.to_string()
                } else {
                    format!("{src_table}->{tgt_table}")
                };
                table_summaries.push(TableCompareSummary {
                    table_id: table_id.clone(),
                    source_table: src_table.to_string(),
                    target_table: tgt_table.to_string(),
                    key_columns: vec![],
                    target_key_columns: vec![],
                    key_kind: "none".into(),
                    compared_columns: vec![],
                    target_columns: vec![],
                    ignored_columns: vec![],
                    unmatched_ignored_columns: vec![],
                    source_rows_read: 0,
                    target_rows_read: 0,
                    source_truncated: false,
                    target_truncated: false,
                    sync_eligible: false,
                    truncation_reason: None,
                    sync_ineligible_reason: Some(e.to_string()),
                    insert_count: 0,
                    update_count: 0,
                    delete_count: 0,
                    unchanged_count: 0,
                    rows: vec![],
                    preview_rows_truncated: false,
                    error: Some(e.to_string()),
                });
                cached_tables.push(CachedTableCompare {
                    table_id,
                    source_table: src_table.to_string(),
                    target_table: tgt_table.to_string(),
                    key_indices: vec![],
                    target_key_columns: vec![],
                    target_columns: vec![],
                    source_truncated: false,
                    target_truncated: false,
                    sync_eligible: false,
                    truncation_reason: None,
                    sync_ineligible_reason: Some(e.to_string()),
                    all_diffs: vec![],
                });
                continue;
            }
        };

        for g in &clean_global_ignored {
            if src_st.columns.iter().any(|c| c.name == *g)
                || tgt_st.columns.iter().any(|c| c.name == *g)
            {
                global_matched_anywhere.insert(g.clone());
            }
        }

        let plan = match resolve_table_plan(spec, &src_st, &tgt_st, &clean_global_ignored) {
            Ok(p) => p,
            Err(e) => {
                let table_id = if tgt_table == src_table {
                    src_table.to_string()
                } else {
                    format!("{src_table}->{tgt_table}")
                };
                table_summaries.push(TableCompareSummary {
                    table_id: table_id.clone(),
                    source_table: src_table.to_string(),
                    target_table: tgt_table.to_string(),
                    key_columns: vec![],
                    target_key_columns: vec![],
                    key_kind: "none".into(),
                    compared_columns: vec![],
                    target_columns: vec![],
                    ignored_columns: vec![],
                    unmatched_ignored_columns: vec![],
                    source_rows_read: 0,
                    target_rows_read: 0,
                    source_truncated: false,
                    target_truncated: false,
                    sync_eligible: false,
                    truncation_reason: None,
                    sync_ineligible_reason: Some(e.to_string()),
                    insert_count: 0,
                    update_count: 0,
                    delete_count: 0,
                    unchanged_count: 0,
                    rows: vec![],
                    preview_rows_truncated: false,
                    error: Some(e.to_string()),
                });
                cached_tables.push(CachedTableCompare {
                    table_id,
                    source_table: src_table.to_string(),
                    target_table: tgt_table.to_string(),
                    key_indices: vec![],
                    target_key_columns: vec![],
                    target_columns: vec![],
                    source_truncated: false,
                    target_truncated: false,
                    sync_eligible: false,
                    truncation_reason: None,
                    sync_ineligible_reason: Some(e.to_string()),
                    all_diffs: vec![],
                });
                continue;
            }
        };

        // 1. Stream source table in keyset batches up to `row_budget`
        let mut src_map: HashMap<Vec<KeyPart>, (usize, Vec<Value>, HashSet<usize>)> = HashMap::new();
        let mut src_seq = 0usize;
        let mut key_error: Option<String> = None;

        let (src_rows_read, src_truncated) = stream_table_side(
            src_drv,
            &req.source_schema,
            &plan.source_table,
            &plan.compared_columns,
            &plan.key_indices,
            &plan.key_columns,
            plan.key_is_proven_unique,
            row_budget,
            batch_size,
            cancel,
            |row, bin| {
                let key = match build_row_key(&row, &plan.key_indices, &bin) {
                    Ok(k) => k,
                    Err(e) => {
                        key_error = Some(e.to_string());
                        return Err(e);
                    }
                };
                if src_map.contains_key(&key) {
                    let msg = format!(
                        "Duplicate row identity detected in source table '{}'",
                        plan.source_table
                    );
                    key_error = Some(msg.clone());
                    return Err(DbError::QueryFailed(msg));
                }
                let seq = src_seq;
                src_seq += 1;
                src_map.insert(key, (seq, row, bin));
                total_rows_scanned = total_rows_scanned.saturating_add(1);
                if total_rows_scanned % 500 == 0 {
                    op.report_progress(
                        format!("reading source {}", plan.source_table),
                        total_rows_scanned,
                        None,
                        None,
                    );
                }
                Ok(())
            },
        )
        .await
        .or_else(|e| {
            if matches!(e, DbError::Cancelled) {
                Err(e)
            } else if key_error.is_some() {
                Ok((src_seq as u64, false))
            } else {
                Err(e)
            }
        })?;

        if let Some(err_msg) = key_error {
            table_summaries.push(TableCompareSummary {
                table_id: plan.table_id.clone(),
                source_table: plan.source_table.clone(),
                target_table: plan.target_table.clone(),
                key_columns: plan.key_columns.clone(),
                target_key_columns: plan.target_key_columns.clone(),
                key_kind: plan.key_kind.clone(),
                compared_columns: plan.compared_columns.clone(),
                target_columns: plan.target_columns.clone(),
                ignored_columns: plan.applied_ignored_columns.clone(),
                unmatched_ignored_columns: plan.unmatched_ignored_columns.clone(),
                source_rows_read: src_rows_read,
                target_rows_read: 0,
                source_truncated: src_truncated,
                target_truncated: false,
                sync_eligible: false,
                truncation_reason: None,
                sync_ineligible_reason: Some(err_msg.clone()),
                insert_count: 0,
                update_count: 0,
                delete_count: 0,
                unchanged_count: 0,
                rows: vec![],
                preview_rows_truncated: false,
                error: Some(err_msg.clone()),
            });
            cached_tables.push(CachedTableCompare {
                table_id: plan.table_id,
                source_table: plan.source_table,
                target_table: plan.target_table,
                key_indices: plan.key_indices,
                target_key_columns: plan.target_key_columns,
                target_columns: plan.target_columns,
                source_truncated: src_truncated,
                target_truncated: false,
                sync_eligible: false,
                truncation_reason: None,
                sync_ineligible_reason: Some(err_msg),
                all_diffs: vec![],
            });
            continue;
        }

        // 2. Stream target table in keyset batches up to `row_budget` and diff on the fly
        let mut seen_tgt_keys: HashSet<Vec<KeyPart>> = HashSet::new();
        let mut updates: Vec<(usize, RowDiffItem)> = Vec::new();
        let mut deletes: Vec<RowDiffItem> = Vec::new();
        let mut unchanged_count: u64 = 0;
        let mut tgt_key_error: Option<String> = None;

        let (tgt_rows_read, tgt_truncated) = stream_table_side(
            tgt_drv,
            &req.target_schema,
            &plan.target_table,
            &plan.target_columns,
            &plan.key_indices,
            &plan.target_key_columns,
            plan.key_is_proven_unique,
            row_budget,
            batch_size,
            cancel,
            |tgt_row, tgt_bin| {
                let key = match build_row_key(&tgt_row, &plan.key_indices, &tgt_bin) {
                    Ok(k) => k,
                    Err(e) => {
                        tgt_key_error = Some(e.to_string());
                        return Err(e);
                    }
                };
                if !seen_tgt_keys.insert(key.clone()) {
                    let msg = format!(
                        "Duplicate row identity detected in target table '{}'",
                        plan.target_table
                    );
                    tgt_key_error = Some(msg.clone());
                    return Err(DbError::QueryFailed(msg));
                }

                total_rows_scanned = total_rows_scanned.saturating_add(1);
                if total_rows_scanned % 500 == 0 {
                    op.report_progress(
                        format!("diffing {}", plan.target_table),
                        total_rows_scanned,
                        None,
                        None,
                    );
                }

                if let Some((seq, src_row, src_bin)) = src_map.remove(&key) {
                    let mut changed = Vec::new();
                    for c in 0..plan.compared_columns.len() {
                        if !cells_equal(
                            &src_row[c],
                            src_bin.contains(&c),
                            &tgt_row[c],
                            tgt_bin.contains(&c),
                        ) {
                            changed.push(c);
                        }
                    }
                    if changed.is_empty() {
                        unchanged_count = unchanged_count.saturating_add(1);
                    } else {
                        let key_values: Vec<Value> =
                            plan.key_indices.iter().map(|&i| src_row[i].clone()).collect();
                        let key_binary_indices: Vec<usize> = plan
                            .key_indices
                            .iter()
                            .enumerate()
                            .filter_map(|(pos, col_idx)| src_bin.contains(col_idx).then_some(pos))
                            .collect();
                        let mut src_bin_vec: Vec<usize> = src_bin.into_iter().collect();
                        src_bin_vec.sort_unstable();
                        let mut tgt_bin_vec: Vec<usize> = tgt_bin.into_iter().collect();
                        tgt_bin_vec.sort_unstable();
                        updates.push((
                            seq,
                            RowDiffItem {
                                id: String::new(),
                                kind: RowDiffKind::Update,
                                key_values,
                                key_binary_indices,
                                source_row: Some(src_row),
                                target_row: Some(tgt_row),
                                source_binary_cols: src_bin_vec,
                                target_binary_cols: tgt_bin_vec,
                                changed_columns: changed,
                            },
                        ));
                    }
                } else {
                    let key_values: Vec<Value> =
                        plan.key_indices.iter().map(|&i| tgt_row[i].clone()).collect();
                    let key_binary_indices: Vec<usize> = plan
                        .key_indices
                        .iter()
                        .enumerate()
                        .filter_map(|(pos, col_idx)| tgt_bin.contains(col_idx).then_some(pos))
                        .collect();
                    let mut tgt_bin_vec: Vec<usize> = tgt_bin.into_iter().collect();
                    tgt_bin_vec.sort_unstable();
                    let all_cols: Vec<usize> = (0..plan.compared_columns.len()).collect();
                    deletes.push(RowDiffItem {
                        id: format!("delete:{}", deletes.len()),
                        kind: RowDiffKind::Delete,
                        key_values,
                        key_binary_indices,
                        source_row: None,
                        target_row: Some(tgt_row),
                        source_binary_cols: vec![],
                        target_binary_cols: tgt_bin_vec,
                        changed_columns: all_cols,
                    });
                }
                Ok(())
            },
        )
        .await
        .or_else(|e| {
            if matches!(e, DbError::Cancelled) {
                Err(e)
            } else if tgt_key_error.is_some() {
                Ok((seen_tgt_keys.len() as u64, false))
            } else {
                Err(e)
            }
        })?;

        if let Some(err_msg) = tgt_key_error {
            table_summaries.push(TableCompareSummary {
                table_id: plan.table_id.clone(),
                source_table: plan.source_table.clone(),
                target_table: plan.target_table.clone(),
                key_columns: plan.key_columns.clone(),
                target_key_columns: plan.target_key_columns.clone(),
                key_kind: plan.key_kind.clone(),
                compared_columns: plan.compared_columns.clone(),
                target_columns: plan.target_columns.clone(),
                ignored_columns: plan.applied_ignored_columns.clone(),
                unmatched_ignored_columns: plan.unmatched_ignored_columns.clone(),
                source_rows_read: src_rows_read,
                target_rows_read: tgt_rows_read,
                source_truncated: src_truncated,
                target_truncated: tgt_truncated,
                sync_eligible: false,
                truncation_reason: None,
                sync_ineligible_reason: Some(err_msg.clone()),
                insert_count: 0,
                update_count: 0,
                delete_count: 0,
                unchanged_count: 0,
                rows: vec![],
                preview_rows_truncated: false,
                error: Some(err_msg.clone()),
            });
            cached_tables.push(CachedTableCompare {
                table_id: plan.table_id,
                source_table: plan.source_table,
                target_table: plan.target_table,
                key_indices: plan.key_indices,
                target_key_columns: plan.target_key_columns,
                target_columns: plan.target_columns,
                source_truncated: src_truncated,
                target_truncated: tgt_truncated,
                sync_eligible: false,
                truncation_reason: None,
                sync_ineligible_reason: Some(err_msg),
                all_diffs: vec![],
            });
            continue;
        }

        // Remaining unmatched source rows become Inserts (sorted in original source order).
        let mut remaining_src: Vec<(usize, Vec<Value>, HashSet<usize>)> =
            src_map.into_values().collect();
        remaining_src.sort_by_key(|(seq, _, _)| *seq);
        let mut inserts: Vec<RowDiffItem> = Vec::with_capacity(remaining_src.len());
        let all_cols: Vec<usize> = (0..plan.compared_columns.len()).collect();
        for (i, (_, src_row, src_bin)) in remaining_src.into_iter().enumerate() {
            let key_values: Vec<Value> =
                plan.key_indices.iter().map(|&idx| src_row[idx].clone()).collect();
            let key_binary_indices: Vec<usize> = plan
                .key_indices
                .iter()
                .enumerate()
                .filter_map(|(pos, col_idx)| src_bin.contains(col_idx).then_some(pos))
                .collect();
            let mut src_bin_vec: Vec<usize> = src_bin.into_iter().collect();
            src_bin_vec.sort_unstable();
            inserts.push(RowDiffItem {
                id: format!("insert:{i}"),
                kind: RowDiffKind::Insert,
                key_values,
                key_binary_indices,
                source_row: Some(src_row),
                target_row: None,
                source_binary_cols: src_bin_vec,
                target_binary_cols: vec![],
                changed_columns: all_cols.clone(),
            });
        }

        updates.sort_by_key(|(seq, _)| *seq);
        let updates_vec: Vec<RowDiffItem> = updates
            .into_iter()
            .enumerate()
            .map(|(i, (_, mut item))| {
                item.id = format!("update:{i}");
                item
            })
            .collect();

        let insert_count = inserts.len();
        let update_count = updates_vec.len();
        let delete_count = deletes.len();

        let mut all_diffs = Vec::with_capacity(insert_count + update_count + delete_count);
        all_diffs.extend(inserts);
        all_diffs.extend(updates_vec);
        all_diffs.extend(deletes);

        // HARD TRUNCATION FUSE INVARIANT:
        // If EITHER source OR target reached `row_budget` truncation, sync_eligible MUST be false!
        let is_truncated = src_truncated || tgt_truncated;
        let truncation_reason = if is_truncated {
            let side = match (src_truncated, tgt_truncated) {
                (true, true) => "both source and target",
                (true, false) => "source",
                (false, true) => "target",
                _ => unreachable!(),
            };
            Some(format!(
                "Table '{}' ({side}) exceeded row budget ({row_budget} rows); sync SQL generation and writes are refused to prevent accidental data loss",
                plan.source_table
            ))
        } else {
            None
        };

        let sync_ineligible_reason = if is_truncated {
            truncation_reason.clone()
        } else if !plan.key_is_proven_unique {
            Some(format!(
                "Table '{}' matching key ({}) is not a complete primary key or non-partial NOT NULL unique index; comparison is read-only",
                plan.source_table,
                plan.key_columns.join(", ")
            ))
        } else {
            None
        };
        let sync_eligible = !is_truncated && plan.key_is_proven_unique;

        let preview_rows_truncated = all_diffs.len() > max_preview;
        let preview_rows: Vec<RowDiffItem> = all_diffs.iter().take(max_preview).cloned().collect();

        table_summaries.push(TableCompareSummary {
            table_id: plan.table_id.clone(),
            source_table: plan.source_table.clone(),
            target_table: plan.target_table.clone(),
            key_columns: plan.key_columns,
            target_key_columns: plan.target_key_columns.clone(),
            key_kind: plan.key_kind,
            compared_columns: plan.compared_columns,
            target_columns: plan.target_columns.clone(),
            ignored_columns: plan.applied_ignored_columns,
            unmatched_ignored_columns: plan.unmatched_ignored_columns,
            source_rows_read: src_rows_read,
            target_rows_read: tgt_rows_read,
            source_truncated: src_truncated,
            target_truncated: tgt_truncated,
            sync_eligible,
            truncation_reason: truncation_reason.clone(),
            sync_ineligible_reason: sync_ineligible_reason.clone(),
            insert_count,
            update_count,
            delete_count,
            unchanged_count,
            rows: preview_rows,
            preview_rows_truncated,
            error: None,
        });

        cached_tables.push(CachedTableCompare {
            table_id: plan.table_id,
            source_table: plan.source_table,
            target_table: plan.target_table,
            key_indices: plan.key_indices,
            target_key_columns: plan.target_key_columns,
            target_columns: plan.target_columns,
            source_truncated: src_truncated,
            target_truncated: tgt_truncated,
            sync_eligible,
            truncation_reason,
            sync_ineligible_reason,
            all_diffs,
        });
    }

    let unmatched_global: Vec<String> = clean_global_ignored
        .into_iter()
        .filter(|g| !global_matched_anywhere.contains(g))
        .collect();

    let total_inserts: usize = table_summaries.iter().map(|t| t.insert_count).sum();
    let total_updates: usize = table_summaries.iter().map(|t| t.update_count).sum();
    let total_deletes: usize = table_summaries.iter().map(|t| t.delete_count).sum();
    let any_truncated = table_summaries
        .iter()
        .any(|t| t.source_truncated || t.target_truncated);

    let now = Instant::now();
    let store = global_store();
    let compare_id = store.insert(CachedCompare {
        owner_id,
        source_conn_id: req.source_conn_id.clone(),
        target_conn_id: req.target_conn_id.clone(),
        target_schema: req.target_schema.clone(),
        target_dialect: tgt_drv.db_type(),
        tables: cached_tables,
        created_at: now,
        expires_at: now + store.ttl,
    });

    Ok((
        BatchCompareResult {
            compare_id,
            operation_id: op_id.to_string(),
            source_conn_id: req.source_conn_id.clone(),
            source_schema: req.source_schema.clone(),
            source_dialect: src_drv.db_type(),
            target_conn_id: req.target_conn_id.clone(),
            target_schema: req.target_schema.clone(),
            target_dialect: tgt_drv.db_type(),
            row_budget,
            tables: table_summaries,
            unmatched_ignored_columns: unmatched_global,
            total_inserts,
            total_updates,
            total_deletes,
            any_truncated,
            duration_ms: started.elapsed().as_millis() as u64,
        },
        total_rows_scanned,
    ))
}

// ── SQL generation with unconditional truncation fuse ────────────────────────

struct BuiltSyncBatch {
    statements: Vec<String>,
    insert_count: usize,
    update_count: usize,
    delete_count: usize,
    selected_tables: Vec<String>,
}

fn build_sync_batch(
    cached: &CachedCompare,
    selection: Option<&DataCompareSyncSelection>,
) -> Result<BuiltSyncBatch, DbError> {
    let explicit_tables = selection
        .map(|s| s.tables.as_slice())
        .filter(|t| !t.is_empty());

    // Resolve which tables are being synced.
    let resolved_selections: Vec<(&CachedTableCompare, Option<TableSyncSelection>)> =
        if let Some(sel_tables) = explicit_tables {
            let mut out = Vec::with_capacity(sel_tables.len());
            for ts in sel_tables {
                let table = cached
                    .tables
                    .iter()
                    .find(|t| t.table_id == ts.table_id || t.source_table == ts.table_id)
                    .ok_or_else(|| {
                        DbError::NotFound(format!(
                            "table '{}' not found in compare session",
                            ts.table_id
                        ))
                    })?;
                out.push((table, Some(ts.clone())));
            }
            out
        } else {
            cached.tables.iter().map(|t| (t, None)).collect()
        };

    // HARD TRUNCATION FUSE CHECK FIRST — NEVER generate a single line of SQL if any selected
    // table is truncated (even if include_deletes == false or no rows selected)!
    for (tbl, _) in &resolved_selections {
        if tbl.source_truncated || tbl.target_truncated {
            let reason = tbl.truncation_reason.clone().unwrap_or_else(|| {
                format!(
                    "table '{}' is truncated (source_truncated={}, target_truncated={})",
                    tbl.source_table, tbl.source_truncated, tbl.target_truncated
                )
            });
            return Err(DbError::SyncRefusedTruncated(reason));
        }
    }

    let db = cached.target_dialect;
    let schema_opt = (!cached.target_schema.trim().is_empty()).then_some(cached.target_schema.as_str());
    let mut statements = Vec::new();
    let mut insert_count = 0usize;
    let mut update_count = 0usize;
    let mut delete_count = 0usize;
    let mut selected_tables = Vec::new();

    for (tbl, sel_opt) in resolved_selections {
        if !tbl.sync_eligible {
            let has_explicit_pick = sel_opt.is_some();
            if has_explicit_pick || !tbl.all_diffs.is_empty() {
                return Err(DbError::Unsupported(
                    tbl.sync_ineligible_reason.clone().unwrap_or_else(|| {
                        format!(
                            "Table '{}' is not eligible for synchronization (read-only comparison)",
                            tbl.source_table
                        )
                    }),
                ));
            }
            continue;
        }

        let (row_id_filter, inc_ins, inc_upd, inc_del) = match sel_opt {
            Some(ref s) => (
                s.row_ids
                    .as_ref()
                    .map(|ids| ids.iter().map(String::as_str).collect::<HashSet<_>>()),
                s.include_inserts,
                s.include_updates,
                s.include_deletes,
            ),
            None => (None, true, true, true),
        };

        let table_ref = qualified_table(db, true, schema_opt, &tbl.target_table);
        let key_idx_set: HashSet<usize> = tbl.key_indices.iter().copied().collect();
        let mut table_had_stmt = false;

        for diff in &tbl.all_diffs {
            if let Some(ref allowed) = row_id_filter {
                if !allowed.contains(diff.id.as_str()) {
                    continue;
                }
            }
            match diff.kind {
                RowDiffKind::Insert => {
                    if !inc_ins {
                        continue;
                    }
                    let Some(ref src_row) = diff.source_row else {
                        continue;
                    };
                    let src_bin: HashSet<usize> = diff.source_binary_cols.iter().copied().collect();
                    let cols_sql = tbl
                        .target_columns
                        .iter()
                        .map(|c| quote_ident(db, c))
                        .collect::<Vec<_>>()
                        .join(", ");
                    let vals_sql = src_row
                        .iter()
                        .enumerate()
                        .map(|(c, v)| sql_value(db, v, src_bin.contains(&c)))
                        .collect::<Result<Vec<_>, _>>()?
                        .join(", ");
                    statements.push(format!("INSERT INTO {table_ref} ({cols_sql}) VALUES ({vals_sql});"));
                    insert_count += 1;
                    table_had_stmt = true;
                }
                RowDiffKind::Update => {
                    if !inc_upd {
                        continue;
                    }
                    let Some(ref src_row) = diff.source_row else {
                        continue;
                    };
                    let src_bin: HashSet<usize> = diff.source_binary_cols.iter().copied().collect();
                    let changed_set: HashSet<usize> = diff.changed_columns.iter().copied().collect();
                    let mut set_parts = Vec::new();
                    for (c, col_name) in tbl.target_columns.iter().enumerate() {
                        if key_idx_set.contains(&c) {
                            continue;
                        }
                        if !changed_set.is_empty() && !changed_set.contains(&c) {
                            continue;
                        }
                        let lit = sql_value(db, &src_row[c], src_bin.contains(&c))?;
                        set_parts.push(format!("{} = {lit}", quote_ident(db, col_name)));
                    }
                    if set_parts.is_empty() {
                        continue;
                    }
                    let where_sql = build_where_key_sql(db, tbl, src_row, &src_bin)?;
                    statements.push(format!(
                        "UPDATE {table_ref} SET {} WHERE {where_sql};",
                        set_parts.join(", ")
                    ));
                    update_count += 1;
                    table_had_stmt = true;
                }
                RowDiffKind::Delete => {
                    if !inc_del {
                        continue;
                    }
                    let Some(ref tgt_row) = diff.target_row else {
                        continue;
                    };
                    let tgt_bin: HashSet<usize> = diff.target_binary_cols.iter().copied().collect();
                    let where_sql = build_where_key_sql(db, tbl, tgt_row, &tgt_bin)?;
                    statements.push(format!("DELETE FROM {table_ref} WHERE {where_sql};"));
                    delete_count += 1;
                    table_had_stmt = true;
                }
            }
        }

        if table_had_stmt {
            selected_tables.push(tbl.table_id.clone());
        }
    }

    Ok(BuiltSyncBatch {
        statements,
        insert_count,
        update_count,
        delete_count,
        selected_tables,
    })
}

fn build_where_key_sql(
    db: DatabaseType,
    tbl: &CachedTableCompare,
    row: &[Value],
    bin_cols: &HashSet<usize>,
) -> Result<String, DbError> {
    let mut parts = Vec::with_capacity(tbl.key_indices.len());
    for (pos, &col_idx) in tbl.key_indices.iter().enumerate() {
        let tgt_col = &tbl.target_key_columns[pos];
        let val = &row[col_idx];
        if val.is_null() {
            return Err(DbError::QueryFailed(format!(
                "Refusing to emit sync WHERE clause with NULL key column '{tgt_col}'"
            )));
        }
        let lit = sql_value(db, val, bin_cols.contains(&col_idx))?;
        parts.push(format!("{} = {lit}", quote_ident(db, tgt_col)));
    }
    Ok(parts.join(" AND "))
}

// ── Core RPC 2: Preview / Export Sync SQL (read-only, never writes DB) ───────

pub async fn build_data_compare_sync_sql_core(
    mgr: &ConnManager,
    owner_id: Option<i64>,
    is_admin: bool,
    compare_id: &str,
    selection: Option<DataCompareSyncSelection>,
) -> Result<DataCompareSyncSqlResult, DbError> {
    let store = global_store();
    let cached = store.get(compare_id, owner_id, is_admin)?;

    // Ensure the bound connections are still live (prevents stale handle reuse after disconnect).
    if mgr.get(&cached.target_conn_id).await.is_none() {
        store.remove(compare_id);
        return Err(DbError::NotFound(cached.target_conn_id));
    }

    let built = build_sync_batch(&cached, selection.as_ref())?;
    let sql = built.statements.join("\n");
    Ok(DataCompareSyncSqlResult {
        compare_id: compare_id.to_string(),
        target_conn_id: cached.target_conn_id,
        target_schema: cached.target_schema,
        statements: built.statements,
        sql,
        insert_count: built.insert_count,
        update_count: built.update_count,
        delete_count: built.delete_count,
        selected_tables: built.selected_tables,
    })
}

// ── Core RPC 3: Apply Sync in Transaction (WU-02 Read-Only Gate + Truncation Fuse) ─

pub async fn apply_data_compare_sync_core(
    mgr: &ConnManager,
    owner_id: Option<i64>,
    is_admin: bool,
    compare_id: &str,
    selection: Option<DataCompareSyncSelection>,
    operation_id: Option<String>,
    history_dir: Option<PathBuf>,
    sink: Option<Arc<dyn EventSink>>,
) -> Result<DataCompareSyncApplyResult, DbError> {
    let started = Instant::now();
    let store = global_store();
    let cached = store.get(compare_id, owner_id, is_admin)?;

    // 1. WU-02 Read-Only Gate (command-level + GuardedDriver structural enforcement).
    mgr.assert_write_allowed(
        &cached.target_conn_id,
        "apply data compare sync",
        Some(&cached.target_schema),
    )
    .await?;

    let target_drv = mgr.get(&cached.target_conn_id).await.ok_or_else(|| {
        store.remove(compare_id);
        DbError::NotFound(cached.target_conn_id.clone())
    })?;

    if !target_drv.capabilities().writable {
        return Err(DbError::Unsupported("read-only engine".into()));
    }
    if matches!(
        target_drv.db_type(),
        DatabaseType::Redis | DatabaseType::Mongodb | DatabaseType::Elasticsearch
    ) {
        return Err(DbError::Unsupported(
            "Transactional data compare sync is not supported for this engine".into(),
        ));
    }

    // 2. Build statements from server-side cached diff (enforces hard truncation fuse!).
    let built = build_sync_batch(&cached, selection.as_ref())?;
    let stmt_count = built.statements.len();

    // 3. Register cancellable task in WU-13 OperationRegistry.
    let op = mgr.operations.register(RegisterOperation {
        operation_id,
        kind: TaskKind::Compare,
        title: format!("Data Compare Sync ({stmt_count} statement(s))"),
        conn_id: Some(cached.target_conn_id.clone()),
        owner_id,
        history_dir,
        sink,
    })?;
    let op_id = op.operation_id().to_string();
    let cancel = op.token();

    if stmt_count == 0 {
        op.complete(0, Some(0), None, None, None, None);
        return Ok(DataCompareSyncApplyResult {
            compare_id: compare_id.to_string(),
            operation_id: op_id,
            target_conn_id: cached.target_conn_id,
            target_schema: cached.target_schema,
            executed_statements: 0,
            affected_rows: 0,
            insert_count: 0,
            update_count: 0,
            delete_count: 0,
            selected_tables: built.selected_tables,
            duration_ms: started.elapsed().as_millis() as u64,
        });
    }

    op.report_phase("applying", 0, Some(stmt_count as u64), None);

    // Pre-validate every statement as pure DML (INSERT/UPDATE/DELETE only — never DDL/TCL).
    let target_db = target_drv.db_type();
    let validated: Vec<String> = match built
        .statements
        .iter()
        .map(|s| batch_statement(target_db, s))
        .collect::<Result<Vec<_>, _>>()
    {
        Ok(v) => v,
        Err(e) => {
            op.fail(Some("failed".into()), 0, Some(stmt_count as u64), e.to_string());
            return Err(e);
        }
    };

    // Execute inside one atomic transaction via `exec_statement_batch`, observing `cancel`.
    let cancel_for_iter = cancel.clone();
    let batch_iter = validated.into_iter().map(move |stmt| {
        if cancel_for_iter.is_cancelled() {
            Err(DbError::Cancelled)
        } else {
            Ok(stmt)
        }
    });

    match target_drv.exec_statement_batch(Box::new(batch_iter)).await {
        Ok(affected_rows) => {
            op.complete(
                affected_rows,
                Some(stmt_count as u64),
                None,
                None,
                None,
                None,
            );
            Ok(DataCompareSyncApplyResult {
                compare_id: compare_id.to_string(),
                operation_id: op_id,
                target_conn_id: cached.target_conn_id,
                target_schema: cached.target_schema,
                executed_statements: stmt_count,
                affected_rows,
                insert_count: built.insert_count,
                update_count: built.update_count,
                delete_count: built.delete_count,
                selected_tables: built.selected_tables,
                duration_ms: started.elapsed().as_millis() as u64,
            })
        }
        Err(DbError::Cancelled) => {
            op.cancel_and_finish(Some("cancelled".into()), 0, Some(stmt_count as u64));
            Err(DbError::Cancelled)
        }
        Err(err) => {
            op.fail(
                Some("failed".into()),
                0,
                Some(stmt_count as u64),
                err.to_string(),
            );
            Err(err)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::driver::{connect, ConnectArgs};

    fn mem_sqlite_args() -> ConnectArgs {
        ConnectArgs {
            db_type: DatabaseType::Sqlite,
            host: ":memory:".into(),
            port: 0,
            user: String::new(),
            ..Default::default()
        }
    }

    async fn setup_pair() -> (ConnManager, String, String) {
        let mgr = ConnManager::default();
        let src = connect(&mem_sqlite_args()).await.unwrap();
        let tgt = connect(&mem_sqlite_args()).await.unwrap();
        mgr.insert("src-test".into(), Arc::from(src)).await;
        mgr.insert("tgt-test".into(), Arc::from(tgt)).await;
        (mgr, "src-test".into(), "tgt-test".into())
    }

    #[tokio::test]
    async fn ignored_columns_excluded_from_diff_and_unmatched_reported() {
        let (mgr, src, tgt) = setup_pair().await;
        for cid in [&src, &tgt] {
            mgr.query(
                cid,
                "CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT, updated_at TEXT, note TEXT)",
                0, None, None, None,
            ).await.unwrap();
        }
        mgr.query(&src, "INSERT INTO users VALUES (1, 'Alice', '2026-01-01', 's1'), (2, 'Bob', '2026-01-02', 's2')", 0, None, None, None).await.unwrap();
        mgr.query(&tgt, "INSERT INTO users VALUES (1, 'Alice', '2026-12-12', 't1'), (2, 'Bobby', '2026-12-12', 't2')", 0, None, None, None).await.unwrap();

        let res = run_batch_compare_core(
            &mgr,
            None,
            BatchCompareRequest {
                source_conn_id: src,
                source_schema: "main".into(),
                target_conn_id: tgt,
                target_schema: "main".into(),
                tables: vec![BatchCompareTableSpec {
                    source_table: "users".into(),
                    ignored_columns: vec!["note".into(), "missing_per_table_col".into()],
                    ..Default::default()
                }],
                ignored_columns: vec!["updated_at".into(), "ghost_global_col".into()],
                ..Default::default()
            },
            None,
            None,
            None,
        ).await.expect("compare with ignored cols should succeed");

        assert_eq!(res.tables.len(), 1);
        let tbl = &res.tables[0];
        assert!(tbl.sync_eligible);
        assert_eq!(tbl.insert_count, 0);
        assert_eq!(tbl.delete_count, 0);
        assert_eq!(tbl.update_count, 1);
        assert_eq!(tbl.unchanged_count, 1);
        assert!(tbl.unmatched_ignored_columns.contains(&"ghost_global_col".to_string()));
        assert!(tbl.unmatched_ignored_columns.contains(&"missing_per_table_col".to_string()));
        assert!(res.unmatched_ignored_columns.contains(&"ghost_global_col".to_string()));

        let sql_res = build_data_compare_sync_sql_core(&mgr, None, true, &res.compare_id, None)
            .await
            .expect("build sync sql");
        assert_eq!(sql_res.statements.len(), 1);
        assert!(sql_res.sql.contains("\"name\" = 'Bob'"));
        assert!(!sql_res.sql.contains("updated_at"));
        assert!(!sql_res.sql.contains("note"));
    }

    #[tokio::test]
    async fn binary_cell_never_confused_with_hex_text_literal() {
        let (mgr, src, tgt) = setup_pair().await;
        for cid in [&src, &tgt] {
            mgr.query(
                cid,
                "CREATE TABLE payloads (id INTEGER PRIMARY KEY, raw_val BLOB, txt_val TEXT)",
                0, None, None, None,
            ).await.unwrap();
        }
        mgr.query(&src, "INSERT INTO payloads VALUES (1, X'deadbeef', '0xdeadbeef')", 0, None, None, None).await.unwrap();
        mgr.query(&tgt, "INSERT INTO payloads VALUES (1, '0xdeadbeef', X'deadbeef')", 0, None, None, None).await.unwrap();

        let res = run_batch_compare_core(
            &mgr,
            None,
            BatchCompareRequest {
                source_conn_id: src.clone(),
                source_schema: "main".into(),
                target_conn_id: tgt.clone(),
                target_schema: "main".into(),
                tables: vec![BatchCompareTableSpec {
                    source_table: "payloads".into(),
                    ..Default::default()
                }],
                ..Default::default()
            },
            None,
            None,
            None,
        ).await.expect("binary vs text compare");

        let tbl = &res.tables[0];
        assert_eq!(tbl.update_count, 1, "BLOB 0xdeadbeef MUST differ from TEXT '0xdeadbeef'");
        assert_eq!(tbl.rows[0].changed_columns, vec![1, 2]);
        assert!(tbl.rows[0].source_binary_cols.contains(&1));
        assert!(!tbl.rows[0].source_binary_cols.contains(&2));
        assert!(!tbl.rows[0].target_binary_cols.contains(&1));
        assert!(tbl.rows[0].target_binary_cols.contains(&2));

        let sql_res = build_data_compare_sync_sql_core(&mgr, None, true, &res.compare_id, None)
            .await
            .expect("build binary sync sql");
        assert!(sql_res.sql.contains("X'deadbeef'") || sql_res.sql.contains("X'DEADBEEF'"));
        assert!(sql_res.sql.contains("'0xdeadbeef'"));

        apply_data_compare_sync_core(&mgr, None, true, &res.compare_id, None, None, None, None)
            .await
            .expect("apply binary sync");

        let res2 = run_batch_compare_core(
            &mgr,
            None,
            BatchCompareRequest {
                source_conn_id: src,
                source_schema: "main".into(),
                target_conn_id: tgt,
                target_schema: "main".into(),
                tables: vec![BatchCompareTableSpec {
                    source_table: "payloads".into(),
                    ..Default::default()
                }],
                ..Default::default()
            },
            None,
            None,
            None,
        ).await.unwrap();
        assert_eq!(res2.total_inserts + res2.total_updates + res2.total_deletes, 0);
    }

    #[tokio::test]
    async fn truncation_fuse_refuses_sync_sql_and_apply_with_sync_refused_truncated() {
        let (mgr, src, tgt) = setup_pair().await;
        for cid in [&src, &tgt] {
            mgr.query(cid, "CREATE TABLE big_t (id INTEGER PRIMARY KEY, val TEXT)", 0, None, None, None).await.unwrap();
        }
        let mut src_stmts = Vec::new();
        for i in 1..=30 {
            src_stmts.push(format!("INSERT INTO big_t VALUES ({i}, 's{i}')"));
        }
        mgr.get(&src).await.unwrap().exec_batch(&src_stmts).await.unwrap();
        mgr.query(&tgt, "INSERT INTO big_t VALUES (1, 'different'), (999, 'target-only')", 0, None, None, None).await.unwrap();

        let res = run_batch_compare_core(
            &mgr,
            None,
            BatchCompareRequest {
                source_conn_id: src,
                source_schema: "main".into(),
                target_conn_id: tgt.clone(),
                target_schema: "main".into(),
                tables: vec![BatchCompareTableSpec {
                    source_table: "big_t".into(),
                    ..Default::default()
                }],
                row_budget: Some(10),
                batch_size: Some(5),
                ..Default::default()
            },
            None,
            None,
            None,
        ).await.expect("truncated compare should return summary");

        assert!(res.any_truncated);
        let tbl = &res.tables[0];
        assert!(tbl.source_truncated);
        assert!(!tbl.sync_eligible, "truncated table MUST have sync_eligible = false");
        assert!(tbl.truncation_reason.is_some());

        let sel = DataCompareSyncSelection {
            tables: vec![TableSyncSelection {
                table_id: tbl.table_id.clone(),
                row_ids: None,
                include_inserts: true,
                include_updates: true,
                include_deletes: false,
            }],
        };
        let build_err = build_data_compare_sync_sql_core(&mgr, None, true, &res.compare_id, Some(sel.clone()))
            .await
            .expect_err("build_sync_sql on truncated table MUST fail");
        assert!(matches!(build_err, DbError::SyncRefusedTruncated(_)), "got {build_err:?}");

        let apply_err = apply_data_compare_sync_core(&mgr, None, true, &res.compare_id, Some(sel), None, None, None)
            .await
            .expect_err("apply_sync on truncated table MUST fail");
        assert!(matches!(apply_err, DbError::SyncRefusedTruncated(_)), "got {apply_err:?}");

        let check = mgr.query(&tgt, "SELECT id, val FROM big_t ORDER BY id", 10, None, None, None).await.unwrap();
        assert_eq!(check.rows.len(), 2);
        assert_eq!(check.rows[0][1], serde_json::json!("different"));
        assert_eq!(check.rows[1][0], serde_json::json!(999));
    }

    #[tokio::test]
    async fn structured_unique_index_accepts_non_null_non_partial_and_rejects_partial_or_nullable() {
        let (mgr, src, tgt) = setup_pair().await;
        for cid in [&src, &tgt] {
            mgr.query(cid, "CREATE TABLE t_uq_ok (code TEXT NOT NULL, val TEXT)", 0, None, None, None).await.unwrap();
            mgr.query(cid, "CREATE UNIQUE INDEX uq_ok_code ON t_uq_ok (code)", 0, None, None, None).await.unwrap();
            mgr.query(cid, "CREATE TABLE t_uq_partial (code TEXT NOT NULL, active INTEGER, val TEXT)", 0, None, None, None).await.unwrap();
            mgr.query(cid, "CREATE UNIQUE INDEX uq_partial_code ON t_uq_partial (code) WHERE active = 1", 0, None, None, None).await.unwrap();
            mgr.query(cid, "CREATE TABLE t_uq_nullable (code TEXT, val TEXT)", 0, None, None, None).await.unwrap();
            mgr.query(cid, "CREATE UNIQUE INDEX uq_nullable_code ON t_uq_nullable (code)", 0, None, None, None).await.unwrap();
        }
        mgr.query(&src, "INSERT INTO t_uq_ok VALUES ('A', 'new')", 0, None, None, None).await.unwrap();
        mgr.query(&tgt, "INSERT INTO t_uq_ok VALUES ('A', 'old')", 0, None, None, None).await.unwrap();
        mgr.query(&src, "INSERT INTO t_uq_partial VALUES ('A', 1, 'new')", 0, None, None, None).await.unwrap();
        mgr.query(&tgt, "INSERT INTO t_uq_partial VALUES ('A', 1, 'old')", 0, None, None, None).await.unwrap();
        mgr.query(&src, "INSERT INTO t_uq_nullable VALUES ('A', 'new')", 0, None, None, None).await.unwrap();
        mgr.query(&tgt, "INSERT INTO t_uq_nullable VALUES ('A', 'old')", 0, None, None, None).await.unwrap();

        let res = run_batch_compare_core(
            &mgr,
            None,
            BatchCompareRequest {
                source_conn_id: src,
                source_schema: "main".into(),
                target_conn_id: tgt,
                target_schema: "main".into(),
                tables: vec![
                    BatchCompareTableSpec { source_table: "t_uq_ok".into(), key_columns: Some(vec!["code".into()]), ..Default::default() },
                    BatchCompareTableSpec { source_table: "t_uq_partial".into(), key_columns: Some(vec!["code".into()]), ..Default::default() },
                    BatchCompareTableSpec { source_table: "t_uq_nullable".into(), key_columns: Some(vec!["code".into()]), ..Default::default() },
                ],
                ..Default::default()
            },
            None,
            None,
            None,
        ).await.expect("unique index classification compare");

        assert!(res.tables[0].sync_eligible, "non-partial NOT NULL unique index must be sync_eligible");
        assert_eq!(res.tables[0].key_kind, "unique_index");
        assert!(!res.tables[1].sync_eligible, "partial unique index must NOT be sync_eligible");
        assert!(!res.tables[2].sync_eligible, "nullable unique index must NOT be sync_eligible");
    }

    #[tokio::test]
    async fn field_mapping_pairs_renamed_columns_and_generates_mapped_sync_sql() {
        let (mgr, src, tgt) = setup_pair().await;
        mgr.query(&src, "CREATE TABLE src_users (id INTEGER PRIMARY KEY, full_name TEXT)", 0, None, None, None).await.unwrap();
        mgr.query(&tgt, "CREATE TABLE dst_users (id INTEGER PRIMARY KEY, display_name TEXT)", 0, None, None, None).await.unwrap();
        mgr.query(&src, "INSERT INTO src_users VALUES (1, 'Ada Lovelace'), (2, 'Grace Hopper')", 0, None, None, None).await.unwrap();
        mgr.query(&tgt, "INSERT INTO dst_users VALUES (1, 'Ada')", 0, None, None, None).await.unwrap();

        let mut mappings = BTreeMap::new();
        mappings.insert("full_name".to_string(), "display_name".to_string());

        let res = run_batch_compare_core(
            &mgr,
            None,
            BatchCompareRequest {
                source_conn_id: src,
                source_schema: "main".into(),
                target_conn_id: tgt.clone(),
                target_schema: "main".into(),
                tables: vec![BatchCompareTableSpec {
                    source_table: "src_users".into(),
                    target_table: Some("dst_users".into()),
                    column_mappings: mappings,
                    ..Default::default()
                }],
                ..Default::default()
            },
            None,
            None,
            None,
        ).await.expect("mapped compare");

        let tbl = &res.tables[0];
        assert!(tbl.sync_eligible);
        assert_eq!(tbl.insert_count, 1);
        assert_eq!(tbl.update_count, 1);

        let sql_res = build_data_compare_sync_sql_core(&mgr, None, true, &res.compare_id, None)
            .await
            .expect("mapped sync sql");
        assert!(sql_res.sql.contains("\"display_name\" = 'Ada Lovelace'"));
        assert!(sql_res.sql.contains("INSERT INTO \"main\".\"dst_users\" (\"id\", \"display_name\") VALUES (2, 'Grace Hopper');"));

        apply_data_compare_sync_core(&mgr, None, true, &res.compare_id, None, None, None, None)
            .await
            .expect("apply mapped sync");

        let rows = mgr.query(&tgt, "SELECT id, display_name FROM dst_users ORDER BY id", 10, None, None, None).await.unwrap();
        assert_eq!(rows.rows.len(), 2);
        assert_eq!(rows.rows[0][1], serde_json::json!("Ada Lovelace"));
        assert_eq!(rows.rows[1][1], serde_json::json!("Grace Hopper"));
    }
}
