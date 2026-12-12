//! Pure cross-connection Schema Diff engine, topological dependency sorter,
//! target fingerprint calculator, sync/rollback DDL generator, and destructive impact analyzer (`WU-11`).
//!
//! Hard invariants:
//! - Topological creation order: sequences -> referenced parent tables -> child tables -> FKs ->
//!   constraints -> indexes -> views (base before dependent) -> functions -> triggers.
//! - Deletion order is strict reverse: triggers -> functions -> views -> indexes -> constraints ->
//!   FKs -> child tables -> parent tables -> sequences.
//! - Self-referencing foreign keys (`A -> A`) are explicitly ALLOWED.
//! - Mutual/multi-table cyclic foreign keys (`A <-> B` / `A -> B -> C -> A`) return an explicit error.
//! - Irreversible destructive changes (`DROP TABLE`, `DROP COLUMN`, type narrowing, etc.) are
//!   explicitly recorded in `missing_rollback_objects` and `impact_report`.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt::Write as _;

use regex::Regex;
use ring::digest::{digest, SHA256};
use serde::{Deserialize, Serialize};

use crate::db::capabilities::capabilities_for;
use crate::db::driver::{ColumnDef, ConstraintDef, ForeignKeyDef, IndexDef, TableStructure};
use crate::db::sql::dialect_profile::profile_for_database_type;
use crate::db::sql::identifiers::{qualified_table, quote_ident, quote_literal, unquote_ident};
use crate::db::{DatabaseType, DbError};

fn default_true() -> bool {
    true
}

/// Options controlling Schema Diff comparison & filtering.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SchemaDiffOptions {
    #[serde(default)]
    pub table_filter_regex: Option<String>,
    /// Explicit source-name -> target-name table alias/rename mappings.
    #[serde(default)]
    pub table_mappings: BTreeMap<String, String>,
    #[serde(default = "default_true")]
    pub ignore_comments: bool,
    #[serde(default = "default_true")]
    pub ignore_auto_increment: bool,
    #[serde(default)]
    pub ignore_column_order: bool,
    #[serde(default)]
    pub ignore_case: bool,
    #[serde(default = "default_true")]
    pub include_views: bool,
    #[serde(default = "default_true")]
    pub include_triggers: bool,
    #[serde(default = "default_true")]
    pub include_sequences: bool,
    #[serde(default = "default_true")]
    pub include_functions: bool,
    #[serde(default)]
    pub swap_direction: bool,
}

impl Default for SchemaDiffOptions {
    fn default() -> Self {
        Self {
            table_filter_regex: None,
            table_mappings: BTreeMap::new(),
            ignore_comments: true,
            ignore_auto_increment: true,
            ignore_column_order: false,
            ignore_case: false,
            include_views: true,
            include_triggers: true,
            include_sequences: true,
            include_functions: true,
            swap_direction: false,
        }
    }
}

/// Pure introspected table model for schema diffing.
#[derive(Debug, Clone, Default)]
pub struct TableModel {
    pub name: String,
    pub structure: TableStructure,
    /// Native or reconstructed CREATE TABLE statement (table definition only).
    pub ddl: String,
    /// Optional per-trigger CREATE TRIGGER DDL keyed by trigger name.
    pub trigger_ddls: BTreeMap<String, String>,
    /// Optional per-index CREATE INDEX DDL keyed by index name.
    pub index_ddls: BTreeMap<String, String>,
}

/// Pure introspected view model.
#[derive(Debug, Clone, Default)]
pub struct ViewModel {
    pub name: String,
    pub ddl: String,
}

/// Pure introspected sequence model.
#[derive(Debug, Clone, Default)]
pub struct SequenceModel {
    pub name: String,
    pub detail: Option<String>,
    pub ddl: String,
}

/// Pure introspected function/procedure model.
#[derive(Debug, Clone, Default)]
pub struct RoutineModel {
    pub name: String,
    /// "function" | "procedure"
    pub kind: String,
    pub ddl: String,
}

/// Pure in-memory snapshot of one schema from a connection.
#[derive(Debug, Clone)]
pub struct SchemaModel {
    pub dialect: DatabaseType,
    pub schema_name: String,
    pub tables: BTreeMap<String, TableModel>,
    pub views: BTreeMap<String, ViewModel>,
    pub sequences: BTreeMap<String, SequenceModel>,
    pub functions: BTreeMap<String, RoutineModel>,
}

impl SchemaModel {
    pub fn new(dialect: DatabaseType, schema_name: impl Into<String>) -> Self {
        Self {
            dialect,
            schema_name: schema_name.into(),
            tables: BTreeMap::new(),
            views: BTreeMap::new(),
            sequences: BTreeMap::new(),
            functions: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiffObjectKind {
    Sequence,
    Table,
    ForeignKey,
    Constraint,
    Index,
    View,
    Function,
    Trigger,
}

impl DiffObjectKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Sequence => "sequence",
            Self::Table => "table",
            Self::ForeignKey => "foreign_key",
            Self::Constraint => "constraint",
            Self::Index => "index",
            Self::View => "view",
            Self::Function => "function",
            Self::Trigger => "trigger",
        }
    }

    fn create_rank(self) -> u8 {
        match self {
            Self::Sequence => 0,
            Self::Table => 1,
            Self::ForeignKey => 2,
            Self::Constraint => 3,
            Self::Index => 4,
            Self::View => 5,
            Self::Function => 6,
            Self::Trigger => 7,
        }
    }

    fn drop_rank(self) -> u8 {
        7 - self.create_rank()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DiffChangeKind {
    Added,
    Removed,
    Modified,
}

impl DiffChangeKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Added => "added",
            Self::Removed => "removed",
            Self::Modified => "modified",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SchemaDiffObject {
    pub id: String,
    pub object_type: DiffObjectKind,
    pub schema: String,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_table: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_name: Option<String>,
    pub change_kind: DiffChangeKind,
    pub destructive: bool,
    pub destructive_reasons: Vec<String>,
    pub source_ddl: String,
    pub target_ddl: String,
    pub summary: String,
    pub dependencies: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SchemaDiffSummary {
    pub added: usize,
    pub removed: usize,
    pub modified: usize,
    pub total: usize,
    pub destructive: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SchemaDiffImpactItem {
    pub object_id: String,
    pub object_type: DiffObjectKind,
    pub name: String,
    pub change_kind: DiffChangeKind,
    pub destructive: bool,
    pub reasons: Vec<String>,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct SchemaDiffImpactReport {
    pub total_objects: usize,
    pub destructive_count: usize,
    pub has_destructive: bool,
    pub items: Vec<SchemaDiffImpactItem>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MissingRollbackObject {
    pub object_id: String,
    pub object_type: DiffObjectKind,
    pub name: String,
    pub reason: String,
}

/// Pure output of comparing two `SchemaModel` snapshots (before assigning a server-side `diff_id`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SchemaDiffResult {
    pub objects: Vec<SchemaDiffObject>,
    pub summary: SchemaDiffSummary,
    pub impact_report: SchemaDiffImpactReport,
    pub target_fingerprint: String,
    pub warnings: Vec<String>,
}

/// Pure output of building a sync + rollback plan for a subset of `SchemaDiffObject` IDs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuiltSyncPlan {
    pub selected_object_ids: Vec<String>,
    pub ordered_statements: Vec<String>,
    pub rollback_statements: Vec<String>,
    pub missing_rollback_objects: Vec<MissingRollbackObject>,
    pub impact_report: SchemaDiffImpactReport,
    pub target_fingerprint: String,
    pub transactional_ddl: bool,
    pub warnings: Vec<String>,
}

// ── Identifier & dialect qualification helpers ──────────────────────────────

fn use_schema_prefix(db: DatabaseType, schema: &str) -> bool {
    let trimmed = schema.trim();
    if trimmed.is_empty() {
        return false;
    }
    match db {
        DatabaseType::Sqlite | DatabaseType::Rqlite => !trimmed.eq_ignore_ascii_case("main"),
        DatabaseType::Mysql | DatabaseType::Clickhouse => true,
        _ => capabilities_for(db).schemas,
    }
}

fn qualify_obj(db: DatabaseType, schema: &str, name: &str) -> String {
    let has_schemas = use_schema_prefix(db, schema);
    qualified_table(db, has_schemas, Some(schema), name)
}

fn ensure_semicolon(sql: &str) -> String {
    let t = sql.trim();
    if t.is_empty() {
        return String::new();
    }
    if t.ends_with(';') {
        t.to_string()
    } else {
        format!("{t};")
    }
}

fn norm_key(s: &str, ignore_case: bool) -> String {
    if ignore_case {
        s.trim().to_ascii_lowercase()
    } else {
        s.trim().to_string()
    }
}

fn normalize_ws(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn normalize_type(ty: &str) -> String {
    let collapsed = normalize_ws(ty).to_ascii_lowercase();
    collapsed
        .replace(" ( ", "(")
        .replace(" (", "(")
        .replace("( ", "(")
        .replace(" )", ")")
        .replace(", ", ",")
        .replace(" ,", ",")
}

fn normalize_default(def: Option<&str>) -> String {
    let Some(raw) = def else {
        return String::new();
    };
    let mut s = raw.trim().to_string();
    while s.starts_with('(') && s.ends_with(')') && balanced_outer_parens(&s) {
        s = s[1..s.len() - 1].trim().to_string();
    }
    normalize_ws(&s)
}

fn balanced_outer_parens(s: &str) -> bool {
    if !s.starts_with('(') || !s.ends_with(')') {
        return false;
    }
    let mut depth = 0i32;
    let chars: Vec<char> = s.chars().collect();
    for (idx, &ch) in chars.iter().enumerate() {
        match ch {
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 && idx + 1 < chars.len() {
                    return false;
                }
            }
            _ => {}
        }
    }
    depth == 0
}

fn normalize_sql_for_compare(sql: &str, ignore_case: bool) -> String {
    let stripped = sql.trim().trim_end_matches(';').trim();
    let ws = normalize_ws(stripped);
    let unquoted = ws.replace('"', "").replace('`', "");
    if ignore_case {
        unquoted.to_ascii_lowercase()
    } else {
        unquoted
    }
}

fn is_auto_index(idx: &IndexDef) -> bool {
    let low = idx.name.to_ascii_lowercase();
    low == "primary"
        || low.ends_with("_pkey")
        || low.starts_with("sqlite_autoindex_")
        || idx.columns.trim().is_empty()
}

fn normalize_index_columns(idx: &IndexDef, ignore_case: bool) -> String {
    if !idx.column_defs.is_empty() {
        idx.column_defs
            .iter()
            .map(|c| {
                let base = c
                    .expression
                    .as_deref()
                    .unwrap_or(&c.name)
                    .trim()
                    .trim_matches(|ch| matches!(ch, '"' | '`' | '[' | ']'));
                let name = if ignore_case {
                    base.to_ascii_lowercase()
                } else {
                    base.to_string()
                };
                match c.order.as_deref() {
                    Some(ord) if ord.eq_ignore_ascii_case("DESC") => format!("{name} DESC"),
                    _ => name,
                }
            })
            .collect::<Vec<_>>()
            .join(", ")
    } else {
        idx.columns
            .split(',')
            .map(|part| {
                let p = part.trim();
                let upper = p.to_ascii_uppercase();
                let (col, desc) = if upper.ends_with(" DESC") {
                    (&p[..p.len() - 5], true)
                } else if upper.ends_with(" ASC") {
                    (&p[..p.len() - 4], false)
                } else {
                    (p, false)
                };
                let unq = unquote_ident(col);
                let name = if ignore_case {
                    unq.to_ascii_lowercase()
                } else {
                    unq
                };
                if desc {
                    format!("{name} DESC")
                } else {
                    name
                }
            })
            .collect::<Vec<_>>()
            .join(", ")
    }
}

/// Extract `(ref_schema_opt, ref_table, ref_col)` from `ForeignKeyDef.references`.
fn parse_fk_reference(references: &str) -> (Option<String>, String, String) {
    let parts: Vec<String> = references
        .split('.')
        .map(unquote_ident)
        .filter(|s| !s.is_empty())
        .collect();
    match parts.len() {
        0 => (None, String::new(), String::new()),
        1 => (None, parts[0].clone(), String::new()),
        2 => (None, parts[0].clone(), parts[1].clone()),
        _ => (
            Some(parts[0].clone()),
            parts[1].clone(),
            parts[2..].join("."),
        ),
    }
}

fn fk_identity(fk: &ForeignKeyDef, table_name: &str, ignore_case: bool) -> String {
    if let Some(cn) = fk.constraint_name.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        norm_key(cn, ignore_case)
    } else {
        let (_, rt, rc) = parse_fk_reference(&fk.references);
        norm_key(&format!("fk_{table_name}_{}_{}_{}", fk.column, rt, rc), ignore_case)
    }
}

fn fk_display_name(fk: &ForeignKeyDef, table_name: &str) -> String {
    if let Some(cn) = fk.constraint_name.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        cn.to_string()
    } else {
        format!("fk_{}_{}", table_name, fk.column)
    }
}

fn normalize_fk_action(action: &str) -> String {
    let t = normalize_ws(action).to_ascii_uppercase();
    if t.is_empty() {
        "NO ACTION".to_string()
    } else {
        t
    }
}

fn normalize_constraint_expr(expr: &str, ignore_case: bool) -> String {
    let mut s = expr.trim().to_string();
    while s.starts_with('(') && s.ends_with(')') && balanced_outer_parens(&s) {
        s = s[1..s.len() - 1].trim().to_string();
    }
    let ws = normalize_ws(&s).replace('"', "").replace('`', "");
    if ignore_case {
        ws.to_ascii_lowercase()
    } else {
        ws
    }
}

// ── Deterministic SHA-256 Target Schema Fingerprint ─────────────────────────

/// Computes a deterministic 64-char SHA-256 hex digest of every structural object in `model`.
/// Any concurrent DDL mutation to tables, columns, indexes, FKs, constraints, triggers, views,
/// sequences, or routines changes this digest immediately (enforcing TOCTOU safety).
pub fn compute_schema_fingerprint(model: &SchemaModel) -> String {
    let mut buf = String::new();
    let _ = writeln!(buf, "dialect:{:?};schema:{}", model.dialect, model.schema_name);

    for (tname, tbl) in &model.tables {
        let _ = writeln!(buf, "T:{tname}|comment:{}", tbl.structure.comment.trim());
        for c in &tbl.structure.columns {
            let _ = writeln!(
                buf,
                "  C:{}|{}|{}|{}|{}|{}",
                c.name,
                normalize_type(&c.type_name),
                c.nullable,
                normalize_default(c.default.as_deref()),
                c.key,
                c.comment.trim()
            );
        }
        let mut idxs: Vec<&IndexDef> = tbl.structure.indexes.iter().collect();
        idxs.sort_by(|a, b| a.name.cmp(&b.name));
        for ix in idxs {
            let _ = writeln!(
                buf,
                "  I:{}|{}|{}|{}|{}",
                ix.name,
                ix.unique,
                normalize_index_columns(ix, false),
                ix.method,
                ix.predicate.as_deref().unwrap_or("").trim()
            );
        }
        let mut fks: Vec<&ForeignKeyDef> = tbl.structure.fks.iter().collect();
        fks.sort_by(|a, b| {
            (
                a.constraint_name.as_deref().unwrap_or(""),
                &a.column,
                &a.references,
            )
                .cmp(&(
                    b.constraint_name.as_deref().unwrap_or(""),
                    &b.column,
                    &b.references,
                ))
        });
        for fk in fks {
            let _ = writeln!(
                buf,
                "  FK:{}|{}|{}|{}|{}",
                fk.constraint_name.as_deref().unwrap_or(""),
                fk.column,
                fk.references,
                normalize_fk_action(&fk.on_delete),
                normalize_fk_action(&fk.on_update)
            );
        }
        let mut cons: Vec<&ConstraintDef> = tbl.structure.constraints.iter().collect();
        cons.sort_by(|a, b| (&a.name, &a.kind, &a.expression).cmp(&(&b.name, &b.kind, &b.expression)));
        for con in cons {
            let _ = writeln!(
                buf,
                "  CON:{}|{}|{}|{}",
                con.name,
                con.kind,
                normalize_constraint_expr(&con.expression, false),
                con.columns.join(",")
            );
        }
        let mut trgs: Vec<&str> = tbl.structure.triggers.iter().map(|t| t.name.as_str()).collect();
        trgs.sort_unstable();
        for trg in trgs {
            let ddl = tbl
                .trigger_ddls
                .get(trg)
                .map(|d| normalize_sql_for_compare(d, false))
                .unwrap_or_default();
            let _ = writeln!(buf, "  TRG:{trg}|{ddl}");
        }
        if let Some(opts) = &tbl.structure.options {
            let _ = writeln!(
                buf,
                "  OPT:{:?}|{:?}|{:?}|{:?}|{:?}",
                opts.engine, opts.charset, opts.collation, opts.partition_by, opts.storage_parameters
            );
        }
    }

    for (vname, v) in &model.views {
        let _ = writeln!(buf, "V:{vname}|{}", normalize_sql_for_compare(&v.ddl, false));
    }
    for (sname, s) in &model.sequences {
        let _ = writeln!(
            buf,
            "SEQ:{sname}|{:?}|{}",
            s.detail,
            normalize_sql_for_compare(&s.ddl, false)
        );
    }
    for (fname, f) in &model.functions {
        let _ = writeln!(
            buf,
            "FN:{fname}|{}|{}",
            f.kind,
            normalize_sql_for_compare(&f.ddl, false)
        );
    }

    let hash = digest(&SHA256, buf.as_bytes());
    let mut hex = String::with_capacity(64);
    for b in hash.as_ref() {
        let _ = write!(&mut hex, "{b:02x}");
    }
    hex
}

// ── Type narrowing & destructive analysis ───────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq)]
enum ParsedTypeFamily {
    Int(u8),                  // rank: 1=tinyint, 2=smallint, 3=int, 4=bigint
    Float(u8),                // rank: 1=real/float4, 2=double/float8
    Decimal(Option<(u32, u32)>), // (precision, scale)
    Char(Option<u32>),        // None = unbounded TEXT
    Bool,
    Blob,
    Temporal,
    Json,
    Other(String),
}

fn parse_type_family(raw: &str) -> ParsedTypeFamily {
    let norm = normalize_type(raw);
    let base = norm.split('(').next().unwrap_or("").trim();
    let args: Vec<u32> = norm
        .split_once('(')
        .and_then(|(_, rest)| rest.split(')').next())
        .map(|inside| {
            inside
                .split(',')
                .filter_map(|p| p.trim().parse::<u32>().ok())
                .collect()
        })
        .unwrap_or_default();

    match base {
        "tinyint" | "int1" => ParsedTypeFamily::Int(1),
        "smallint" | "int2" | "smallserial" => ParsedTypeFamily::Int(2),
        "int" | "integer" | "int4" | "mediumint" | "serial" => ParsedTypeFamily::Int(3),
        "bigint" | "int8" | "bigserial" => ParsedTypeFamily::Int(4),
        "real" | "float4" | "float" => ParsedTypeFamily::Float(1),
        "double" | "double precision" | "float8" => ParsedTypeFamily::Float(2),
        "numeric" | "decimal" | "dec" | "number" => {
            if args.len() >= 2 {
                ParsedTypeFamily::Decimal(Some((args[0], args[1])))
            } else if args.len() == 1 {
                ParsedTypeFamily::Decimal(Some((args[0], 0)))
            } else {
                ParsedTypeFamily::Decimal(None)
            }
        }
        "text" | "clob" | "longtext" | "mediumtext" | "ntext" => ParsedTypeFamily::Char(None),
        "varchar" | "character varying" | "nvarchar" | "char" | "character" | "nchar" | "varchar2" => {
            ParsedTypeFamily::Char(args.first().copied())
        }
        "bool" | "boolean" | "bit" => ParsedTypeFamily::Bool,
        "blob" | "bytea" | "binary" | "varbinary" => ParsedTypeFamily::Blob,
        "date" | "time" | "timestamp" | "timestamptz" | "datetime" | "timestamp without time zone"
        | "timestamp with time zone" => ParsedTypeFamily::Temporal,
        "json" | "jsonb" => ParsedTypeFamily::Json,
        _ => ParsedTypeFamily::Other(norm),
    }
}

fn is_type_narrowing(old_ty: &str, new_ty: &str) -> bool {
    if normalize_type(old_ty) == normalize_type(new_ty) {
        return false;
    }
    match (parse_type_family(old_ty), parse_type_family(new_ty)) {
        (ParsedTypeFamily::Int(a), ParsedTypeFamily::Int(b)) => b < a,
        (ParsedTypeFamily::Float(a), ParsedTypeFamily::Float(b)) => b < a,
        (ParsedTypeFamily::Decimal(Some((p1, s1))), ParsedTypeFamily::Decimal(Some((p2, s2)))) => {
            p2 < p1 || s2 < s1
        }
        (ParsedTypeFamily::Decimal(None), ParsedTypeFamily::Decimal(Some(_))) => true,
        (ParsedTypeFamily::Char(None), ParsedTypeFamily::Char(Some(_))) => true,
        (ParsedTypeFamily::Char(Some(a)), ParsedTypeFamily::Char(Some(b))) => b < a,
        (ParsedTypeFamily::Int(_), ParsedTypeFamily::Decimal(_))
        | (ParsedTypeFamily::Int(_), ParsedTypeFamily::Float(_))
        | (ParsedTypeFamily::Int(_), ParsedTypeFamily::Char(None)) => false,
        (a, b) if a == b => false,
        // Cross-family type rewrite (e.g. text -> int) risks conversion failure / data loss.
        _ => true,
    }
}

// ── Table DDL & Alter SQL synthesis ─────────────────────────────────────────

fn format_column_def_sql(db: DatabaseType, col: &ColumnDef, include_comment: bool) -> String {
    let mut line = format!("{} {}", quote_ident(db, &col.name), col.type_name.trim());
    if !col.nullable {
        line.push_str(" NOT NULL");
    }
    if let Some(def) = col.default.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        line.push_str(&format!(" DEFAULT {def}"));
    }
    if include_comment && db == DatabaseType::Mysql && !col.comment.trim().is_empty() {
        line.push_str(&format!(" COMMENT {}", quote_literal(col.comment.trim())));
    }
    line
}

fn render_create_table_ddl(
    db: DatabaseType,
    schema: &str,
    table_name: &str,
    st: &TableStructure,
    table_mappings: &BTreeMap<String, String>,
    options: &SchemaDiffOptions,
) -> String {
    let qtable = qualify_obj(db, schema, table_name);
    let mut body: Vec<String> = Vec::new();
    let pk_cols: Vec<String> = st
        .columns
        .iter()
        .filter(|c| c.key.eq_ignore_ascii_case("PK"))
        .map(|c| quote_ident(db, &c.name))
        .collect();

    for col in &st.columns {
        body.push(format!(
            "  {}",
            format_column_def_sql(db, col, !options.ignore_comments)
        ));
    }
    if !pk_cols.is_empty() {
        body.push(format!("  PRIMARY KEY ({})", pk_cols.join(", ")));
    }
    for fk in &st.fks {
        body.push(format!(
            "  {}",
            format_fk_clause(db, schema, fk, table_mappings)
        ));
    }
    for con in &st.constraints {
        if con.kind.eq_ignore_ascii_case("PRIMARY KEY") {
            continue;
        }
        if let Some(clause) = format_constraint_clause(db, con) {
            body.push(format!("  {clause}"));
        }
    }

    let mut ddl = format!("CREATE TABLE {qtable} (\n{}\n)", body.join(",\n"));
    if let Some(opts) = &st.options {
        if let Some(part) = opts.partition_by.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            ddl.push_str(&format!(" PARTITION BY {part}"));
        }
        if db == DatabaseType::Sqlite || db == DatabaseType::Rqlite {
            for p in &opts.storage_parameters {
                if !p.trim().is_empty() {
                    ddl.push(' ');
                    ddl.push_str(p.trim());
                }
            }
        }
    }
    if !options.ignore_comments && db == DatabaseType::Mysql && !st.comment.trim().is_empty() {
        ddl.push_str(&format!(" COMMENT={}", quote_literal(st.comment.trim())));
    }
    ddl.push(';');
    ddl
}

