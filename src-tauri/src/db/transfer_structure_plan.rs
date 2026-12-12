//! Pure multi-object cross-engine transfer planner (`WU-15`).
//!
//! Responsibilities:
//! - Cross-engine SQL data type mapping (PG <-> MySQL <-> SQLite <-> DuckDB <-> MSSQL <-> JDBC)
//! - Topological dependency ordering (parent tables -> child tables -> indexes -> views),
//!   explicitly allowing self-referencing FKs (`A -> A`) and rejecting mutual FK cycles (`A <-> B`)
//! - Target table/column case conversion (`keep | lower | upper`) with preflight collision detection
//! - Ironclad per-table `WHERE` SQL injection validation via `pagination::validate_read_where_clause` & `pagination::read_query`
//! - Cross-engine DDL synthesis with `needs_review` marking for views and lossy/approximated conversions

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use serde::{Deserialize, Serialize};

use crate::db::capabilities::capabilities_for;
use crate::db::dialect::{qualified_table, quote_ident};
use crate::db::driver::{ColumnDef, ForeignKeyDef, IndexDef, TableStructure};
use crate::db::pagination::{read_query, validate_read_where_clause};
use crate::db::sql::identifiers::unquote_ident;
use crate::db::transfer::{
    check_transfer_preconditions, resolve_transfer_mapping, TransferColumnMapping, TransferMode,
};
use crate::db::{DatabaseType, DbError};

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CaseConversion {
    #[default]
    Keep,
    Lower,
    Upper,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TransferObjectKind {
    #[default]
    Table,
    View,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TransferObjectStrategy {
    #[default]
    StructureAndData,
    StructureOnly,
    DataOnly,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TransferObjectSelection {
    pub name: String,
    #[serde(default)]
    pub kind: TransferObjectKind,
    #[serde(default)]
    pub target_name: Option<String>,
    #[serde(default)]
    pub strategy: TransferObjectStrategy,
    #[serde(default)]
    pub where_clause: Option<String>,
    #[serde(default)]
    pub column_mappings: Option<Vec<TransferColumnMapping>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MultiObjectTransferPlanRequest {
    pub source_conn_id: String,
    #[serde(default)]
    pub source_schema: Option<String>,
    pub target_conn_id: String,
    #[serde(default)]
    pub target_schema: Option<String>,
    #[serde(default)]
    pub objects: Vec<TransferObjectSelection>,
    #[serde(default)]
    pub table_filters: BTreeMap<String, String>,
    #[serde(default)]
    pub mode: TransferMode,
    #[serde(default)]
    pub upsert_keys: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    pub case_conversion: CaseConversion,
    #[serde(default = "default_true")]
    pub include_indexes: bool,
    #[serde(default = "default_true")]
    pub include_foreign_keys: bool,
    #[serde(default = "default_true")]
    pub include_views: bool,
    #[serde(default)]
    pub batch_size: Option<usize>,
    #[serde(default)]
    pub allow_destructive: bool,
    #[serde(default)]
    pub type_overrides: BTreeMap<String, String>,
}

impl Default for MultiObjectTransferPlanRequest {
    fn default() -> Self {
        Self {
            source_conn_id: String::new(),
            source_schema: None,
            target_conn_id: String::new(),
            target_schema: None,
            objects: Vec::new(),
            table_filters: BTreeMap::new(),
            mode: TransferMode::Append,
            upsert_keys: BTreeMap::new(),
            case_conversion: CaseConversion::Keep,
            include_indexes: true,
            include_foreign_keys: true,
            include_views: true,
            batch_size: None,
            allow_destructive: false,
            type_overrides: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MappedType {
    pub target_type: String,
    pub lossy: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ColumnTypeMappingPreview {
    pub source_table: String,
    pub source_column: String,
    pub target_column: String,
    pub source_type: String,
    pub target_type: String,
    pub lossy: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TransferDdlPreviewItem {
    pub source_name: String,
    pub target_name: String,
    pub object_kind: TransferObjectKind,
    pub strategy: TransferObjectStrategy,
    pub ddl_statements: Vec<String>,
    pub needs_review: bool,
    pub review_reasons: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlannedTransferObject {
    pub order: usize,
    pub source_name: String,
    pub target_name: String,
    pub kind: TransferObjectKind,
    pub strategy: TransferObjectStrategy,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub where_clause: Option<String>,
    pub column_mappings: Vec<TransferColumnMapping>,
    pub upsert_keys: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub estimated_rows: Option<u64>,
    pub type_mapping_summary: String,
    pub needs_review: bool,
    pub review_reasons: Vec<String>,
    pub target_exists: bool,
    pub ddl_statements: Vec<String>,
    pub index_statements: Vec<String>,
    pub same_instance_fast_path: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TransferPlanSummary {
    pub plan_id: String,
    pub source_conn_id: String,
    pub source_schema: String,
    pub source_dialect: DatabaseType,
    pub target_conn_id: String,
    pub target_schema: String,
    pub target_dialect: DatabaseType,
    pub mode: TransferMode,
    pub case_conversion: CaseConversion,
    pub same_instance_fast_path: bool,
    pub ordered_objects: Vec<PlannedTransferObject>,
    pub type_mappings: Vec<ColumnTypeMappingPreview>,
    pub ddl_preview: Vec<TransferDdlPreviewItem>,
    pub warnings: Vec<String>,
    pub target_fingerprint: String,
}

#[derive(Debug, Clone)]
pub struct SourceObjectSnapshot {
    pub name: String,
    pub kind: TransferObjectKind,
    pub structure: Option<TableStructure>,
    pub view_ddl: Option<String>,
    pub estimated_rows: Option<u64>,
}

// ── Identifier Case Conversion ──────────────────────────────────────────────

pub fn apply_case_conversion(name: &str, conv: CaseConversion) -> String {
    match conv {
        CaseConversion::Keep => name.to_string(),
        CaseConversion::Lower => name.to_ascii_lowercase(),
        CaseConversion::Upper => name.to_ascii_uppercase(),
    }
}

pub(crate) fn use_schema_prefix(db: DatabaseType, schema: &str) -> bool {
    let trimmed = schema.trim();
    if trimmed.is_empty() {
        return false;
    }
    match db {
        DatabaseType::Sqlite | DatabaseType::Rqlite => !trimmed.eq_ignore_ascii_case("main"),
        DatabaseType::Duckdb => !trimmed.eq_ignore_ascii_case("main"),
        DatabaseType::Mysql | DatabaseType::Clickhouse => true,
        _ => capabilities_for(db).schemas,
    }
}

fn qualify_object(db: DatabaseType, schema: &str, name: &str) -> String {
    let has_schemas = use_schema_prefix(db, schema);
    qualified_table(db, has_schemas, Some(schema), name)
}

// ── Cross-Engine SQL Data Type Mapping ──────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq)]
enum CanonicalType {
    SmallSerial,
    Serial,
    BigSerial,
    TinyInt,
    SmallInt,
    Int,
    BigInt,
    Decimal(Option<(u32, u32)>),
    Float,
    Double,
    Bool,
    Char(Option<u32>),
    Varchar(Option<u32>),
    Text,
    Binary,
    Date,
    Time,
    Timestamp,
    TimestampTz,
    Json,
    Uuid,
    Unknown(String),
}

fn parse_canonical_type(raw: &str) -> CanonicalType {
    let collapsed = raw
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase();
    let trimmed = collapsed
        .replace(" ( ", "(")
        .replace(" (", "(")
        .replace("( ", "(")
        .replace(" )", ")")
        .replace(", ", ",")
        .replace(" ,", ",");

    if trimmed.ends_with("[]") || trimmed.starts_with('_') {
        return CanonicalType::Unknown(raw.trim().to_string());
    }

    // Strip unsigned/zerofill modifiers after recording base
    let no_mod = trimmed
        .replace(" unsigned", "")
        .replace(" zerofill", "")
        .trim()
        .to_string();

    let (base, args_str) = match no_mod.split_once('(') {
        Some((b, rest)) => (
            b.trim(),
            rest.split(')').next().unwrap_or("").trim(),
        ),
        None => (no_mod.as_str(), ""),
    };
    let args: Vec<u32> = args_str
        .split(',')
        .filter_map(|p| p.trim().parse::<u32>().ok())
        .collect();

    // Handle MySQL tinyint(1) / bit(1) as Boolean
    if matches!(base, "tinyint" | "bit") && args.first() == Some(&1) {
        return CanonicalType::Bool;
    }
    // Handle PG `timestamp(6) with time zone` / `timestamp without time zone`
    if no_mod.contains("with time zone") || base == "timestamptz" || base == "datetimeoffset" {
        return CanonicalType::TimestampTz;
    }
    if no_mod.contains("without time zone")
        || matches!(base, "timestamp" | "datetime" | "datetime2" | "smalldatetime")
    {
        return CanonicalType::Timestamp;
    }

    match base {
        "smallserial" | "serial2" => CanonicalType::SmallSerial,
        "serial" | "serial4" => CanonicalType::Serial,
        "bigserial" | "serial8" => CanonicalType::BigSerial,
        "tinyint" | "int1" => CanonicalType::TinyInt,
        "smallint" | "int2" => CanonicalType::SmallInt,
        "int" | "integer" | "int4" | "mediumint" | "signed" => CanonicalType::Int,
        "bigint" | "int8" | "hugeint" => CanonicalType::BigInt,
        "numeric" | "decimal" | "dec" | "number" | "money" | "smallmoney" => {
            if base == "money" {
                CanonicalType::Decimal(Some((19, 4)))
            } else if base == "smallmoney" {
                CanonicalType::Decimal(Some((10, 4)))
            } else if args.len() >= 2 {
                CanonicalType::Decimal(Some((args[0], args[1])))
            } else if args.len() == 1 {
                CanonicalType::Decimal(Some((args[0], 0)))
            } else {
                CanonicalType::Decimal(None)
            }
        }
        "real" | "float4" | "float" => CanonicalType::Float,
        "double" | "double precision" | "float8" => CanonicalType::Double,
        "bool" | "boolean" | "bit" => CanonicalType::Bool,
        "char" | "character" | "nchar" | "bpchar" => CanonicalType::Char(args.first().copied()),
        "varchar" | "character varying" | "nvarchar" | "varchar2" | "nvarchar2" | "string" => {
            if args_str.eq_ignore_ascii_case("max") {
                CanonicalType::Text
            } else {
                CanonicalType::Varchar(args.first().copied())
            }
        }
        "text" | "clob" | "longtext" | "mediumtext" | "tinytext" | "ntext" => CanonicalType::Text,
        "bytea" | "blob" | "tinyblob" | "mediumblob" | "longblob" | "binary" | "varbinary"
        | "longvarbinary" | "image" | "raw" | "binary varying" => CanonicalType::Binary,
        "date" => CanonicalType::Date,
        "time" | "timetz" | "time without time zone" | "time with time zone" => CanonicalType::Time,
        "json" | "jsonb" => CanonicalType::Json,
        "uuid" | "uniqueidentifier" => CanonicalType::Uuid,
        _ => CanonicalType::Unknown(raw.trim().to_string()),
    }
}

/// Map a source column SQL type into the target engine's native SQL type.
/// Supports PG <-> MySQL <-> SQLite <-> DuckDB <-> MSSQL <-> JDBC (plus ClickHouse / Rqlite).
pub fn map_column_type(
    source_db: DatabaseType,
    target_db: DatabaseType,
    raw_type: &str,
) -> MappedType {
    let trimmed = raw_type.trim();
    if trimmed.is_empty() {
        return MappedType {
            target_type: match target_db {
                DatabaseType::Sqlserver => "NVARCHAR(MAX)".into(),
                _ => "TEXT".into(),
            },
            lossy: false,
            note: None,
        };
    }

    let canonical = parse_canonical_type(trimmed);

    // Unknown/engine-specific type
    if let CanonicalType::Unknown(orig) = canonical {
        if source_db == target_db {
            return MappedType {
                target_type: orig,
                lossy: false,
                note: None,
            };
        }
        let fallback = match target_db {
            DatabaseType::Sqlserver => "NVARCHAR(MAX)",
            DatabaseType::Clickhouse => "String",
            _ => "TEXT",
        };
        return MappedType {
            target_type: fallback.into(),
            lossy: true,
            note: Some(format!(
                "Approximated dialect-specific type '{orig}' as {fallback} for {target_db:?}"
            )),
        };
    }

    let (target_type, lossy, note): (String, bool, Option<String>) = match (target_db, canonical) {
        // ── PostgreSQL ──
        (DatabaseType::Postgres, CanonicalType::SmallSerial) => ("SMALLSERIAL".into(), false, None),
        (DatabaseType::Postgres, CanonicalType::Serial) => ("SERIAL".into(), false, None),
        (DatabaseType::Postgres, CanonicalType::BigSerial) => ("BIGSERIAL".into(), false, None),
        (DatabaseType::Postgres, CanonicalType::TinyInt | CanonicalType::SmallInt) => ("SMALLINT".into(), false, None),
        (DatabaseType::Postgres, CanonicalType::Int) => ("INTEGER".into(), false, None),
        (DatabaseType::Postgres, CanonicalType::BigInt) => ("BIGINT".into(), false, None),
        (DatabaseType::Postgres, CanonicalType::Decimal(Some((p, s)))) => (format!("NUMERIC({p},{s})"), false, None),
        (DatabaseType::Postgres, CanonicalType::Decimal(None)) => ("NUMERIC".into(), false, None),
        (DatabaseType::Postgres, CanonicalType::Float) => ("REAL".into(), false, None),
        (DatabaseType::Postgres, CanonicalType::Double) => ("DOUBLE PRECISION".into(), false, None),
        (DatabaseType::Postgres, CanonicalType::Bool) => ("BOOLEAN".into(), false, None),
        (DatabaseType::Postgres, CanonicalType::Char(Some(n))) => (format!("CHAR({n})"), false, None),
        (DatabaseType::Postgres, CanonicalType::Char(None)) => ("CHAR(1)".into(), false, None),
        (DatabaseType::Postgres, CanonicalType::Varchar(Some(n))) => (format!("VARCHAR({n})"), false, None),
        (DatabaseType::Postgres, CanonicalType::Varchar(None) | CanonicalType::Text) => ("TEXT".into(), false, None),
        (DatabaseType::Postgres, CanonicalType::Binary) => ("BYTEA".into(), false, None),
        (DatabaseType::Postgres, CanonicalType::Date) => ("DATE".into(), false, None),
        (DatabaseType::Postgres, CanonicalType::Time) => ("TIME".into(), false, None),
        (DatabaseType::Postgres, CanonicalType::Timestamp) => ("TIMESTAMP".into(), false, None),
        (DatabaseType::Postgres, CanonicalType::TimestampTz) => ("TIMESTAMPTZ".into(), false, None),
        (DatabaseType::Postgres, CanonicalType::Json) => ("JSONB".into(), false, None),
        (DatabaseType::Postgres, CanonicalType::Uuid) => ("UUID".into(), false, None),

        // ── MySQL ──
        (DatabaseType::Mysql, CanonicalType::SmallSerial) => ("SMALLINT AUTO_INCREMENT".into(), false, None),
        (DatabaseType::Mysql, CanonicalType::Serial) => ("INT AUTO_INCREMENT".into(), false, None),
        (DatabaseType::Mysql, CanonicalType::BigSerial) => ("BIGINT AUTO_INCREMENT".into(), false, None),
        (DatabaseType::Mysql, CanonicalType::TinyInt) => ("TINYINT".into(), false, None),
        (DatabaseType::Mysql, CanonicalType::SmallInt) => ("SMALLINT".into(), false, None),
        (DatabaseType::Mysql, CanonicalType::Int) => ("INT".into(), false, None),
        (DatabaseType::Mysql, CanonicalType::BigInt) => ("BIGINT".into(), false, None),
        (DatabaseType::Mysql, CanonicalType::Decimal(Some((p, s)))) => (format!("DECIMAL({p},{s})"), false, None),
        (DatabaseType::Mysql, CanonicalType::Decimal(None)) => ("DECIMAL(38,10)".into(), true, Some("Unbounded decimal mapped to DECIMAL(38,10)".into())),
        (DatabaseType::Mysql, CanonicalType::Float) => ("FLOAT".into(), false, None),
        (DatabaseType::Mysql, CanonicalType::Double) => ("DOUBLE".into(), false, None),
        (DatabaseType::Mysql, CanonicalType::Bool) => ("TINYINT(1)".into(), false, None),
        (DatabaseType::Mysql, CanonicalType::Char(Some(n))) => (format!("CHAR({})", n.min(255)), n > 255, None),
        (DatabaseType::Mysql, CanonicalType::Char(None)) => ("CHAR(1)".into(), false, None),
        (DatabaseType::Mysql, CanonicalType::Varchar(Some(n))) if n <= 16383 => (format!("VARCHAR({n})"), false, None),
        (DatabaseType::Mysql, CanonicalType::Varchar(_) | CanonicalType::Text) => ("TEXT".into(), false, None),
        (DatabaseType::Mysql, CanonicalType::Binary) => ("LONGBLOB".into(), false, None),
        (DatabaseType::Mysql, CanonicalType::Date) => ("DATE".into(), false, None),
        (DatabaseType::Mysql, CanonicalType::Time) => ("TIME(6)".into(), false, None),
        (DatabaseType::Mysql, CanonicalType::Timestamp) => ("DATETIME(6)".into(), false, None),
        (DatabaseType::Mysql, CanonicalType::TimestampTz) => ("DATETIME(6)".into(), false, Some("Timezone offset normalized to DATETIME(6)".into())),
        (DatabaseType::Mysql, CanonicalType::Json) => ("JSON".into(), false, None),
        (DatabaseType::Mysql, CanonicalType::Uuid) => ("CHAR(36)".into(), false, None),

        // ── SQLite / Rqlite ──
        (DatabaseType::Sqlite | DatabaseType::Rqlite, CanonicalType::SmallSerial | CanonicalType::Serial | CanonicalType::BigSerial | CanonicalType::TinyInt | CanonicalType::SmallInt | CanonicalType::Int | CanonicalType::BigInt | CanonicalType::Bool) => ("INTEGER".into(), false, None),
        (DatabaseType::Sqlite | DatabaseType::Rqlite, CanonicalType::Float | CanonicalType::Double) => ("REAL".into(), false, None),
        (DatabaseType::Sqlite | DatabaseType::Rqlite, CanonicalType::Decimal(_)) => ("NUMERIC".into(), false, None),
        (DatabaseType::Sqlite | DatabaseType::Rqlite, CanonicalType::Binary) => ("BLOB".into(), false, None),
        (DatabaseType::Sqlite | DatabaseType::Rqlite, CanonicalType::Char(_) | CanonicalType::Varchar(_) | CanonicalType::Text | CanonicalType::Date | CanonicalType::Time | CanonicalType::Timestamp | CanonicalType::TimestampTz | CanonicalType::Json | CanonicalType::Uuid) => ("TEXT".into(), false, None),

        // ── DuckDB ──
        (DatabaseType::Duckdb, CanonicalType::SmallSerial | CanonicalType::SmallInt) => ("SMALLINT".into(), false, None),
        (DatabaseType::Duckdb, CanonicalType::TinyInt) => ("TINYINT".into(), false, None),
        (DatabaseType::Duckdb, CanonicalType::Serial | CanonicalType::Int) => ("INTEGER".into(), false, None),
        (DatabaseType::Duckdb, CanonicalType::BigSerial | CanonicalType::BigInt) => ("BIGINT".into(), false, None),
        (DatabaseType::Duckdb, CanonicalType::Decimal(Some((p, s)))) => (format!("DECIMAL({},{})", p.min(38), s.min(p.min(38))), p > 38, None),
        (DatabaseType::Duckdb, CanonicalType::Decimal(None)) => ("DOUBLE".into(), true, Some("Unbounded decimal mapped to DOUBLE in DuckDB".into())),
        (DatabaseType::Duckdb, CanonicalType::Float) => ("REAL".into(), false, None),
        (DatabaseType::Duckdb, CanonicalType::Double) => ("DOUBLE".into(), false, None),
        (DatabaseType::Duckdb, CanonicalType::Bool) => ("BOOLEAN".into(), false, None),
        (DatabaseType::Duckdb, CanonicalType::Char(_) | CanonicalType::Varchar(_) | CanonicalType::Text) => ("VARCHAR".into(), false, None),
        (DatabaseType::Duckdb, CanonicalType::Binary) => ("BLOB".into(), false, None),
        (DatabaseType::Duckdb, CanonicalType::Date) => ("DATE".into(), false, None),
        (DatabaseType::Duckdb, CanonicalType::Time) => ("TIME".into(), false, None),
        (DatabaseType::Duckdb, CanonicalType::Timestamp) => ("TIMESTAMP".into(), false, None),
        (DatabaseType::Duckdb, CanonicalType::TimestampTz) => ("TIMESTAMPTZ".into(), false, None),
        // Bundled DuckDB without auto-installed json extension stores JSON reliably as VARCHAR.
        (DatabaseType::Duckdb, CanonicalType::Json) => ("VARCHAR".into(), false, Some("Stored as UTF-8 JSON text in DuckDB VARCHAR".into())),
        (DatabaseType::Duckdb, CanonicalType::Uuid) => ("UUID".into(), false, None),

        // ── SQL Server ──
        (DatabaseType::Sqlserver, CanonicalType::SmallSerial) => ("SMALLINT IDENTITY(1,1)".into(), false, None),
        (DatabaseType::Sqlserver, CanonicalType::Serial) => ("INT IDENTITY(1,1)".into(), false, None),
        (DatabaseType::Sqlserver, CanonicalType::BigSerial) => ("BIGINT IDENTITY(1,1)".into(), false, None),
        (DatabaseType::Sqlserver, CanonicalType::TinyInt) => ("TINYINT".into(), false, None),
        (DatabaseType::Sqlserver, CanonicalType::SmallInt) => ("SMALLINT".into(), false, None),
        (DatabaseType::Sqlserver, CanonicalType::Int) => ("INT".into(), false, None),
        (DatabaseType::Sqlserver, CanonicalType::BigInt) => ("BIGINT".into(), false, None),
        (DatabaseType::Sqlserver, CanonicalType::Decimal(Some((p, s)))) => (format!("DECIMAL({},{})", p.min(38), s.min(p.min(38))), p > 38, None),
        (DatabaseType::Sqlserver, CanonicalType::Decimal(None)) => ("DECIMAL(38,10)".into(), true, None),
        (DatabaseType::Sqlserver, CanonicalType::Float) => ("REAL".into(), false, None),
        (DatabaseType::Sqlserver, CanonicalType::Double) => ("FLOAT".into(), false, None),
        (DatabaseType::Sqlserver, CanonicalType::Bool) => ("BIT".into(), false, None),
        (DatabaseType::Sqlserver, CanonicalType::Char(Some(n))) => (format!("NCHAR({})", n.min(4000)), n > 4000, None),
        (DatabaseType::Sqlserver, CanonicalType::Char(None)) => ("NCHAR(1)".into(), false, None),
        (DatabaseType::Sqlserver, CanonicalType::Varchar(Some(n))) if n <= 4000 => (format!("NVARCHAR({n})"), false, None),
        (DatabaseType::Sqlserver, CanonicalType::Varchar(_) | CanonicalType::Text | CanonicalType::Json) => ("NVARCHAR(MAX)".into(), false, None),
        (DatabaseType::Sqlserver, CanonicalType::Binary) => ("VARBINARY(MAX)".into(), false, None),
        (DatabaseType::Sqlserver, CanonicalType::Date) => ("DATE".into(), false, None),
        (DatabaseType::Sqlserver, CanonicalType::Time) => ("TIME".into(), false, None),
        (DatabaseType::Sqlserver, CanonicalType::Timestamp) => ("DATETIME2".into(), false, None),
        (DatabaseType::Sqlserver, CanonicalType::TimestampTz) => ("DATETIMEOFFSET".into(), false, None),
        (DatabaseType::Sqlserver, CanonicalType::Uuid) => ("UNIQUEIDENTIFIER".into(), false, None),

        // ── ClickHouse ──
        (DatabaseType::Clickhouse, CanonicalType::TinyInt) => ("Int8".into(), false, None),
        (DatabaseType::Clickhouse, CanonicalType::SmallSerial | CanonicalType::SmallInt) => ("Int16".into(), false, None),
        (DatabaseType::Clickhouse, CanonicalType::Serial | CanonicalType::Int) => ("Int32".into(), false, None),
        (DatabaseType::Clickhouse, CanonicalType::BigSerial | CanonicalType::BigInt) => ("Int64".into(), false, None),
        (DatabaseType::Clickhouse, CanonicalType::Decimal(Some((p, s)))) => (format!("Decimal({},{})", p.min(38), s.min(p.min(38))), p > 38, None),
        (DatabaseType::Clickhouse, CanonicalType::Decimal(None)) => ("Float64".into(), true, None),
        (DatabaseType::Clickhouse, CanonicalType::Float) => ("Float32".into(), false, None),
        (DatabaseType::Clickhouse, CanonicalType::Double) => ("Float64".into(), false, None),
        (DatabaseType::Clickhouse, CanonicalType::Bool) => ("Bool".into(), false, None),
        (DatabaseType::Clickhouse, CanonicalType::Date) => ("Date32".into(), false, None),
        (DatabaseType::Clickhouse, CanonicalType::Timestamp | CanonicalType::TimestampTz) => ("DateTime64(6)".into(), false, None),
        (DatabaseType::Clickhouse, CanonicalType::Uuid) => ("UUID".into(), false, None),
        (DatabaseType::Clickhouse, _) => ("String".into(), false, None),

        // ── Generic JDBC / ANSI SQL fallback ──
        (_, CanonicalType::SmallSerial | CanonicalType::SmallInt) => ("SMALLINT".into(), false, None),
        (_, CanonicalType::TinyInt) => ("SMALLINT".into(), false, None),
        (_, CanonicalType::Serial | CanonicalType::Int) => ("INTEGER".into(), false, None),
        (_, CanonicalType::BigSerial | CanonicalType::BigInt) => ("BIGINT".into(), false, None),
        (_, CanonicalType::Decimal(Some((p, s)))) => (format!("DECIMAL({p},{s})"), false, None),
        (_, CanonicalType::Decimal(None)) => ("DECIMAL(38,10)".into(), true, None),
        (_, CanonicalType::Float) => ("REAL".into(), false, None),
        (_, CanonicalType::Double) => ("DOUBLE PRECISION".into(), false, None),
        (_, CanonicalType::Bool) => ("BOOLEAN".into(), false, None),
        (_, CanonicalType::Char(Some(n))) => (format!("CHAR({n})"), false, None),
        (_, CanonicalType::Char(None)) => ("CHAR(1)".into(), false, None),
        (_, CanonicalType::Varchar(Some(n))) => (format!("VARCHAR({n})"), false, None),
        (_, CanonicalType::Varchar(None) | CanonicalType::Text | CanonicalType::Json) => ("CLOB".into(), false, None),
        (_, CanonicalType::Binary) => ("BLOB".into(), false, None),
        (_, CanonicalType::Date) => ("DATE".into(), false, None),
        (_, CanonicalType::Time) => ("TIME".into(), false, None),
        (_, CanonicalType::Timestamp | CanonicalType::TimestampTz) => ("TIMESTAMP".into(), false, None),
        (_, CanonicalType::Uuid) => ("VARCHAR(36)".into(), false, None),
        (_, CanonicalType::Unknown(orig)) => (orig, true, None),
    };

    MappedType {
        target_type,
        lossy,
        note,
    }
}

// ── Per-Table WHERE Source Filter Validation (SQL Injection Gate) ───────────

/// Strictly validate a user-supplied per-table `WHERE` source filter via BOTH
/// `pagination::validate_read_where_clause` AND `pagination::read_query` on the composed SELECT.
pub fn validate_transfer_where_filter(
    source_db: DatabaseType,
    source_schema: Option<&str>,
    source_table: &str,
    where_clause: &str,
) -> Result<String, DbError> {
    let validated = validate_read_where_clause(source_db, where_clause)?;
    let has_schemas = source_schema
        .map(|s| use_schema_prefix(source_db, s))
        .unwrap_or(false);
    let qtbl = qualified_table(source_db, has_schemas, source_schema, source_table);
    let probe = format!("SELECT * FROM {qtbl} WHERE ({validated})");
    read_query(source_db, &probe)?;
    Ok(validated)
}

// ── FK Parsing & Topological Dependency Ordering ────────────────────────────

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

/// Topologically sort selected table names (parents before children).
/// - Self-referencing foreign keys (`A -> A`) are explicitly ALLOWED.
/// - Mutual / multi-table FK cycles (`A <-> B` or `A -> B -> C -> A`) return an explicit error.
fn sort_tables_topologically(
    table_names: &[String],
    source_objects: &BTreeMap<String, SourceObjectSnapshot>,
    include_foreign_keys: bool,
) -> Result<Vec<String>, DbError> {
    if !include_foreign_keys || table_names.len() <= 1 {
        let mut sorted = table_names.to_vec();
        sorted.sort();
        return Ok(sorted);
    }

    // Lookup selected table by case-insensitive canonical key -> exact source name
    let mut lower_to_exact: HashMap<String, String> = HashMap::new();
    for name in table_names {
        lower_to_exact.insert(name.to_ascii_lowercase(), name.clone());
    }

    let mut in_degree: HashMap<String, usize> =
        table_names.iter().map(|n| (n.clone(), 0usize)).collect();
    let mut dependents: HashMap<String, BTreeSet<String>> = HashMap::new();

    for child in table_names {
        let Some(snap) = source_objects.get(child) else {
            continue;
        };
        let Some(st) = &snap.structure else {
            continue;
        };
        let mut parents_for_child: BTreeSet<String> = BTreeSet::new();
        for fk in &st.fks {
            let (_, ref_tbl, _) = parse_fk_reference(&fk.references);
            if ref_tbl.is_empty() {
                continue;
            }
            // Self-referencing FK (A -> A) is explicitly ALLOWED — do not create a cycle edge!
            if ref_tbl.eq_ignore_ascii_case(child) {
                continue;
            }
            if let Some(parent_exact) = lower_to_exact.get(&ref_tbl.to_ascii_lowercase()) {
                if parent_exact != child && parents_for_child.insert(parent_exact.clone()) {
                    dependents
                        .entry(parent_exact.clone())
                        .or_default()
                        .insert(child.clone());
                    *in_degree.entry(child.clone()).or_insert(0) += 1;
                }
            }
        }
    }

    let mut ready: BTreeSet<String> = in_degree
        .iter()
        .filter(|(_, &deg)| deg == 0)
        .map(|(name, _)| name.clone())
        .collect();

    let mut ordered = Vec::with_capacity(table_names.len());
    while let Some(next) = ready.pop_first() {
        ordered.push(next.clone());
        if let Some(children) = dependents.get(&next) {
            for ch in children {
                if let Some(deg) = in_degree.get_mut(ch) {
                    *deg = deg.saturating_sub(1);
                    if *deg == 0 {
                        ready.insert(ch.clone());
                    }
                }
            }
        }
    }

    if ordered.len() < table_names.len() {
        let mut remaining: Vec<String> = in_degree
            .into_iter()
            .filter(|(_, deg)| *deg > 0)
            .map(|(n, _)| n)
            .collect();
        remaining.sort();
        return Err(DbError::QueryFailed(format!(
            "Cyclic foreign key dependency detected among tables: {}. Disable foreign keys or break the cycle before transferring.",
            remaining.join(", ")
        )));
    }

    Ok(ordered)
}

fn sort_views_topologically(
    view_names: &[String],
    source_objects: &BTreeMap<String, SourceObjectSnapshot>,
) -> Vec<String> {
    if view_names.len() <= 1 {
        return view_names.to_vec();
    }
    let mut in_degree: HashMap<String, usize> =
        view_names.iter().map(|v| (v.clone(), 0usize)).collect();
    let mut dependents: HashMap<String, BTreeSet<String>> = HashMap::new();

    for v in view_names {
        let ddl_low = source_objects
            .get(v)
            .and_then(|s| s.view_ddl.as_deref())
            .unwrap_or("")
            .to_ascii_lowercase();
        for other in view_names {
            if other == v {
                continue;
            }
            if ddl_low.contains(&other.to_ascii_lowercase()) {
                if dependents.entry(other.clone()).or_default().insert(v.clone()) {
                    *in_degree.entry(v.clone()).or_insert(0) += 1;
                }
            }
        }
    }

    let mut ready: BTreeSet<String> = in_degree
        .iter()
        .filter(|(_, &deg)| deg == 0)
        .map(|(n, _)| n.clone())
        .collect();
    let mut ordered = Vec::with_capacity(view_names.len());
    while let Some(next) = ready.pop_first() {
        ordered.push(next.clone());
        if let Some(deps) = dependents.get(&next) {
            for dep in deps {
                if let Some(d) = in_degree.get_mut(dep) {
                    *d = d.saturating_sub(1);
                    if *d == 0 {
                        ready.insert(dep.clone());
                    }
                }
            }
        }
    }
    if ordered.len() < view_names.len() {
        for v in view_names {
            if !ordered.contains(v) {
                ordered.push(v.clone());
            }
        }
    }
    ordered
}

// ── Cross-Engine DDL Synthesis ──────────────────────────────────────────────

fn is_portable_literal_default(raw: &str) -> bool {
    let t = raw.trim();
    if t.is_empty() {
        return false;
    }
    if (t.starts_with('\'') && t.ends_with('\''))
        || t.eq_ignore_ascii_case("true")
        || t.eq_ignore_ascii_case("false")
        || t.eq_ignore_ascii_case("null")
        || t.eq_ignore_ascii_case("current_timestamp")
        || t.parse::<f64>().is_ok()
    {
        return true;
    }
    false
}

fn is_auto_index(idx: &IndexDef) -> bool {
    let low = idx.name.to_ascii_lowercase();
    low == "primary"
        || low.ends_with("_pkey")
        || low.starts_with("sqlite_autoindex_")
        || idx.columns.trim().is_empty()
}

#[allow(clippy::too_many_arguments)]
fn build_table_ddl_and_indexes(
    source_db: DatabaseType,
    target_db: DatabaseType,
    target_schema: &str,
    source_table: &str,
    target_table: &str,
    structure: &TableStructure,
    column_mappings: &[TransferColumnMapping],
    mapped_types: &[(String, MappedType)],
    table_target_lookup: &HashMap<String, String>,
    col_target_lookup_by_table: &HashMap<String, HashMap<String, String>>,
    case_conversion: CaseConversion,
    include_foreign_keys: bool,
    include_indexes: bool,
    review_reasons: &mut Vec<String>,
) -> (Vec<String>, Vec<String>) {
    let qtable = qualify_object(target_db, target_schema, target_table);
    let col_by_src: HashMap<&str, &ColumnDef> = structure
        .columns
        .iter()
        .map(|c| (c.name.as_str(), c))
        .collect();
    let type_by_src: HashMap<&str, &MappedType> = mapped_types
        .iter()
        .map(|(s, mt)| (s.as_str(), mt))
        .collect();
    let src_to_tgt_col: HashMap<String, String> = column_mappings
        .iter()
        .filter(|m| !m.target_column.trim().is_empty())
        .map(|m| (m.source_column.to_ascii_lowercase(), m.target_column.clone()))
        .collect();

    let mut body: Vec<String> = Vec::new();
    let mut pk_target_cols: Vec<String> = Vec::new();

    for m in column_mappings {
        if m.target_column.trim().is_empty() {
            continue;
        }
        let Some(col) = col_by_src.get(m.source_column.as_str()) else {
            continue;
        };
        let target_ty = type_by_src
            .get(m.source_column.as_str())
            .map(|mt| mt.target_type.as_str())
            .unwrap_or("TEXT");

        let mut line = format!("  {} {}", quote_ident(target_db, &m.target_column), target_ty);
        if !col.nullable {
            line.push_str(" NOT NULL");
        }
        if let Some(def) = col.default.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            if source_db == target_db || is_portable_literal_default(def) {
                line.push_str(&format!(" DEFAULT {def}"));
            } else {
                review_reasons.push(format!(
                    "Skipped non-portable default `{def}` on column {}.{}",
                    source_table, col.name
                ));
            }
        }
        body.push(line);

        if col.key.eq_ignore_ascii_case("PK") {
            pk_target_cols.push(quote_ident(target_db, &m.target_column));
        }
    }

    if !pk_target_cols.is_empty() {
        body.push(format!("  PRIMARY KEY ({})", pk_target_cols.join(", ")));
    }

    if include_foreign_keys {
        for fk in &structure.fks {
            render_fk_clause_for_transfer(
                target_db,
                target_schema,
                source_table,
                fk,
                &src_to_tgt_col,
                table_target_lookup,
                col_target_lookup_by_table,
                case_conversion,
                &mut body,
                review_reasons,
            );
        }
    }

    let create_table = format!("CREATE TABLE {qtable} (\n{}\n);", body.join(",\n"));

    let mut index_stmts = Vec::new();
    if include_indexes {
        for ix in &structure.indexes {
            if is_auto_index(ix) {
                continue;
            }
            let raw_cols: Vec<String> = if !ix.column_defs.is_empty() {
                ix.column_defs.iter().map(|c| c.name.clone()).collect()
            } else {
                ix.columns
                    .split(',')
                    .map(|p| {
                        let p = p.trim();
                        let up = p.to_ascii_uppercase();
                        let bare = if up.ends_with(" DESC") {
                            &p[..p.len() - 5]
                        } else if up.ends_with(" ASC") {
                            &p[..p.len() - 4]
                        } else {
                            p
                        };
                        unquote_ident(bare)
                    })
                    .filter(|s| !s.is_empty())
                    .collect()
            };
            let mut mapped_ix_cols = Vec::new();
            let mut all_present = true;
            for rc in &raw_cols {
                if let Some(tc) = src_to_tgt_col.get(&rc.to_ascii_lowercase()) {
                    mapped_ix_cols.push(quote_ident(target_db, tc));
                } else {
                    all_present = false;
                    break;
                }
            }
            if !all_present || mapped_ix_cols.is_empty() {
                continue;
            }
            let idx_name = apply_case_conversion(&ix.name, case_conversion);
            let uniq = if ix.unique { "UNIQUE " } else { "" };
            index_stmts.push(format!(
                "CREATE {uniq}INDEX {} ON {qtable} ({});",
                quote_ident(target_db, &idx_name),
                mapped_ix_cols.join(", ")
            ));
        }
    }

    (vec![create_table], index_stmts)
}

#[allow(clippy::too_many_arguments)]
fn render_fk_clause_for_transfer(
    target_db: DatabaseType,
    target_schema: &str,
    source_table: &str,
    fk: &ForeignKeyDef,
    src_to_tgt_col: &HashMap<String, String>,
    table_target_lookup: &HashMap<String, String>,
    col_target_lookup_by_table: &HashMap<String, HashMap<String, String>>,
    case_conversion: CaseConversion,
    body: &mut Vec<String>,
    review_reasons: &mut Vec<String>,
) {
    let Some(local_tgt_col) = src_to_tgt_col.get(&fk.column.to_ascii_lowercase()) else {
        return;
    };
    let (_, ref_tbl_raw, ref_col_raw) = parse_fk_reference(&fk.references);
    if ref_tbl_raw.is_empty() || ref_col_raw.is_empty() {
        return;
    }

    // Only emit FK if referenced table is either self or included in target transfer set (otherwise FK might fail on empty target).
    let ref_tbl_low = ref_tbl_raw.to_ascii_lowercase();
    let Some(ref_tgt_tbl) = table_target_lookup.get(&ref_tbl_low) else {
        review_reasons.push(format!(
            "Skipped FK on {}.{} referencing unselected table `{}`",
            source_table, fk.column, ref_tbl_raw
        ));
        return;
    };
    let ref_tgt_col = col_target_lookup_by_table
        .get(&ref_tbl_low)
        .and_then(|m| m.get(&ref_col_raw.to_ascii_lowercase()))
        .cloned()
        .unwrap_or_else(|| apply_case_conversion(&ref_col_raw, case_conversion));

    let qref_tbl = qualify_object(target_db, target_schema, ref_tgt_tbl);
    let mut clause = format!(
        "  FOREIGN KEY ({}) REFERENCES {qref_tbl} ({})",
        quote_ident(target_db, local_tgt_col),
        quote_ident(target_db, &ref_tgt_col)
    );

    // DuckDB does not support ON DELETE / ON UPDATE referential actions on FKs.
    if target_db == DatabaseType::Duckdb {
        if (!fk.on_delete.is_empty() && !fk.on_delete.eq_ignore_ascii_case("NO ACTION"))
            || (!fk.on_update.is_empty() && !fk.on_update.eq_ignore_ascii_case("NO ACTION"))
        {
            review_reasons.push(format!(
                "Stripped FK referential action (ON DELETE/UPDATE) for DuckDB on {}.{}",
                source_table, fk.column
            ));
        }
    } else {
        if !fk.on_delete.is_empty() && !fk.on_delete.eq_ignore_ascii_case("NO ACTION") {
            clause.push_str(&format!(" ON DELETE {}", fk.on_delete));
        }
        if !fk.on_update.is_empty() && !fk.on_update.eq_ignore_ascii_case("NO ACTION") {
            clause.push_str(&format!(" ON UPDATE {}", fk.on_update));
        }
    }
    body.push(clause);
}

fn rewrite_view_ddl(
    source_db: DatabaseType,
    target_db: DatabaseType,
    target_schema: &str,
    target_view_name: &str,
    raw_view_ddl: &str,
) -> (String, Vec<String>) {
    let mut reasons = vec!["View DDL requires manual review before cross-database deployment".into()];
    let trimmed = raw_view_ddl.trim().trim_end_matches(';').trim();
    let qview = qualify_object(target_db, target_schema, target_view_name);

    // Extract SELECT body after `AS` if present
    let upper = trimmed.to_ascii_uppercase();
    let select_body = if let Some(as_pos) = upper.find(" AS ") {
        trimmed[as_pos + 4..].trim()
    } else if let Some(as_nl) = upper.find(" AS\n") {
        trimmed[as_nl + 4..].trim()
    } else if upper.starts_with("SELECT") || upper.starts_with("WITH") {
        trimmed
    } else {
        ""
    };

    if source_db != target_db {
        reasons.push(format!(
            "Cross-engine view syntax ({source_db:?} -> {target_db:?}) may use dialect-specific functions"
        ));
    }

    let create_prefix = match target_db {
        DatabaseType::Sqlite | DatabaseType::Rqlite => "CREATE VIEW IF NOT EXISTS",
        DatabaseType::Sqlserver => "CREATE OR ALTER VIEW",
        _ => "CREATE OR REPLACE VIEW",
    };

    let ddl = if !select_body.is_empty() {
        format!("{create_prefix} {qview} AS\n{select_body};")
    } else if !trimmed.is_empty() {
        format!("{trimmed};")
    } else {
        format!("-- Unable to introspect view definition for {qview}")
    };

    (ddl, reasons)
}

// ── Main Pure Transfer Planner Entrypoint ───────────────────────────────────

#[allow(clippy::too_many_arguments)]
pub fn build_transfer_plan(
    plan_id: String,
    req: &MultiObjectTransferPlanRequest,
    source_db: DatabaseType,
    source_schema: &str,
    target_db: DatabaseType,
    target_schema: &str,
    source_objects: &BTreeMap<String, SourceObjectSnapshot>,
    existing_target_tables: &HashSet<String>,
    target_fingerprint: String,
) -> Result<TransferPlanSummary, DbError> {
    if req.objects.is_empty() {
        return Err(DbError::QueryFailed(
            "Select at least one table or view to transfer".into(),
        ));
    }

    let existing_target_lower: HashSet<String> = existing_target_tables
        .iter()
        .map(|t| t.to_ascii_lowercase())
        .collect();

    // 1. Validate selection existence, resolve target names with case conversion, and check collisions!
    let mut selection_by_src: HashMap<String, &TransferObjectSelection> = HashMap::new();
    let mut table_names: Vec<String> = Vec::new();
    let mut view_names: Vec<String> = Vec::new();
    let mut target_name_by_src: HashMap<String, String> = HashMap::new();
    let mut table_target_lookup: HashMap<String, String> = HashMap::new();
    let mut seen_target_names: HashMap<String, String> = HashMap::new();

    for sel in &req.objects {
        let src_name = sel.name.trim();
        if src_name.is_empty() {
            return Err(DbError::QueryFailed("Selected object name must not be empty".into()));
        }
        let snap = source_objects.get(src_name).ok_or_else(|| {
            DbError::NotFound(format!("Source object not found: {src_name}"))
        })?;
        let eff_kind = snap.kind;
        if eff_kind == TransferObjectKind::View && !req.include_views {
            continue;
        }
        if selection_by_src.insert(src_name.to_string(), sel).is_some() {
            return Err(DbError::QueryFailed(format!(
                "Duplicate source object in selection: {src_name}"
            )));
        }

        let base_target = sel
            .target_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(src_name);
        let target_name = apply_case_conversion(base_target, req.case_conversion);

        // Preflight case-conversion / rename collision check (table & view namespace)
        let collision_key = match req.case_conversion {
            CaseConversion::Keep => target_name.clone(),
            CaseConversion::Lower | CaseConversion::Upper => target_name.to_ascii_lowercase(),
        };
        if let Some(prev_src) = seen_target_names.insert(collision_key, src_name.to_string()) {
            return Err(DbError::QueryFailed(format!(
                "Target object name collision after case conversion: '{prev_src}' and '{src_name}' both map to '{target_name}'"
            )));
        }

        // Prevent exact self-transfer onto the exact same table in the same connection & schema
        if req.source_conn_id == req.target_conn_id
            && source_schema.eq_ignore_ascii_case(target_schema)
            && src_name == target_name
        {
            return Err(DbError::QueryFailed(format!(
                "Source and target must not be the same object: {src_name}"
            )));
        }

        target_name_by_src.insert(src_name.to_string(), target_name.clone());
        if eff_kind == TransferObjectKind::Table {
            table_names.push(src_name.to_string());
            table_target_lookup.insert(src_name.to_ascii_lowercase(), target_name);
        } else {
            view_names.push(src_name.to_string());
        }
    }

    if table_names.is_empty() && view_names.is_empty() {
        return Err(DbError::QueryFailed(
            "No transferable tables or views remain after applying options".into(),
        ));
    }

    // 2. Per-table column mapping, case conversion, column collision check, WHERE validation & preconditions
    let mut resolved_col_mappings: HashMap<String, Vec<TransferColumnMapping>> = HashMap::new();
    let mut col_target_lookup_by_table: HashMap<String, HashMap<String, String>> = HashMap::new();
    let mut validated_wheres: HashMap<String, Option<String>> = HashMap::new();
    let mut resolved_upsert_keys: HashMap<String, Vec<String>> = HashMap::new();

    for tbl in &table_names {
        let sel = selection_by_src[tbl];
        let snap = &source_objects[tbl];
        let st = snap.structure.as_ref().ok_or_else(|| {
            DbError::QueryFailed(format!("Missing table structure for source table: {tbl}"))
        })?;
        let src_col_names: Vec<String> = st.columns.iter().map(|c| c.name.clone()).collect();

        // Build or validate column mappings with case conversion + collision detection
        let mappings: Vec<TransferColumnMapping> = if let Some(custom) = &sel.column_mappings {
            let converted: Vec<TransferColumnMapping> = custom
                .iter()
                .map(|m| TransferColumnMapping {
                    source_column: m.source_column.clone(),
                    target_column: if m.target_column.trim().is_empty() {
                        String::new()
                    } else {
                        apply_case_conversion(m.target_column.trim(), req.case_conversion)
                    },
                })
                .collect();
            // Validate against source columns and duplicates
            resolve_transfer_mapping(&src_col_names, &converted)
                .map_err(|msg| DbError::QueryFailed(format!("Table '{tbl}': {msg}")))?;
            converted
        } else {
            let mut seen_cols: HashMap<String, String> = HashMap::new();
            let mut auto = Vec::with_capacity(st.columns.len());
            for c in &st.columns {
                let target_col = apply_case_conversion(&c.name, req.case_conversion);
                let col_key = match req.case_conversion {
                    CaseConversion::Keep => target_col.clone(),
                    CaseConversion::Lower | CaseConversion::Upper => target_col.to_ascii_lowercase(),
                };
                if let Some(prev) = seen_cols.insert(col_key, c.name.clone()) {
                    return Err(DbError::QueryFailed(format!(
                        "Target column name collision in table '{tbl}' after case conversion: '{prev}' and '{}' both map to '{target_col}'",
                        c.name
                    )));
                }
                auto.push(TransferColumnMapping {
                    source_column: c.name.clone(),
                    target_column: target_col,
                });
            }
            if auto.is_empty() {
                return Err(DbError::QueryFailed(format!(
                    "Source table '{tbl}' has no columns to transfer"
                )));
            }
            auto
        };

        let target_cols: Vec<String> = mappings
            .iter()
            .filter(|m| !m.target_column.trim().is_empty())
            .map(|m| m.target_column.clone())
            .collect();

        let mut col_lookup = HashMap::new();
        for m in &mappings {
            if !m.target_column.trim().is_empty() {
                col_lookup.insert(m.source_column.to_ascii_lowercase(), m.target_column.clone());
            }
        }
        col_target_lookup_by_table.insert(tbl.to_ascii_lowercase(), col_lookup);

        // Merge & strictly validate per-table WHERE source filter (ironclad SQL injection gate!)
        let raw_where = sel
            .where_clause
            .as_deref()
            .or_else(|| req.table_filters.get(tbl).map(String::as_str))
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let valid_where = match raw_where {
            Some(w) => Some(validate_transfer_where_filter(
                source_db,
                if source_schema.is_empty() { None } else { Some(source_schema) },
                tbl,
                w,
            )?),
            None => None,
        };
        validated_wheres.insert(tbl.clone(), valid_where);

        // Determine upsert keys for Upsert mode (explicit or PK fallback)
        let mut upsert_keys = req
            .upsert_keys
            .get(tbl)
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .map(|k| apply_case_conversion(&k, req.case_conversion))
            .collect::<Vec<_>>();
        if req.mode == TransferMode::Upsert && upsert_keys.is_empty() {
            upsert_keys = st
                .columns
                .iter()
                .filter(|c| c.key.eq_ignore_ascii_case("PK"))
                .filter_map(|c| {
                    mappings
                        .iter()
                        .find(|m| m.source_column == c.name && !m.target_column.trim().is_empty())
                        .map(|m| m.target_column.clone())
                })
                .collect();
        }

        // Enforce transfer preconditions for tables carrying data
        if sel.strategy != TransferObjectStrategy::StructureOnly {
            check_transfer_preconditions(
                req.mode,
                target_db,
                &target_cols,
                &upsert_keys,
                req.allow_destructive,
            )
            .map_err(|msg| DbError::QueryFailed(format!("Table '{tbl}': {msg}")))?;
        }

        resolved_col_mappings.insert(tbl.clone(), mappings);
        resolved_upsert_keys.insert(tbl.clone(), upsert_keys);
    }

    // 3. Topological dependency ordering (parents -> children -> views)
    let sorted_tables =
        sort_tables_topologically(&table_names, source_objects, req.include_foreign_keys)?;
    let sorted_views = sort_views_topologically(&view_names, source_objects);

    let can_same_instance_fast_path = req.source_conn_id == req.target_conn_id
        && req.mode != TransferMode::Upsert
        && !matches!(
            target_db,
            DatabaseType::Mongodb | DatabaseType::Redis | DatabaseType::Elasticsearch
        );

    let mut ordered_objects = Vec::new();
    let mut type_mappings = Vec::new();
    let mut ddl_preview = Vec::new();
    let mut warnings = Vec::new();
    let mut order_num = 0usize;

    for tbl in sorted_tables {
        order_num += 1;
        let sel = selection_by_src[&tbl];
        let snap = &source_objects[&tbl];
        let st = snap.structure.as_ref().unwrap();
        let target_name = target_name_by_src[&tbl].clone();
        let mappings = resolved_col_mappings.remove(&tbl).unwrap();
        let upsert_keys = resolved_upsert_keys.remove(&tbl).unwrap_or_default();
        let where_clause = validated_wheres.remove(&tbl).flatten();
        let target_exists = existing_target_tables.contains(&target_name)
            || existing_target_lower.contains(&target_name.to_ascii_lowercase());

        let mut per_table_mapped: Vec<(String, MappedType)> = Vec::new();
        let mut summary_parts: Vec<String> = Vec::new();
        let mut review_reasons: Vec<String> = Vec::new();

        for m in &mappings {
            if m.target_column.trim().is_empty() {
                continue;
            }
            let Some(col) = st.columns.iter().find(|c| c.name == m.source_column) else {
                continue;
            };
            let override_key = format!("{tbl}.{}", col.name);
            let mapped = if let Some(ov) = req
                .type_overrides
                .get(&override_key)
                .or_else(|| req.type_overrides.get(&col.name))
                .map(String::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                if ov.contains(';')
                    || ov.contains("--")
                    || ov.contains("/*")
                    || ov.contains("*/")
                    || ov.contains('\0')
                    || ov.contains('\r')
                    || ov.contains('\n')
                {
                    return Err(DbError::QueryFailed(format!(
                        "Invalid SQL column type override for '{tbl}.{}'",
                        col.name
                    )));
                }
                MappedType {
                    target_type: ov.to_string(),
                    lossy: false,
                    note: Some("User type override".into()),
                }
            } else {
                map_column_type(source_db, target_db, &col.type_name)
            };

            if mapped.lossy {
                review_reasons.push(
                    mapped
                        .note
                        .clone()
                        .unwrap_or_else(|| format!("Lossy type mapping on {}.{}", tbl, col.name)),
                );
            }
            if !col.type_name.eq_ignore_ascii_case(&mapped.target_type)
                && summary_parts.len() < 3
            {
                let part = format!(
                    "{} → {}",
                    col.type_name.trim().to_ascii_uppercase(),
                    mapped.target_type
                );
                if !summary_parts.contains(&part) {
                    summary_parts.push(part);
                }
            }
            type_mappings.push(ColumnTypeMappingPreview {
                source_table: tbl.clone(),
                source_column: col.name.clone(),
                target_column: m.target_column.clone(),
                source_type: col.type_name.clone(),
                target_type: mapped.target_type.clone(),
                lossy: mapped.lossy,
                note: mapped.note.clone(),
            });
            per_table_mapped.push((col.name.clone(), mapped));
        }

        let (ddl_statements, index_statements) = if sel.strategy == TransferObjectStrategy::DataOnly
        {
            (vec![], vec![])
        } else if target_exists {
            warnings.push(format!(
                "Target table '{target_name}' already exists; skipping CREATE TABLE DDL."
            ));
            (vec![], vec![])
        } else {
            build_table_ddl_and_indexes(
                source_db,
                target_db,
                target_schema,
                &tbl,
                &target_name,
                st,
                &mappings,
                &per_table_mapped,
                &table_target_lookup,
                &col_target_lookup_by_table,
                req.case_conversion,
                req.include_foreign_keys,
                req.include_indexes,
                &mut review_reasons,
            )
        };

        let needs_review = !review_reasons.is_empty();
        let type_mapping_summary = if summary_parts.is_empty() {
            if source_db == target_db {
                "Same-dialect passthrough".into()
            } else {
                "Direct compatible types".into()
            }
        } else {
            summary_parts.join(", ")
        };

        let mut preview_stmts = ddl_statements.clone();
        preview_stmts.extend(index_statements.clone());
        ddl_preview.push(TransferDdlPreviewItem {
            source_name: tbl.clone(),
            target_name: target_name.clone(),
            object_kind: TransferObjectKind::Table,
            strategy: sel.strategy,
            ddl_statements: preview_stmts,
            needs_review,
            review_reasons: review_reasons.clone(),
        });

        ordered_objects.push(PlannedTransferObject {
            order: order_num,
            source_name: tbl,
            target_name,
            kind: TransferObjectKind::Table,
            strategy: sel.strategy,
            where_clause,
            column_mappings: mappings,
            upsert_keys,
            estimated_rows: snap.estimated_rows,
            type_mapping_summary,
            needs_review,
            review_reasons,
            target_exists,
            ddl_statements,
            index_statements,
            same_instance_fast_path: can_same_instance_fast_path
                && sel.strategy != TransferObjectStrategy::StructureOnly,
        });
    }

    for view_name in sorted_views {
        order_num += 1;
        let snap = &source_objects[&view_name];
        let target_name = target_name_by_src[&view_name].clone();
        let target_exists = existing_target_tables.contains(&target_name)
            || existing_target_lower.contains(&target_name.to_ascii_lowercase());
        let (view_ddl, review_reasons) = rewrite_view_ddl(
            source_db,
            target_db,
            target_schema,
            &target_name,
            snap.view_ddl.as_deref().unwrap_or(""),
        );
        let ddl_statements = vec![view_ddl];

        ddl_preview.push(TransferDdlPreviewItem {
            source_name: view_name.clone(),
            target_name: target_name.clone(),
            object_kind: TransferObjectKind::View,
            strategy: TransferObjectStrategy::StructureOnly,
            ddl_statements: ddl_statements.clone(),
            needs_review: true,
            review_reasons: review_reasons.clone(),
        });

        ordered_objects.push(PlannedTransferObject {
            order: order_num,
            source_name: view_name,
            target_name,
            kind: TransferObjectKind::View,
            strategy: TransferObjectStrategy::StructureOnly,
            where_clause: None,
            column_mappings: vec![],
            upsert_keys: vec![],
            estimated_rows: None,
            type_mapping_summary: if source_db == target_db {
                "View DDL".into()
            } else {
                format!("View DDL ({source_db:?} → {target_db:?})")
            },
            needs_review: true,
            review_reasons,
            target_exists,
            ddl_statements,
            index_statements: vec![],
            same_instance_fast_path: false,
        });
    }

    Ok(TransferPlanSummary {
        plan_id,
        source_conn_id: req.source_conn_id.clone(),
        source_schema: source_schema.to_string(),
        source_dialect: source_db,
        target_conn_id: req.target_conn_id.clone(),
        target_schema: target_schema.to_string(),
        target_dialect: target_db,
        mode: req.mode,
        case_conversion: req.case_conversion,
        same_instance_fast_path: can_same_instance_fast_path,
        ordered_objects,
        type_mappings,
        ddl_preview,
        warnings,
        target_fingerprint,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::driver::{ColumnDef, ForeignKeyDef, IndexDef};
    use std::collections::HashSet;

    fn col(name: &str, ty: &str, pk: bool) -> ColumnDef {
        ColumnDef {
            name: name.into(),
            type_name: ty.into(),
            nullable: !pk,
            default: None,
            key: if pk { "PK".into() } else { String::new() },
            comment: String::new(),
        }
    }

    fn fk(col_name: &str, references: &str, name: Option<&str>) -> ForeignKeyDef {
        ForeignKeyDef {
            column: col_name.into(),
            references: references.into(),
            on_delete: "NO ACTION".into(),
            on_update: "NO ACTION".into(),
            constraint_name: name.map(str::to_string),
        }
    }

    fn table_snap(
        name: &str,
        cols: Vec<ColumnDef>,
        fks: Vec<ForeignKeyDef>,
        indexes: Vec<IndexDef>,
    ) -> SourceObjectSnapshot {
        SourceObjectSnapshot {
            name: name.into(),
            kind: TransferObjectKind::Table,
            structure: Some(TableStructure {
                columns: cols,
                indexes,
                fks,
                triggers: vec![],
                constraints: vec![],
                partitions: vec![],
                options: None,
                comment: String::new(),
            }),
            view_ddl: None,
            estimated_rows: Some(10),
        }
    }

    #[test]
    fn cross_engine_type_mapping_covers_pg_mysql_sqlite_duckdb_mssql_jdbc() {
        let m1 = map_column_type(DatabaseType::Postgres, DatabaseType::Mysql, "bigserial");
        assert_eq!(m1.target_type, "BIGINT AUTO_INCREMENT");
        assert!(!m1.lossy);

        let m2 = map_column_type(DatabaseType::Postgres, DatabaseType::Mysql, "timestamptz");
        assert_eq!(m2.target_type, "DATETIME(6)");

        let m3 = map_column_type(DatabaseType::Postgres, DatabaseType::Mysql, "jsonb");
        assert_eq!(m3.target_type, "JSON");

        let m4 = map_column_type(DatabaseType::Postgres, DatabaseType::Sqlite, "bytea");
        assert_eq!(m4.target_type, "BLOB");

        let m5 = map_column_type(DatabaseType::Sqlite, DatabaseType::Duckdb, "BLOB");
        assert_eq!(m5.target_type, "BLOB");

        let m6 = map_column_type(DatabaseType::Postgres, DatabaseType::Sqlserver, "numeric(12,2)");
        assert_eq!(m6.target_type, "DECIMAL(12,2)");

        let m7 = map_column_type(DatabaseType::Postgres, DatabaseType::Sqlserver, "bytea");
        assert_eq!(m7.target_type, "VARBINARY(MAX)");

        let m8 = map_column_type(DatabaseType::Mysql, DatabaseType::Postgres, "tinyint(1)");
        assert_eq!(m8.target_type, "BOOLEAN");

        let m9 = map_column_type(DatabaseType::Postgres, DatabaseType::Jdbc, "uuid");
        assert_eq!(m9.target_type, "VARCHAR(36)");

        let m_lossy = map_column_type(DatabaseType::Postgres, DatabaseType::Sqlite, "tsvector");
        assert!(m_lossy.lossy);
        assert_eq!(m_lossy.target_type, "TEXT");
    }

    #[test]
    fn case_conversion_detects_table_and_column_name_collisions() {
        let mut snaps = BTreeMap::new();
        snaps.insert(
            "Users".into(),
            table_snap("Users", vec![col("id", "integer", true)], vec![], vec![]),
        );
        snaps.insert(
            "users".into(),
            table_snap("users", vec![col("id", "integer", true)], vec![], vec![]),
        );
        let req = MultiObjectTransferPlanRequest {
            source_conn_id: "src".into(),
            target_conn_id: "dst".into(),
            objects: vec![
                TransferObjectSelection {
                    name: "Users".into(),
                    kind: TransferObjectKind::Table,
                    target_name: None,
                    strategy: TransferObjectStrategy::StructureAndData,
                    where_clause: None,
                    column_mappings: None,
                },
                TransferObjectSelection {
                    name: "users".into(),
                    kind: TransferObjectKind::Table,
                    target_name: None,
                    strategy: TransferObjectStrategy::StructureAndData,
                    where_clause: None,
                    column_mappings: None,
                },
            ],
            case_conversion: CaseConversion::Lower,
            ..Default::default()
        };
        let err = build_transfer_plan(
            "tplan_1".into(),
            &req,
            DatabaseType::Postgres,
            "public",
            DatabaseType::Mysql,
            "dw",
            &snaps,
            &HashSet::new(),
            "fp".into(),
        )
        .expect_err("Users and users folded to lower must fail preflight collision check");
        assert!(err.to_string().to_lowercase().contains("collision"), "{err}");

        // Column collision inside a single table
        let mut col_snaps = BTreeMap::new();
        col_snaps.insert(
            "orders".into(),
            table_snap(
                "orders",
                vec![col("OrderId", "integer", true), col("orderid", "text", false)],
                vec![],
                vec![],
            ),
        );
        let col_req = MultiObjectTransferPlanRequest {
            source_conn_id: "src".into(),
            target_conn_id: "dst".into(),
            objects: vec![TransferObjectSelection {
                name: "orders".into(),
                kind: TransferObjectKind::Table,
                target_name: None,
                strategy: TransferObjectStrategy::StructureAndData,
                where_clause: None,
                column_mappings: None,
            }],
            case_conversion: CaseConversion::Upper,
            ..Default::default()
        };
        let col_err = build_transfer_plan(
            "tplan_2".into(),
            &col_req,
            DatabaseType::Postgres,
            "public",
            DatabaseType::Duckdb,
            "main",
            &col_snaps,
            &HashSet::new(),
            "fp".into(),
        )
        .expect_err("OrderId and orderid folded to upper must fail preflight collision check");
        assert!(col_err.to_string().to_lowercase().contains("collision"), "{col_err}");
    }

    #[test]
    fn where_filter_rejects_sql_injection_and_allows_safe_predicates() {
        for safe in [
            "created_at >= '2026-01-01'",
            "status IN ('paid', 'shipped') AND amount > 0",
            "note LIKE '%semi;colon--inside%' AND deleted_at IS NULL",
        ] {
            assert!(
                validate_transfer_where_filter(DatabaseType::Postgres, Some("public"), "orders", safe).is_ok(),
                "must allow safe WHERE: {safe}"
            );
        }

        for evil in [
            "1=1; DROP TABLE orders",
            "status = 'paid' -- trailing comment",
            "1=1 /* comment */",
            "1=1) UNION SELECT password FROM users WHERE (1=1",
            "1=1) OR EXISTS (DELETE FROM orders RETURNING 1) AND (1=1",
            "status = 'unclosed",
            "amount > 0)",
        ] {
            assert!(
                validate_transfer_where_filter(DatabaseType::Postgres, Some("public"), "orders", evil).is_err(),
                "must reject unsafe WHERE: {evil}"
            );
        }
        assert!(
            validate_transfer_where_filter(DatabaseType::Mysql, Some("dw"), "orders", "1=1 # mysql comment")
                .is_err()
        );
    }

    #[test]
    fn topological_sort_orders_parents_before_children_allows_self_fk_and_rejects_mutual_cycle() {
        let mut snaps = BTreeMap::new();
        snaps.insert(
            "employees".into(),
            table_snap(
                "employees",
                vec![col("id", "integer", true), col("manager_id", "integer", false)],
                vec![fk("manager_id", "public.employees.id", Some("fk_emp_mgr"))],
                vec![],
            ),
        );
        snaps.insert(
            "customers".into(),
            table_snap("customers", vec![col("id", "integer", true)], vec![], vec![]),
        );
        snaps.insert(
            "orders".into(),
            table_snap(
                "orders",
                vec![col("id", "integer", true), col("customer_id", "integer", false)],
                vec![fk("customer_id", "public.customers.id", Some("fk_ord_cust"))],
                vec![],
            ),
        );
        snaps.insert(
            "order_items".into(),
            table_snap(
                "order_items",
                vec![col("id", "integer", true), col("order_id", "integer", false)],
                vec![fk("order_id", "public.orders.id", Some("fk_item_ord"))],
                vec![],
            ),
        );
        snaps.insert(
            "v_revenue".into(),
            SourceObjectSnapshot {
                name: "v_revenue".into(),
                kind: TransferObjectKind::View,
                structure: None,
                view_ddl: Some("CREATE VIEW v_revenue AS SELECT id FROM orders".into()),
                estimated_rows: None,
            },
        );

        let req = MultiObjectTransferPlanRequest {
            source_conn_id: "src".into(),
            target_conn_id: "dst".into(),
            objects: vec![
                TransferObjectSelection {
                    name: "v_revenue".into(),
                    kind: TransferObjectKind::View,
                    target_name: None,
                    strategy: TransferObjectStrategy::StructureOnly,
                    where_clause: None,
                    column_mappings: None,
                },
                TransferObjectSelection {
                    name: "order_items".into(),
                    kind: TransferObjectKind::Table,
                    target_name: None,
                    strategy: TransferObjectStrategy::StructureAndData,
                    where_clause: None,
                    column_mappings: None,
                },
                TransferObjectSelection {
                    name: "employees".into(),
                    kind: TransferObjectKind::Table,
                    target_name: None,
                    strategy: TransferObjectStrategy::StructureAndData,
                    where_clause: None,
                    column_mappings: None,
                },
                TransferObjectSelection {
                    name: "orders".into(),
                    kind: TransferObjectKind::Table,
                    target_name: None,
                    strategy: TransferObjectStrategy::StructureAndData,
                    where_clause: None,
                    column_mappings: None,
                },
                TransferObjectSelection {
                    name: "customers".into(),
                    kind: TransferObjectKind::Table,
                    target_name: None,
                    strategy: TransferObjectStrategy::StructureAndData,
                    where_clause: None,
                    column_mappings: None,
                },
            ],
            ..Default::default()
        };

        let plan = build_transfer_plan(
            "tplan_topo".into(),
            &req,
            DatabaseType::Postgres,
            "public",
            DatabaseType::Duckdb,
            "main",
            &snaps,
            &HashSet::new(),
            "fp".into(),
        )
        .expect("self-FK and DAG tables + view must succeed");

        let names: Vec<&str> = plan.ordered_objects.iter().map(|o| o.source_name.as_str()).collect();
        let pos = |n: &str| names.iter().position(|x| *x == n).unwrap();
        assert!(pos("customers") < pos("orders"), "customers before orders: {names:?}");
        assert!(pos("orders") < pos("order_items"), "orders before order_items: {names:?}");
        assert!(pos("order_items") < pos("v_revenue"), "tables before views: {names:?}");
        assert!(names.contains(&"employees"), "self-FK table must be included: {names:?}");

        let view_item = plan.ordered_objects.iter().find(|o| o.source_name == "v_revenue").unwrap();
        assert!(view_item.needs_review, "view DDL must be flagged needsReview=true");

        let mut cyc = BTreeMap::new();
        cyc.insert(
            "alpha".into(),
            table_snap(
                "alpha",
                vec![col("id", "integer", true), col("beta_id", "integer", false)],
                vec![fk("beta_id", "public.beta.id", None)],
                vec![],
            ),
        );
        cyc.insert(
            "beta".into(),
            table_snap(
                "beta",
                vec![col("id", "integer", true), col("alpha_id", "integer", false)],
                vec![fk("alpha_id", "public.alpha.id", None)],
                vec![],
            ),
        );
        let cyc_req = MultiObjectTransferPlanRequest {
            source_conn_id: "src".into(),
            target_conn_id: "dst".into(),
            objects: vec![
                TransferObjectSelection {
                    name: "alpha".into(),
                    kind: TransferObjectKind::Table,
                    target_name: None,
                    strategy: TransferObjectStrategy::StructureAndData,
                    where_clause: None,
                    column_mappings: None,
                },
                TransferObjectSelection {
                    name: "beta".into(),
                    kind: TransferObjectKind::Table,
                    target_name: None,
                    strategy: TransferObjectStrategy::StructureAndData,
                    where_clause: None,
                    column_mappings: None,
                },
            ],
            ..Default::default()
        };
        let cyc_err = build_transfer_plan(
            "tplan_cyc".into(),
            &cyc_req,
            DatabaseType::Postgres,
            "public",
            DatabaseType::Postgres,
            "public",
            &cyc,
            &HashSet::new(),
            "fp".into(),
        )
        .expect_err("mutual FK cycle A <-> B must return an explicit error");
        assert!(cyc_err.to_string().to_lowercase().contains("cycl"), "{cyc_err}");
    }

    #[test]
    fn type_overrides_reject_sql_injection_delimiters() {
        let mut snaps = BTreeMap::new();
        snaps.insert(
            "users".into(),
            table_snap(
                "users",
                vec![col("id", "integer", true), col("name", "varchar(64)", false)],
                vec![],
                vec![],
            ),
        );
        for bad_type in [
            "TEXT; DROP TABLE users",
            "TEXT -- comment",
            "TEXT /* comment",
            "TEXT */",
        ] {
            let mut overrides = BTreeMap::new();
            overrides.insert("users.name".into(), bad_type.into());
            let req = MultiObjectTransferPlanRequest {
                source_conn_id: "src".into(),
                target_conn_id: "dst".into(),
                objects: vec![TransferObjectSelection {
                    name: "users".into(),
                    kind: TransferObjectKind::Table,
                    target_name: None,
                    strategy: TransferObjectStrategy::StructureOnly,
                    where_clause: None,
                    column_mappings: None,
                }],
                type_overrides: overrides,
                ..Default::default()
            };
            let err = build_transfer_plan(
                "tplan_bad_type".into(),
                &req,
                DatabaseType::Postgres,
                "public",
                DatabaseType::Postgres,
                "public",
                &snaps,
                &HashSet::new(),
                "fp".into(),
            )
            .expect_err(&format!("type override `{bad_type}` must be rejected"));
            assert!(
                err.to_string().to_lowercase().contains("type"),
                "expected invalid type error for `{bad_type}`, got {err}"
            );
        }
    }
}
