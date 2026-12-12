//! Multi-dialect CREATE TABLE (regular & partitioned), multi-change ALTER TABLE SQL generation,
//! transactional-DDL metadata, and SHA-256 structure fingerprinting (`WU-10`).

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;

use ring::digest::{digest, SHA256};
use serde::{Deserialize, Serialize};

use crate::db::driver::{ColumnDef, TableStructure};
use crate::db::sql::dialect_profile::profile_for_dialect;
use crate::db::sql::identifiers::{quote_ident_for_dialect, quote_literal};
use crate::db::sql::types::SqlDialect;
use crate::db::{DatabaseType, DbError};

/// Column definition used in `TableCreatePlan` and `TableStructureChangePlan::add_columns`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "camelCase")]
pub struct CreateColumnSpec {
    pub name: String,
    pub data_type: String,
    #[serde(default = "default_true")]
    pub nullable: bool,
    #[serde(default)]
    pub default: Option<String>,
    #[serde(default)]
    pub primary_key: bool,
    #[serde(default)]
    pub auto_increment: bool,
    #[serde(default)]
    pub unique: bool,
    #[serde(default)]
    pub comment: Option<String>,
    #[serde(default)]
    pub generated_expr: Option<String>,
    /// `Some(true)` => STORED, `Some(false)` or `None` => VIRTUAL (when `generated_expr` is Some).
    #[serde(default)]
    pub generated_stored: Option<bool>,
}

fn default_true() -> bool {
    true
}

/// Foreign key definition for table creation or alteration.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "camelCase")]
pub struct ForeignKeySpec {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub columns: Vec<String>,
    #[serde(default)]
    pub ref_schema: Option<String>,
    pub ref_table: String,
    #[serde(default)]
    pub ref_columns: Vec<String>,
    #[serde(default)]
    pub on_delete: Option<String>,
    #[serde(default)]
    pub on_update: Option<String>,
}

/// Table constraint definition (CHECK / UNIQUE / EXCLUDE).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "camelCase")]
pub struct ConstraintSpec {
    #[serde(default)]
    pub name: Option<String>,
    /// "CHECK" | "UNIQUE" | "EXCLUDE"
    pub kind: String,
    #[serde(default)]
    pub expression: Option<String>,
    #[serde(default)]
    pub columns: Vec<String>,
}

/// Index definition for table creation or alteration.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "camelCase")]
pub struct IndexSpec {
    pub name: String,
    #[serde(default)]
    pub columns: Vec<String>,
    #[serde(default)]
    pub unique: bool,
    #[serde(default)]
    pub method: Option<String>,
    #[serde(default)]
    pub predicate: Option<String>,
}

/// Single partition definition (for PG child partition or MySQL PARTITION item).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "camelCase")]
pub struct PartitionItemSpec {
    pub name: String,
    /// Bound clause, e.g. `FOR VALUES FROM ('2026-01-01') TO ('2026-04-01')` or `VALUES LESS THAN (2027)`.
    pub bound: String,
}

/// Partitioning specification for `TableCreatePlan`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "camelCase")]
pub struct PartitionSpec {
    /// "RANGE" | "LIST" | "HASH"
    pub strategy: String,
    /// Partition key expression, e.g. `created_at` or `YEAR(created_at)`.
    pub expression: String,
    #[serde(default)]
    pub partitions: Vec<PartitionItemSpec>,
}

/// Trigger specification for draft addition.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "camelCase")]
pub struct TriggerSpec {
    pub name: String,
    #[serde(default)]
    pub timing: Option<String>,
    #[serde(default)]
    pub event: Option<String>,
    /// Complete executable `CREATE TRIGGER ...` DDL or trigger body.
    pub body_sql: String,
}

/// Table-level physical / metadata options patch.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "camelCase")]
pub struct TableOptionsPatch {
    #[serde(default)]
    pub comment: Option<String>,
    #[serde(default)]
    pub clear_comment: bool,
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
    pub storage_parameters: Option<Vec<String>>,
    /// SQLite table options toggles.
    #[serde(default)]
    pub without_rowid: Option<bool>,
    #[serde(default)]
    pub strict: Option<bool>,
}

/// Visual CREATE TABLE / partitioned table plan.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "camelCase")]
pub struct TableCreatePlan {
    pub table_name: String,
    #[serde(default)]
    pub if_not_exists: bool,
    #[serde(default)]
    pub columns: Vec<CreateColumnSpec>,
    /// Explicit composite PK order; falls back to columns with `primary_key == true`.
    #[serde(default)]
    pub primary_key: Vec<String>,
    #[serde(default)]
    pub foreign_keys: Vec<ForeignKeySpec>,
    #[serde(default)]
    pub constraints: Vec<ConstraintSpec>,
    #[serde(default)]
    pub indexes: Vec<IndexSpec>,
    #[serde(default)]
    pub partition: Option<PartitionSpec>,
    #[serde(default)]
    pub options: Option<TableOptionsPatch>,
}

/// Modification of an existing column in `TableStructureChangePlan`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "camelCase")]
pub struct ModifyColumnSpec {
    pub original_name: String,
    #[serde(default)]
    pub new_name: Option<String>,
    #[serde(default)]
    pub data_type: Option<String>,
    #[serde(default)]
    pub nullable: Option<bool>,
    #[serde(default)]
    pub default: Option<String>,
    #[serde(default)]
    pub drop_default: bool,
    #[serde(default)]
    pub comment: Option<String>,
    #[serde(default)]
    pub clear_comment: bool,
    #[serde(default)]
    pub primary_key: Option<bool>,
}

/// Unified multi-change table structure draft plan.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "camelCase")]
pub struct TableStructureChangePlan {
    #[serde(default)]
    pub add_columns: Vec<CreateColumnSpec>,
    #[serde(default)]
    pub modify_columns: Vec<ModifyColumnSpec>,
    #[serde(default)]
    pub drop_columns: Vec<String>,
    #[serde(default)]
    pub reorder_columns: Option<Vec<String>>,
    #[serde(default)]
    pub add_indexes: Vec<IndexSpec>,
    #[serde(default)]
    pub drop_indexes: Vec<String>,
    #[serde(default)]
    pub add_fks: Vec<ForeignKeySpec>,
    #[serde(default)]
    pub drop_fks: Vec<String>,
    #[serde(default)]
    pub add_constraints: Vec<ConstraintSpec>,
    #[serde(default)]
    pub drop_constraints: Vec<String>,
    #[serde(default)]
    pub add_triggers: Vec<TriggerSpec>,
    #[serde(default)]
    pub drop_triggers: Vec<String>,
    #[serde(default)]
    pub add_partitions: Vec<PartitionItemSpec>,
    #[serde(default)]
    pub drop_partitions: Vec<String>,
    #[serde(default)]
    pub table_options_patch: Option<TableOptionsPatch>,
    /// Explicitly request SQLite safe rebuild even for simple changes (SQLite only).
    #[serde(default)]
    pub force_rebuild: bool,
}

/// Preview result for `db_preview_create_table`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct CreateTablePreview {
    pub statements: Vec<String>,
    pub transactional_ddl: bool,
    pub warnings: Vec<String>,
}

/// Preview result for `db_preview_table_alter`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AlterPreview {
    pub statements: Vec<String>,
    pub requires_rebuild: bool,
    pub transactional_ddl: bool,
    pub warnings: Vec<String>,
    pub fingerprint: String,
}

/// Execution receipt returned by `db_apply_create_table` and `db_apply_table_alter`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DdlApplyResult {
    pub statements_executed: usize,
    pub total_statements: usize,
    pub used_rebuild: bool,
    pub transactional_ddl: bool,
    pub fingerprint: Option<String>,
    pub warnings: Vec<String>,
}

/// Returns whether DDL statements are transactional in the given dialect.
/// MySQL and Oracle explicitly return `false`.
pub fn is_transactional_ddl(dialect: SqlDialect) -> bool {
    match dialect {
        SqlDialect::Mysql | SqlDialect::Oracle | SqlDialect::Clickhouse | SqlDialect::Generic => {
            false
        }
        _ => profile_for_dialect(dialect).supports_transactional_ddl,
    }
}

/// Compute a deterministic SHA-256 hex structure fingerprint to prevent concurrent DDL drift.
pub fn compute_structure_fingerprint(
    schema: Option<&str>,
    table: &str,
    structure: &TableStructure,
    raw_ddl: Option<&str>,
) -> String {
    let payload = serde_json::json!({
        "schema": schema.unwrap_or("").trim(),
        "table": table.trim(),
        "comment": structure.comment,
        "columns": structure.columns.iter().map(|c| serde_json::json!({
            "name": c.name,
            "type": c.type_name,
            "nullable": c.nullable,
            "default": c.default,
            "key": c.key,
            "comment": c.comment,
        })).collect::<Vec<_>>(),
        "indexes": structure.indexes.iter().map(|ix| serde_json::json!({
            "name": ix.name,
            "columns": ix.columns,
            "unique": ix.unique,
            "method": ix.method,
            "columnDefs": ix.column_defs,
            "predicate": ix.predicate,
        })).collect::<Vec<_>>(),
        "fks": structure.fks.iter().map(|fk| serde_json::json!({
            "column": fk.column,
            "references": fk.references,
            "onDelete": fk.on_delete,
            "onUpdate": fk.on_update,
            "constraintName": fk.constraint_name,
        })).collect::<Vec<_>>(),
        "triggers": structure.triggers.iter().map(|tr| serde_json::json!({
            "name": tr.name,
            "timing": tr.timing,
            "event": tr.event,
        })).collect::<Vec<_>>(),
        "constraints": structure.constraints,
        "partitions": structure.partitions,
        "options": structure.options,
        "rawDdl": raw_ddl.map(str::trim),
    });
    let serialized = serde_json::to_vec(&payload).unwrap_or_default();
    let hash = digest(&SHA256, &serialized);
    let mut hex = String::with_capacity(64);
    for b in hash.as_ref() {
        let _ = write!(&mut hex, "{b:02x}");
    }
    hex
}

fn clean_opt(s: Option<&str>) -> Option<&str> {
    s.map(str::trim).filter(|v| !v.is_empty())
}