fn remap_table_name<'a>(name: &'a str, table_mappings: &'a BTreeMap<String, String>, ignore_case: bool) -> &'a str {
    if let Some(mapped) = table_mappings.get(name) {
        return mapped.as_str();
    }
    if ignore_case {
        for (k, v) in table_mappings {
            if k.eq_ignore_ascii_case(name) {
                return v.as_str();
            }
        }
    }
    name
}

fn format_fk_clause(
    db: DatabaseType,
    target_schema: &str,
    fk: &ForeignKeyDef,
    table_mappings: &BTreeMap<String, String>,
) -> String {
    let (_, raw_ref_table, ref_col) = parse_fk_reference(&fk.references);
    let mapped_ref = remap_table_name(&raw_ref_table, table_mappings, false);
    let qref_tbl = qualify_obj(db, target_schema, mapped_ref);
    let prefix = match fk.constraint_name.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(cn) => format!("CONSTRAINT {} ", quote_ident(db, cn)),
        None => String::new(),
    };
    let mut line = if ref_col.is_empty() {
        format!(
            "{prefix}FOREIGN KEY ({}) REFERENCES {qref_tbl}",
            quote_ident(db, &fk.column)
        )
    } else {
        format!(
            "{prefix}FOREIGN KEY ({}) REFERENCES {qref_tbl} ({})",
            quote_ident(db, &fk.column),
            quote_ident(db, &ref_col)
        )
    };
    let on_del = normalize_fk_action(&fk.on_delete);
    if on_del != "NO ACTION" {
        line.push_str(&format!(" ON DELETE {on_del}"));
    }
    let on_upd = normalize_fk_action(&fk.on_update);
    if on_upd != "NO ACTION" {
        line.push_str(&format!(" ON UPDATE {on_upd}"));
    }
    line
}

fn format_constraint_clause(db: DatabaseType, con: &ConstraintDef) -> Option<String> {
    let cname = if con.name.trim().is_empty() {
        String::new()
    } else {
        format!("CONSTRAINT {} ", quote_ident(db, con.name.trim()))
    };
    if con.kind.eq_ignore_ascii_case("CHECK") && !con.expression.trim().is_empty() {
        let expr = con.expression.trim();
        let wrapped = if balanced_outer_parens(expr) {
            expr.to_string()
        } else {
            format!("({expr})")
        };
        Some(format!("{cname}CHECK {wrapped}"))
    } else if con.kind.eq_ignore_ascii_case("UNIQUE") {
        let expr = if !con.columns.is_empty() {
            format!(
                "({})",
                con.columns
                    .iter()
                    .map(|c| quote_ident(db, c))
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        } else {
            con.expression.trim().to_string()
        };
        if expr.is_empty() {
            None
        } else {
            Some(format!("{cname}UNIQUE {expr}"))
        }
    } else if !con.expression.trim().is_empty() {
        Some(format!("{cname}{} {}", con.kind.trim(), con.expression.trim()))
    } else {
        None
    }
}

fn format_create_index_sql(
    db: DatabaseType,
    schema: &str,
    table_name: &str,
    ix: &IndexDef,
) -> String {
    let uniq = if ix.unique { "UNIQUE " } else { "" };
    let cols_sql = if !ix.column_defs.is_empty() {
        ix.column_defs
            .iter()
            .map(|c| {
                let expr = match &c.expression {
                    Some(e) => e.clone(),
                    None => quote_ident(db, &c.name),
                };
                match c.order.as_deref() {
                    Some(ord) if ord.eq_ignore_ascii_case("DESC") => format!("{expr} DESC"),
                    _ => expr,
                }
            })
            .collect::<Vec<_>>()
            .join(", ")
    } else {
        ix.columns
            .split(',')
            .map(|part| {
                let p = part.trim();
                let upper = p.to_ascii_uppercase();
                let (col, desc) = if upper.ends_with(" DESC") {
                    (&p[..p.len() - 5], true)
                } else if upper.ends_with(" ASC") {
                    (&p[..p.len() - 4], false)
                } else {
                    (p, false)
                };
                let unq = unquote_ident(col);
                let formatted = if unq.contains('(') || unq.contains(' ') {
                    col.trim().to_string()
                } else {
                    quote_ident(db, &unq)
                };
                if desc {
                    format!("{formatted} DESC")
                } else {
                    formatted
                }
            })
            .collect::<Vec<_>>()
            .join(", ")
    };

    // SQLite forbids schema-qualifying the table name after `ON`; schema prefix goes on the index name.
    let mut stmt = match db {
        DatabaseType::Sqlite | DatabaseType::Rqlite => {
            let idx_name = qualify_obj(db, schema, &ix.name);
            format!(
                "CREATE {uniq}INDEX {idx_name} ON {} ({cols_sql})",
                quote_ident(db, table_name)
            )
        }
        _ => {
            let qtable = qualify_obj(db, schema, table_name);
            format!(
                "CREATE {uniq}INDEX {} ON {qtable} ({cols_sql})",
                quote_ident(db, &ix.name)
            )
        }
    };
    if let Some(pred) = ix.predicate.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        let clean_pred = pred
            .strip_prefix("WHERE ")
            .or_else(|| pred.strip_prefix("where "))
            .unwrap_or(pred);
        if clean_pred != "..." {
            stmt.push_str(&format!(" WHERE {clean_pred}"));
        }
    }
    stmt.push(';');
    stmt
}

fn format_drop_index_sql(db: DatabaseType, schema: &str, table_name: &str, index_name: &str) -> String {
    match db {
        DatabaseType::Mysql => format!(
            "DROP INDEX {} ON {};",
            quote_ident(db, index_name),
            qualify_obj(db, schema, table_name)
        ),
        DatabaseType::Sqlserver => format!(
            "DROP INDEX IF EXISTS {} ON {};",
            quote_ident(db, index_name),
            qualify_obj(db, schema, table_name)
        ),
        _ => format!("DROP INDEX IF EXISTS {};", qualify_obj(db, schema, index_name)),
    }
}

fn format_drop_trigger_sql(db: DatabaseType, schema: &str, table_name: &str, trigger_name: &str) -> String {
    match db {
        DatabaseType::Postgres => format!(
            "DROP TRIGGER IF EXISTS {} ON {};",
            quote_ident(db, trigger_name),
            qualify_obj(db, schema, table_name)
        ),
        _ => format!(
            "DROP TRIGGER IF EXISTS {};",
            qualify_obj(db, schema, trigger_name)
        ),
    }
}

fn format_drop_fk_sql(db: DatabaseType, schema: &str, table_name: &str, fk: &ForeignKeyDef) -> String {
    let qtable = qualify_obj(db, schema, table_name);
    let cname = fk_display_name(fk, table_name);
    match db {
        DatabaseType::Mysql => format!("ALTER TABLE {qtable} DROP FOREIGN KEY {};", quote_ident(db, &cname)),
        _ => format!("ALTER TABLE {qtable} DROP CONSTRAINT IF EXISTS {};", quote_ident(db, &cname)),
    }
}

fn format_add_fk_sql(
    db: DatabaseType,
    schema: &str,
    table_name: &str,
    fk: &ForeignKeyDef,
    table_mappings: &BTreeMap<String, String>,
) -> String {
    let qtable = qualify_obj(db, schema, table_name);
    format!(
        "ALTER TABLE {qtable} ADD {};",
        format_fk_clause(db, schema, fk, table_mappings)
    )
}

fn format_drop_constraint_sql(db: DatabaseType, schema: &str, table_name: &str, con: &ConstraintDef) -> String {
    let qtable = qualify_obj(db, schema, table_name);
    match db {
        DatabaseType::Mysql if con.kind.eq_ignore_ascii_case("CHECK") => {
            format!("ALTER TABLE {qtable} DROP CHECK {};", quote_ident(db, &con.name))
        }
        DatabaseType::Mysql if con.kind.eq_ignore_ascii_case("UNIQUE") => {
            format!("ALTER TABLE {qtable} DROP INDEX {};", quote_ident(db, &con.name))
        }
        _ => format!(
            "ALTER TABLE {qtable} DROP CONSTRAINT IF EXISTS {};",
            quote_ident(db, &con.name)
        ),
    }
}

fn format_add_constraint_sql(db: DatabaseType, schema: &str, table_name: &str, con: &ConstraintDef) -> Option<String> {
    let qtable = qualify_obj(db, schema, table_name);
    format_constraint_clause(db, con).map(|c| format!("ALTER TABLE {qtable} ADD {c};"))
}

fn format_drop_view_sql(db: DatabaseType, schema: &str, view_name: &str) -> String {
    format!("DROP VIEW IF EXISTS {};", qualify_obj(db, schema, view_name))
}

fn format_drop_sequence_sql(db: DatabaseType, schema: &str, seq_name: &str) -> String {
    format!("DROP SEQUENCE IF EXISTS {};", qualify_obj(db, schema, seq_name))
}

fn format_drop_table_sql(db: DatabaseType, schema: &str, table_name: &str) -> String {
    format!("DROP TABLE IF EXISTS {};", qualify_obj(db, schema, table_name))
}

fn format_drop_routine_sql(db: DatabaseType, schema: &str, name: &str, kind: &str) -> String {
    let kw = if kind.eq_ignore_ascii_case("procedure") {
        "PROCEDURE"
    } else {
        "FUNCTION"
    };
    format!("DROP {kw} IF EXISTS {};", qualify_obj(db, schema, name))
}

// ── Column & table diff analysis ────────────────────────────────────────────

#[derive(Debug, Clone)]
struct TableColumnDiff {
    added_cols: Vec<ColumnDef>,
    removed_cols: Vec<ColumnDef>,
    modified_cols: Vec<(ColumnDef, ColumnDef)>, // (source, target)
    order_changed: bool,
    comment_changed: bool,
    destructive_reasons: Vec<String>,
    warnings: Vec<String>,
    sync_statements: Vec<String>,
    rollback_statements: Vec<String>,
    irreversible_reasons: Vec<String>,
}

fn analyze_table_column_diff(
    db: DatabaseType,
    target_schema: &str,
    target_table: &str,
    src_st: &TableStructure,
    tgt_st: &TableStructure,
    options: &SchemaDiffOptions,
) -> TableColumnDiff {
    let qtable = qualify_obj(db, target_schema, target_table);
    let mut added_cols = Vec::new();
    let mut removed_cols = Vec::new();
    let mut modified_cols = Vec::new();
    let mut destructive_reasons = Vec::new();
    let mut warnings = Vec::new();
    let mut sync_statements = Vec::new();
    let mut rollback_statements = Vec::new();
    let mut irreversible_reasons = Vec::new();

    let tgt_by_key: HashMap<String, &ColumnDef> = tgt_st
        .columns
        .iter()
        .map(|c| (norm_key(&c.name, options.ignore_case), c))
        .collect();
    let src_by_key: HashMap<String, &ColumnDef> = src_st
        .columns
        .iter()
        .map(|c| (norm_key(&c.name, options.ignore_case), c))
        .collect();

    for scol in &src_st.columns {
        let key = norm_key(&scol.name, options.ignore_case);
        match tgt_by_key.get(&key) {
            None => {
                added_cols.push(scol.clone());
                let def_empty = scol.default.as_deref().map(str::trim).is_none_or(str::is_empty);
                if !scol.nullable && def_empty {
                    destructive_reasons.push(format!(
                        "ADD COLUMN {target_table}.{} NOT NULL without DEFAULT",
                        scol.name
                    ));
                }
                sync_statements.push(format!(
                    "ALTER TABLE {qtable} ADD COLUMN {};",
                    format_column_def_sql(db, scol, !options.ignore_comments)
                ));
                rollback_statements.push(format!(
                    "ALTER TABLE {qtable} DROP COLUMN {};",
                    quote_ident(db, &scol.name)
                ));
            }
            Some(tcol) => {
                let type_diff = normalize_type(&scol.type_name) != normalize_type(&tcol.type_name);
                let null_diff = scol.nullable != tcol.nullable;
                let def_diff = normalize_default(scol.default.as_deref())
                    != normalize_default(tcol.default.as_deref());
                let comment_diff = !options.ignore_comments
                    && scol.comment.trim() != tcol.comment.trim();
                if type_diff || null_diff || def_diff || comment_diff {
                    modified_cols.push((scol.clone(), (*tcol).clone()));
                    if type_diff && is_type_narrowing(&tcol.type_name, &scol.type_name) {
                        let reason = format!(
                            "Type narrowing on {target_table}.{}: {} -> {}",
                            scol.name, tcol.type_name, scol.type_name
                        );
                        destructive_reasons.push(reason.clone());
                        irreversible_reasons.push(reason);
                    }
                    if null_diff && !scol.nullable && tcol.nullable {
                        destructive_reasons.push(format!(
                            "Tightening nullability on {target_table}.{} to NOT NULL",
                            scol.name
                        ));
                    }
                    match db {
                        DatabaseType::Postgres | DatabaseType::Duckdb => {
                            let qcol = quote_ident(db, &scol.name);
                            if type_diff {
                                sync_statements.push(format!(
                                    "ALTER TABLE {qtable} ALTER COLUMN {qcol} TYPE {};",
                                    scol.type_name.trim()
                                ));
                                if !is_type_narrowing(&tcol.type_name, &scol.type_name) {
                                    rollback_statements.push(format!(
                                        "ALTER TABLE {qtable} ALTER COLUMN {qcol} TYPE {};",
                                        tcol.type_name.trim()
                                    ));
                                }
                            }
                            if null_diff {
                                sync_statements.push(format!(
                                    "ALTER TABLE {qtable} ALTER COLUMN {qcol} {};",
                                    if scol.nullable { "DROP NOT NULL" } else { "SET NOT NULL" }
                                ));
                                rollback_statements.push(format!(
                                    "ALTER TABLE {qtable} ALTER COLUMN {qcol} {};",
                                    if tcol.nullable { "DROP NOT NULL" } else { "SET NOT NULL" }
                                ));
                            }
                            if def_diff {
                                if let Some(d) = scol.default.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                                    sync_statements.push(format!(
                                        "ALTER TABLE {qtable} ALTER COLUMN {qcol} SET DEFAULT {d};"
                                    ));
                                } else {
                                    sync_statements.push(format!(
                                        "ALTER TABLE {qtable} ALTER COLUMN {qcol} DROP DEFAULT;"
                                    ));
                                }
                                if let Some(d) = tcol.default.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                                    rollback_statements.push(format!(
                                        "ALTER TABLE {qtable} ALTER COLUMN {qcol} SET DEFAULT {d};"
                                    ));
                                } else {
                                    rollback_statements.push(format!(
                                        "ALTER TABLE {qtable} ALTER COLUMN {qcol} DROP DEFAULT;"
                                    ));
                                }
                            }
                            if comment_diff && db == DatabaseType::Postgres {
                                sync_statements.push(format!(
                                    "COMMENT ON COLUMN {qtable}.{qcol} IS {};",
                                    quote_literal(scol.comment.trim())
                                ));
                                rollback_statements.push(format!(
                                    "COMMENT ON COLUMN {qtable}.{qcol} IS {};",
                                    quote_literal(tcol.comment.trim())
                                ));
                            }
                        }
                        DatabaseType::Mysql => {
                            sync_statements.push(format!(
                                "ALTER TABLE {qtable} MODIFY COLUMN {};",
                                format_column_def_sql(db, scol, !options.ignore_comments)
                            ));
                            if !type_diff || !is_type_narrowing(&tcol.type_name, &scol.type_name) {
                                rollback_statements.push(format!(
                                    "ALTER TABLE {qtable} MODIFY COLUMN {};",
                                    format_column_def_sql(db, tcol, !options.ignore_comments)
                                ));
                            }
                        }
                        DatabaseType::Sqlserver => {
                            sync_statements.push(format!(
                                "ALTER TABLE {qtable} ALTER COLUMN {} {}{};",
                                quote_ident(db, &scol.name),
                                scol.type_name.trim(),
                                if scol.nullable { " NULL" } else { " NOT NULL" }
                            ));
                            if !type_diff || !is_type_narrowing(&tcol.type_name, &scol.type_name) {
                                rollback_statements.push(format!(
                                    "ALTER TABLE {qtable} ALTER COLUMN {} {}{};",
                                    quote_ident(db, &tcol.name),
                                    tcol.type_name.trim(),
                                    if tcol.nullable { " NULL" } else { " NOT NULL" }
                                ));
                            }
                        }
                        DatabaseType::Sqlite | DatabaseType::Rqlite => {
                            warnings.push(format!(
                                "SQLite does not support in-place ALTER COLUMN on {target_table}.{}; table rebuild is required for column type/constraint edits.",
                                scol.name
                            ));
                        }
                        _ => {
                            sync_statements.push(format!(
                                "ALTER TABLE {qtable} MODIFY COLUMN {};",
                                format_column_def_sql(db, scol, !options.ignore_comments)
                            ));
                        }
                    }
                }
            }
        }
    }

    for tcol in &tgt_st.columns {
        let key = norm_key(&tcol.name, options.ignore_case);
        if !src_by_key.contains_key(&key) {
            removed_cols.push(tcol.clone());
            let reason = format!("DROP COLUMN {target_table}.{}", tcol.name);
            destructive_reasons.push(reason.clone());
            irreversible_reasons.push(format!(
                "{reason} loses existing column data and cannot be losslessly restored"
            ));
            sync_statements.push(format!(
                "ALTER TABLE {qtable} DROP COLUMN {};",
                quote_ident(db, &tcol.name)
            ));
        }
    }

    let order_changed = if options.ignore_column_order {
        false
    } else {
        let src_shared: Vec<String> = src_st
            .columns
            .iter()
            .map(|c| norm_key(&c.name, options.ignore_case))
            .filter(|k| tgt_by_key.contains_key(k))
            .collect();
        let tgt_shared: Vec<String> = tgt_st
            .columns
            .iter()
            .map(|c| norm_key(&c.name, options.ignore_case))
            .filter(|k| src_by_key.contains_key(k))
            .collect();
        src_shared != tgt_shared
    };

    let comment_changed = !options.ignore_comments && src_st.comment.trim() != tgt_st.comment.trim();
    if comment_changed {
        match db {
            DatabaseType::Postgres => {
                sync_statements.push(format!(
                    "COMMENT ON TABLE {qtable} IS {};",
                    quote_literal(src_st.comment.trim())
                ));
                rollback_statements.push(format!(
                    "COMMENT ON TABLE {qtable} IS {};",
                    quote_literal(tgt_st.comment.trim())
                ));
            }
            DatabaseType::Mysql => {
                sync_statements.push(format!(
                    "ALTER TABLE {qtable} COMMENT={};",
                    quote_literal(src_st.comment.trim())
                ));
                rollback_statements.push(format!(
                    "ALTER TABLE {qtable} COMMENT={};",
                    quote_literal(tgt_st.comment.trim())
                ));
            }
            _ => {}
        }
    }

    TableColumnDiff {
        added_cols,
        removed_cols,
        modified_cols,
        order_changed,
        comment_changed,
        destructive_reasons,
        warnings,
        sync_statements,
        rollback_statements,
        irreversible_reasons,
    }
}

// ── Topological Dependency Sorting (Self-FK Allowed, Mutual Cycle Rejected) ─

/// Kahn topological sort on directed edges `dep -> dependent` (i.e. `dep` must come BEFORE `dependent`).
/// Self-edges (`u == v`) are explicitly ignored (self-referencing FK `A -> A` is valid!).
/// Any cycle of length >= 2 (`A <-> B`, `A -> B -> C -> A`) returns `Err(DbError::QueryFailed)` naming the cycle.
fn toposort_nodes(
    nodes: &BTreeSet<String>,
    edges: &BTreeMap<String, BTreeSet<String>>, // dep -> {dependents}
    kind_label: &str,
) -> Result<Vec<String>, DbError> {
    let mut in_degree: BTreeMap<String, usize> = nodes.iter().map(|n| (n.clone(), 0)).collect();
    let mut adj: BTreeMap<String, BTreeSet<String>> = nodes
        .iter()
        .map(|n| (n.clone(), BTreeSet::new()))
        .collect();

    for (dep, dependents) in edges {
        if !nodes.contains(dep) {
            continue;
        }
        for target in dependents {
            if !nodes.contains(target) || dep == target {
                // Self-reference (`A -> A`) is explicitly allowed!
                continue;
            }
            if adj.entry(dep.clone()).or_default().insert(target.clone()) {
                *in_degree.entry(target.clone()).or_insert(0) += 1;
            }
        }
    }

    let mut ready: BTreeSet<String> = in_degree
        .iter()
        .filter(|(_, &deg)| deg == 0)
        .map(|(n, _)| n.clone())
        .collect();

    let mut order = Vec::with_capacity(nodes.len());
    while let Some(u) = ready.pop_first() {
        order.push(u.clone());
        if let Some(nexts) = adj.get(&u) {
            for v in nexts {
                if let Some(deg) = in_degree.get_mut(v) {
                    *deg = deg.saturating_sub(1);
                    if *deg == 0 {
                        ready.insert(v.clone());
                    }
                }
            }
        }
    }

    if order.len() < nodes.len() {
        let remaining: BTreeSet<String> = nodes
            .iter()
            .filter(|n| !order.contains(*n))
            .cloned()
            .collect();
        let cycle = find_cycle_path(&remaining, &adj);
        return Err(DbError::QueryFailed(format!(
            "Cyclic {kind_label} dependency detected: {}",
            cycle.join(" -> ")
        )));
    }

    Ok(order)
}

fn find_cycle_path(
    remaining: &BTreeSet<String>,
    adj: &BTreeMap<String, BTreeSet<String>>,
) -> Vec<String> {
    let mut color: HashMap<String, u8> = HashMap::new(); // 0=unvisited, 1=stack, 2=done
    let mut stack: Vec<String> = Vec::new();

    fn dfs(
        u: &str,
        remaining: &BTreeSet<String>,
        adj: &BTreeMap<String, BTreeSet<String>>,
        color: &mut HashMap<String, u8>,
        stack: &mut Vec<String>,
    ) -> Option<Vec<String>> {
        color.insert(u.to_string(), 1);
        stack.push(u.to_string());
        if let Some(neighbors) = adj.get(u) {
            for v in neighbors {
                if !remaining.contains(v) {
                    continue;
                }
                match color.get(v).copied().unwrap_or(0) {
                    1 => {
                        let start = stack.iter().position(|x| x == v).unwrap_or(0);
                        let mut cycle = stack[start..].to_vec();
                        cycle.push(v.clone());
                        return Some(cycle);
                    }
                    0 => {
                        if let Some(found) = dfs(v, remaining, adj, color, stack) {
                            return Some(found);
                        }
                    }
                    _ => {}
                }
            }
        }
        stack.pop();
        color.insert(u.to_string(), 2);
        None
    }

    for node in remaining {
        if color.get(node).copied().unwrap_or(0) == 0 {
            if let Some(cycle) = dfs(node, remaining, adj, &mut color, &mut stack) {
                return cycle;
            }
        }
    }
    remaining.iter().cloned().collect()
}

/// Detect view-to-view references by scanning SQL identifiers (word-boundary match).
fn detect_view_dependencies(
    views: &BTreeMap<String, &ViewModel>,
    ignore_case: bool,
) -> BTreeMap<String, BTreeSet<String>> {
    let mut edges: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let names: Vec<(String, String)> = views
        .keys()
        .map(|k| (k.clone(), k.to_ascii_lowercase()))
        .collect();
    for (vname, vmodel) in views {
        let lower_sql = vmodel.ddl.to_ascii_lowercase();
        for (candidate, cand_low) in &names {
            if norm_key(candidate, ignore_case) == norm_key(vname, ignore_case) {
                continue;
            }
            if contains_sql_ident(&lower_sql, cand_low) {
                edges
                    .entry(candidate.clone())
                    .or_default()
                    .insert(vname.clone());
            }
        }
    }
    edges
}

fn contains_sql_ident(haystack_lower: &str, ident_lower: &str) -> bool {
    if ident_lower.is_empty() {
        return false;
    }
    let bytes = haystack_lower.as_bytes();
    let needle = ident_lower.as_bytes();
    let mut start = 0usize;
    while let Some(pos) = haystack_lower[start..].find(ident_lower) {
        let abs = start + pos;
        let before_ok = abs == 0 || !is_ident_char(bytes[abs - 1]);
        let after_idx = abs + needle.len();
        let after_ok = after_idx >= bytes.len() || !is_ident_char(bytes[after_idx]);
        if before_ok && after_ok {
            return true;
        }
        start = abs + 1;
    }
    false
}