fn qualify_for_dialect(dialect: SqlDialect, schema: Option<&str>, name: &str) -> String {
    let qname = quote_ident_for_dialect(dialect, name.trim());
    match clean_opt(schema) {
        Some(s) => format!("{}.{}", quote_ident_for_dialect(dialect, s), qname),
        None => qname,
    }
}

fn validate_fk_action_if_present(action: Option<&str>, clause: &str) -> Result<Option<String>, DbError> {
    let Some(raw) = clean_opt(action) else {
        return Ok(None);
    };
    let upper = raw.to_ascii_uppercase();
    match upper.as_str() {
        "NO ACTION" | "RESTRICT" | "CASCADE" | "SET NULL" | "SET DEFAULT" => Ok(Some(upper)),
        _ => Err(DbError::QueryFailed(format!(
            "Unsupported {clause} referential action: {raw}"
        ))),
    }
}

fn format_fk_clause(
    dialect: SqlDialect,
    fk: &ForeignKeySpec,
    include_ref_schema: bool,
) -> Result<String, DbError> {
    if fk.columns.is_empty() || fk.ref_table.trim().is_empty() {
        return Err(DbError::QueryFailed(
            "Foreign key requires local columns and a referenced table".into(),
        ));
    }
    let local_cols = fk
        .columns
        .iter()
        .map(|c| quote_ident_for_dialect(dialect, c.trim()))
        .collect::<Vec<_>>()
        .join(", ");
    let ref_tbl = if include_ref_schema {
        qualify_for_dialect(dialect, fk.ref_schema.as_deref(), &fk.ref_table)
    } else {
        quote_ident_for_dialect(dialect, fk.ref_table.trim())
    };
    let prefix = match clean_opt(fk.name.as_deref()) {
        Some(n) => format!("CONSTRAINT {} ", quote_ident_for_dialect(dialect, n)),
        None => String::new(),
    };
    let mut clause = if fk.ref_columns.is_empty() {
        format!("{prefix}FOREIGN KEY ({local_cols}) REFERENCES {ref_tbl}")
    } else {
        let ref_cols = fk
            .ref_columns
            .iter()
            .map(|c| quote_ident_for_dialect(dialect, c.trim()))
            .collect::<Vec<_>>()
            .join(", ");
        format!("{prefix}FOREIGN KEY ({local_cols}) REFERENCES {ref_tbl} ({ref_cols})")
    };
    if let Some(on_del) = validate_fk_action_if_present(fk.on_delete.as_deref(), "ON DELETE")? {
        if on_del != "NO ACTION" {
            clause.push_str(&format!(" ON DELETE {on_del}"));
        }
    }
    if let Some(on_upd) = validate_fk_action_if_present(fk.on_update.as_deref(), "ON UPDATE")? {
        if on_upd != "NO ACTION" {
            clause.push_str(&format!(" ON UPDATE {on_upd}"));
        }
    }
    Ok(clause)
}

fn format_constraint_clause(dialect: SqlDialect, c: &ConstraintSpec) -> Result<String, DbError> {
    let kind = c.kind.trim().to_ascii_uppercase();
    let prefix = match clean_opt(c.name.as_deref()) {
        Some(n) => format!("CONSTRAINT {} ", quote_ident_for_dialect(dialect, n)),
        None => String::new(),
    };
    match kind.as_str() {
        "CHECK" => {
            let expr = clean_opt(c.expression.as_deref())
                .ok_or_else(|| DbError::QueryFailed("CHECK constraint requires an expression".into()))?;
            let wrapped = if expr.starts_with('(') && expr.ends_with(')') {
                expr.to_string()
            } else {
                format!("({expr})")
            };
            Ok(format!("{prefix}CHECK {wrapped}"))
        }
        "UNIQUE" => {
            let body = if !c.columns.is_empty() {
                let cols = c
                    .columns
                    .iter()
                    .map(|col| quote_ident_for_dialect(dialect, col.trim()))
                    .collect::<Vec<_>>()
                    .join(", ");
                format!("({cols})")
            } else if let Some(expr) = clean_opt(c.expression.as_deref()) {
                if expr.starts_with('(') && expr.ends_with(')') {
                    expr.to_string()
                } else {
                    format!("({expr})")
                }
            } else {
                return Err(DbError::QueryFailed(
                    "UNIQUE constraint requires columns or expression".into(),
                ));
            };
            Ok(format!("{prefix}UNIQUE {body}"))
        }
        "EXCLUDE" => {
            let expr = clean_opt(c.expression.as_deref())
                .ok_or_else(|| DbError::QueryFailed("EXCLUDE constraint requires an expression".into()))?;
            Ok(format!("{prefix}EXCLUDE {expr}"))
        }
        other => Err(DbError::QueryFailed(format!(
            "Unsupported constraint kind: {other}"
        ))),
    }
}

fn format_create_index_sql(
    dialect: SqlDialect,
    schema: Option<&str>,
    table: &str,
    ix: &IndexSpec,
) -> Result<String, DbError> {
    let idx_name = ix.name.trim();
    if idx_name.is_empty() || ix.columns.is_empty() {
        return Err(DbError::QueryFailed(
            "Index requires a non-empty name and at least one column".into(),
        ));
    }
    let uniq = if ix.unique { "UNIQUE " } else { "" };
    let cols = ix
        .columns
        .iter()
        .map(|c| {
            let trimmed = c.trim();
            // Support optional trailing ASC/DESC on a column entry.
            let mut parts = trimmed.split_whitespace();
            match (parts.next(), parts.next(), parts.next()) {
                (Some(col), Some(dir), None)
                    if dir.eq_ignore_ascii_case("ASC") || dir.eq_ignore_ascii_case("DESC") =>
                {
                    format!(
                        "{} {}",
                        quote_ident_for_dialect(dialect, col),
                        dir.to_ascii_uppercase()
                    )
                }
                _ => quote_ident_for_dialect(dialect, trimmed),
            }
        })
        .collect::<Vec<_>>()
        .join(", ");

    let mut sql = match dialect {
        SqlDialect::Sqlite => {
            // SQLite requires schema qualification (if any) on the index name, NEVER on the ON table.
            let q_idx = qualify_for_dialect(dialect, schema, idx_name);
            let q_tbl = quote_ident_for_dialect(dialect, table.trim());
            format!("CREATE {uniq}INDEX {q_idx} ON {q_tbl} ({cols})")
        }
        SqlDialect::Postgres => {
            let q_tbl = qualify_for_dialect(dialect, schema, table);
            let q_idx = quote_ident_for_dialect(dialect, idx_name);
            let using = clean_opt(ix.method.as_deref())
                .map(|m| format!(" USING {m}"))
                .unwrap_or_default();
            format!("CREATE {uniq}INDEX {q_idx} ON {q_tbl}{using} ({cols})")
        }
        SqlDialect::Mysql => {
            let q_tbl = qualify_for_dialect(dialect, schema, table);
            let q_idx = quote_ident_for_dialect(dialect, idx_name);
            let using = clean_opt(ix.method.as_deref())
                .map(|m| format!(" USING {m}"))
                .unwrap_or_default();
            format!("CREATE {uniq}INDEX {q_idx} ON {q_tbl} ({cols}){using}")
        }
        _ => {
            let q_tbl = qualify_for_dialect(dialect, schema, table);
            let q_idx = quote_ident_for_dialect(dialect, idx_name);
            format!("CREATE {uniq}INDEX {q_idx} ON {q_tbl} ({cols})")
        }
    };

    if let Some(pred) = clean_opt(ix.predicate.as_deref()) {
        if matches!(
            dialect,
            SqlDialect::Postgres | SqlDialect::Sqlite | SqlDialect::Sqlserver
        ) {
            let body = pred
                .strip_prefix("WHERE ")
                .or_else(|| pred.strip_prefix("where "))
                .unwrap_or(pred);
            sql.push_str(&format!(" WHERE {body}"));
        }
    }
    sql.push(';');
    Ok(sql)
}

fn format_column_def(
    dialect: SqlDialect,
    col: &CreateColumnSpec,
    inline_single_sqlite_autoinc_pk: bool,
) -> Result<String, DbError> {
    let name = col.name.trim();
    let dtype = col.data_type.trim();
    if name.is_empty() || dtype.is_empty() {
        return Err(DbError::QueryFailed(
            "Column definition requires non-empty name and data type".into(),
        ));
    }
    let mut parts = vec![quote_ident_for_dialect(dialect, name), dtype.to_string()];

    if let Some(gen_expr) = clean_opt(col.generated_expr.as_deref()) {
        let storage = if col.generated_stored.unwrap_or(false) {
            "STORED"
        } else {
            "VIRTUAL"
        };
        match dialect {
            SqlDialect::Postgres | SqlDialect::Duckdb => {
                parts.push(format!("GENERATED ALWAYS AS ({gen_expr}) STORED"));
            }
            SqlDialect::Sqlserver => {
                let persisted = if col.generated_stored.unwrap_or(false) {
                    " PERSISTED"
                } else {
                    ""
                };
                // SQL Server computed columns omit the declared type.
                return Ok(format!(
                    "{} AS ({gen_expr}){persisted}",
                    quote_ident_for_dialect(dialect, name)
                ));
            }
            _ => {
                parts.push(format!("GENERATED ALWAYS AS ({gen_expr}) {storage}"));
            }
        }
        if !col.nullable {
            parts.push("NOT NULL".into());
        }
        return Ok(parts.join(" "));
    }

    if inline_single_sqlite_autoinc_pk {
        parts.push("PRIMARY KEY AUTOINCREMENT".into());
    } else {
        if !col.nullable {
            parts.push("NOT NULL".into());
        }
        if col.auto_increment {
            match dialect {
                SqlDialect::Mysql => parts.push("AUTO_INCREMENT".into()),
                SqlDialect::Sqlserver => parts.push("IDENTITY(1,1)".into()),
                SqlDialect::Postgres => {
                    let low = dtype.to_ascii_lowercase();
                    if !low.contains("serial") && !low.contains("identity") {
                        parts.push("GENERATED BY DEFAULT AS IDENTITY".into());
                    }
                }
                SqlDialect::Oracle => {
                    parts.push("GENERATED BY DEFAULT AS IDENTITY".into());
                }
                _ => {}
            }
        }
        if let Some(def) = clean_opt(col.default.as_deref()) {
            parts.push(format!("DEFAULT {def}"));
        }
        if col.unique && !col.primary_key {
            parts.push("UNIQUE".into());
        }
    }

    if dialect == SqlDialect::Mysql {
        if let Some(comment) = clean_opt(col.comment.as_deref()) {
            parts.push(format!("COMMENT {}", quote_literal(comment)));
        }
    }
    Ok(parts.join(" "))
}