fn is_ident_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn build_table_fk_edges(
    tables: &BTreeMap<String, &TableModel>,
    table_mappings: &BTreeMap<String, String>,
    ignore_case: bool,
) -> BTreeMap<String, BTreeSet<String>> {
    let key_to_name: HashMap<String, String> = tables
        .keys()
        .map(|k| (norm_key(k, ignore_case), k.clone()))
        .collect();
    let mut edges: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();

    for (tname, tmodel) in tables {
        for fk in &tmodel.structure.fks {
            let (_, raw_ref_table, _) = parse_fk_reference(&fk.references);
            if raw_ref_table.is_empty() {
                continue;
            }
            let mapped = remap_table_name(&raw_ref_table, table_mappings, ignore_case);
            let ref_key = norm_key(mapped, ignore_case);
            if let Some(parent_name) = key_to_name.get(&ref_key) {
                if parent_name != tname {
                    // parent -> child (parent created before child; self-FK A == A skipped!)
                    edges
                        .entry(parent_name.clone())
                        .or_default()
                        .insert(tname.clone());
                }
            }
        }
    }
    edges
}

// ── Core `diff_schemas` & `build_sync_plan` ─────────────────────────────────

fn compile_filter(regex_opt: Option<&str>) -> Result<Option<Regex>, DbError> {
    let Some(raw) = regex_opt.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    Regex::new(raw)
        .map(Some)
        .map_err(|e| DbError::QueryFailed(format!("Invalid table filter regex `{raw}`: {e}")))
}

fn matches_filter(re: Option<&Regex>, names: &[&str]) -> bool {
    let Some(re) = re else {
        return true;
    };
    names.iter().any(|n| re.is_match(n))
}

fn table_ddl_for_display(
    db: DatabaseType,
    schema: &str,
    table_name: &str,
    model: &TableModel,
    mappings: &BTreeMap<String, String>,
    options: &SchemaDiffOptions,
) -> String {
    if !model.ddl.trim().is_empty() && model.name == table_name {
        model.ddl.trim().to_string()
    } else {
        render_create_table_ddl(db, schema, table_name, &model.structure, mappings, options)
    }
}

/// Compare two introspected `SchemaModel` snapshots and produce a topologically ordered diff.
pub fn diff_schemas(
    source: &SchemaModel,
    target: &SchemaModel,
    options: &SchemaDiffOptions,
) -> Result<SchemaDiffResult, DbError> {
    if options.swap_direction {
        let mut flipped = options.clone();
        flipped.swap_direction = false;
        flipped.table_mappings = options
            .table_mappings
            .iter()
            .map(|(k, v)| (v.clone(), k.clone()))
            .collect();
        return diff_schemas(target, source, &flipped);
    }

    let filter = compile_filter(options.table_filter_regex.as_deref())?;
    let target_fp = compute_schema_fingerprint(target);
    let mut warnings = Vec::new();
    let mut objects: Vec<SchemaDiffObject> = Vec::new();
    let tgt_db = target.dialect;
    let tgt_schema = &target.schema_name;

    // 1. Validate FK cycles on source tables (for added tables) and target tables (for removed tables)
    //    Build normalized source->target table pairs respecting `table_mappings` & `ignore_case`.
    let mut tgt_tables_by_key: HashMap<String, (&String, &TableModel)> = HashMap::new();
    for (k, v) in &target.tables {
        tgt_tables_by_key.insert(norm_key(k, options.ignore_case), (k, v));
    }

    let mut matched_target_keys: HashSet<String> = HashSet::new();
    let mut effective_src_tables: BTreeMap<String, (&String, &TableModel)> = BTreeMap::new();
    for (sname, smodel) in &source.tables {
        let mapped_name = remap_table_name(sname, &options.table_mappings, options.ignore_case).to_string();
        if !matches_filter(filter.as_ref(), &[sname.as_str(), mapped_name.as_str()]) {
            continue;
        }
        effective_src_tables.insert(mapped_name, (sname, smodel));
    }

    // Track added & removed tables to verify topological sortability (rejects mutual FK cycles A <-> B).
    let mut added_table_models: BTreeMap<String, &TableModel> = BTreeMap::new();
    let mut removed_table_models: BTreeMap<String, &TableModel> = BTreeMap::new();

    for (effective_name, (src_orig_name, src_tbl)) in &effective_src_tables {
        let key = norm_key(effective_name, options.ignore_case);
        match tgt_tables_by_key.get(&key) {
            None => {
                added_table_models.insert(effective_name.clone(), *src_tbl);
            }
            Some((tgt_orig_name, _)) => {
                matched_target_keys.insert(key);
                let _ = (src_orig_name, tgt_orig_name);
            }
        }
    }
    for (tname, tmodel) in &target.tables {
        let key = norm_key(tname, options.ignore_case);
        if matched_target_keys.contains(&key) {
            continue;
        }
        if !matches_filter(filter.as_ref(), &[tname.as_str()]) {
            continue;
        }
        removed_table_models.insert(tname.clone(), tmodel);
    }

    // Verify no mutual FK cycles in added tables or removed tables (self-FK A -> A is allowed!).
    let added_fk_edges = build_table_fk_edges(&added_table_models, &options.table_mappings, options.ignore_case);
    let added_nodes: BTreeSet<String> = added_table_models.keys().cloned().collect();
    let added_order = toposort_nodes(&added_nodes, &added_fk_edges, "foreign key")?;

    let removed_fk_edges = build_table_fk_edges(&removed_table_models, &BTreeMap::new(), options.ignore_case);
    let removed_nodes: BTreeSet<String> = removed_table_models.keys().cloned().collect();
    let _removed_order = toposort_nodes(&removed_nodes, &removed_fk_edges, "foreign key")?;

    // 2. Sequences
    if options.include_sequences {
        let tgt_seqs: HashMap<String, (&String, &SequenceModel)> = target
            .sequences
            .iter()
            .map(|(k, v)| (norm_key(k, options.ignore_case), (k, v)))
            .collect();
        let mut seen_tgt_seqs: HashSet<String> = HashSet::new();

        for (sname, smodel) in &source.sequences {
            if !matches_filter(filter.as_ref(), &[sname.as_str()]) {
                continue;
            }
            let key = norm_key(sname, options.ignore_case);
            let src_ddl = if smodel.ddl.trim().is_empty() {
                format!("CREATE SEQUENCE {};", qualify_obj(tgt_db, tgt_schema, sname))
            } else {
                ensure_semicolon(&smodel.ddl)
            };
            match tgt_seqs.get(&key) {
                None => {
                    objects.push(SchemaDiffObject {
                        id: format!("sequence:{sname}"),
                        object_type: DiffObjectKind::Sequence,
                        schema: tgt_schema.clone(),
                        name: sname.clone(),
                        parent_table: None,
                        source_name: Some(sname.clone()),
                        target_name: Some(sname.clone()),
                        change_kind: DiffChangeKind::Added,
                        destructive: false,
                        destructive_reasons: Vec::new(),
                        source_ddl: src_ddl,
                        target_ddl: "-- Target schema does not contain this sequence".into(),
                        summary: format!("Add sequence {sname}"),
                        dependencies: Vec::new(),
                    });
                }
                Some((tname, tmodel)) => {
                    seen_tgt_seqs.insert(key);
                    let tgt_ddl = if tmodel.ddl.trim().is_empty() {
                        format!("CREATE SEQUENCE {};", qualify_obj(tgt_db, tgt_schema, tname))
                    } else {
                        ensure_semicolon(&tmodel.ddl)
                    };
                    if normalize_sql_for_compare(&src_ddl, options.ignore_case)
                        != normalize_sql_for_compare(&tgt_ddl, options.ignore_case)
                    {
                        objects.push(SchemaDiffObject {
                            id: format!("sequence:{tname}"),
                            object_type: DiffObjectKind::Sequence,
                            schema: tgt_schema.clone(),
                            name: (*tname).clone(),
                            parent_table: None,
                            source_name: Some(sname.clone()),
                            target_name: Some((*tname).clone()),
                            change_kind: DiffChangeKind::Modified,
                            destructive: false,
                            destructive_reasons: Vec::new(),
                            source_ddl: src_ddl,
                            target_ddl: tgt_ddl,
                            summary: format!("Modify sequence {tname}"),
                            dependencies: Vec::new(),
                        });
                    }
                }
            }
        }
        for (tname, tmodel) in &target.sequences {
            let key = norm_key(tname, options.ignore_case);
            if seen_tgt_seqs.contains(&key) || !matches_filter(filter.as_ref(), &[tname.as_str()]) {
                continue;
            }
            let tgt_ddl = if tmodel.ddl.trim().is_empty() {
                format!("CREATE SEQUENCE {};", qualify_obj(tgt_db, tgt_schema, tname))
            } else {
                ensure_semicolon(&tmodel.ddl)
            };
            objects.push(SchemaDiffObject {
                id: format!("sequence:{tname}"),
                object_type: DiffObjectKind::Sequence,
                schema: tgt_schema.clone(),
                name: tname.clone(),
                parent_table: None,
                source_name: None,
                target_name: Some(tname.clone()),
                change_kind: DiffChangeKind::Removed,
                destructive: true,
                destructive_reasons: vec![format!("DROP SEQUENCE {tname}")],
                source_ddl: "-- Removed in source schema".into(),
                target_ddl: tgt_ddl,
                summary: format!("Drop sequence {tname}"),
                dependencies: Vec::new(),
            });
        }
    }

    // 3. Tables (Added in topological parent->child order, Modified, Removed) + Child objects (Indexes/FKs/Constraints/Triggers)
    for tname in &added_order {
        let (src_orig, src_tbl) = effective_src_tables[tname];
        let mut deps = Vec::new();
        for fk in &src_tbl.structure.fks {
            let (_, rt, _) = parse_fk_reference(&fk.references);
            let mapped_ref = remap_table_name(&rt, &options.table_mappings, options.ignore_case);
            if norm_key(mapped_ref, options.ignore_case) != norm_key(tname, options.ignore_case)
                && added_table_models.contains_key(mapped_ref)
            {
                let dep_id = format!("table:{mapped_ref}");
                if !deps.contains(&dep_id) {
                    deps.push(dep_id);
                }
            }
        }
        let src_ddl = render_create_table_ddl(
            tgt_db,
            tgt_schema,
            tname,
            &src_tbl.structure,
            &options.table_mappings,
            options,
        );
        objects.push(SchemaDiffObject {
            id: format!("table:{tname}"),
            object_type: DiffObjectKind::Table,
            schema: tgt_schema.clone(),
            name: tname.clone(),
            parent_table: None,
            source_name: Some(src_orig.clone()),
            target_name: Some(tname.clone()),
            change_kind: DiffChangeKind::Added,
            destructive: false,
            destructive_reasons: Vec::new(),
            source_ddl: src_ddl,
            target_ddl: "-- Target schema does not contain this table".into(),
            summary: format!("Create table {tname} ({} columns)", src_tbl.structure.columns.len()),
            dependencies: deps,
        });

        // Emit explicit non-PK indexes on the newly added table as dependent Index objects.
        for ix in &src_tbl.structure.indexes {
            if is_auto_index(ix) {
                continue;
            }
            let ix_ddl = format_create_index_sql(tgt_db, tgt_schema, tname, ix);
            objects.push(SchemaDiffObject {
                id: format!("index:{tname}.{}", ix.name),
                object_type: DiffObjectKind::Index,
                schema: tgt_schema.clone(),
                name: ix.name.clone(),
                parent_table: Some(tname.clone()),
                source_name: Some(ix.name.clone()),
                target_name: Some(ix.name.clone()),
                change_kind: DiffChangeKind::Added,
                destructive: false,
                destructive_reasons: Vec::new(),
                source_ddl: ix_ddl,
                target_ddl: "-- Target schema does not contain this index".into(),
                summary: format!("Create index {} on {tname}", ix.name),
                dependencies: vec![format!("table:{tname}")],
            });
        }

        // Emit triggers on the newly added table as dependent Trigger objects.
        if options.include_triggers {
            for trg in &src_tbl.structure.triggers {
                let trg_ddl = src_tbl
                    .trigger_ddls
                    .get(&trg.name)
                    .map(|s| ensure_semicolon(s))
                    .unwrap_or_else(|| {
                        format!(
                            "-- Trigger {} on {tname} ({} {})",
                            trg.name,
                            trg.timing.as_deref().unwrap_or("AFTER"),
                            trg.event.as_deref().unwrap_or("INSERT")
                        )
                    });
                objects.push(SchemaDiffObject {
                    id: format!("trigger:{tname}.{}", trg.name),
                    object_type: DiffObjectKind::Trigger,
                    schema: tgt_schema.clone(),
                    name: trg.name.clone(),
                    parent_table: Some(tname.clone()),
                    source_name: Some(trg.name.clone()),
                    target_name: Some(trg.name.clone()),
                    change_kind: DiffChangeKind::Added,
                    destructive: false,
                    destructive_reasons: Vec::new(),
                    source_ddl: trg_ddl,
                    target_ddl: "-- Target schema does not contain this trigger".into(),
                    summary: format!("Create trigger {} on {tname}", trg.name),
                    dependencies: vec![format!("table:{tname}")],
                });
            }
        }
    }

    // Matched tables (present in both source & target)
    for (effective_name, (src_orig_name, src_tbl)) in &effective_src_tables {
        let key = norm_key(effective_name, options.ignore_case);
        let Some((tgt_orig_name, tgt_tbl)) = tgt_tables_by_key.get(&key) else {
            continue;
        };
        let tname = (*tgt_orig_name).as_str();
        let col_diff = analyze_table_column_diff(
            tgt_db,
            tgt_schema,
            tname,
            &src_tbl.structure,
            &tgt_tbl.structure,
            options,
        );
        warnings.extend(col_diff.warnings.clone());

        let has_col_changes = !col_diff.added_cols.is_empty()
            || !col_diff.removed_cols.is_empty()
            || !col_diff.modified_cols.is_empty()
            || col_diff.order_changed
            || col_diff.comment_changed;
        if has_col_changes {
            let mut parts = Vec::new();
            if !col_diff.added_cols.is_empty() {
                parts.push(format!("+{} col", col_diff.added_cols.len()));
            }
            if !col_diff.removed_cols.is_empty() {
                parts.push(format!("-{} col", col_diff.removed_cols.len()));
            }
            if !col_diff.modified_cols.is_empty() {
                parts.push(format!("~{} col", col_diff.modified_cols.len()));
            }
            if col_diff.order_changed {
                parts.push("column order".into());
            }
            if col_diff.comment_changed {
                parts.push("comment".into());
            }
            let src_ddl = table_ddl_for_display(
                tgt_db,
                tgt_schema,
                tname,
                src_tbl,
                &options.table_mappings,
                options,
            );
            let tgt_ddl = table_ddl_for_display(
                tgt_db,
                tgt_schema,
                tname,
                tgt_tbl,
                &BTreeMap::new(),
                options,
            );
            objects.push(SchemaDiffObject {
                id: format!("table:{tname}"),
                object_type: DiffObjectKind::Table,
                schema: tgt_schema.clone(),
                name: tname.to_string(),
                parent_table: None,
                source_name: Some((*src_orig_name).clone()),
                target_name: Some(tname.to_string()),
                change_kind: DiffChangeKind::Modified,
                destructive: !col_diff.destructive_reasons.is_empty(),
                destructive_reasons: col_diff.destructive_reasons.clone(),
                source_ddl: src_ddl,
                target_ddl: tgt_ddl,
                summary: format!("Alter table {tname}: {}", parts.join(", ")),
                dependencies: Vec::new(),
            });
        }

        // Diff Indexes on matched table
        let src_idxs: BTreeMap<String, &IndexDef> = src_tbl
            .structure
            .indexes
            .iter()
            .filter(|ix| !is_auto_index(ix))
            .map(|ix| (norm_key(&ix.name, options.ignore_case), ix))
            .collect();
        let tgt_idxs: BTreeMap<String, &IndexDef> = tgt_tbl
            .structure
            .indexes
            .iter()
            .filter(|ix| !is_auto_index(ix))
            .map(|ix| (norm_key(&ix.name, options.ignore_case), ix))
            .collect();
        for (ikey, six) in &src_idxs {
            let s_ddl = format_create_index_sql(tgt_db, tgt_schema, tname, six);
            match tgt_idxs.get(ikey) {
                None => {
                    objects.push(SchemaDiffObject {
                        id: format!("index:{tname}.{}", six.name),
                        object_type: DiffObjectKind::Index,
                        schema: tgt_schema.clone(),
                        name: six.name.clone(),
                        parent_table: Some(tname.to_string()),
                        source_name: Some(six.name.clone()),
                        target_name: Some(six.name.clone()),
                        change_kind: DiffChangeKind::Added,
                        destructive: false,
                        destructive_reasons: Vec::new(),
                        source_ddl: s_ddl,
                        target_ddl: "-- Target schema does not contain this index".into(),
                        summary: format!("Create index {} on {tname}", six.name),
                        dependencies: if has_col_changes {
                            vec![format!("table:{tname}")]
                        } else {
                            Vec::new()
                        },
                    });
                }
                Some(tix) => {
                    let same = six.unique == tix.unique
                        && normalize_index_columns(six, options.ignore_case)
                            == normalize_index_columns(tix, options.ignore_case)
                        && normalize_sql_for_compare(
                            six.predicate.as_deref().unwrap_or(""),
                            options.ignore_case,
                        ) == normalize_sql_for_compare(
                            tix.predicate.as_deref().unwrap_or(""),
                            options.ignore_case,
                        );
                    if !same {
                        let t_ddl = format_create_index_sql(tgt_db, tgt_schema, tname, tix);
                        objects.push(SchemaDiffObject {
                            id: format!("index:{tname}.{}", tix.name),
                            object_type: DiffObjectKind::Index,
                            schema: tgt_schema.clone(),
                            name: tix.name.clone(),
                            parent_table: Some(tname.to_string()),
                            source_name: Some(six.name.clone()),
                            target_name: Some(tix.name.clone()),
                            change_kind: DiffChangeKind::Modified,
                            destructive: false,
                            destructive_reasons: Vec::new(),
                            source_ddl: s_ddl,
                            target_ddl: t_ddl,
                            summary: format!("Rebuild index {} on {tname}", tix.name),
                            dependencies: if has_col_changes {
                                vec![format!("table:{tname}")]
                            } else {
                                Vec::new()
                            },
                        });
                    }
                }
            }
        }
        for (ikey, tix) in &tgt_idxs {
            if src_idxs.contains_key(ikey) {
                continue;
            }
            let t_ddl = format_create_index_sql(tgt_db, tgt_schema, tname, tix);
            objects.push(SchemaDiffObject {
                id: format!("index:{tname}.{}", tix.name),
                object_type: DiffObjectKind::Index,
                schema: tgt_schema.clone(),
                name: tix.name.clone(),
                parent_table: Some(tname.to_string()),
                source_name: None,
                target_name: Some(tix.name.clone()),
                change_kind: DiffChangeKind::Removed,
                destructive: false,
                destructive_reasons: Vec::new(),
                source_ddl: "-- Removed in source schema".into(),
                target_ddl: t_ddl,
                summary: format!("Drop index {} on {tname}", tix.name),
                dependencies: Vec::new(),
            });
        }

        // Diff Foreign Keys on matched table
        let src_fks: BTreeMap<String, &ForeignKeyDef> = src_tbl
            .structure
            .fks
            .iter()
            .map(|f| (fk_identity(f, tname, options.ignore_case), f))
            .collect();
        let tgt_fks: BTreeMap<String, &ForeignKeyDef> = tgt_tbl
            .structure
            .fks
            .iter()
            .map(|f| (fk_identity(f, tname, options.ignore_case), f))
            .collect();
        for (fkey, sfk) in &src_fks {
            let disp = fk_display_name(sfk, tname);
            let s_ddl = format_add_fk_sql(tgt_db, tgt_schema, tname, sfk, &options.table_mappings);
            let (_, s_rt, s_rc) = parse_fk_reference(&sfk.references);
            let s_mapped_rt = remap_table_name(&s_rt, &options.table_mappings, options.ignore_case);
            match tgt_fks.get(fkey) {
                None => {
                    objects.push(SchemaDiffObject {
                        id: format!("fk:{tname}.{disp}"),
                        object_type: DiffObjectKind::ForeignKey,
                        schema: tgt_schema.clone(),
                        name: disp.clone(),
                        parent_table: Some(tname.to_string()),
                        source_name: Some(disp.clone()),
                        target_name: Some(disp),
                        change_kind: DiffChangeKind::Added,
                        destructive: false,
                        destructive_reasons: Vec::new(),
                        source_ddl: s_ddl,
                        target_ddl: "-- Target schema does not contain this foreign key".into(),
                        summary: format!("Add foreign key on {tname}.{}", sfk.column),
                        dependencies: if added_table_models.contains_key(s_mapped_rt) {
                            vec![format!("table:{s_mapped_rt}")]
                        } else {
                            Vec::new()
                        },
                    });
                }
                Some(tfk) => {
                    let (_, t_rt, t_rc) = parse_fk_reference(&tfk.references);
                    let same = norm_key(&sfk.column, options.ignore_case)
                        == norm_key(&tfk.column, options.ignore_case)
                        && norm_key(s_mapped_rt, options.ignore_case)
                            == norm_key(&t_rt, options.ignore_case)
                        && norm_key(&s_rc, options.ignore_case) == norm_key(&t_rc, options.ignore_case)
                        && normalize_fk_action(&sfk.on_delete) == normalize_fk_action(&tfk.on_delete)
                        && normalize_fk_action(&sfk.on_update) == normalize_fk_action(&tfk.on_update);
                    if !same {
                        let t_ddl = format_add_fk_sql(tgt_db, tgt_schema, tname, tfk, &BTreeMap::new());
                        let t_disp = fk_display_name(tfk, tname);
                        objects.push(SchemaDiffObject {
                            id: format!("fk:{tname}.{t_disp}"),
                            object_type: DiffObjectKind::ForeignKey,
                            schema: tgt_schema.clone(),
                            name: t_disp.clone(),
                            parent_table: Some(tname.to_string()),
                            source_name: Some(disp),
                            target_name: Some(t_disp),
                            change_kind: DiffChangeKind::Modified,
                            destructive: false,
                            destructive_reasons: Vec::new(),
                            source_ddl: s_ddl,
                            target_ddl: t_ddl,
                            summary: format!("Modify foreign key on {tname}.{}", sfk.column),
                            dependencies: Vec::new(),
                        });
                    }
                }
            }
        }
        for (fkey, tfk) in &tgt_fks {
            if src_fks.contains_key(fkey) {
                continue;
            }
            let t_disp = fk_display_name(tfk, tname);
            let t_ddl = format_add_fk_sql(tgt_db, tgt_schema, tname, tfk, &BTreeMap::new());
            objects.push(SchemaDiffObject {
                id: format!("fk:{tname}.{t_disp}"),
                object_type: DiffObjectKind::ForeignKey,
                schema: tgt_schema.clone(),
                name: t_disp.clone(),
                parent_table: Some(tname.to_string()),
                source_name: None,
                target_name: Some(t_disp),
                change_kind: DiffChangeKind::Removed,
                destructive: false,
                destructive_reasons: Vec::new(),
                source_ddl: "-- Removed in source schema".into(),
                target_ddl: t_ddl,
                summary: format!("Drop foreign key on {tname}.{}", tfk.column),
                dependencies: Vec::new(),
            });
        }

        // Diff Constraints (CHECK / UNIQUE) on matched table
        let src_cons: BTreeMap<String, &ConstraintDef> = src_tbl
            .structure
            .constraints
            .iter()
            .filter(|c| !c.kind.eq_ignore_ascii_case("PRIMARY KEY"))
            .map(|c| (norm_key(&c.name, options.ignore_case), c))
            .collect();
        let tgt_cons: BTreeMap<String, &ConstraintDef> = tgt_tbl
            .structure
            .constraints
            .iter()
            .filter(|c| !c.kind.eq_ignore_ascii_case("PRIMARY KEY"))
            .map(|c| (norm_key(&c.name, options.ignore_case), c))
            .collect();
        for (ckey, scon) in &src_cons {
            let s_ddl = format_add_constraint_sql(tgt_db, tgt_schema, tname, scon).unwrap_or_default();
            match tgt_cons.get(ckey) {
                None => {
                    objects.push(SchemaDiffObject {
                        id: format!("constraint:{tname}.{}", scon.name),
                        object_type: DiffObjectKind::Constraint,
                        schema: tgt_schema.clone(),
                        name: scon.name.clone(),
                        parent_table: Some(tname.to_string()),
                        source_name: Some(scon.name.clone()),
                        target_name: Some(scon.name.clone()),
                        change_kind: DiffChangeKind::Added,
                        destructive: false,
                        destructive_reasons: Vec::new(),
                        source_ddl: s_ddl,
                        target_ddl: "-- Target schema does not contain this constraint".into(),
                        summary: format!("Add constraint {} on {tname}", scon.name),
                        dependencies: Vec::new(),
                    });
                }
                Some(tcon) => {
                    let same = scon.kind.eq_ignore_ascii_case(&tcon.kind)
                        && normalize_constraint_expr(&scon.expression, options.ignore_case)
                            == normalize_constraint_expr(&tcon.expression, options.ignore_case);
                    if !same {
                        let t_ddl =
                            format_add_constraint_sql(tgt_db, tgt_schema, tname, tcon).unwrap_or_default();
                        objects.push(SchemaDiffObject {
                            id: format!("constraint:{tname}.{}", tcon.name),
                            object_type: DiffObjectKind::Constraint,
                            schema: tgt_schema.clone(),
                            name: tcon.name.clone(),
                            parent_table: Some(tname.to_string()),
                            source_name: Some(scon.name.clone()),
                            target_name: Some(tcon.name.clone()),
                            change_kind: DiffChangeKind::Modified,
                            destructive: false,
                            destructive_reasons: Vec::new(),
                            source_ddl: s_ddl,
                            target_ddl: t_ddl,
                            summary: format!("Modify constraint {} on {tname}", tcon.name),
                            dependencies: Vec::new(),
                        });
                    }
                }
            }
        }
        for (ckey, tcon) in &tgt_cons {
            if src_cons.contains_key(ckey) {
                continue;
            }
            let t_ddl = format_add_constraint_sql(tgt_db, tgt_schema, tname, tcon).unwrap_or_default();
            objects.push(SchemaDiffObject {
                id: format!("constraint:{tname}.{}", tcon.name),
                object_type: DiffObjectKind::Constraint,
                schema: tgt_schema.clone(),
                name: tcon.name.clone(),
                parent_table: Some(tname.to_string()),
                source_name: None,
                target_name: Some(tcon.name.clone()),
                change_kind: DiffChangeKind::Removed,
                destructive: false,
                destructive_reasons: Vec::new(),
                source_ddl: "-- Removed in source schema".into(),
                target_ddl: t_ddl,
                summary: format!("Drop constraint {} on {tname}", tcon.name),
                dependencies: Vec::new(),
            });
        }

        // Diff Triggers on matched table
        if options.include_triggers {
            let src_trgs: BTreeMap<String, (&str, Option<&String>)> = src_tbl
                .structure
                .triggers
                .iter()
                .map(|tr| {
                    (
                        norm_key(&tr.name, options.ignore_case),
                        (tr.name.as_str(), src_tbl.trigger_ddls.get(&tr.name)),
                    )
                })
                .collect();
            let tgt_trgs: BTreeMap<String, (&str, Option<&String>)> = tgt_tbl
                .structure
                .triggers
                .iter()
                .map(|tr| {
                    (
                        norm_key(&tr.name, options.ignore_case),
                        (tr.name.as_str(), tgt_tbl.trigger_ddls.get(&tr.name)),
                    )
                })
                .collect();

            for (tr_key, (s_tr_name, s_tr_ddl)) in &src_trgs {
                let s_ddl = s_tr_ddl
                    .map(|d| ensure_semicolon(d))
                    .unwrap_or_else(|| format!("-- Trigger {s_tr_name} on {tname}"));
                match tgt_trgs.get(tr_key) {
                    None => {
                        objects.push(SchemaDiffObject {
                            id: format!("trigger:{tname}.{s_tr_name}"),
                            object_type: DiffObjectKind::Trigger,
                            schema: tgt_schema.clone(),
                            name: (*s_tr_name).to_string(),
                            parent_table: Some(tname.to_string()),
                            source_name: Some((*s_tr_name).to_string()),
                            target_name: Some((*s_tr_name).to_string()),
                            change_kind: DiffChangeKind::Added,
                            destructive: false,
                            destructive_reasons: Vec::new(),
                            source_ddl: s_ddl,
                            target_ddl: "-- Target schema does not contain this trigger".into(),
                            summary: format!("Create trigger {s_tr_name} on {tname}"),
                            dependencies: if has_col_changes {
                                vec![format!("table:{tname}")]
                            } else {
                                Vec::new()
                            },
                        });
                    }
                    Some((t_tr_name, t_tr_ddl)) => {
                        let t_ddl = t_tr_ddl
                            .map(|d| ensure_semicolon(d))
                            .unwrap_or_else(|| format!("-- Trigger {t_tr_name} on {tname}"));
                        if normalize_sql_for_compare(&s_ddl, options.ignore_case)
                            != normalize_sql_for_compare(&t_ddl, options.ignore_case)
                        {
                            objects.push(SchemaDiffObject {
                                id: format!("trigger:{tname}.{t_tr_name}"),
                                object_type: DiffObjectKind::Trigger,
                                schema: tgt_schema.clone(),
                                name: (*t_tr_name).to_string(),
                                parent_table: Some(tname.to_string()),
                                source_name: Some((*s_tr_name).to_string()),
                                target_name: Some((*t_tr_name).to_string()),
                                change_kind: DiffChangeKind::Modified,
                                destructive: false,
                                destructive_reasons: Vec::new(),
                                source_ddl: s_ddl,
                                target_ddl: t_ddl,
                                summary: format!("Update trigger {t_tr_name} on {tname}"),
                                dependencies: Vec::new(),
                            });
                        }
                    }
                }
            }
            for (tr_key, (t_tr_name, t_tr_ddl)) in &tgt_trgs {
                if src_trgs.contains_key(tr_key) {
                    continue;
                }
                let t_ddl = t_tr_ddl
                    .map(|d| ensure_semicolon(d))
                    .unwrap_or_else(|| format!("-- Trigger {t_tr_name} on {tname}"));
                objects.push(SchemaDiffObject {
                    id: format!("trigger:{tname}.{t_tr_name}"),
                    object_type: DiffObjectKind::Trigger,
                    schema: tgt_schema.clone(),
                    name: (*t_tr_name).to_string(),
                    parent_table: Some(tname.to_string()),
                    source_name: None,
                    target_name: Some((*t_tr_name).to_string()),
                    change_kind: DiffChangeKind::Removed,
                    destructive: false,
                    destructive_reasons: Vec::new(),
                    source_ddl: "-- Removed in source schema".into(),
                    target_ddl: t_ddl,
                    summary: format!("Drop trigger {t_tr_name} on {tname}"),
                    dependencies: Vec::new(),
                });
            }
        }
    }

    // Removed tables (exist only in target)
    for (tname, tgt_tbl) in &removed_table_models {
        let tgt_ddl = table_ddl_for_display(
            tgt_db,
            tgt_schema,
            tname,
            tgt_tbl,
            &BTreeMap::new(),
            options,
        );
        objects.push(SchemaDiffObject {
            id: format!("table:{tname}"),
            object_type: DiffObjectKind::Table,
            schema: tgt_schema.clone(),
            name: tname.clone(),
            parent_table: None,
            source_name: None,
            target_name: Some(tname.clone()),
            change_kind: DiffChangeKind::Removed,
            destructive: true,
            destructive_reasons: vec![format!("DROP TABLE {tname}")],
            source_ddl: "-- Removed in source schema".into(),
            target_ddl: tgt_ddl,
            summary: format!("Drop table {tname}"),
            dependencies: Vec::new(),
        });
    }

    // 4. Views
    if options.include_views {
        let tgt_views: HashMap<String, (&String, &ViewModel)> = target
            .views
            .iter()
            .map(|(k, v)| (norm_key(k, options.ignore_case), (k, v)))
            .collect();
        let mut seen_views: HashSet<String> = HashSet::new();

        for (vname, vmodel) in &source.views {
            if !matches_filter(filter.as_ref(), &[vname.as_str()]) {
                continue;
            }
            let key = norm_key(vname, options.ignore_case);
            let s_ddl = ensure_semicolon(&vmodel.ddl);
            match tgt_views.get(&key) {
                None => {
                    objects.push(SchemaDiffObject {
                        id: format!("view:{vname}"),
                        object_type: DiffObjectKind::View,
                        schema: tgt_schema.clone(),
                        name: vname.clone(),
                        parent_table: None,
                        source_name: Some(vname.clone()),
                        target_name: Some(vname.clone()),
                        change_kind: DiffChangeKind::Added,
                        destructive: false,
                        destructive_reasons: Vec::new(),
                        source_ddl: s_ddl,
                        target_ddl: "-- Target schema does not contain this view".into(),
                        summary: format!("Create view {vname}"),
                        dependencies: Vec::new(),
                    });
                }
                Some((tv_name, tv_model)) => {
                    seen_views.insert(key);
                    let t_ddl = ensure_semicolon(&tv_model.ddl);
                    if normalize_sql_for_compare(&s_ddl, options.ignore_case)
                        != normalize_sql_for_compare(&t_ddl, options.ignore_case)
                    {
                        objects.push(SchemaDiffObject {
                            id: format!("view:{tv_name}"),
                            object_type: DiffObjectKind::View,
                            schema: tgt_schema.clone(),
                            name: (*tv_name).clone(),
                            parent_table: None,
                            source_name: Some(vname.clone()),
                            target_name: Some((*tv_name).clone()),
                            change_kind: DiffChangeKind::Modified,
                            destructive: false,
                            destructive_reasons: Vec::new(),
                            source_ddl: s_ddl,
                            target_ddl: t_ddl,
                            summary: format!("Update view {tv_name}"),
                            dependencies: Vec::new(),
                        });
                    }
                }
            }
        }
        for (tv_name, tv_model) in &target.views {
            let key = norm_key(tv_name, options.ignore_case);
            if seen_views.contains(&key) || !matches_filter(filter.as_ref(), &[tv_name.as_str()]) {
                continue;
            }
            objects.push(SchemaDiffObject {
                id: format!("view:{tv_name}"),
                object_type: DiffObjectKind::View,
                schema: tgt_schema.clone(),
                name: tv_name.clone(),
                parent_table: None,
                source_name: None,
                target_name: Some(tv_name.clone()),
                change_kind: DiffChangeKind::Removed,
                destructive: false,
                destructive_reasons: Vec::new(),
                source_ddl: "-- Removed in source schema".into(),
                target_ddl: ensure_semicolon(&tv_model.ddl),
                summary: format!("Drop view {tv_name}"),
                dependencies: Vec::new(),
            });
        }
    }

    // 5. Functions / Procedures
    if options.include_functions {
        let tgt_fns: HashMap<String, (&String, &RoutineModel)> = target
            .functions
            .iter()
            .map(|(k, v)| (norm_key(k, options.ignore_case), (k, v)))
            .collect();
        let mut seen_fns: HashSet<String> = HashSet::new();

        for (fname, fmodel) in &source.functions {
            if !matches_filter(filter.as_ref(), &[fname.as_str()]) {
                continue;
            }
            let key = norm_key(fname, options.ignore_case);
            let s_ddl = ensure_semicolon(&fmodel.ddl);
            match tgt_fns.get(&key) {
                None => {
                    objects.push(SchemaDiffObject {
                        id: format!("function:{fname}"),
                        object_type: DiffObjectKind::Function,
                        schema: tgt_schema.clone(),
                        name: fname.clone(),
                        parent_table: None,
                        source_name: Some(fname.clone()),
                        target_name: Some(fname.clone()),
                        change_kind: DiffChangeKind::Added,
                        destructive: false,
                        destructive_reasons: Vec::new(),
                        source_ddl: s_ddl,
                        target_ddl: "-- Target schema does not contain this routine".into(),
                        summary: format!("Create {} {fname}", fmodel.kind),
                        dependencies: Vec::new(),
                    });
                }
                Some((tf_name, tf_model)) => {
                    seen_fns.insert(key);
                    let t_ddl = ensure_semicolon(&tf_model.ddl);
                    if normalize_sql_for_compare(&s_ddl, options.ignore_case)
                        != normalize_sql_for_compare(&t_ddl, options.ignore_case)
                    {
                        objects.push(SchemaDiffObject {
                            id: format!("function:{tf_name}"),
                            object_type: DiffObjectKind::Function,
                            schema: tgt_schema.clone(),
                            name: (*tf_name).clone(),
                            parent_table: None,
                            source_name: Some(fname.clone()),
                            target_name: Some((*tf_name).clone()),
                            change_kind: DiffChangeKind::Modified,
                            destructive: false,
                            destructive_reasons: Vec::new(),
                            source_ddl: s_ddl,
                            target_ddl: t_ddl,
                            summary: format!("Update {} {tf_name}", tf_model.kind),
                            dependencies: Vec::new(),
                        });
                    }
                }
            }
        }
        for (tf_name, tf_model) in &target.functions {
            let key = norm_key(tf_name, options.ignore_case);
            if seen_fns.contains(&key) || !matches_filter(filter.as_ref(), &[tf_name.as_str()]) {
                continue;
            }
            objects.push(SchemaDiffObject {
                id: format!("function:{tf_name}"),
                object_type: DiffObjectKind::Function,
                schema: tgt_schema.clone(),
                name: tf_name.clone(),
                parent_table: None,
                source_name: None,
                target_name: Some(tf_name.clone()),
                change_kind: DiffChangeKind::Removed,
                destructive: false,
                destructive_reasons: Vec::new(),
                source_ddl: "-- Removed in source schema".into(),
                target_ddl: ensure_semicolon(&tf_model.ddl),
                summary: format!("Drop {} {tf_name}", tf_model.kind),
                dependencies: Vec::new(),
            });
        }
    }

    let summary = summarize_objects(&objects);
    let impact_report = build_impact_report(&objects, &[]);

    Ok(SchemaDiffResult {
        objects,
        summary,
        impact_report,
        target_fingerprint: target_fp,
        warnings,
    })
}