/// Build multi-dialect CREATE TABLE (and optional partition/index/comment) preview statements.
pub fn build_create_table_preview(
    db_type: DatabaseType,
    driver_profile: Option<&str>,
    schema: Option<&str>,
    plan: &TableCreatePlan,
) -> Result<CreateTablePreview, DbError> {
    if !SqlDialect::is_relational_sql(db_type) {
        return Err(DbError::Unsupported(format!(
            "CREATE TABLE SQL designer is not supported for {db_type:?}"
        )));
    }
    let table = plan.table_name.trim();
    if table.is_empty() {
        return Err(DbError::QueryFailed("Table name cannot be empty".into()));
    }
    if plan.columns.is_empty() {
        return Err(DbError::QueryFailed(
            "Table requires at least one column".into(),
        ));
    }

    let dialect = SqlDialect::from_database_type(db_type, driver_profile);
    let transactional_ddl = is_transactional_ddl(dialect);
    let mut warnings = Vec::new();
    if !transactional_ddl {
        warnings.push(format!(
            "{dialect:?} commits DDL statements implicitly; a failure on a later statement will not roll back earlier statements."
        ));
    }

    // Validate duplicate column names (case-insensitive)
    let mut seen_cols = HashSet::new();
    for c in &plan.columns {
        let lower = c.name.trim().to_ascii_lowercase();
        if lower.is_empty() {
            return Err(DbError::QueryFailed("Column name cannot be empty".into()));
        }
        if !seen_cols.insert(lower) {
            return Err(DbError::QueryFailed(format!(
                "Duplicate column name: {}",
                c.name.trim()
            )));
        }
    }

    // Partition support validation
    if let Some(part) = &plan.partition {
        if matches!(dialect, SqlDialect::Sqlite | SqlDialect::Duckdb) {
            return Err(DbError::Unsupported(format!(
                "{dialect:?} does not support declarative table partitioning"
            )));
        }
        let strat = part.strategy.trim().to_ascii_uppercase();
        if !matches!(strat.as_str(), "RANGE" | "LIST" | "HASH") {
            return Err(DbError::QueryFailed(format!(
                "Unsupported partition strategy: {}",
                part.strategy
            )));
        }
        if part.expression.trim().is_empty() {
            return Err(DbError::QueryFailed(
                "Partition expression / key column cannot be empty".into(),
            ));
        }
    }

    let pk_cols: Vec<String> = if !plan.primary_key.is_empty() {
        plan.primary_key
            .iter()
            .map(|c| c.trim().to_string())
            .filter(|c| !c.is_empty())
            .collect()
    } else {
        plan.columns
            .iter()
            .filter(|c| c.primary_key)
            .map(|c| c.name.trim().to_string())
            .collect()
    };

    let sqlite_without_rowid = plan
        .options
        .as_ref()
        .and_then(|o| o.without_rowid)
        .unwrap_or(false);
    let sqlite_strict = plan
        .options
        .as_ref()
        .and_then(|o| o.strict)
        .unwrap_or(false);

    let inline_autoinc_col: Option<String> = if dialect == SqlDialect::Sqlite
        && !sqlite_without_rowid
        && pk_cols.len() == 1
    {
        plan.columns
            .iter()
            .find(|c| {
                c.name.trim().eq_ignore_ascii_case(&pk_cols[0])
                    && c.auto_increment
                    && c.data_type.trim().eq_ignore_ascii_case("INTEGER")
            })
            .map(|c| c.name.trim().to_string())
    } else {
        None
    };

    let mut body: Vec<String> = Vec::new();
    for col in &plan.columns {
        let is_inline_autoinc = inline_autoinc_col
            .as_deref()
            .is_some_and(|n| n.eq_ignore_ascii_case(col.name.trim()));
        body.push(format!(
            "  {}",
            format_column_def(dialect, col, is_inline_autoinc)?
        ));
    }

    if !pk_cols.is_empty() && inline_autoinc_col.is_none() {
        let pk_list = pk_cols
            .iter()
            .map(|c| quote_ident_for_dialect(dialect, c))
            .collect::<Vec<_>>()
            .join(", ");
        body.push(format!("  PRIMARY KEY ({pk_list})"));
    }

    let include_fk_schema = !matches!(dialect, SqlDialect::Sqlite);
    for fk in &plan.foreign_keys {
        body.push(format!(
            "  {}",
            format_fk_clause(dialect, fk, include_fk_schema)?
        ));
    }

    for con in &plan.constraints {
        body.push(format!("  {}", format_constraint_clause(dialect, con)?));
    }

    let qtable = qualify_for_dialect(dialect, schema, table);
    let if_ne = if plan.if_not_exists && !matches!(dialect, SqlDialect::Sqlserver | SqlDialect::Oracle) {
        "IF NOT EXISTS "
    } else {
        ""
    };
    let mut create_stmt = format!("CREATE TABLE {if_ne}{qtable} (\n{}\n)", body.join(",\n"));

    // Dialect-specific trailing clauses (partition + physical options)
    let mut extra_statements: Vec<String> = Vec::new();
    match dialect {
        SqlDialect::Postgres => {
            if let Some(part) = &plan.partition {
                let strat = part.strategy.trim().to_ascii_uppercase();
                create_stmt.push_str(&format!(
                    " PARTITION BY {strat} ({})",
                    part.expression.trim()
                ));
                for p in &part.partitions {
                    let pname = p.name.trim();
                    let bound = p.bound.trim();
                    if !pname.is_empty() && !bound.is_empty() {
                        let qp = qualify_for_dialect(dialect, schema, pname);
                        extra_statements.push(format!(
                            "CREATE TABLE {qp} PARTITION OF {qtable} {bound};"
                        ));
                    }
                }
            }
            if let Some(opts) = &plan.options {
                if let Some(params) = opts.storage_parameters.as_ref().filter(|v| !v.is_empty()) {
                    create_stmt.push_str(&format!("\nWITH ({})", params.join(", ")));
                }
                if let Some(ts) = clean_opt(opts.tablespace.as_deref()) {
                    create_stmt.push_str(&format!(
                        " TABLESPACE {}",
                        quote_ident_for_dialect(dialect, ts)
                    ));
                }
            }
        }
        SqlDialect::Mysql => {
            if let Some(opts) = &plan.options {
                if let Some(eng) = clean_opt(opts.engine.as_deref()) {
                    create_stmt.push_str(&format!(" ENGINE={eng}"));
                }
                if let Some(cs) = clean_opt(opts.charset.as_deref()) {
                    create_stmt.push_str(&format!(" DEFAULT CHARSET={cs}"));
                }
                if let Some(col) = clean_opt(opts.collation.as_deref()) {
                    create_stmt.push_str(&format!(" COLLATE={col}"));
                }
                if let Some(ai) = clean_opt(opts.auto_increment.as_deref()) {
                    create_stmt.push_str(&format!(" AUTO_INCREMENT={ai}"));
                }
                if let Some(comment) = clean_opt(opts.comment.as_deref()) {
                    create_stmt.push_str(&format!(" COMMENT={}", quote_literal(comment)));
                }
            }
            if let Some(part) = &plan.partition {
                let strat = part.strategy.trim().to_ascii_uppercase();
                create_stmt.push_str(&format!(
                    "\nPARTITION BY {strat} ({})",
                    part.expression.trim()
                ));
                if !part.partitions.is_empty() {
                    let items: Vec<String> = part
                        .partitions
                        .iter()
                        .filter(|p| !p.name.trim().is_empty() && !p.bound.trim().is_empty())
                        .map(|p| {
                            format!(
                                "  PARTITION {} {}",
                                quote_ident_for_dialect(dialect, p.name.trim()),
                                p.bound.trim()
                            )
                        })
                        .collect();
                    if !items.is_empty() {
                        create_stmt.push_str(&format!(" (\n{}\n)", items.join(",\n")));
                    }
                }
            }
        }
        SqlDialect::Sqlserver => {
            if let Some(part) = &plan.partition {
                let scheme = plan
                    .options
                    .as_ref()
                    .and_then(|o| clean_opt(o.tablespace.as_deref()))
                    .unwrap_or("ps_default");
                create_stmt.push_str(&format!(
                    " ON {}({})",
                    quote_ident_for_dialect(dialect, scheme),
                    quote_ident_for_dialect(dialect, part.expression.trim())
                ));
                warnings.push(format!(
                    "SQL Server partitioning requires partition scheme [{scheme}] and its partition function to exist beforehand."
                ));
            } else if let Some(fg) = plan
                .options
                .as_ref()
                .and_then(|o| clean_opt(o.tablespace.as_deref()))
            {
                create_stmt.push_str(&format!(" ON {}", quote_ident_for_dialect(dialect, fg)));
            }
        }
        SqlDialect::Sqlite => {
            let mut sqlite_opts = Vec::new();
            if sqlite_without_rowid {
                sqlite_opts.push("WITHOUT ROWID");
            }
            if sqlite_strict {
                sqlite_opts.push("STRICT");
            }
            if !sqlite_opts.is_empty() {
                create_stmt.push(' ');
                create_stmt.push_str(&sqlite_opts.join(", "));
            }
        }
        SqlDialect::Oracle => {
            if let Some(part) = &plan.partition {
                let strat = part.strategy.trim().to_ascii_uppercase();
                create_stmt.push_str(&format!(
                    "\nPARTITION BY {strat} ({})",
                    part.expression.trim()
                ));
                if !part.partitions.is_empty() {
                    let items: Vec<String> = part
                        .partitions
                        .iter()
                        .filter(|p| !p.name.trim().is_empty() && !p.bound.trim().is_empty())
                        .map(|p| {
                            format!(
                                "  PARTITION {} {}",
                                quote_ident_for_dialect(dialect, p.name.trim()),
                                p.bound.trim()
                            )
                        })
                        .collect();
                    if !items.is_empty() {
                        create_stmt.push_str(&format!(" (\n{}\n)", items.join(",\n")));
                    }
                }
            }
            if let Some(ts) = plan
                .options
                .as_ref()
                .and_then(|o| clean_opt(o.tablespace.as_deref()))
            {
                create_stmt.push_str(&format!(
                    " TABLESPACE {}",
                    quote_ident_for_dialect(dialect, ts)
                ));
            }
        }
        _ => {}
    }

    create_stmt.push(';');

    let mut statements = vec![create_stmt];
    statements.extend(extra_statements);

    for ix in &plan.indexes {
        statements.push(format_create_index_sql(dialect, schema, table, ix)?);
    }

    // Separate COMMENT ON statements for PG / DuckDB / Oracle
    if matches!(
        dialect,
        SqlDialect::Postgres | SqlDialect::Duckdb | SqlDialect::Oracle
    ) {
        if let Some(comment) = plan
            .options
            .as_ref()
            .and_then(|o| clean_opt(o.comment.as_deref()))
        {
            statements.push(format!(
                "COMMENT ON TABLE {qtable} IS {};",
                quote_literal(comment)
            ));
        }
        for col in &plan.columns {
            if let Some(comment) = clean_opt(col.comment.as_deref()) {
                statements.push(format!(
                    "COMMENT ON COLUMN {qtable}.{} IS {};",
                    quote_ident_for_dialect(dialect, col.name.trim()),
                    quote_literal(comment)
                ));
            }
        }
    }

    Ok(CreateTablePreview {
        statements,
        transactional_ddl,
        warnings,
    })
}

/// Determine whether a SQLite change plan requires the safe table rebuild pipeline.
pub fn sqlite_plan_requires_rebuild(
    current: &TableStructure,
    plan: &TableStructureChangePlan,
) -> bool {
    if plan.force_rebuild {
        return true;
    }
    if !plan.add_fks.is_empty()
        || !plan.drop_fks.is_empty()
        || !plan.add_constraints.is_empty()
        || !plan.drop_constraints.is_empty()
    {
        return true;
    }

    // Reordering columns always requires SQLite table rebuild.
    if let Some(desired) = &plan.reorder_columns {
        let drop_set: HashSet<String> = plan
            .drop_columns
            .iter()
            .map(|c| c.trim().to_ascii_lowercase())
            .collect();
        let rename_map: HashMap<String, String> = plan
            .modify_columns
            .iter()
            .filter_map(|m| {
                let new_n = clean_opt(m.new_name.as_deref())?;
                Some((m.original_name.trim().to_ascii_lowercase(), new_n.to_ascii_lowercase()))
            })
            .collect();
        let current_order: Vec<String> = current
            .columns
            .iter()
            .filter(|c| !drop_set.contains(&c.name.to_ascii_lowercase()))
            .map(|c| {
                let low = c.name.to_ascii_lowercase();
                rename_map.get(&low).cloned().unwrap_or(low)
            })
            .collect();
        let desired_existing: Vec<String> = desired
            .iter()
            .map(|c| c.trim().to_ascii_lowercase())
            .filter(|c| current_order.contains(c))
            .collect();
        if desired_existing != current_order {
            return true;
        }
    }

    // SQLite ALTER TABLE ADD COLUMN forbids PK, UNIQUE, generated STORED, or NOT NULL without DEFAULT.
    for col in &plan.add_columns {
        if col.primary_key
            || col.unique
            || (!col.nullable && clean_opt(col.default.as_deref()).is_none())
            || col.generated_expr.is_some()
        {
            return true;
        }
    }

    // SQLite only supports native RENAME COLUMN; any type/nullability/default/PK change needs rebuild.
    for m in &plan.modify_columns {
        if m.data_type.is_some()
            || m.nullable.is_some()
            || m.default.is_some()
            || m.drop_default
            || m.primary_key.is_some()
        {
            return true;
        }
    }

    // Dropping a column referenced by PK, UNIQUE, FK, or an existing index requires rebuild in SQLite.
    if !plan.drop_columns.is_empty() {
        let drop_set: HashSet<String> = plan
            .drop_columns
            .iter()
            .map(|c| c.trim().to_ascii_lowercase())
            .collect();
        for col in &current.columns {
            if drop_set.contains(&col.name.to_ascii_lowercase())
                && !col.key.trim().is_empty()
            {
                return true;
            }
        }
        for fk in &current.fks {
            if drop_set.contains(&fk.column.to_ascii_lowercase()) {
                return true;
            }
        }
        for ix in &current.indexes {
            let ix_cols: Vec<String> = if !ix.column_defs.is_empty() {
                ix.column_defs
                    .iter()
                    .map(|d| d.name.to_ascii_lowercase())
                    .collect()
            } else {
                ix.columns
                    .split(',')
                    .map(|s| s.trim().to_ascii_lowercase())
                    .collect()
            };
            if ix_cols.iter().any(|c| drop_set.contains(c)) {
                return true;
            }
        }
    }

    // Table option changes (`WITHOUT ROWID` / `STRICT`) require rebuild.
    if let Some(opts) = &plan.table_options_patch {
        if opts.without_rowid.is_some() || opts.strict.is_some() {
            return true;
        }
    }

    false
}

fn find_col<'a>(current: &'a TableStructure, name: &str) -> Option<&'a ColumnDef> {
    current
        .columns
        .iter()
        .find(|c| c.name.eq_ignore_ascii_case(name.trim()))
}

fn mysql_col_def_from_existing(
    orig: &ColumnDef,
    patch: Option<&ModifyColumnSpec>,
) -> (String, String) {
    let new_name = patch
        .and_then(|p| clean_opt(p.new_name.as_deref()))
        .unwrap_or(&orig.name);
    let dtype = patch
        .and_then(|p| clean_opt(p.data_type.as_deref()))
        .unwrap_or(&orig.type_name);
    let nullable = patch.and_then(|p| p.nullable).unwrap_or(orig.nullable);
    let default_val = if patch.is_some_and(|p| p.drop_default) {
        None
    } else if let Some(d) = patch.and_then(|p| clean_opt(p.default.as_deref())) {
        Some(d)
    } else {
        clean_opt(orig.default.as_deref())
    };
    let comment_val = if patch.is_some_and(|p| p.clear_comment) {
        None
    } else if let Some(c) = patch.and_then(|p| clean_opt(p.comment.as_deref())) {
        Some(c)
    } else {
        clean_opt(Some(orig.comment.as_str()))
    };

    let mut parts = vec![quote_ident_for_dialect(SqlDialect::Mysql, new_name), dtype.to_string()];
    if !nullable {
        parts.push("NOT NULL".into());
    } else {
        parts.push("NULL".into());
    }
    if let Some(def) = default_val {
        parts.push(format!("DEFAULT {def}"));
    }
    if let Some(c) = comment_val {
        parts.push(format!("COMMENT {}", quote_literal(c)));
    }
    (new_name.to_string(), parts.join(" "))
}