fn summarize_objects(objects: &[SchemaDiffObject]) -> SchemaDiffSummary {
    let mut added = 0usize;
    let mut removed = 0usize;
    let mut modified = 0usize;
    let mut destructive = 0usize;
    for o in objects {
        match o.change_kind {
            DiffChangeKind::Added => added += 1,
            DiffChangeKind::Removed => removed += 1,
            DiffChangeKind::Modified => modified += 1,
        }
        if o.destructive {
            destructive += 1;
        }
    }
    SchemaDiffSummary {
        added,
        removed,
        modified,
        total: objects.len(),
        destructive,
    }
}

fn build_impact_report(
    objects: &[SchemaDiffObject],
    extra_warnings: &[(String, Vec<String>)],
) -> SchemaDiffImpactReport {
    let warn_map: HashMap<&str, &[String]> = extra_warnings
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_slice()))
        .collect();
    let mut destructive_count = 0usize;
    let mut items = Vec::with_capacity(objects.len());
    for obj in objects {
        if obj.destructive {
            destructive_count += 1;
        }
        items.push(SchemaDiffImpactItem {
            object_id: obj.id.clone(),
            object_type: obj.object_type,
            name: obj.name.clone(),
            change_kind: obj.change_kind,
            destructive: obj.destructive,
            reasons: obj.destructive_reasons.clone(),
            warnings: warn_map
                .get(obj.id.as_str())
                .map(|w| w.to_vec())
                .unwrap_or_default(),
        });
    }
    SchemaDiffImpactReport {
        total_objects: items.len(),
        destructive_count,
        has_destructive: destructive_count > 0,
        items,
    }
}