/// Build multi-dialect ALTER TABLE preview statements + fingerprint + rebuild/transactional flags.
/// Note: for SQLite tables where `requires_rebuild == true`, callers with live DB access should
/// prefer `sqlite_rebuild::build_sqlite_rebuild_plan` to generate exact rebuild statements from
/// `sqlite_master` (including generated columns, triggers, and `WITHOUT ROWID`/`STRICT`); this
/// pure function also provides a deterministic fallback preview from `TableStructure`.
pub fn build_table_alter_preview(
    db_type: DatabaseType,
    driver_profile: Option<&str>,
    schema: Option<&str>,
    table: &str,
    current: &TableStructure,
    raw_ddl: Option<&str>,
    plan: &TableStructureChangePlan,
) -> Result<AlterPreview, DbError> {
    if !SqlDialect::is_relational_sql(db_type) {
        return Err(DbError::Unsupported(format!(
            "ALTER TABLE designer is not supported for {db_type:?}"
        )));
    }
    let table_trimmed = table.trim();
    if table_trimmed.is_empty() {
        return Err(DbError::QueryFailed("Table name cannot be empty".into()));
    }

    let dialect = SqlDialect::from_database_type(db_type, driver_profile);
    let transactional_ddl = is_transactional_ddl(dialect);
    let fingerprint = compute_structure_fingerprint(schema, table_trimmed, current, raw_ddl);
    let qtable = qualify_for_dialect(dialect, schema, table_trimmed);
    let mut warnings = Vec::new();

    if !transactional_ddl {
        warnings.push(format!(
            "{dialect:?} DDL statements commit implicitly and cannot be rolled back if a later statement fails."
        ));
    }

    // SQLite rebuild path detection
    if dialect == SqlDialect::Sqlite && sqlite_plan_requires_rebuild(current, plan) {
        let preview_stmts = build_sqlite_fallback_rebuild_preview(schema, table_trimmed, current, plan)?;
        warnings.push(
            "SQLite safe rebuild protocol: PRAGMA foreign_keys = OFF outside transaction -> BEGIN IMMEDIATE -> recreate temp table -> copy rows -> DROP old -> RENAME tmp -> recreate indexes/triggers -> PRAGMA foreign_key_check (0 rows) -> COMMIT -> RAII restore PRAGMA foreign_keys."
                .into(),
        );
        return Ok(AlterPreview {
            statements: preview_stmts,
            requires_rebuild: true,
            transactional_ddl: true,
            warnings,
            fingerprint,
        });
    }

    let mut stmts: Vec<String> = Vec::new();

    // 1. Drop triggers
    for tr in &plan.drop_triggers {
        let tr_name = tr.trim();
        if tr_name.is_empty() {
            continue;
        }
        match dialect {
            SqlDialect::Postgres => stmts.push(format!(
                "DROP TRIGGER IF EXISTS {} ON {qtable};",
                quote_ident_for_dialect(dialect, tr_name)
            )),
            SqlDialect::Mysql | SqlDialect::Sqlite => stmts.push(format!(
                "DROP TRIGGER IF EXISTS {};",
                qualify_for_dialect(dialect, schema, tr_name)
            )),
            SqlDialect::Sqlserver => stmts.push(format!(
                "DROP TRIGGER IF EXISTS {};",
                qualify_for_dialect(dialect, schema, tr_name)
            )),
            _ => stmts.push(format!(
                "DROP TRIGGER {};",
                qualify_for_dialect(dialect, schema, tr_name)
            )),
        }
    }

    // 2. Drop foreign keys
    for fk_name in &plan.drop_fks {
        let n = fk_name.trim();
        if n.is_empty() {
            continue;
        }
        let qn = quote_ident_for_dialect(dialect, n);
        match dialect {
            SqlDialect::Mysql => stmts.push(format!("ALTER TABLE {qtable} DROP FOREIGN KEY {qn};")),
            SqlDialect::Postgres | SqlDialect::Sqlserver | SqlDialect::Oracle | SqlDialect::Generic => {
                stmts.push(format!("ALTER TABLE {qtable} DROP CONSTRAINT {qn};"));
            }
            SqlDialect::Duckdb => {
                warnings.push(format!(
                    "DuckDB has limited ALTER TABLE DROP CONSTRAINT support for foreign key `{n}`."
                ));
                stmts.push(format!("ALTER TABLE {qtable} DROP CONSTRAINT {qn};"));
            }
            _ => {}
        }
    }

    // 3. Drop constraints
    for con_name in &plan.drop_constraints {
        let n = con_name.trim();
        if n.is_empty() {
            continue;
        }
        let qn = quote_ident_for_dialect(dialect, n);
        match dialect {
            SqlDialect::Mysql => {
                let is_unique = current
                    .constraints
                    .iter()
                    .find(|c| c.name.eq_ignore_ascii_case(n))
                    .is_some_and(|c| c.kind.eq_ignore_ascii_case("UNIQUE"));
                if is_unique {
                    stmts.push(format!("ALTER TABLE {qtable} DROP INDEX {qn};"));
                } else {
                    stmts.push(format!("ALTER TABLE {qtable} DROP CHECK {qn};"));
                }
            }
            _ => stmts.push(format!("ALTER TABLE {qtable} DROP CONSTRAINT {qn};")),
        }
    }

    // 4. Drop indexes
    for idx_name in &plan.drop_indexes {
        let n = idx_name.trim();
        if n.is_empty() {
            continue;
        }
        match dialect {
            SqlDialect::Mysql => stmts.push(format!(
                "DROP INDEX {} ON {qtable};",
                quote_ident_for_dialect(dialect, n)
            )),
            SqlDialect::Sqlserver => stmts.push(format!(
                "DROP INDEX {} ON {qtable};",
                quote_ident_for_dialect(dialect, n)
            )),
            SqlDialect::Postgres | SqlDialect::Sqlite | SqlDialect::Duckdb => stmts.push(format!(
                "DROP INDEX IF EXISTS {};",
                qualify_for_dialect(dialect, schema, n)
            )),
            _ => stmts.push(format!(
                "DROP INDEX {};",
                qualify_for_dialect(dialect, schema, n)
            )),
        }
    }

    // 5. Drop partitions
    for part_name in &plan.drop_partitions {
        let n = part_name.trim();
        if n.is_empty() {
            continue;
        }
        match dialect {
            SqlDialect::Postgres => stmts.push(format!(
                "DROP TABLE {};",
                qualify_for_dialect(dialect, schema, n)
            )),
            SqlDialect::Mysql | SqlDialect::Oracle => stmts.push(format!(
                "ALTER TABLE {qtable} DROP PARTITION {};",
                quote_ident_for_dialect(dialect, n)
            )),
            _ => warnings.push(format!(
                "Dropping partition `{n}` is not natively supported on {dialect:?}."
            )),
        }
    }

    // 6. Drop columns
    for col in &plan.drop_columns {
        let c = col.trim();
        if c.is_empty() {
            continue;
        }
        stmts.push(format!(
            "ALTER TABLE {qtable} DROP COLUMN {};",
            quote_ident_for_dialect(dialect, c)
        ));
    }

    // 7. Modify columns
    let mod_by_orig: HashMap<String, &ModifyColumnSpec> = plan
        .modify_columns
        .iter()
        .map(|m| (m.original_name.trim().to_ascii_lowercase(), m))
        .collect();

    for m in &plan.modify_columns {
        let orig_name = m.original_name.trim();
        if orig_name.is_empty() {
            continue;
        }
        let existing = find_col(current, orig_name);
        let new_name = clean_opt(m.new_name.as_deref()).filter(|n| !n.eq_ignore_ascii_case(orig_name));
        let target_name = new_name.unwrap_or(orig_name);
        let q_orig = quote_ident_for_dialect(dialect, orig_name);
        let q_target = quote_ident_for_dialect(dialect, target_name);

        match dialect {
            SqlDialect::Postgres => {
                if let Some(nn) = new_name {
                    stmts.push(format!(
                        "ALTER TABLE {qtable} RENAME COLUMN {q_orig} TO {};",
                        quote_ident_for_dialect(dialect, nn)
                    ));
                }
                if let Some(dt) = clean_opt(m.data_type.as_deref()) {
                    stmts.push(format!(
                        "ALTER TABLE {qtable} ALTER COLUMN {q_target} TYPE {dt};"
                    ));
                }
                if let Some(nullable) = m.nullable {
                    let act = if nullable { "DROP NOT NULL" } else { "SET NOT NULL" };
                    stmts.push(format!(
                        "ALTER TABLE {qtable} ALTER COLUMN {q_target} {act};"
                    ));
                }
                if m.drop_default {
                    stmts.push(format!(
                        "ALTER TABLE {qtable} ALTER COLUMN {q_target} DROP DEFAULT;"
                    ));
                } else if let Some(def) = clean_opt(m.default.as_deref()) {
                    stmts.push(format!(
                        "ALTER TABLE {qtable} ALTER COLUMN {q_target} SET DEFAULT {def};"
                    ));
                }
                if m.clear_comment {
                    stmts.push(format!(
                        "COMMENT ON COLUMN {qtable}.{q_target} IS NULL;"
                    ));
                } else if let Some(cmt) = clean_opt(m.comment.as_deref()) {
                    stmts.push(format!(
                        "COMMENT ON COLUMN {qtable}.{q_target} IS {};",
                        quote_literal(cmt)
                    ));
                }
            }
            SqlDialect::Mysql => {
                let attr_changed = m.data_type.is_some()
                    || m.nullable.is_some()
                    || m.default.is_some()
                    || m.drop_default
                    || m.comment.is_some()
                    || m.clear_comment;
                if let Some(nn) = new_name {
                    if !attr_changed {
                        stmts.push(format!(
                            "ALTER TABLE {qtable} RENAME COLUMN {q_orig} TO {};",
                            quote_ident_for_dialect(dialect, nn)
                        ));
                    } else if let Some(orig) = existing {
                        let (_, full_def) = mysql_col_def_from_existing(orig, Some(m));
                        stmts.push(format!(
                            "ALTER TABLE {qtable} CHANGE COLUMN {q_orig} {full_def};"
                        ));
                    } else {
                        let dt = clean_opt(m.data_type.as_deref()).unwrap_or("TEXT");
                        let null_s = if m.nullable.unwrap_or(true) { "NULL" } else { "NOT NULL" };
                        stmts.push(format!(
                            "ALTER TABLE {qtable} CHANGE COLUMN {q_orig} {q_target} {dt} {null_s};"
                        ));
                    }
                } else if attr_changed {
                    if let Some(orig) = existing {
                        let (_, full_def) = mysql_col_def_from_existing(orig, Some(m));
                        stmts.push(format!("ALTER TABLE {qtable} MODIFY COLUMN {full_def};"));
                    } else {
                        let dt = clean_opt(m.data_type.as_deref()).unwrap_or("TEXT");
                        let null_s = if m.nullable.unwrap_or(true) { "NULL" } else { "NOT NULL" };
                        stmts.push(format!(
                            "ALTER TABLE {qtable} MODIFY COLUMN {q_target} {dt} {null_s};"
                        ));
                    }
                }
            }
            SqlDialect::Sqlserver => {
                if let Some(nn) = new_name {
                    let obj = match clean_opt(schema) {
                        Some(s) => format!("{s}.{table_trimmed}.{orig_name}"),
                        None => format!("{table_trimmed}.{orig_name}"),
                    };
                    stmts.push(format!(
                        "EXEC sp_rename N{}, N{}, N'COLUMN';",
                        quote_literal(&obj),
                        quote_literal(nn)
                    ));
                }
                if m.data_type.is_some() || m.nullable.is_some() {
                    let dt = clean_opt(m.data_type.as_deref())
                        .or_else(|| existing.map(|e| e.type_name.as_str()))
                        .unwrap_or("NVARCHAR(MAX)");
                    let nullable = m
                        .nullable
                        .or_else(|| existing.map(|e| e.nullable))
                        .unwrap_or(true);
                    let null_kw = if nullable { "NULL" } else { "NOT NULL" };
                    stmts.push(format!(
                        "ALTER TABLE {qtable} ALTER COLUMN {q_target} {dt} {null_kw};"
                    ));
                }
                if m.drop_default {
                    warnings.push(format!(
                        "SQL Server dropping default on [{target_name}] requires dropping its named DEFAULT constraint."
                    ));
                } else if let Some(def) = clean_opt(m.default.as_deref()) {
                    stmts.push(format!(
                        "ALTER TABLE {qtable} ADD DEFAULT ({def}) FOR {q_target};"
                    ));
                }
            }
            SqlDialect::Duckdb => {
                if let Some(nn) = new_name {
                    stmts.push(format!(
                        "ALTER TABLE {qtable} RENAME COLUMN {q_orig} TO {};",
                        quote_ident_for_dialect(dialect, nn)
                    ));
                }
                if let Some(dt) = clean_opt(m.data_type.as_deref()) {
                    stmts.push(format!(
                        "ALTER TABLE {qtable} ALTER COLUMN {q_target} SET DATA TYPE {dt};"
                    ));
                }
                if let Some(nullable) = m.nullable {
                    let act = if nullable { "DROP NOT NULL" } else { "SET NOT NULL" };
                    stmts.push(format!(
                        "ALTER TABLE {qtable} ALTER COLUMN {q_target} {act};"
                    ));
                }
                if m.drop_default {
                    stmts.push(format!(
                        "ALTER TABLE {qtable} ALTER COLUMN {q_target} DROP DEFAULT;"
                    ));
                } else if let Some(def) = clean_opt(m.default.as_deref()) {
                    stmts.push(format!(
                        "ALTER TABLE {qtable} ALTER COLUMN {q_target} SET DEFAULT {def};"
                    ));
                }
                if m.clear_comment {
                    stmts.push(format!("COMMENT ON COLUMN {qtable}.{q_target} IS NULL;"));
                } else if let Some(cmt) = clean_opt(m.comment.as_deref()) {
                    stmts.push(format!(
                        "COMMENT ON COLUMN {qtable}.{q_target} IS {};",
                        quote_literal(cmt)
                    ));
                }
            }
            SqlDialect::Sqlite => {
                if let Some(nn) = new_name {
                    stmts.push(format!(
                        "ALTER TABLE {qtable} RENAME COLUMN {q_orig} TO {};",
                        quote_ident_for_dialect(dialect, nn)
                    ));
                }
            }
            SqlDialect::Oracle | SqlDialect::Generic | SqlDialect::Clickhouse => {
                if let Some(nn) = new_name {
                    stmts.push(format!(
                        "ALTER TABLE {qtable} RENAME COLUMN {q_orig} TO {};",
                        quote_ident_for_dialect(dialect, nn)
                    ));
                }
                if m.data_type.is_some() || m.nullable.is_some() || m.default.is_some() {
                    let dt = clean_opt(m.data_type.as_deref())
                        .or_else(|| existing.map(|e| e.type_name.as_str()))
                        .unwrap_or("VARCHAR2(255)");
                    let mut clause = format!("{q_target} {dt}");
                    if let Some(def) = clean_opt(m.default.as_deref()) {
                        clause.push_str(&format!(" DEFAULT {def}"));
                    }
                    if let Some(nullable) = m.nullable {
                        clause.push_str(if nullable { " NULL" } else { " NOT NULL" });
                    }
                    stmts.push(format!("ALTER TABLE {qtable} MODIFY ({clause});"));
                }
            }
        }
    }

    // 8. Add columns
    for col in &plan.add_columns {
        let def = format_column_def(dialect, col, false)?;
        match dialect {
            SqlDialect::Sqlserver => stmts.push(format!("ALTER TABLE {qtable} ADD {def};")),
            SqlDialect::Oracle => stmts.push(format!("ALTER TABLE {qtable} ADD ({def});")),
            _ => stmts.push(format!("ALTER TABLE {qtable} ADD COLUMN {def};")),
        }
        if matches!(
            dialect,
            SqlDialect::Postgres | SqlDialect::Duckdb | SqlDialect::Oracle
        ) {
            if let Some(cmt) = clean_opt(col.comment.as_deref()) {
                stmts.push(format!(
                    "COMMENT ON COLUMN {qtable}.{} IS {};",
                    quote_ident_for_dialect(dialect, col.name.trim()),
                    quote_literal(cmt)
                ));
            }
        }
    }

    // 9. Reorder columns (MySQL native MODIFY ... FIRST/AFTER; other non-SQLite dialects warn)
    if let Some(desired_order) = &plan.reorder_columns {
        if !desired_order.is_empty() {
            if dialect == SqlDialect::Mysql {
                // Build map of final column name -> MySQL full definition
                let mut defs_by_name: HashMap<String, String> = HashMap::new();
                for c in &current.columns {
                    let low = c.name.to_ascii_lowercase();
                    if plan
                        .drop_columns
                        .iter()
                        .any(|d| d.trim().eq_ignore_ascii_case(&c.name))
                    {
                        continue;
                    }
                    let patch = mod_by_orig.get(&low).copied();
                    let (final_name, def) = mysql_col_def_from_existing(c, patch);
                    defs_by_name.insert(final_name.to_ascii_lowercase(), def);
                }
                for c in &plan.add_columns {
                    let def = format_column_def(SqlDialect::Mysql, c, false)?;
                    defs_by_name.insert(c.name.trim().to_ascii_lowercase(), def);
                }
                for (i, col_name) in desired_order.iter().enumerate() {
                    if let Some(def) = defs_by_name.get(&col_name.trim().to_ascii_lowercase()) {
                        let pos = if i == 0 {
                            "FIRST".to_string()
                        } else {
                            format!(
                                "AFTER {}",
                                quote_ident_for_dialect(dialect, desired_order[i - 1].trim())
                            )
                        };
                        stmts.push(format!("ALTER TABLE {qtable} MODIFY COLUMN {def} {pos};"));
                    }
                }
            } else {
                warnings.push(format!(
                    "{dialect:?} does not support in-place physical column reordering; reorder step was skipped."
                ));
            }
        }
    }

    // 10. Add constraints
    for con in &plan.add_constraints {
        let clause = format_constraint_clause(dialect, con)?;
        stmts.push(format!("ALTER TABLE {qtable} ADD {clause};"));
    }

    // 11. Add foreign keys
    let include_fk_schema = !matches!(dialect, SqlDialect::Sqlite);
    for fk in &plan.add_fks {
        let clause = format_fk_clause(dialect, fk, include_fk_schema)?;
        stmts.push(format!("ALTER TABLE {qtable} ADD {clause};"));
    }

    // 12. Add indexes
    for ix in &plan.add_indexes {
        stmts.push(format_create_index_sql(dialect, schema, table_trimmed, ix)?);
    }

    // 13. Add partitions
    for part in &plan.add_partitions {
        let pname = part.name.trim();
        let bound = part.bound.trim();
        if pname.is_empty() || bound.is_empty() {
            continue;
        }
        match dialect {
            SqlDialect::Postgres => {
                let qp = qualify_for_dialect(dialect, schema, pname);
                stmts.push(format!("CREATE TABLE {qp} PARTITION OF {qtable} {bound};"));
            }
            SqlDialect::Mysql => {
                stmts.push(format!(
                    "ALTER TABLE {qtable} ADD PARTITION (PARTITION {} {bound});",
                    quote_ident_for_dialect(dialect, pname)
                ));
            }
            SqlDialect::Oracle => {
                stmts.push(format!(
                    "ALTER TABLE {qtable} ADD PARTITION {} {bound};",
                    quote_ident_for_dialect(dialect, pname)
                ));
            }
            _ => warnings.push(format!(
                "Adding partition `{pname}` is not natively supported on {dialect:?}."
            )),
        }
    }

    // 14. Add triggers
    for tr in &plan.add_triggers {
        let body = tr.body_sql.trim();
        if body.is_empty() {
            continue;
        }
        let stmt = if body.ends_with(';') {
            body.to_string()
        } else {
            format!("{body};")
        };
        stmts.push(stmt);
    }

    // 15. Table options patch
    if let Some(opts) = &plan.table_options_patch {
        match dialect {
            SqlDialect::Postgres => {
                if opts.clear_comment {
                    stmts.push(format!("COMMENT ON TABLE {qtable} IS NULL;"));
                } else if let Some(cmt) = clean_opt(opts.comment.as_deref()) {
                    stmts.push(format!(
                        "COMMENT ON TABLE {qtable} IS {};",
                        quote_literal(cmt)
                    ));
                }
                if let Some(ts) = clean_opt(opts.tablespace.as_deref()) {
                    stmts.push(format!(
                        "ALTER TABLE {qtable} SET TABLESPACE {};",
                        quote_ident_for_dialect(dialect, ts)
                    ));
                }
                if let Some(params) = opts.storage_parameters.as_ref().filter(|p| !p.is_empty()) {
                    stmts.push(format!(
                        "ALTER TABLE {qtable} SET ({});",
                        params.join(", ")
                    ));
                }
            }
            SqlDialect::Mysql => {
                let mut clauses = Vec::new();
                if let Some(eng) = clean_opt(opts.engine.as_deref()) {
                    clauses.push(format!("ENGINE={eng}"));
                }
                if let Some(cs) = clean_opt(opts.charset.as_deref()) {
                    clauses.push(format!("DEFAULT CHARSET={cs}"));
                }
                if let Some(col) = clean_opt(opts.collation.as_deref()) {
                    clauses.push(format!("COLLATE={col}"));
                }
                if let Some(ai) = clean_opt(opts.auto_increment.as_deref()) {
                    clauses.push(format!("AUTO_INCREMENT={ai}"));
                }
                if opts.clear_comment {
                    clauses.push("COMMENT=''".into());
                } else if let Some(cmt) = clean_opt(opts.comment.as_deref()) {
                    clauses.push(format!("COMMENT={}", quote_literal(cmt)));
                }
                if !clauses.is_empty() {
                    stmts.push(format!("ALTER TABLE {qtable} {};", clauses.join(", ")));
                }
            }
            SqlDialect::Duckdb | SqlDialect::Oracle => {
                if opts.clear_comment {
                    stmts.push(format!("COMMENT ON TABLE {qtable} IS NULL;"));
                } else if let Some(cmt) = clean_opt(opts.comment.as_deref()) {
                    stmts.push(format!(
                        "COMMENT ON TABLE {qtable} IS {};",
                        quote_literal(cmt)
                    ));
                }
            }
            _ => {}
        }
    }

    Ok(AlterPreview {
        statements: stmts,
        requires_rebuild: false,
        transactional_ddl,
        warnings,
        fingerprint,
    })
}