/// Build topologically ordered sync statements, rollback statements, irreversible-object list,
/// and impact report for `selected_object_ids`.
pub fn build_sync_plan(
    source: &SchemaModel,
    target: &SchemaModel,
    diff: &SchemaDiffResult,
    selected_object_ids: &[String],
    enable_rollback: bool,
    options: &SchemaDiffOptions,
) -> Result<BuiltSyncPlan, DbError> {
    if options.swap_direction {
        let mut flipped = options.clone();
        flipped.swap_direction = false;
        flipped.table_mappings = options
            .table_mappings
            .iter()
            .map(|(k, v)| (v.clone(), k.clone()))
            .collect();
        return build_sync_plan(target, source, diff, selected_object_ids, enable_rollback, &flipped);
    }

    let selected_set: HashSet<&str> = selected_object_ids.iter().map(String::as_str).collect();
    let selected_objs: Vec<&SchemaDiffObject> = diff
        .objects
        .iter()
        .filter(|o| selected_set.contains(o.id.as_str()))
        .collect();

    let tgt_db = target.dialect;
    let tgt_schema = &target.schema_name;
    let transactional_ddl = profile_for_database_type(tgt_db).supports_transactional_ddl;

    // Split into drops (Removed) and creates/modifications (Added | Modified)
    let mut drop_objs: Vec<&SchemaDiffObject> = Vec::new();
    let mut apply_objs: Vec<&SchemaDiffObject> = Vec::new();
    for obj in &selected_objs {
        match obj.change_kind {
            DiffChangeKind::Removed => drop_objs.push(*obj),
            DiffChangeKind::Added | DiffChangeKind::Modified => apply_objs.push(*obj),
        }
    }

    // Topological sort for Added tables (parent -> child) and Removed tables (child -> parent)
    let mut added_tables_map: BTreeMap<String, &TableModel> = BTreeMap::new();
    for obj in &apply_objs {
        if obj.object_type == DiffObjectKind::Table && obj.change_kind == DiffChangeKind::Added {
            let src_name = obj.source_name.as_deref().unwrap_or(&obj.name);
            if let Some(tm) = source.tables.get(src_name) {
                added_tables_map.insert(obj.name.clone(), tm);
            }
        }
    }
    let added_edges = build_table_fk_edges(&added_tables_map, &options.table_mappings, options.ignore_case);
    let added_nodes: BTreeSet<String> = added_tables_map.keys().cloned().collect();
    let added_table_order = toposort_nodes(&added_nodes, &added_edges, "foreign key")?;
    let added_table_rank: HashMap<String, usize> = added_table_order
        .iter()
        .enumerate()
        .map(|(i, n)| (n.clone(), i))
        .collect();

    let mut removed_tables_map: BTreeMap<String, &TableModel> = BTreeMap::new();
    for obj in &drop_objs {
        if obj.object_type == DiffObjectKind::Table {
            if let Some(tm) = target.tables.get(&obj.name) {
                removed_tables_map.insert(obj.name.clone(), tm);
            }
        }
    }
    let removed_edges = build_table_fk_edges(&removed_tables_map, &BTreeMap::new(), options.ignore_case);
    let removed_nodes: BTreeSet<String> = removed_tables_map.keys().cloned().collect();
    let mut removed_table_order = toposort_nodes(&removed_nodes, &removed_edges, "foreign key")?;
    // Deletion order is STRICT REVERSE: drop child tables BEFORE parent tables!
    removed_table_order.reverse();
    let removed_table_rank: HashMap<String, usize> = removed_table_order
        .iter()
        .enumerate()
        .map(|(i, n)| (n.clone(), i))
        .collect();

    // Topological sort for Views (base view -> dependent view for create; reverse for drop)
    let src_views_map: BTreeMap<String, &ViewModel> = source
        .views
        .iter()
        .map(|(k, v)| (k.clone(), v))
        .collect();
    let src_view_edges = detect_view_dependencies(&src_views_map, options.ignore_case);
    let src_view_nodes: BTreeSet<String> = src_views_map.keys().cloned().collect();
    let src_view_order = toposort_nodes(&src_view_nodes, &src_view_edges, "view")?;
    let src_view_rank: HashMap<String, usize> = src_view_order
        .iter()
        .enumerate()
        .map(|(i, n)| (n.clone(), i))
        .collect();

    let tgt_views_map: BTreeMap<String, &ViewModel> = target
        .views
        .iter()
        .map(|(k, v)| (k.clone(), v))
        .collect();
    let tgt_view_edges = detect_view_dependencies(&tgt_views_map, options.ignore_case);
    let tgt_view_nodes: BTreeSet<String> = tgt_views_map.keys().cloned().collect();
    let mut tgt_view_order = toposort_nodes(&tgt_view_nodes, &tgt_view_edges, "view")?;
    tgt_view_order.reverse();
    let tgt_view_drop_rank: HashMap<String, usize> = tgt_view_order
        .iter()
        .enumerate()
        .map(|(i, n)| (n.clone(), i))
        .collect();

    // Sort drop objects: triggers -> functions -> views (dep first) -> indexes -> constraints -> FKs -> child tables -> parent tables -> sequences
    drop_objs.sort_by(|a, b| {
        let ra = (
            a.object_type.drop_rank(),
            if a.object_type == DiffObjectKind::Table {
                removed_table_rank.get(&a.name).copied().unwrap_or(usize::MAX)
            } else if a.object_type == DiffObjectKind::View {
                tgt_view_drop_rank.get(&a.name).copied().unwrap_or(usize::MAX)
            } else {
                0
            },
            &a.id,
        );
        let rb = (
            b.object_type.drop_rank(),
            if b.object_type == DiffObjectKind::Table {
                removed_table_rank.get(&b.name).copied().unwrap_or(usize::MAX)
            } else if b.object_type == DiffObjectKind::View {
                tgt_view_drop_rank.get(&b.name).copied().unwrap_or(usize::MAX)
            } else {
                0
            },
            &b.id,
        );
        ra.cmp(&rb)
    });

    // Sort create/modify objects: sequences -> parent tables -> child tables -> FKs -> constraints -> indexes -> base views -> dep views -> functions -> triggers
    apply_objs.sort_by(|a, b| {
        let ra = (
            a.object_type.create_rank(),
            if a.object_type == DiffObjectKind::Table {
                added_table_rank.get(&a.name).copied().unwrap_or(usize::MAX)
            } else if a.object_type == DiffObjectKind::View {
                src_view_rank
                    .get(a.source_name.as_deref().unwrap_or(&a.name))
                    .copied()
                    .unwrap_or(usize::MAX)
            } else {
                0
            },
            &a.id,
        );
        let rb = (
            b.object_type.create_rank(),
            if b.object_type == DiffObjectKind::Table {
                added_table_rank.get(&b.name).copied().unwrap_or(usize::MAX)
            } else if b.object_type == DiffObjectKind::View {
                src_view_rank
                    .get(b.source_name.as_deref().unwrap_or(&b.name))
                    .copied()
                    .unwrap_or(usize::MAX)
            } else {
                0
            },
            &b.id,
        );
        ra.cmp(&rb)
    });

    let mut ordered_statements: Vec<String> = Vec::new();
    let mut rollback_drops: Vec<(u8, usize, String, String)> = Vec::new(); // (drop_rank, sub_rank, id, sql)
    let mut rollback_creates: Vec<(u8, usize, String, String)> = Vec::new(); // (create_rank, sub_rank, id, sql)
    let mut missing_rollback_objects: Vec<MissingRollbackObject> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();
    let mut obj_warnings: Vec<(String, Vec<String>)> = Vec::new();

    if !transactional_ddl {
        warnings.push(format!(
            "Target dialect {:?} does not support fully transactional DDL; statements execute sequentially.",
            tgt_db
        ));
    }

    // Emit Phase 1: Drops (Removed objects in reverse dependency order)
    for obj in &drop_objs {
        match obj.object_type {
            DiffObjectKind::Trigger => {
                let tbl = obj.parent_table.as_deref().unwrap_or("");
                ordered_statements.push(format_drop_trigger_sql(tgt_db, tgt_schema, tbl, &obj.name));
                if enable_rollback && !obj.target_ddl.trim_start().starts_with("--") {
                    rollback_creates.push((
                        DiffObjectKind::Trigger.create_rank(),
                        0,
                        obj.id.clone(),
                        ensure_semicolon(&obj.target_ddl),
                    ));
                }
            }
            DiffObjectKind::Function => {
                let kind = target
                    .functions
                    .get(&obj.name)
                    .map(|f| f.kind.as_str())
                    .unwrap_or("function");
                ordered_statements.push(format_drop_routine_sql(tgt_db, tgt_schema, &obj.name, kind));
                if enable_rollback && !obj.target_ddl.trim_start().starts_with("--") {
                    rollback_creates.push((
                        DiffObjectKind::Function.create_rank(),
                        0,
                        obj.id.clone(),
                        ensure_semicolon(&obj.target_ddl),
                    ));
                }
            }
            DiffObjectKind::View => {
                ordered_statements.push(format_drop_view_sql(tgt_db, tgt_schema, &obj.name));
                if enable_rollback && !obj.target_ddl.trim_start().starts_with("--") {
                    let v_rank = tgt_view_order
                        .iter()
                        .rev()
                        .position(|n| n == &obj.name)
                        .unwrap_or(0);
                    rollback_creates.push((
                        DiffObjectKind::View.create_rank(),
                        v_rank,
                        obj.id.clone(),
                        ensure_semicolon(&obj.target_ddl),
                    ));
                }
            }
            DiffObjectKind::Index => {
                let tbl = obj.parent_table.as_deref().unwrap_or("");
                ordered_statements.push(format_drop_index_sql(tgt_db, tgt_schema, tbl, &obj.name));
                if enable_rollback && !obj.target_ddl.trim_start().starts_with("--") {
                    rollback_creates.push((
                        DiffObjectKind::Index.create_rank(),
                        0,
                        obj.id.clone(),
                        ensure_semicolon(&obj.target_ddl),
                    ));
                }
            }
            DiffObjectKind::Constraint => {
                let tbl = obj.parent_table.as_deref().unwrap_or("");
                if let Some(tmodel) = target.tables.get(tbl) {
                    if let Some(con) = tmodel.structure.constraints.iter().find(|c| c.name == obj.name) {
                        ordered_statements.push(format_drop_constraint_sql(tgt_db, tgt_schema, tbl, con));
                        if enable_rollback {
                            if let Some(add_sql) = format_add_constraint_sql(tgt_db, tgt_schema, tbl, con) {
                                rollback_creates.push((
                                    DiffObjectKind::Constraint.create_rank(),
                                    0,
                                    obj.id.clone(),
                                    add_sql,
                                ));
                            }
                        }
                    }
                }
            }
            DiffObjectKind::ForeignKey => {
                let tbl = obj.parent_table.as_deref().unwrap_or("");
                if let Some(tmodel) = target.tables.get(tbl) {
                    if let Some(fk) = tmodel
                        .structure
                        .fks
                        .iter()
                        .find(|f| fk_display_name(f, tbl) == obj.name)
                    {
                        ordered_statements.push(format_drop_fk_sql(tgt_db, tgt_schema, tbl, fk));
                        if enable_rollback {
                            rollback_creates.push((
                                DiffObjectKind::ForeignKey.create_rank(),
                                0,
                                obj.id.clone(),
                                format_add_fk_sql(tgt_db, tgt_schema, tbl, fk, &BTreeMap::new()),
                            ));
                        }
                    }
                }
            }
            DiffObjectKind::Table => {
                ordered_statements.push(format_drop_table_sql(tgt_db, tgt_schema, &obj.name));
                missing_rollback_objects.push(MissingRollbackObject {
                    object_id: obj.id.clone(),
                    object_type: DiffObjectKind::Table,
                    name: obj.name.clone(),
                    reason: format!(
                        "DROP TABLE {} permanently removes table rows and cannot be losslessly rolled back",
                        obj.name
                    ),
                });
            }
            DiffObjectKind::Sequence => {
                ordered_statements.push(format_drop_sequence_sql(tgt_db, tgt_schema, &obj.name));
                missing_rollback_objects.push(MissingRollbackObject {
                    object_id: obj.id.clone(),
                    object_type: DiffObjectKind::Sequence,
                    name: obj.name.clone(),
                    reason: format!(
                        "DROP SEQUENCE {} loses current sequence value state",
                        obj.name
                    ),
                });
            }
        }
    }

    // Emit Phase 2: Creates & Modifications (in strict forward topological order)
    for obj in &apply_objs {
        match (obj.object_type, obj.change_kind) {
            (DiffObjectKind::Sequence, DiffChangeKind::Added) => {
                ordered_statements.push(ensure_semicolon(&obj.source_ddl));
                if enable_rollback {
                    rollback_drops.push((
                        DiffObjectKind::Sequence.drop_rank(),
                        0,
                        obj.id.clone(),
                        format_drop_sequence_sql(tgt_db, tgt_schema, &obj.name),
                    ));
                }
            }
            (DiffObjectKind::Sequence, DiffChangeKind::Modified) => {
                ordered_statements.push(format_drop_sequence_sql(tgt_db, tgt_schema, &obj.name));
                ordered_statements.push(ensure_semicolon(&obj.source_ddl));
                missing_rollback_objects.push(MissingRollbackObject {
                    object_id: obj.id.clone(),
                    object_type: DiffObjectKind::Sequence,
                    name: obj.name.clone(),
                    reason: format!("Recreating sequence {} resets sequence counter state", obj.name),
                });
            }
            (DiffObjectKind::Table, DiffChangeKind::Added) => {
                ordered_statements.push(ensure_semicolon(&obj.source_ddl));
                if enable_rollback {
                    // Reverse of creation order: drop child tables BEFORE parent tables!
                    let create_idx = added_table_rank.get(&obj.name).copied().unwrap_or(0);
                    let rev_idx = added_table_order.len().saturating_sub(create_idx + 1);
                    rollback_drops.push((
                        DiffObjectKind::Table.drop_rank(),
                        rev_idx,
                        obj.id.clone(),
                        format_drop_table_sql(tgt_db, tgt_schema, &obj.name),
                    ));
                }
            }
            (DiffObjectKind::Table, DiffChangeKind::Modified) => {
                let src_name = obj.source_name.as_deref().unwrap_or(&obj.name);
                if let (Some(src_tbl), Some(tgt_tbl)) =
                    (source.tables.get(src_name), target.tables.get(&obj.name))
                {
                    let col_diff = analyze_table_column_diff(
                        tgt_db,
                        tgt_schema,
                        &obj.name,
                        &src_tbl.structure,
                        &tgt_tbl.structure,
                        options,
                    );
                    if !col_diff.warnings.is_empty() {
                        warnings.extend(col_diff.warnings.clone());
                        obj_warnings.push((obj.id.clone(), col_diff.warnings.clone()));
                    }
                    ordered_statements.extend(col_diff.sync_statements);
                    if enable_rollback {
                        for rsql in col_diff.rollback_statements {
                            rollback_drops.push((
                                DiffObjectKind::Table.drop_rank(),
                                0,
                                obj.id.clone(),
                                rsql,
                            ));
                        }
                    }
                    for reason in col_diff.irreversible_reasons {
                        missing_rollback_objects.push(MissingRollbackObject {
                            object_id: obj.id.clone(),
                            object_type: DiffObjectKind::Table,
                            name: obj.name.clone(),
                            reason,
                        });
                    }
                }
            }
            (DiffObjectKind::ForeignKey, DiffChangeKind::Added) => {
                ordered_statements.push(ensure_semicolon(&obj.source_ddl));
                if enable_rollback {
                    let tbl = obj.parent_table.as_deref().unwrap_or("");
                    let synthetic = ForeignKeyDef {
                        column: String::new(),
                        references: String::new(),
                        on_delete: String::new(),
                        on_update: String::new(),
                        constraint_name: Some(obj.name.clone()),
                    };
                    rollback_drops.push((
                        DiffObjectKind::ForeignKey.drop_rank(),
                        0,
                        obj.id.clone(),
                        format_drop_fk_sql(tgt_db, tgt_schema, tbl, &synthetic),
                    ));
                }
            }
            (DiffObjectKind::ForeignKey, DiffChangeKind::Modified) => {
                let tbl = obj.parent_table.as_deref().unwrap_or("");
                let synthetic = ForeignKeyDef {
                    column: String::new(),
                    references: String::new(),
                    on_delete: String::new(),
                    on_update: String::new(),
                    constraint_name: Some(obj.name.clone()),
                };
                ordered_statements.push(format_drop_fk_sql(tgt_db, tgt_schema, tbl, &synthetic));
                ordered_statements.push(ensure_semicolon(&obj.source_ddl));
                if enable_rollback && !obj.target_ddl.trim_start().starts_with("--") {
                    rollback_drops.push((
                        DiffObjectKind::ForeignKey.drop_rank(),
                        0,
                        obj.id.clone(),
                        format_drop_fk_sql(tgt_db, tgt_schema, tbl, &synthetic),
                    ));
                    rollback_creates.push((
                        DiffObjectKind::ForeignKey.create_rank(),
                        0,
                        obj.id.clone(),
                        ensure_semicolon(&obj.target_ddl),
                    ));
                }
            }
            (DiffObjectKind::Constraint, DiffChangeKind::Added) => {
                ordered_statements.push(ensure_semicolon(&obj.source_ddl));
                if enable_rollback {
                    let tbl = obj.parent_table.as_deref().unwrap_or("");
                    let synthetic = ConstraintDef {
                        name: obj.name.clone(),
                        kind: "CHECK".into(),
                        ..Default::default()
                    };
                    rollback_drops.push((
                        DiffObjectKind::Constraint.drop_rank(),
                        0,
                        obj.id.clone(),
                        format_drop_constraint_sql(tgt_db, tgt_schema, tbl, &synthetic),
                    ));
                }
            }
            (DiffObjectKind::Constraint, DiffChangeKind::Modified) => {
                let tbl = obj.parent_table.as_deref().unwrap_or("");
                let synthetic = ConstraintDef {
                    name: obj.name.clone(),
                    kind: "CHECK".into(),
                    ..Default::default()
                };
                ordered_statements.push(format_drop_constraint_sql(tgt_db, tgt_schema, tbl, &synthetic));
                ordered_statements.push(ensure_semicolon(&obj.source_ddl));
                if enable_rollback && !obj.target_ddl.trim_start().starts_with("--") {
                    rollback_drops.push((
                        DiffObjectKind::Constraint.drop_rank(),
                        0,
                        obj.id.clone(),
                        format_drop_constraint_sql(tgt_db, tgt_schema, tbl, &synthetic),
                    ));
                    rollback_creates.push((
                        DiffObjectKind::Constraint.create_rank(),
                        0,
                        obj.id.clone(),
                        ensure_semicolon(&obj.target_ddl),
                    ));
                }
            }
            (DiffObjectKind::Index, DiffChangeKind::Added) => {
                ordered_statements.push(ensure_semicolon(&obj.source_ddl));
                if enable_rollback {
                    let tbl = obj.parent_table.as_deref().unwrap_or("");
                    rollback_drops.push((
                        DiffObjectKind::Index.drop_rank(),
                        0,
                        obj.id.clone(),
                        format_drop_index_sql(tgt_db, tgt_schema, tbl, &obj.name),
                    ));
                }
            }
            (DiffObjectKind::Index, DiffChangeKind::Modified) => {
                let tbl = obj.parent_table.as_deref().unwrap_or("");
                ordered_statements.push(format_drop_index_sql(tgt_db, tgt_schema, tbl, &obj.name));
                ordered_statements.push(ensure_semicolon(&obj.source_ddl));
                if enable_rollback && !obj.target_ddl.trim_start().starts_with("--") {
                    rollback_drops.push((
                        DiffObjectKind::Index.drop_rank(),
                        0,
                        obj.id.clone(),
                        format_drop_index_sql(tgt_db, tgt_schema, tbl, &obj.name),
                    ));
                    rollback_creates.push((
                        DiffObjectKind::Index.create_rank(),
                        0,
                        obj.id.clone(),
                        ensure_semicolon(&obj.target_ddl),
                    ));
                }
            }
            (DiffObjectKind::View, DiffChangeKind::Added) => {
                ordered_statements.push(ensure_semicolon(&obj.source_ddl));
                if enable_rollback {
                    let v_idx = src_view_rank
                        .get(obj.source_name.as_deref().unwrap_or(&obj.name))
                        .copied()
                        .unwrap_or(0);
                    let rev_idx = src_view_order.len().saturating_sub(v_idx + 1);
                    rollback_drops.push((
                        DiffObjectKind::View.drop_rank(),
                        rev_idx,
                        obj.id.clone(),
                        format_drop_view_sql(tgt_db, tgt_schema, &obj.name),
                    ));
                }
            }
            (DiffObjectKind::View, DiffChangeKind::Modified) => {
                // SQLite does not support CREATE OR REPLACE VIEW -> drop then create
                if matches!(tgt_db, DatabaseType::Sqlite | DatabaseType::Rqlite)
                    || !obj.source_ddl.to_ascii_uppercase().contains("OR REPLACE")
                {
                    ordered_statements.push(format_drop_view_sql(tgt_db, tgt_schema, &obj.name));
                }
                ordered_statements.push(ensure_semicolon(&obj.source_ddl));
                if enable_rollback && !obj.target_ddl.trim_start().starts_with("--") {
                    if matches!(tgt_db, DatabaseType::Sqlite | DatabaseType::Rqlite)
                        || !obj.target_ddl.to_ascii_uppercase().contains("OR REPLACE")
                    {
                        rollback_drops.push((
                            DiffObjectKind::View.drop_rank(),
                            0,
                            obj.id.clone(),
                            format_drop_view_sql(tgt_db, tgt_schema, &obj.name),
                        ));
                    }
                    rollback_creates.push((
                        DiffObjectKind::View.create_rank(),
                        0,
                        obj.id.clone(),
                        ensure_semicolon(&obj.target_ddl),
                    ));
                }
            }
            (DiffObjectKind::Function, DiffChangeKind::Added) => {
                ordered_statements.push(ensure_semicolon(&obj.source_ddl));
                if enable_rollback {
                    let kind = source
                        .functions
                        .get(obj.source_name.as_deref().unwrap_or(&obj.name))
                        .map(|f| f.kind.as_str())
                        .unwrap_or("function");
                    rollback_drops.push((
                        DiffObjectKind::Function.drop_rank(),
                        0,
                        obj.id.clone(),
                        format_drop_routine_sql(tgt_db, tgt_schema, &obj.name, kind),
                    ));
                }
            }
            (DiffObjectKind::Function, DiffChangeKind::Modified) => {
                ordered_statements.push(ensure_semicolon(&obj.source_ddl));
                if enable_rollback && !obj.target_ddl.trim_start().starts_with("--") {
                    rollback_creates.push((
                        DiffObjectKind::Function.create_rank(),
                        0,
                        obj.id.clone(),
                        ensure_semicolon(&obj.target_ddl),
                    ));
                }
            }
            (DiffObjectKind::Trigger, DiffChangeKind::Added) => {
                if !obj.source_ddl.trim_start().starts_with("--") {
                    ordered_statements.push(ensure_semicolon(&obj.source_ddl));
                    if enable_rollback {
                        let tbl = obj.parent_table.as_deref().unwrap_or("");
                        rollback_drops.push((
                            DiffObjectKind::Trigger.drop_rank(),
                            0,
                            obj.id.clone(),
                            format_drop_trigger_sql(tgt_db, tgt_schema, tbl, &obj.name),
                        ));
                    }
                } else {
                    warnings.push(format!(
                        "Trigger {} has no native DDL body available; skipped automatic creation.",
                        obj.name
                    ));
                }
            }
            (DiffObjectKind::Trigger, DiffChangeKind::Modified) => {
                let tbl = obj.parent_table.as_deref().unwrap_or("");
                if !obj.source_ddl.trim_start().starts_with("--") {
                    ordered_statements.push(format_drop_trigger_sql(tgt_db, tgt_schema, tbl, &obj.name));
                    ordered_statements.push(ensure_semicolon(&obj.source_ddl));
                    if enable_rollback && !obj.target_ddl.trim_start().starts_with("--") {
                        rollback_drops.push((
                            DiffObjectKind::Trigger.drop_rank(),
                            0,
                            obj.id.clone(),
                            format_drop_trigger_sql(tgt_db, tgt_schema, tbl, &obj.name),
                        ));
                        rollback_creates.push((
                            DiffObjectKind::Trigger.create_rank(),
                            0,
                            obj.id.clone(),
                            ensure_semicolon(&obj.target_ddl),
                        ));
                    }
                }
            }
            (_, DiffChangeKind::Removed) => {}
        }
    }

    // Assemble rollback statements in strict reverse dependency order: drops first, then recreates.
    rollback_drops.sort_by(|a, b| (a.0, a.1, &a.2).cmp(&(b.0, b.1, &b.2)));
    rollback_creates.sort_by(|a, b| (a.0, a.1, &a.2).cmp(&(b.0, b.1, &b.2)));
    let mut rollback_statements: Vec<String> = Vec::new();
    if enable_rollback {
        rollback_statements.extend(rollback_drops.into_iter().map(|(_, _, _, sql)| sql));
        rollback_statements.extend(rollback_creates.into_iter().map(|(_, _, _, sql)| sql));
    }

    let selected_owned: Vec<SchemaDiffObject> = selected_objs.iter().map(|o| (*o).clone()).collect();
    let impact_report = build_impact_report(&selected_owned, &obj_warnings);

    Ok(BuiltSyncPlan {
        selected_object_ids: selected_objs.iter().map(|o| o.id.clone()).collect(),
        ordered_statements,
        rollback_statements,
        missing_rollback_objects,
        impact_report,
        target_fingerprint: diff.target_fingerprint.clone(),
        transactional_ddl,
        warnings,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::driver::{ColumnDef, ForeignKeyDef, IndexDef, TriggerDef};

    fn col(name: &str, ty: &str, nullable: bool, default: Option<&str>, key: &str) -> ColumnDef {
        ColumnDef {
            name: name.into(),
            type_name: ty.into(),
            nullable,
            default: default.map(str::to_string),
            key: key.into(),
            comment: String::new(),
        }
    }

    fn fk(col_name: &str, refs: &str, on_del: &str, cname: Option<&str>) -> ForeignKeyDef {
        ForeignKeyDef {
            column: col_name.into(),
            references: refs.into(),
            on_delete: on_del.into(),
            on_update: "NO ACTION".into(),
            constraint_name: cname.map(str::to_string),
        }
    }

    fn simple_table(name: &str, columns: Vec<ColumnDef>, fks: Vec<ForeignKeyDef>) -> TableModel {
        TableModel {
            name: name.into(),
            structure: TableStructure {
                columns,
                fks,
                ..Default::default()
            },
            ddl: String::new(),
            trigger_ddls: BTreeMap::new(),
            index_ddls: BTreeMap::new(),
        }
    }

    #[test]
    fn toposort_orders_sequences_parents_children_indexes_views_triggers_and_drops_in_reverse() {
        let mut src = SchemaModel::new(DatabaseType::Postgres, "public");
        src.sequences.insert(
            "orders_seq".into(),
            SequenceModel {
                name: "orders_seq".into(),
                detail: Some("bigint".into()),
                ddl: "CREATE SEQUENCE \"public\".\"orders_seq\";".into(),
            },
        );
        src.tables.insert(
            "customers".into(),
            simple_table(
                "customers",
                vec![col("id", "bigint", false, None, "PK"), col("name", "text", false, None, "")],
                vec![],
            ),
        );
        let mut orders = simple_table(
            "orders",
            vec![
                col("id", "bigint", false, Some("nextval('orders_seq')"), "PK"),
                col("customer_id", "bigint", false, None, "FK"),
            ],
            vec![fk("customer_id", "public.customers.id", "RESTRICT", Some("fk_orders_cust"))],
        );
        orders.structure.indexes.push(IndexDef {
            name: "idx_orders_cust".into(),
            columns: "customer_id".into(),
            unique: false,
            method: "btree".into(),
            ..Default::default()
        });
        orders.structure.triggers.push(TriggerDef {
            name: "trg_orders_ins".into(),
            timing: Some("AFTER".into()),
            event: Some("INSERT".into()),
        });
        orders.trigger_ddls.insert(
            "trg_orders_ins".into(),
            "CREATE TRIGGER \"trg_orders_ins\" AFTER INSERT ON \"public\".\"orders\" FOR EACH ROW EXECUTE FUNCTION audit_fn();".into(),
        );
        src.tables.insert("orders".into(), orders);
        src.views.insert(
            "v_orders".into(),
            ViewModel {
                name: "v_orders".into(),
                ddl: "CREATE OR REPLACE VIEW \"public\".\"v_orders\" AS SELECT id, customer_id FROM \"public\".\"orders\";".into(),
            },
        );

        let tgt = SchemaModel::new(DatabaseType::Postgres, "public");
        let opts = SchemaDiffOptions::default();
        let diff = diff_schemas(&src, &tgt, &opts).expect("diff should succeed");
        let all_ids: Vec<String> = diff.objects.iter().map(|o| o.id.clone()).collect();
        let plan = build_sync_plan(&src, &tgt, &diff, &all_ids, true, &opts)
            .expect("plan should succeed");

        let pos = |needle: &str| {
            plan.ordered_statements
                .iter()
                .position(|s| s.contains(needle))
                .unwrap_or_else(|| panic!("expected statement containing `{needle}` in {:?}", plan.ordered_statements))
        };

        let seq_pos = pos("CREATE SEQUENCE");
        let cust_pos = pos("CREATE TABLE \"public\".\"customers\"");
        let ord_pos = pos("CREATE TABLE \"public\".\"orders\"");
        let idx_pos = pos("CREATE INDEX \"idx_orders_cust\"");
        let view_pos = pos("VIEW \"public\".\"v_orders\"");
        let trg_pos = pos("CREATE TRIGGER \"trg_orders_ins\"");

        assert!(seq_pos < cust_pos, "sequence must precede tables");
        assert!(cust_pos < ord_pos, "parent table customers must precede child table orders");
        assert!(ord_pos < idx_pos, "table must precede index");
        assert!(ord_pos < view_pos, "table must precede view");
        assert!(view_pos < trg_pos || ord_pos < trg_pos, "table must precede trigger");

        // Rollback must drop in reverse order: trigger/view/index before orders, orders before customers, sequence last!
        let rpos = |needle: &str| {
            plan.rollback_statements
                .iter()
                .position(|s| s.contains(needle))
                .unwrap_or_else(|| panic!("expected rollback containing `{needle}` in {:?}", plan.rollback_statements))
        };
        let r_trg = rpos("DROP TRIGGER");
        let r_view = rpos("DROP VIEW");
        let r_idx = rpos("DROP INDEX");
        let r_ord = rpos("DROP TABLE IF EXISTS \"public\".\"orders\"");
        let r_cust = rpos("DROP TABLE IF EXISTS \"public\".\"customers\"");
        let r_seq = rpos("DROP SEQUENCE");

        assert!(r_trg < r_ord, "rollback must drop trigger before table");
        assert!(r_view < r_ord, "rollback must drop view before table");
        assert!(r_idx < r_ord, "rollback must drop index before table");
        assert!(r_ord < r_cust, "rollback must drop child table before parent table");
        assert!(r_cust < r_seq, "rollback must drop tables before sequence");
    }

    #[test]
    fn self_referencing_fk_is_allowed_while_mutual_fk_cycle_returns_explicit_error() {
        // 1. Self-referencing FK: categories(parent_id) -> categories(id) MUST succeed!
        let mut src_self = SchemaModel::new(DatabaseType::Sqlite, "main");
        src_self.tables.insert(
            "categories".into(),
            simple_table(
                "categories",
                vec![
                    col("id", "INTEGER", false, None, "PK"),
                    col("parent_id", "INTEGER", true, None, "FK"),
                ],
                vec![fk("parent_id", "main.categories.id", "SET NULL", None)],
            ),
        );
        let tgt_empty = SchemaModel::new(DatabaseType::Sqlite, "main");
        let opts = SchemaDiffOptions::default();
        let diff_self = diff_schemas(&src_self, &tgt_empty, &opts)
            .expect("self-referencing FK must be allowed");
        let ids: Vec<String> = diff_self.objects.iter().map(|o| o.id.clone()).collect();
        let plan_self = build_sync_plan(&src_self, &tgt_empty, &diff_self, &ids, true, &opts)
            .expect("self-referencing FK plan must succeed");
        assert_eq!(plan_self.ordered_statements.len(), 1);
        assert!(plan_self.ordered_statements[0].contains("categories"));

        // 2. Mutual FK cycle: alpha -> beta -> alpha MUST fail explicitly!
        let mut src_cycle = SchemaModel::new(DatabaseType::Postgres, "public");
        src_cycle.tables.insert(
            "alpha".into(),
            simple_table(
                "alpha",
                vec![
                    col("id", "bigint", false, None, "PK"),
                    col("beta_id", "bigint", true, None, "FK"),
                ],
                vec![fk("beta_id", "public.beta.id", "NO ACTION", Some("fk_a_b"))],
            ),
        );
        src_cycle.tables.insert(
            "beta".into(),
            simple_table(
                "beta",
                vec![
                    col("id", "bigint", false, None, "PK"),
                    col("alpha_id", "bigint", true, None, "FK"),
                ],
                vec![fk("alpha_id", "public.alpha.id", "NO ACTION", Some("fk_b_a"))],
            ),
        );
        let tgt_pg = SchemaModel::new(DatabaseType::Postgres, "public");
        let diff_cycle = diff_schemas(&src_cycle, &tgt_pg, &opts);
        let err = match diff_cycle {
            Err(e) => e,
            Ok(d) => {
                let cids: Vec<String> = d.objects.iter().map(|o| o.id.clone()).collect();
                build_sync_plan(&src_cycle, &tgt_pg, &d, &cids, true, &opts)
                    .expect_err("mutual FK cycle A <-> B must error")
            }
        };
        let msg = err.to_string().to_lowercase();
        assert!(
            msg.contains("cycle") || msg.contains("cyclic"),
            "cycle error should clearly state cyclic dependency, got: {err}"
        );
        assert!(msg.contains("alpha") && msg.contains("beta"), "error should name tables in cycle: {err}");
    }

    #[test]
    fn bidirectional_swap_is_symmetric_for_added_and_removed() {
        let mut a = SchemaModel::new(DatabaseType::Sqlite, "main");
        a.tables.insert(
            "only_in_a".into(),
            simple_table("only_in_a", vec![col("id", "INTEGER", false, None, "PK")], vec![]),
        );
        let mut b = SchemaModel::new(DatabaseType::Sqlite, "main");
        b.tables.insert(
            "only_in_b".into(),
            simple_table("only_in_b", vec![col("id", "INTEGER", false, None, "PK")], vec![]),
        );
        let opts = SchemaDiffOptions::default();
        let ab = diff_schemas(&a, &b, &opts).unwrap();
        let ba = diff_schemas(&b, &a, &opts).unwrap();

        assert_eq!(ab.summary.added, 1);
        assert_eq!(ab.summary.removed, 1);
        assert_eq!(ba.summary.added, 1);
        assert_eq!(ba.summary.removed, 1);
        assert!(ab.objects.iter().any(|o| o.name == "only_in_a" && o.change_kind == DiffChangeKind::Added));
        assert!(ab.objects.iter().any(|o| o.name == "only_in_b" && o.change_kind == DiffChangeKind::Removed));
        assert!(ba.objects.iter().any(|o| o.name == "only_in_b" && o.change_kind == DiffChangeKind::Added));
        assert!(ba.objects.iter().any(|o| o.name == "only_in_a" && o.change_kind == DiffChangeKind::Removed));

        // Also test swap_direction option produces exact same result as swapping args
        let ab_swapped = diff_schemas(
            &a,
            &b,
            &SchemaDiffOptions {
                swap_direction: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(ab_swapped.objects.len(), ba.objects.len());
        assert!(ab_swapped.objects.iter().any(|o| o.name == "only_in_b" && o.change_kind == DiffChangeKind::Added));
    }

    #[test]
    fn regex_filter_and_table_alias_mapping_work_together() {
        let mut src = SchemaModel::new(DatabaseType::Postgres, "public");
        src.tables.insert(
            "orders_v2".into(),
            simple_table(
                "orders_v2",
                vec![
                    col("id", "bigint", false, None, "PK"),
                    col("channel_code", "varchar(32)", true, None, ""),
                ],
                vec![],
            ),
        );
        src.tables.insert(
            "audit_tmp".into(),
            simple_table("audit_tmp", vec![col("id", "bigint", false, None, "PK")], vec![]),
        );

        let mut tgt = SchemaModel::new(DatabaseType::Postgres, "public");
        tgt.tables.insert(
            "orders".into(),
            simple_table("orders", vec![col("id", "bigint", false, None, "PK")], vec![]),
        );

        let mut mappings = BTreeMap::new();
        mappings.insert("orders_v2".into(), "orders".into());
        let opts = SchemaDiffOptions {
            table_filter_regex: Some("^orders".into()),
            table_mappings: mappings,
            ..Default::default()
        };

        let diff = diff_schemas(&src, &tgt, &opts).unwrap();
        assert_eq!(diff.objects.len(), 1, "audit_tmp must be filtered out: {:?}", diff.objects);
        let obj = &diff.objects[0];
        assert_eq!(obj.change_kind, DiffChangeKind::Modified);
        assert_eq!(obj.source_name.as_deref(), Some("orders_v2"));
        assert_eq!(obj.target_name.as_deref(), Some("orders"));

        let plan = build_sync_plan(&src, &tgt, &diff, &[obj.id.clone()], true, &opts).unwrap();
        assert!(
            plan.ordered_statements
                .iter()
                .any(|s| s.contains("ALTER TABLE") && s.contains("orders") && s.contains("ADD COLUMN") && s.contains("channel_code")),
            "expected ADD COLUMN on mapped target table `orders`: {:?}",
            plan.ordered_statements
        );
    }

    #[test]
    fn destructive_changes_flag_impact_report_and_missing_rollback_objects() {
        let mut src = SchemaModel::new(DatabaseType::Postgres, "public");
        src.tables.insert(
            "orders".into(),
            simple_table(
                "orders",
                vec![
                    col("id", "bigint", false, None, "PK"),
                    col("amount", "numeric(8,2)", false, Some("0"), ""), // narrowed from numeric(14,2)
                    col("required_code", "varchar(16)", false, None, ""), // NOT NULL without DEFAULT
                ],
                vec![],
            ),
        );

        let mut tgt = SchemaModel::new(DatabaseType::Postgres, "public");
        tgt.tables.insert(
            "orders".into(),
            simple_table(
                "orders",
                vec![
                    col("id", "bigint", false, None, "PK"),
                    col("amount", "numeric(14,2)", false, Some("0"), ""),
                    col("legacy_code", "varchar(16)", true, None, ""), // will be dropped
                ],
                vec![],
            ),
        );
        tgt.tables.insert(
            "deprecated_log".into(),
            simple_table("deprecated_log", vec![col("id", "bigint", false, None, "PK")], vec![]),
        );

        let opts = SchemaDiffOptions::default();
        let diff = diff_schemas(&src, &tgt, &opts).unwrap();
        assert!(diff.impact_report.has_destructive);
        assert_eq!(diff.impact_report.destructive_count, 2);

        let all_ids: Vec<String> = diff.objects.iter().map(|o| o.id.clone()).collect();
        let plan = build_sync_plan(&src, &tgt, &diff, &all_ids, true, &opts).unwrap();

        assert!(plan.impact_report.has_destructive);
        assert!(
            plan.missing_rollback_objects.iter().any(|m| m.name.contains("deprecated_log")),
            "DROP TABLE must appear in missingRollbackObjects: {:?}",
            plan.missing_rollback_objects
        );
        assert!(
            plan.missing_rollback_objects.iter().any(|m| m.name.contains("orders") || m.reason.contains("legacy_code")),
            "DROP COLUMN / type narrowing must appear in missingRollbackObjects: {:?}",
            plan.missing_rollback_objects
        );
    }

    #[test]
    fn target_fingerprint_changes_on_any_structural_mutation() {
        let mut tgt = SchemaModel::new(DatabaseType::Sqlite, "main");
        tgt.tables.insert(
            "orders".into(),
            simple_table("orders", vec![col("id", "INTEGER", false, None, "PK")], vec![]),
        );
        let fp1 = compute_schema_fingerprint(&tgt);
        let fp1_again = compute_schema_fingerprint(&tgt);
        assert_eq!(fp1, fp1_again);
        assert_eq!(fp1.len(), 64, "SHA-256 hex digest must be 64 chars");

        tgt.tables
            .get_mut("orders")
            .unwrap()
            .structure
            .columns
            .push(col("extra", "TEXT", true, None, ""));
        let fp2 = compute_schema_fingerprint(&tgt);
        assert_ne!(fp1, fp2, "structural change must alter target fingerprint");
    }

    #[test]
    fn removed_parent_and_child_tables_drop_child_before_parent() {
        let src = SchemaModel::new(DatabaseType::Postgres, "public");
        let mut tgt = SchemaModel::new(DatabaseType::Postgres, "public");
        tgt.tables.insert(
            "parent_tbl".into(),
            simple_table("parent_tbl", vec![col("id", "bigint", false, None, "PK")], vec![]),
        );
        tgt.tables.insert(
            "child_tbl".into(),
            simple_table(
                "child_tbl",
                vec![
                    col("id", "bigint", false, None, "PK"),
                    col("parent_id", "bigint", false, None, "FK"),
                ],
                vec![fk("parent_id", "public.parent_tbl.id", "RESTRICT", Some("fk_child_parent"))],
            ),
        );
        let opts = SchemaDiffOptions::default();
        let diff = diff_schemas(&src, &tgt, &opts).unwrap();
        let all_ids: Vec<String> = diff.objects.iter().map(|o| o.id.clone()).collect();
        let plan = build_sync_plan(&src, &tgt, &diff, &all_ids, true, &opts).unwrap();

        let child_pos = plan
            .ordered_statements
            .iter()
            .position(|s| s.contains("child_tbl"))
            .unwrap();
        let parent_pos = plan
            .ordered_statements
            .iter()
            .position(|s| s.contains("parent_tbl"))
            .unwrap();
        assert!(child_pos < parent_pos, "must DROP child_tbl before parent_tbl: {:?}", plan.ordered_statements);
    }
}