/// Pure fallback preview for SQLite rebuild when only `TableStructure` is available (no live `sqlite_master`).
fn build_sqlite_fallback_rebuild_preview(
    schema: Option<&str>,
    table: &str,
    current: &TableStructure,
    plan: &TableStructureChangePlan,
) -> Result<Vec<String>, DbError> {
    let ns = clean_opt(schema).unwrap_or("main");
    let q_old = qualify_for_dialect(SqlDialect::Sqlite, Some(ns), table);
    let tmp_name = format!("__catio_rebuild_{table}");
    let q_tmp = qualify_for_dialect(SqlDialect::Sqlite, Some(ns), &tmp_name);

    let drop_set: HashSet<String> = plan
        .drop_columns
        .iter()
        .map(|c| c.trim().to_ascii_lowercase())
        .collect();
    let mod_map: HashMap<String, &ModifyColumnSpec> = plan
        .modify_columns
        .iter()
        .map(|m| (m.original_name.trim().to_ascii_lowercase(), m))
        .collect();

    let mut cols: Vec<(Option<String>, CreateColumnSpec)> = Vec::new();
    for c in &current.columns {
        let low = c.name.to_ascii_lowercase();
        if drop_set.contains(&low) {
            continue;
        }
        let m = mod_map.get(&low).copied();
        let spec = CreateColumnSpec {
            name: m
                .and_then(|p| clean_opt(p.new_name.as_deref()))
                .unwrap_or(&c.name)
                .to_string(),
            data_type: m
                .and_then(|p| clean_opt(p.data_type.as_deref()))
                .unwrap_or(&c.type_name)
                .to_string(),
            nullable: m.and_then(|p| p.nullable).unwrap_or(c.nullable),
            default: if m.is_some_and(|p| p.drop_default) {
                None
            } else if let Some(d) = m.and_then(|p| clean_opt(p.default.as_deref())) {
                Some(d.to_string())
            } else {
                c.default.clone()
            },
            primary_key: m
                .and_then(|p| p.primary_key)
                .unwrap_or_else(|| c.key.eq_ignore_ascii_case("PK")),
            auto_increment: false,
            unique: c.key.eq_ignore_ascii_case("UNI"),
            comment: None,
            generated_expr: None,
            generated_stored: None,
        };
        cols.push((Some(c.name.clone()), spec));
    }
    for add in &plan.add_columns {
        cols.push((None, add.clone()));
    }

    let mut body: Vec<String> = Vec::new();
    let mut pk_cols: Vec<String> = Vec::new();
    for (_, col) in &cols {
        if col.primary_key {
            pk_cols.push(col.name.clone());
        }
        body.push(format!("  {}", format_column_def(SqlDialect::Sqlite, col, false)?));
    }
    if !pk_cols.is_empty() {
        let pk_list = pk_cols
            .iter()
            .map(|c| quote_ident_for_dialect(SqlDialect::Sqlite, c))
            .collect::<Vec<_>>()
            .join(", ");
        body.push(format!("  PRIMARY KEY ({pk_list})"));
    }
    for fk in &plan.add_fks {
        body.push(format!(
            "  {}",
            format_fk_clause(SqlDialect::Sqlite, fk, false)?
        ));
    }
    for con in &plan.add_constraints {
        body.push(format!("  {}", format_constraint_clause(SqlDialect::Sqlite, con)?));
    }

    let create_sql = format!("CREATE TABLE {q_tmp} (\n{}\n);", body.join(",\n"));
    let copied: Vec<(&str, &str)> = cols
        .iter()
        .filter_map(|(orig, spec)| Some((orig.as_deref()?, spec.name.as_str())))
        .collect();

    let mut stmts = vec![
        "PRAGMA foreign_keys = OFF;".to_string(),
        "BEGIN IMMEDIATE;".to_string(),
        create_sql,
    ];
    if !copied.is_empty() {
        let dst = copied
            .iter()
            .map(|(_, d)| quote_ident_for_dialect(SqlDialect::Sqlite, d))
            .collect::<Vec<_>>()
            .join(", ");
        let src = copied
            .iter()
            .map(|(s, _)| quote_ident_for_dialect(SqlDialect::Sqlite, s))
            .collect::<Vec<_>>()
            .join(", ");
        stmts.push(format!("INSERT INTO {q_tmp} ({dst}) SELECT {src} FROM {q_old};"));
    }
    stmts.push(format!("DROP TABLE {q_old};"));
    stmts.push(format!(
        "ALTER TABLE {q_tmp} RENAME TO {};",
        quote_ident_for_dialect(SqlDialect::Sqlite, table)
    ));
    for ix in &plan.add_indexes {
        stmts.push(format_create_index_sql(SqlDialect::Sqlite, Some(ns), table, ix)?);
    }
    stmts.push(format!(
        "PRAGMA {}.foreign_key_check;",
        quote_ident_for_dialect(SqlDialect::Sqlite, ns)
    ));
    stmts.push("COMMIT;".to_string());
    stmts.push("PRAGMA foreign_keys = ON;".to_string());
    Ok(stmts)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::driver::{ColumnDef, ConstraintDef, ForeignKeyDef, IndexDef, TableOptions};

    fn sample_structure() -> TableStructure {
        TableStructure {
            comment: "Orders".into(),
            columns: vec![
                ColumnDef {
                    name: "id".into(),
                    type_name: "bigint".into(),
                    nullable: false,
                    default: None,
                    key: "PK".into(),
                    comment: "Primary key".into(),
                },
                ColumnDef {
                    name: "status".into(),
                    type_name: "varchar(32)".into(),
                    nullable: false,
                    default: Some("'pending'".into()),
                    key: String::new(),
                    comment: "Order status".into(),
                },
                ColumnDef {
                    name: "amount".into(),
                    type_name: "numeric(12,2)".into(),
                    nullable: true,
                    default: Some("0".into()),
                    key: String::new(),
                    comment: String::new(),
                },
            ],
            indexes: vec![IndexDef {
                name: "idx_orders_status".into(),
                columns: "status".into(),
                unique: false,
                method: "btree".into(),
                ..Default::default()
            }],
            fks: vec![ForeignKeyDef {
                column: "id".into(),
                references: "public.customers.id".into(),
                on_delete: "RESTRICT".into(),
                on_update: "NO ACTION".into(),
                constraint_name: Some("fk_orders_customer".into()),
            }],
            triggers: vec![],
            constraints: vec![ConstraintDef {
                name: "chk_amount".into(),
                kind: "CHECK".into(),
                expression: "amount >= 0".into(),
                columns: vec!["amount".into()],
                enforced: Some(true),
            }],
            partitions: vec![],
            options: Some(TableOptions {
                engine: Some("InnoDB".into()),
                charset: Some("utf8mb4".into()),
                ..Default::default()
            }),
        }
    }

    #[test]
    fn transactional_ddl_flags_mysql_and_oracle_false() {
        assert!(is_transactional_ddl(SqlDialect::Postgres));
        assert!(is_transactional_ddl(SqlDialect::Sqlite));
        assert!(is_transactional_ddl(SqlDialect::Duckdb));
        assert!(is_transactional_ddl(SqlDialect::Sqlserver));
        assert!(!is_transactional_ddl(SqlDialect::Mysql));
        assert!(!is_transactional_ddl(SqlDialect::Oracle));
    }

    #[test]
    fn create_table_postgres_partitioned_with_constraints_and_indexes() {
        let plan = TableCreatePlan {
            table_name: "orders".into(),
            if_not_exists: true,
            columns: vec![
                CreateColumnSpec {
                    name: "id".into(),
                    data_type: "bigint".into(),
                    nullable: false,
                    primary_key: true,
                    ..Default::default()
                },
                CreateColumnSpec {
                    name: "created_at".into(),
                    data_type: "timestamptz".into(),
                    nullable: false,
                    primary_key: true,
                    default: Some("now()".into()),
                    ..Default::default()
                },
                CreateColumnSpec {
                    name: "customer_id".into(),
                    data_type: "bigint".into(),
                    nullable: false,
                    comment: Some("Customer ID".into()),
                    ..Default::default()
                },
                CreateColumnSpec {
                    name: "amount".into(),
                    data_type: "numeric(12,2)".into(),
                    nullable: false,
                    default: Some("0".into()),
                    ..Default::default()
                },
            ],
            primary_key: vec!["id".into(), "created_at".into()],
            foreign_keys: vec![ForeignKeySpec {
                name: Some("fk_orders_customer".into()),
                columns: vec!["customer_id".into()],
                ref_schema: Some("public".into()),
                ref_table: "customers".into(),
                ref_columns: vec!["id".into()],
                on_delete: Some("RESTRICT".into()),
                on_update: None,
            }],
            constraints: vec![ConstraintSpec {
                name: Some("chk_amount_pos".into()),
                kind: "CHECK".into(),
                expression: Some("amount >= 0".into()),
                columns: vec![],
            }],
            indexes: vec![IndexSpec {
                name: "idx_orders_customer".into(),
                columns: vec!["customer_id".into()],
                unique: false,
                method: Some("btree".into()),
                predicate: Some("amount > 0".into()),
            }],
            partition: Some(PartitionSpec {
                strategy: "RANGE".into(),
                expression: "created_at".into(),
                partitions: vec![PartitionItemSpec {
                    name: "orders_2026_q1".into(),
                    bound: "FOR VALUES FROM ('2026-01-01') TO ('2026-04-01')".into(),
                }],
            }),
            options: Some(TableOptionsPatch {
                comment: Some("Partitioned orders".into()),
                tablespace: Some("pg_default".into()),
                storage_parameters: Some(vec!["fillfactor=80".into()]),
                ..Default::default()
            }),
        };

        let preview = build_create_table_preview(
            DatabaseType::Postgres,
            None,
            Some("public"),
            &plan,
        )
        .expect("pg create table");
        assert!(preview.transactional_ddl);
        let joined = preview.statements.join("\n");
        assert!(joined.contains(r#"CREATE TABLE IF NOT EXISTS "public"."orders""#), "{joined}");
        assert!(joined.contains(r#"PRIMARY KEY ("id", "created_at")"#), "{joined}");
        assert!(joined.contains(r#"PARTITION BY RANGE (created_at)"#), "{joined}");
        assert!(joined.contains(r#"CREATE TABLE "public"."orders_2026_q1" PARTITION OF "public"."orders""#), "{joined}");
        assert!(joined.contains(r#"CREATE INDEX "idx_orders_customer" ON "public"."orders" USING btree ("customer_id") WHERE amount > 0"#), "{joined}");
        assert!(joined.contains(r#"COMMENT ON TABLE "public"."orders" IS 'Partitioned orders'"#), "{joined}");
        assert!(joined.contains(r#"COMMENT ON COLUMN "public"."orders"."customer_id" IS 'Customer ID'"#), "{joined}");
    }

    #[test]
    fn create_table_mysql_partitioned_marks_non_transactional() {
        let plan = TableCreatePlan {
            table_name: "events".into(),
            columns: vec![
                CreateColumnSpec {
                    name: "id".into(),
                    data_type: "BIGINT".into(),
                    nullable: false,
                    primary_key: true,
                    auto_increment: true,
                    ..Default::default()
                },
                CreateColumnSpec {
                    name: "event_year".into(),
                    data_type: "INT".into(),
                    nullable: false,
                    primary_key: true,
                    ..Default::default()
                },
            ],
            partition: Some(PartitionSpec {
                strategy: "RANGE".into(),
                expression: "event_year".into(),
                partitions: vec![PartitionItemSpec {
                    name: "p2026".into(),
                    bound: "VALUES LESS THAN (2027)".into(),
                }],
            }),
            options: Some(TableOptionsPatch {
                engine: Some("InnoDB".into()),
                charset: Some("utf8mb4".into()),
                comment: Some("Event log".into()),
                ..Default::default()
            }),
            ..Default::default()
        };

        let preview = build_create_table_preview(DatabaseType::Mysql, None, Some("analytics"), &plan)
            .expect("mysql create");
        assert!(!preview.transactional_ddl);
        let sql = &preview.statements[0];
        assert!(sql.contains("CREATE TABLE `analytics`.`events`"), "{sql}");
        assert!(sql.contains("AUTO_INCREMENT"), "{sql}");
        assert!(sql.contains("ENGINE=InnoDB"), "{sql}");
        assert!(sql.contains("DEFAULT CHARSET=utf8mb4"), "{sql}");
        assert!(sql.contains("PARTITION BY RANGE (event_year)"), "{sql}");
        assert!(sql.contains("PARTITION `p2026` VALUES LESS THAN (2027)"), "{sql}");
    }

    #[test]
    fn create_table_mssql_sqlite_and_duckdb_dialects() {
        let base_plan = TableCreatePlan {
            table_name: "items".into(),
            columns: vec![
                CreateColumnSpec {
                    name: "id".into(),
                    data_type: "INT".into(),
                    nullable: false,
                    primary_key: true,
                    auto_increment: true,
                    ..Default::default()
                },
                CreateColumnSpec {
                    name: "price".into(),
                    data_type: "DOUBLE".into(),
                    nullable: false,
                    default: Some("0".into()),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };

        let mssql = build_create_table_preview(DatabaseType::Sqlserver, None, Some("dbo"), &base_plan).unwrap();
        assert!(mssql.transactional_ddl);
        assert!(mssql.statements[0].contains("CREATE TABLE [dbo].[items]"), "{:?}", mssql.statements);
        assert!(mssql.statements[0].contains("IDENTITY(1,1)"), "{:?}", mssql.statements);

        let mut sqlite_plan = base_plan.clone();
        sqlite_plan.columns[0].data_type = "INTEGER".into();
        sqlite_plan.options = Some(TableOptionsPatch {
            strict: Some(true),
            ..Default::default()
        });
        let sqlite = build_create_table_preview(DatabaseType::Sqlite, None, Some("main"), &sqlite_plan).unwrap();
        assert!(sqlite.transactional_ddl);
        assert!(sqlite.statements[0].contains("STRICT"), "{:?}", sqlite.statements);

        let duck = build_create_table_preview(DatabaseType::Duckdb, None, Some("main"), &base_plan).unwrap();
        assert!(duck.transactional_ddl);
        assert!(duck.statements[0].contains(r#"CREATE TABLE "main"."items""#), "{:?}", duck.statements);

        // Partitioned table on SQLite or DuckDB must be explicitly rejected as Unsupported.
        let mut bad_part = base_plan.clone();
        bad_part.partition = Some(PartitionSpec {
            strategy: "RANGE".into(),
            expression: "id".into(),
            partitions: vec![],
        });
        assert!(matches!(
            build_create_table_preview(DatabaseType::Sqlite, None, Some("main"), &bad_part),
            Err(DbError::Unsupported(_))
        ));
        assert!(matches!(
            build_create_table_preview(DatabaseType::Duckdb, None, Some("main"), &bad_part),
            Err(DbError::Unsupported(_))
        ));
    }

    #[test]
    fn multi_change_alter_generates_statements_across_5_dialects() {
        let st = sample_structure();
        let plan = TableStructureChangePlan {
            add_columns: vec![CreateColumnSpec {
                name: "updated_by".into(),
                data_type: "varchar(64)".into(),
                nullable: true,
                comment: Some("Operator".into()),
                ..Default::default()
            }],
            modify_columns: vec![ModifyColumnSpec {
                original_name: "status".into(),
                new_name: Some("order_status".into()),
                data_type: Some("varchar(48)".into()),
                nullable: Some(true),
                default: Some("'open'".into()),
                ..Default::default()
            }],
            drop_columns: vec!["amount".into()],
            add_indexes: vec![IndexSpec {
                name: "idx_orders_updated_by".into(),
                columns: vec!["updated_by".into()],
                unique: false,
                method: None,
                predicate: None,
            }],
            drop_indexes: vec!["idx_orders_status".into()],
            drop_fks: vec!["fk_orders_customer".into()],
            drop_constraints: vec!["chk_amount".into()],
            add_constraints: vec![ConstraintSpec {
                name: Some("chk_status_len".into()),
                kind: "CHECK".into(),
                expression: Some("length(order_status) > 0".into()),
                columns: vec![],
            }],
            table_options_patch: Some(TableOptionsPatch {
                comment: Some("Updated orders".into()),
                ..Default::default()
            }),
            ..Default::default()
        };

        let pg = build_table_alter_preview(DatabaseType::Postgres, None, Some("public"), "orders", &st, None, &plan).unwrap();
        assert!(pg.transactional_ddl);
        assert!(!pg.requires_rebuild);
        let pg_sql = pg.statements.join("\n");
        assert!(pg_sql.contains(r#"RENAME COLUMN "status" TO "order_status""#), "{pg_sql}");
        assert!(pg_sql.contains(r#"ALTER COLUMN "order_status" TYPE varchar(48)"#), "{pg_sql}");
        assert!(pg_sql.contains(r#"DROP COLUMN "amount""#), "{pg_sql}");
        assert!(pg_sql.contains(r#"CREATE INDEX "idx_orders_updated_by""#), "{pg_sql}");
        assert!(pg_sql.contains(r#"COMMENT ON TABLE "public"."orders" IS 'Updated orders'"#), "{pg_sql}");

        let my = build_table_alter_preview(DatabaseType::Mysql, None, Some("shop"), "orders", &st, None, &plan).unwrap();
        assert!(!my.transactional_ddl);
        let my_sql = my.statements.join("\n");
        assert!(my_sql.contains("CHANGE COLUMN `status` `order_status` varchar(48)"), "{my_sql}");
        assert!(my_sql.contains("DROP FOREIGN KEY `fk_orders_customer`"), "{my_sql}");
        assert!(my_sql.contains("DROP INDEX `idx_orders_status` ON `shop`.`orders`"), "{my_sql}");

        let ms = build_table_alter_preview(DatabaseType::Sqlserver, None, Some("dbo"), "orders", &st, None, &plan).unwrap();
        assert!(ms.transactional_ddl);
        let ms_sql = ms.statements.join("\n");
        assert!(ms_sql.contains("EXEC sp_rename"), "{ms_sql}");
        assert!(ms_sql.contains("ALTER TABLE [dbo].[orders] ALTER COLUMN [order_status] varchar(48) NULL"), "{ms_sql}");

        let dk = build_table_alter_preview(DatabaseType::Duckdb, None, Some("main"), "orders", &st, None, &plan).unwrap();
        assert!(dk.transactional_ddl);
        let dk_sql = dk.statements.join("\n");
        assert!(dk_sql.contains(r#"SET DATA TYPE varchar(48)"#), "{dk_sql}");

        let sq = build_table_alter_preview(DatabaseType::Sqlite, None, Some("main"), "orders", &st, None, &plan).unwrap();
        assert!(sq.requires_rebuild, "modifying column type/FK/constraints on SQLite must require rebuild");
        assert!(sq.transactional_ddl);

        let ora = build_table_alter_preview(DatabaseType::Jdbc, Some("oracle"), Some("APP"), "orders", &st, None, &plan).unwrap();
        assert!(!ora.transactional_ddl, "Oracle JDBC profile must mark transactional_ddl=false");
    }

    #[test]
    fn mysql_reorder_emits_first_and_after_clauses() {
        let st = sample_structure();
        let plan = TableStructureChangePlan {
            reorder_columns: Some(vec!["amount".into(), "id".into(), "status".into()]),
            ..Default::default()
        };
        let my = build_table_alter_preview(DatabaseType::Mysql, None, Some("shop"), "orders", &st, None, &plan).unwrap();
        let joined = my.statements.join("\n");
        assert!(joined.contains("MODIFY COLUMN `amount` numeric(12,2) NULL DEFAULT 0 FIRST;"), "{joined}");
        assert!(joined.contains("AFTER `amount`;"), "{joined}");
    }

    #[test]
    fn structure_fingerprint_detects_concurrent_drift() {
        let mut st = sample_structure();
        let fp1 = compute_structure_fingerprint(Some("public"), "orders", &st, None);
        let fp2 = compute_structure_fingerprint(Some("public"), "orders", &st, None);
        assert_eq!(fp1, fp2);
        assert_eq!(fp1.len(), 64);

        st.columns.push(ColumnDef {
            name: "drift".into(),
            type_name: "text".into(),
            nullable: true,
            default: None,
            key: String::new(),
            comment: String::new(),
        });
        let fp3 = compute_structure_fingerprint(Some("public"), "orders", &st, None);
        assert_ne!(fp1, fp3);
    }
}
