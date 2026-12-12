//! 数据库对象管理 SQL 生成（纯函数，易 TDD）。
//!
//! 按 DatabaseType/方言生成 DROP TABLE|VIEW|PROCEDURE|FUNCTION、RENAME、TRUNCATE
//! TABLE、复制表结构 的 SQL。参考 dbx crates/dbx-core/src/db_admin_sql.rs，按
//! Catio 现有的较小引擎集（Postgres/Mysql/Sqlite/Duckdb/Sqlserver/Clickhouse/
//! Rqlite/Mongodb/Elasticsearch/Redis/Jdbc）裁剪 + 适配。
//!
//! 标识符引用复用 dialect::quote_ident（PG/SQLite/… 用 "x"，MySQL 用 `x`，
//! SQLServer 用 [x]），schema 限定复用 dialect::qualified_table。

use serde::{Deserialize, Serialize};

use crate::db::DatabaseType;
use crate::db::capabilities::capabilities_for;
use crate::db::dialect::{qualified_table, quote_ident, quote_literal};
use crate::db::dml::value_to_sql_for;

/// 可被删除/重命名的顶层数据库对象类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum DatabaseObjectType {
    Table,
    View,
    Procedure,
    Function,
    MaterializedView,
    Sequence,
}

/// 可被删除的“表的子对象”类型（列/索引/外键约束/触发器/约束/分区）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum TableChildObjectType {
    Column,
    Index,
    ForeignKey,
    Trigger,
    Constraint,
    Partition,
}

/// DROP 对象的入参。schema 仅在 schema-aware 引擎且非空时参与限定。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DropObjectSqlOptions {
    pub database_type: DatabaseType,
    pub object_type: DatabaseObjectType,
    #[serde(default)]
    pub schema: Option<String>,
    pub name: String,
}

/// RENAME 对象的入参。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RenameObjectSqlOptions {
    pub database_type: DatabaseType,
    pub object_type: DatabaseObjectType,
    #[serde(default)]
    pub schema: Option<String>,
    pub old_name: String,
    pub new_name: String,
}

/// DROP 表的子对象（索引/外键/触发器）的入参。`table_name` 是子对象所属的表，
/// `name` 是子对象自身的名字（索引名/约束名/触发器名）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DropTableChildObjectSqlOptions {
    pub database_type: DatabaseType,
    pub object_type: TableChildObjectType,
    #[serde(default)]
    pub schema: Option<String>,
    pub table_name: String,
    pub name: String,
}

/// TRUNCATE / 清空表的入参（也用于复制表结构的“源/目标”载体之外的简单表操作）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TableAdminSqlOptions {
    pub database_type: DatabaseType,
    #[serde(default)]
    pub schema: Option<String>,
    pub table_name: String,
}

/// 复制表结构（新建一张同结构空表）的入参。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DuplicateTableStructureSqlOptions {
    pub database_type: DatabaseType,
    #[serde(default)]
    pub schema: Option<String>,
    pub source_name: String,
    pub target_name: String,
}

/// 该引擎在对象管理 DDL 里是否应让传入的 schema 参与限定。
///
/// 对 schema-aware 引擎（PG/SQLServer/DuckDB/JDBC）复用 capabilities 判定。但 MySQL
/// 与 ClickHouse 的 `capabilities.schemas == false`（它们没有 PG 式的 schema 命名空间），
/// 而 schema browser 给这两类引擎传入的“schema”实为**数据库名**：在破坏性 DDL
/// （DROP/RENAME/TRUNCATE/duplicate）中必须生成 `db.table` 限定，否则会落到连接当前
/// 选中的库上，造成跨库误操作。因此这里对 MySQL/ClickHouse 强制按可限定处理。
///
/// 注意：表数据预览/DML 走的是 dialect::qualified_table + capabilities.schemas，那条
/// 路径连接已通过 `USE <db>` 切到目标库，无需（也不应）再叠库名限定；二者口径不同
/// 是有意为之，仅在对象管理 DDL 这里收紧。
fn should_qualify_with_schema(db: DatabaseType) -> bool {
    use DatabaseType::*;
    matches!(db, Mysql | Clickhouse) || capabilities_for(db).schemas
}

/// schema 限定的对象名。MySQL/ClickHouse 的 schema 即库名，参与 `db.table` 限定。
fn qualified(db: DatabaseType, schema: Option<&str>, name: &str) -> String {
    qualified_table(db, should_qualify_with_schema(db), schema, name)
}

fn object_type_keyword(object_type: DatabaseObjectType) -> &'static str {
    match object_type {
        DatabaseObjectType::Table => "TABLE",
        DatabaseObjectType::View => "VIEW",
        DatabaseObjectType::Procedure => "PROCEDURE",
        DatabaseObjectType::Function => "FUNCTION",
        DatabaseObjectType::MaterializedView => "MATERIALIZED VIEW",
        DatabaseObjectType::Sequence => "SEQUENCE",
    }
}

fn database_label(db: DatabaseType) -> String {
    serde_json::to_value(db)
        .ok()
        .and_then(|v| v.as_str().map(str::to_string))
        .unwrap_or_else(|| "this database".to_string())
}

/// 该引擎是否支持任意（关系型 DDL）对象管理操作。文档/KV/检索引擎（Mongo/
/// Redis/Elasticsearch）没有 SQL DDL 概念，统一拒绝，避免生成出无意义的 SQL。
fn is_sql_engine(db: DatabaseType) -> bool {
    !matches!(
        db,
        DatabaseType::Mongodb | DatabaseType::Redis | DatabaseType::Elasticsearch
    )
}

fn ensure_sql_engine(db: DatabaseType) -> Result<(), String> {
    if is_sql_engine(db) {
        Ok(())
    } else {
        Err(format!("Object administration is not supported for {}.", database_label(db)))
    }
}

/// DROP TABLE|VIEW|PROCEDURE|FUNCTION。
pub fn build_drop_object_sql(options: DropObjectSqlOptions) -> Result<String, String> {
    ensure_sql_engine(options.database_type)?;
    Ok(format!(
        "DROP {} {};",
        object_type_keyword(options.object_type),
        qualified(options.database_type, options.schema.as_deref(), &options.name)
    ))
}

/// `schema.name` 的 schema 限定（不带表名，用于 PG 系的 `DROP INDEX schema.idx`、
/// `DROP TRIGGER schema.trg`）。仅在该引擎应按 schema 限定且 schema 非空时加前缀。
fn schema_qualified(db: DatabaseType, schema: Option<&str>, name: &str) -> String {
    match schema {
        Some(s) if should_qualify_with_schema(db) && !s.is_empty() => {
            format!("{}.{}", quote_ident(db, s), quote_ident(db, name))
        }
        _ => quote_ident(db, name),
    }
}

/// DROP 表的子对象（列/索引/外键/触发器），按方言生成正确语法。不支持的组合返回
/// Err（前端按引擎隐藏入口，这里作后端兜底防御）。
///
/// 适配 Catio 引擎集（参考 dbx db_admin_sql.rs build_drop_table_child_object_sql）：
/// - 列：`ALTER TABLE t DROP COLUMN c`（所有 SQL 引擎）。
/// - 索引：MySQL/SQLServer 用 `DROP INDEX i ON t`；PG 系（schema 非空）用
///   `DROP INDEX schema.i`；SQLite/Rqlite/DuckDB/JDBC/PG（无 schema）用 `DROP INDEX i`；
///   ClickHouse 不支持单独删除二级索引（需 ALTER TABLE ... DROP INDEX，且形态特殊）→ Err。
/// - 外键：MySQL 用 `ALTER TABLE t DROP FOREIGN KEY fk`；SQLite/Rqlite 无 ALTER DROP
///   CONSTRAINT → Err；其余用 `ALTER TABLE t DROP CONSTRAINT fk`。
/// - 触发器：Postgres 用 `DROP TRIGGER trg ON t`；SQLServer 用 `DROP TRIGGER trg`；
///   ClickHouse 无触发器 → Err；其余（含 schema 限定）用 `DROP TRIGGER [schema.]trg`。
pub fn build_drop_table_child_object_sql(
    options: DropTableChildObjectSqlOptions,
) -> Result<String, String> {
    let db = options.database_type;
    ensure_sql_engine(db)?;
    let table = qualified(db, options.schema.as_deref(), &options.table_name);
    let name = quote_ident(db, &options.name);
    match options.object_type {
        TableChildObjectType::Column => Ok(format!("ALTER TABLE {table} DROP COLUMN {name};")),
        TableChildObjectType::Index => {
            if matches!(db, DatabaseType::Clickhouse) {
                return Err(format!("Dropping indexes is not supported for {}.", database_label(db)));
            }
            if matches!(db, DatabaseType::Mysql | DatabaseType::Sqlserver) {
                return Ok(format!("DROP INDEX {name} ON {table};"));
            }
            // Postgres/JDBC：索引按 schema 限定（DROP INDEX 不接表名）。
            Ok(format!("DROP INDEX {};", schema_qualified(db, options.schema.as_deref(), &options.name)))
        }
        TableChildObjectType::ForeignKey => {
            if matches!(db, DatabaseType::Mysql) {
                Ok(format!("ALTER TABLE {table} DROP FOREIGN KEY {name};"))
            } else if matches!(db, DatabaseType::Sqlite | DatabaseType::Rqlite) {
                Err(format!("Dropping foreign keys is not supported for {}.", database_label(db)))
            } else {
                Ok(format!("ALTER TABLE {table} DROP CONSTRAINT {name};"))
            }
        }
        TableChildObjectType::Trigger => {
            if matches!(db, DatabaseType::Clickhouse) {
                return Err(format!("Triggers are not supported for {}.", database_label(db)));
            }
            if matches!(db, DatabaseType::Postgres) {
                return Ok(format!("DROP TRIGGER {name} ON {table};"));
            }
            if matches!(db, DatabaseType::Sqlserver) {
                return Ok(format!("DROP TRIGGER {name};"));
            }
            // MySQL/SQLite/Rqlite/DuckDB/JDBC：DROP TRIGGER [schema.]trg。
            Ok(format!("DROP TRIGGER {};", schema_qualified(db, options.schema.as_deref(), &options.name)))
        }
        TableChildObjectType::Constraint => {
            if matches!(db, DatabaseType::Sqlite | DatabaseType::Rqlite) {
                return Err(format!(
                    "Dropping constraints is not supported for {}.",
                    database_label(db)
                ));
            }
            Ok(format!("ALTER TABLE {table} DROP CONSTRAINT {name};"))
        }
        TableChildObjectType::Partition => match db {
            DatabaseType::Postgres => Ok(format!(
                "DROP TABLE {};",
                schema_qualified(db, options.schema.as_deref(), &options.name)
            )),
            DatabaseType::Mysql | DatabaseType::Jdbc => {
                Ok(format!("ALTER TABLE {table} DROP PARTITION {name};"))
            }
            DatabaseType::Clickhouse => Ok(format!(
                "ALTER TABLE {table} DROP PARTITION {};",
                quote_literal(&options.name)
            )),
            _ => Err(format!(
                "Dropping partitions is not supported for {}.",
                database_label(db)
            )),
        },
    }
}

/// TRUNCATE TABLE。SQLite/DuckDB 无 TRUNCATE，退化为 DELETE FROM；ClickHouse 支持
/// TRUNCATE TABLE。
pub fn build_truncate_table_sql(options: TableAdminSqlOptions) -> Result<String, String> {
    ensure_sql_engine(options.database_type)?;
    let table = qualified(options.database_type, options.schema.as_deref(), &options.table_name);
    Ok(
        if matches!(options.database_type, DatabaseType::Sqlite | DatabaseType::Rqlite | DatabaseType::Duckdb) {
            format!("DELETE FROM {table};")
        } else {
            format!("TRUNCATE TABLE {table};")
        },
    )
}

/// 该引擎+对象类型是否支持重命名。Catio 引擎集下：
/// - SQLServer：表/视图/过程/函数都能 sp_rename。
/// - MySQL：表/视图（RENAME TABLE）。
/// - SQLite/Rqlite：仅表（ALTER TABLE ... RENAME TO）。
/// - Postgres：表/视图（ALTER TABLE/VIEW ... RENAME TO）。
/// - ClickHouse：表（RENAME TABLE）。
/// - DuckDB：表/视图（ALTER TABLE/VIEW ... RENAME TO）。
/// - JDBC：保守地按 PG 语义支持表/视图（多数关系型 JDBC 引擎可用）。
pub fn supports_object_rename(db: DatabaseType, object_type: DatabaseObjectType) -> bool {
    use DatabaseObjectType::*;
    use DatabaseType::*;
    match db {
        Sqlserver => true,
        Mysql => matches!(object_type, Table | View),
        Postgres | Duckdb | Jdbc => matches!(object_type, Table | View),
        Sqlite | Rqlite | Clickhouse => object_type == Table,
        // 文档/KV/检索引擎无 DDL 重命名。
        Mongodb | Redis | Elasticsearch => false,
    }
}

/// 生成 RENAME 对象 SQL。不支持的组合返回 Err（前端按引擎隐藏入口，这里作为后端
/// 兜底防御）。
pub fn build_rename_object_sql(options: RenameObjectSqlOptions) -> Result<String, String> {
    let db = options.database_type;
    if !supports_object_rename(db, options.object_type) {
        return Err(format!(
            "Renaming {} is not supported for {}.",
            object_type_keyword(options.object_type),
            database_label(db)
        ));
    }

    let old = qualified(db, options.schema.as_deref(), &options.old_name);
    // 新名只是裸标识符（不带 schema —— 重命名不跨 schema）。
    let new_bare = quote_ident(db, &options.new_name);

    Ok(match db {
        DatabaseType::Sqlserver => {
            // sp_rename 'schema.old', 'new', 'OBJECT'。schema 与 old_name 各自先做单引号
            // 转义再拼接，避免任一含单引号（如 O'Brien）时拼出畸形的 N'...' 字面量。
            let target = match options.schema.as_deref().filter(|s| !s.is_empty()) {
                Some(s) => format!("{}.{}", sqlserver_escape(s), sqlserver_escape(&options.old_name)),
                None => sqlserver_escape(&options.old_name),
            };
            format!(
                "EXEC sp_rename N'{}', {}, N'OBJECT';",
                target,
                sqlserver_string(&options.new_name)
            )
        }
        DatabaseType::Mysql | DatabaseType::Clickhouse => {
            // RENAME TABLE old TO new（视图在 MySQL 也走 RENAME TABLE）。
            format!("RENAME TABLE {old} TO {new_bare};")
        }
        DatabaseType::Sqlite | DatabaseType::Rqlite => {
            format!("ALTER TABLE {old} RENAME TO {new_bare};")
        }
        // Postgres/DuckDB/JDBC：ALTER TABLE|VIEW old RENAME TO new。
        _ => format!(
            "ALTER {} {old} RENAME TO {new_bare};",
            object_type_keyword(options.object_type)
        ),
    })
}

/// 复制一张表的结构（不含数据），新建空表。
pub fn build_duplicate_table_structure_sql(
    options: DuplicateTableStructureSqlOptions,
) -> Result<String, String> {
    let db = options.database_type;
    ensure_sql_engine(db)?;
    let source = qualified(db, options.schema.as_deref(), &options.source_name);
    let target = qualified(db, options.schema.as_deref(), &options.target_name);
    Ok(match db {
        DatabaseType::Mysql => format!("CREATE TABLE {target} LIKE {source};"),
        DatabaseType::Postgres => format!("CREATE TABLE {target} (LIKE {source} INCLUDING ALL);"),
        DatabaseType::Sqlserver => format!("SELECT TOP 0 * INTO {target} FROM {source};"),
        // SQLite/Rqlite/DuckDB/ClickHouse/JDBC：CREATE TABLE ... AS SELECT ... WHERE 0。
        _ => format!("CREATE TABLE {target} AS SELECT * FROM {source} WHERE 0;"),
    })
}

// ── WU-09: 11 new management operations (completing the 13-op parity set) ───

fn ensure_non_empty(label: &str, value: &str) -> Result<String, String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(format!("{label} cannot be empty."));
    }
    Ok(trimmed.to_string())
}

fn validate_charset_or_collation(label: &str, value: &str) -> Result<String, String> {
    let trimmed = ensure_non_empty(label, value)?;
    if !trimmed
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
    {
        return Err(format!("Invalid {label}: `{trimmed}`."));
    }
    Ok(trimmed)
}

fn ensure_server_database_admin(db: DatabaseType, op: &str) -> Result<(), String> {
    ensure_sql_engine(db)?;
    if matches!(db, DatabaseType::Sqlite | DatabaseType::Rqlite | DatabaseType::Duckdb) {
        return Err(format!(
            "{op} is not supported for embedded engine {}. Use Attach Database instead.",
            database_label(db)
        ));
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateDatabaseSqlOptions {
    pub database_type: DatabaseType,
    pub name: String,
    #[serde(default)]
    pub charset: Option<String>,
    #[serde(default)]
    pub collation: Option<String>,
    #[serde(default)]
    pub owner: Option<String>,
}

pub fn build_create_database_sql(options: CreateDatabaseSqlOptions) -> Result<String, String> {
    let db = options.database_type;
    ensure_server_database_admin(db, "CREATE DATABASE")?;
    let name = ensure_non_empty("Database name", &options.name)?;
    let ident = quote_ident(db, &name);
    let mut sql = format!("CREATE DATABASE {ident}");
    match db {
        DatabaseType::Mysql => {
            if let Some(cs) = options.charset.as_deref().filter(|s| !s.trim().is_empty()) {
                let cs = validate_charset_or_collation("charset", cs)?;
                sql.push_str(&format!(" CHARACTER SET {cs}"));
            }
            if let Some(col) = options.collation.as_deref().filter(|s| !s.trim().is_empty()) {
                let col = validate_charset_or_collation("collation", col)?;
                sql.push_str(&format!(" COLLATE {col}"));
            }
        }
        DatabaseType::Postgres => {
            if let Some(owner) = options.owner.as_deref().filter(|s| !s.trim().is_empty()) {
                sql.push_str(&format!(" OWNER {}", quote_ident(db, owner.trim())));
            }
            if let Some(cs) = options.charset.as_deref().filter(|s| !s.trim().is_empty()) {
                sql.push_str(&format!(" ENCODING {}", quote_literal(cs.trim())));
            }
        }
        _ => {}
    }
    sql.push(';');
    Ok(sql)
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DropDatabaseSqlOptions {
    pub database_type: DatabaseType,
    pub name: String,
    #[serde(default)]
    pub if_exists: bool,
}

pub fn build_drop_database_sql(options: DropDatabaseSqlOptions) -> Result<String, String> {
    let db = options.database_type;
    ensure_server_database_admin(db, "DROP DATABASE")?;
    let name = ensure_non_empty("Database name", &options.name)?;
    let ident = quote_ident(db, &name);
    if options.if_exists {
        Ok(format!("DROP DATABASE IF EXISTS {ident};"))
    } else {
        Ok(format!("DROP DATABASE {ident};"))
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AlterDatabaseSqlOptions {
    pub database_type: DatabaseType,
    pub name: String,
    #[serde(default)]
    pub new_name: Option<String>,
    #[serde(default)]
    pub charset: Option<String>,
    #[serde(default)]
    pub collation: Option<String>,
    #[serde(default)]
    pub owner: Option<String>,
}

pub fn build_alter_database_sql(options: AlterDatabaseSqlOptions) -> Result<String, String> {
    let db = options.database_type;
    ensure_server_database_admin(db, "ALTER DATABASE")?;
    let name = ensure_non_empty("Database name", &options.name)?;
    let ident = quote_ident(db, &name);
    let new_name = options.new_name.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let charset = options.charset.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let collation = options.collation.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let owner = options.owner.as_deref().map(str::trim).filter(|s| !s.is_empty());

    match db {
        DatabaseType::Postgres => {
            if let Some(nn) = new_name {
                Ok(format!("ALTER DATABASE {ident} RENAME TO {};", quote_ident(db, nn)))
            } else if let Some(ow) = owner {
                Ok(format!("ALTER DATABASE {ident} OWNER TO {};", quote_ident(db, ow)))
            } else {
                Err("ALTER DATABASE on PostgreSQL requires newName or owner.".into())
            }
        }
        DatabaseType::Mysql => {
            let mut clauses = Vec::new();
            if let Some(cs) = charset {
                clauses.push(format!("CHARACTER SET {}", validate_charset_or_collation("charset", cs)?));
            }
            if let Some(col) = collation {
                clauses.push(format!("COLLATE {}", validate_charset_or_collation("collation", col)?));
            }
            if clauses.is_empty() {
                return Err(
                    "MySQL ALTER DATABASE requires charset or collation (renaming databases is unsupported in MySQL)."
                        .into(),
                );
            }
            Ok(format!("ALTER DATABASE {ident} {};", clauses.join(" ")))
        }
        DatabaseType::Sqlserver => {
            if let Some(nn) = new_name {
                Ok(format!("ALTER DATABASE {ident} MODIFY NAME = {};", quote_ident(db, nn)))
            } else {
                Err("ALTER DATABASE on SQL Server requires newName.".into())
            }
        }
        _ => {
            if let Some(nn) = new_name {
                Ok(format!("ALTER DATABASE {ident} RENAME TO {};", quote_ident(db, nn)))
            } else {
                Err(format!("ALTER DATABASE for {} requires newName.", database_label(db)))
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AttachDatabaseSqlOptions {
    pub database_type: DatabaseType,
    pub path: String,
    pub alias: String,
    #[serde(default)]
    pub read_only: bool,
}

/// P0 Web Server security redline: in Web Server mode, `ATTACH DATABASE` may ONLY target
/// `:memory:` so a web user can never mount `catio.db` or arbitrary host files.
pub fn validate_attach_path_for_web(path: &str) -> Result<(), String> {
    if path.trim() == ":memory:" {
        Ok(())
    } else {
        Err("In Web Server mode, db_attach_database only allows `:memory:` (arbitrary host file paths are blocked).".into())
    }
}

pub fn build_attach_database_sql(
    options: AttachDatabaseSqlOptions,
    web_mode: bool,
) -> Result<String, String> {
    let db = options.database_type;
    if !matches!(db, DatabaseType::Sqlite | DatabaseType::Duckdb) {
        return Err(format!(
            "ATTACH DATABASE is only supported for SQLite and DuckDB (got {}).",
            database_label(db)
        ));
    }
    if web_mode {
        validate_attach_path_for_web(&options.path)?;
    }
    let path = ensure_non_empty("Database path", &options.path)?;
    let alias = ensure_non_empty("Database alias", &options.alias)?;
    let q_alias = quote_ident(db, &alias);
    let q_path = quote_literal(&path);
    match db {
        DatabaseType::Sqlite => Ok(format!("ATTACH DATABASE {q_path} AS {q_alias};")),
        DatabaseType::Duckdb => {
            if options.read_only {
                Ok(format!("ATTACH {q_path} AS {q_alias} (READ_ONLY);"))
            } else {
                Ok(format!("ATTACH {q_path} AS {q_alias};"))
            }
        }
        _ => unreachable!(),
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateSchemaSqlOptions {
    pub database_type: DatabaseType,
    pub name: String,
    #[serde(default)]
    pub if_not_exists: bool,
    #[serde(default)]
    pub authorization: Option<String>,
}

pub fn build_create_schema_sql(options: CreateSchemaSqlOptions) -> Result<String, String> {
    let db = options.database_type;
    if !matches!(
        db,
        DatabaseType::Postgres | DatabaseType::Duckdb | DatabaseType::Sqlserver | DatabaseType::Jdbc
    ) {
        return Err(format!(
            "CREATE SCHEMA is not supported for {}.",
            database_label(db)
        ));
    }
    let name = ensure_non_empty("Schema name", &options.name)?;
    let ident = quote_ident(db, &name);
    let ine = if options.if_not_exists && db != DatabaseType::Sqlserver {
        "IF NOT EXISTS "
    } else {
        ""
    };
    let mut sql = format!("CREATE SCHEMA {ine}{ident}");
    if let Some(auth) = options.authorization.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        sql.push_str(&format!(" AUTHORIZATION {}", quote_ident(db, auth)));
    }
    sql.push(';');
    Ok(sql)
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DropSchemaSqlOptions {
    pub database_type: DatabaseType,
    pub name: String,
    #[serde(default)]
    pub if_exists: bool,
    #[serde(default)]
    pub cascade: bool,
}

pub fn build_drop_schema_sql(options: DropSchemaSqlOptions) -> Result<String, String> {
    let db = options.database_type;
    if !matches!(
        db,
        DatabaseType::Postgres | DatabaseType::Duckdb | DatabaseType::Sqlserver | DatabaseType::Jdbc
    ) {
        return Err(format!(
            "DROP SCHEMA is not supported for {}.",
            database_label(db)
        ));
    }
    let name = ensure_non_empty("Schema name", &options.name)?;
    let ident = quote_ident(db, &name);
    let ie = if options.if_exists { "IF EXISTS " } else { "" };
    let cascade = if options.cascade && db != DatabaseType::Sqlserver {
        " CASCADE"
    } else {
        ""
    };
    Ok(format!("DROP SCHEMA {ie}{ident}{cascade};"))
}

/// Empty a table via `DELETE FROM` (distinct from `TRUNCATE TABLE`, preserves identity/triggers/rollback semantics).
pub fn build_empty_table_sql(options: TableAdminSqlOptions) -> Result<String, String> {
    let db = options.database_type;
    ensure_sql_engine(db)?;
    let table_name = ensure_non_empty("Table name", &options.table_name)?;
    let table = qualified(db, options.schema.as_deref(), &table_name);
    if db == DatabaseType::Clickhouse {
        Ok(format!("ALTER TABLE {table} DELETE WHERE 1 = 1;"))
    } else {
        Ok(format!("DELETE FROM {table};"))
    }
}

/// Duplicate both table structure AND existing data into a new table.
pub fn build_duplicate_table_with_data_sql(
    options: DuplicateTableStructureSqlOptions,
) -> Result<String, String> {
    let db = options.database_type;
    ensure_sql_engine(db)?;
    let source_name = ensure_non_empty("Source table", &options.source_name)?;
    let target_name = ensure_non_empty("Target table", &options.target_name)?;
    let source = qualified(db, options.schema.as_deref(), &source_name);
    let target = qualified(db, options.schema.as_deref(), &target_name);
    Ok(match db {
        DatabaseType::Sqlserver => format!("SELECT * INTO {target} FROM {source};"),
        _ => format!("CREATE TABLE {target} AS SELECT * FROM {source};"),
    })
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RefreshMaterializedViewSqlOptions {
    pub database_type: DatabaseType,
    #[serde(default)]
    pub schema: Option<String>,
    pub name: String,
    #[serde(default)]
    pub concurrently: bool,
}

pub fn build_refresh_materialized_view_sql(
    options: RefreshMaterializedViewSqlOptions,
) -> Result<String, String> {
    let db = options.database_type;
    if !matches!(
        db,
        DatabaseType::Postgres | DatabaseType::Clickhouse | DatabaseType::Jdbc
    ) {
        return Err(format!(
            "Refreshing materialized views is not supported for {}.",
            database_label(db)
        ));
    }
    let name = ensure_non_empty("Materialized view name", &options.name)?;
    let target = qualified(db, options.schema.as_deref(), &name);
    let conc = if options.concurrently && db == DatabaseType::Postgres {
        "CONCURRENTLY "
    } else {
        ""
    };
    Ok(format!("REFRESH MATERIALIZED VIEW {conc}{target};"))
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VacuumTableSqlOptions {
    pub database_type: DatabaseType,
    #[serde(default)]
    pub schema: Option<String>,
    #[serde(default)]
    pub table_name: Option<String>,
    #[serde(default)]
    pub full: bool,
    #[serde(default)]
    pub analyze: bool,
}

pub fn build_vacuum_table_sql(options: VacuumTableSqlOptions) -> Result<String, String> {
    let db = options.database_type;
    ensure_sql_engine(db)?;
    let table_opt = options
        .table_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    match db {
        DatabaseType::Postgres => {
            let mut flags = Vec::new();
            if options.full {
                flags.push("FULL");
            }
            if options.analyze {
                flags.push("ANALYZE");
            }
            let flag_str = if flags.is_empty() {
                String::new()
            } else {
                format!(" ({})", flags.join(", "))
            };
            if let Some(t) = table_opt {
                let qt = qualified(db, options.schema.as_deref(), t);
                Ok(format!("VACUUM{flag_str} {qt};"))
            } else {
                Ok(format!("VACUUM{flag_str};"))
            }
        }
        DatabaseType::Sqlite | DatabaseType::Rqlite => {
            if options.analyze && !options.full {
                if let Some(t) = table_opt {
                    let qt = qualified(db, options.schema.as_deref(), t);
                    return Ok(format!("ANALYZE {qt};"));
                }
            }
            Ok("VACUUM;".into())
        }
        DatabaseType::Duckdb => {
            if let Some(t) = table_opt {
                let qt = qualified(db, options.schema.as_deref(), t);
                Ok(format!("VACUUM {qt};"))
            } else {
                Ok("VACUUM;".into())
            }
        }
        DatabaseType::Mysql => {
            let t = table_opt.ok_or_else(|| "OPTIMIZE/ANALYZE TABLE on MySQL requires a table name.".to_string())?;
            let qt = qualified(db, options.schema.as_deref(), t);
            if options.analyze && !options.full {
                Ok(format!("ANALYZE TABLE {qt};"))
            } else {
                Ok(format!("OPTIMIZE TABLE {qt};"))
            }
        }
        DatabaseType::Clickhouse => {
            let t = table_opt.ok_or_else(|| "OPTIMIZE TABLE on ClickHouse requires a table name.".to_string())?;
            let qt = qualified(db, options.schema.as_deref(), t);
            Ok(format!("OPTIMIZE TABLE {qt} FINAL;"))
        }
        DatabaseType::Sqlserver => {
            let t = table_opt.ok_or_else(|| "UPDATE STATISTICS on SQL Server requires a table name.".to_string())?;
            let qt = qualified(db, options.schema.as_deref(), t);
            Ok(format!("UPDATE STATISTICS {qt};"))
        }
        DatabaseType::Jdbc => {
            if let Some(t) = table_opt {
                let qt = qualified(db, options.schema.as_deref(), t);
                Ok(format!("ANALYZE TABLE {qt};"))
            } else {
                Ok("ANALYZE;".into())
            }
        }
        _ => unreachable!(),
    }
}

/// One typed parameter supplied when invoking a stored procedure or function.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProcedureParamValue {
    #[serde(default)]
    pub name: Option<String>,
    pub value: serde_json::Value,
    #[serde(default)]
    pub sql_type: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExecuteProcedureSqlOptions {
    pub database_type: DatabaseType,
    #[serde(default)]
    pub schema: Option<String>,
    pub name: String,
    /// "procedure" | "function"
    #[serde(default)]
    pub kind: Option<String>,
    #[serde(default)]
    pub params: Vec<ProcedureParamValue>,
}

pub fn build_execute_procedure_sql(options: ExecuteProcedureSqlOptions) -> Result<String, String> {
    let db = options.database_type;
    ensure_sql_engine(db)?;
    if matches!(db, DatabaseType::Sqlite | DatabaseType::Rqlite | DatabaseType::Clickhouse) {
        return Err(format!(
            "Executing stored procedures/functions is not supported for {}.",
            database_label(db)
        ));
    }
    let name = ensure_non_empty("Routine name", &options.name)?;
    let target = qualified(db, options.schema.as_deref(), &name);
    let is_function = options
        .kind
        .as_deref()
        .is_some_and(|k| k.eq_ignore_ascii_case("function"));

    let rendered_args: Vec<String> = options
        .params
        .iter()
        .map(|p| {
            let lit = value_to_sql_for(db, &p.value);
            if db == DatabaseType::Sqlserver && !is_function {
                if let Some(pname) = p.name.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                    let at_name = if pname.starts_with('@') {
                        pname.to_string()
                    } else {
                        format!("@{pname}")
                    };
                    if at_name[1..]
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == '_')
                        && at_name.len() > 1
                    {
                        return format!("{at_name} = {lit}");
                    }
                }
            }
            lit
        })
        .collect();
    let args_csv = rendered_args.join(", ");

    Ok(match db {
        DatabaseType::Postgres => {
            if is_function {
                format!("SELECT * FROM {target}({args_csv});")
            } else {
                format!("CALL {target}({args_csv});")
            }
        }
        DatabaseType::Sqlserver => {
            if is_function {
                format!("SELECT {target}({args_csv});")
            } else if args_csv.is_empty() {
                format!("EXEC {target};")
            } else {
                format!("EXEC {target} {args_csv};")
            }
        }
        DatabaseType::Mysql | DatabaseType::Duckdb | DatabaseType::Jdbc => {
            if is_function {
                format!("SELECT {target}({args_csv});")
            } else {
                format!("CALL {target}({args_csv});")
            }
        }
        _ => unreachable!(),
    })
}

/// SQLServer 字符串字面量内的单引号转义（不含外层 N'…' 包裹），用于把多个标识符
/// 片段（schema / 对象名）各自转义后再拼接成 sp_rename 的目标字符串。
fn sqlserver_escape(value: &str) -> String {
    value.replace('\'', "''")
}

fn sqlserver_string(value: &str) -> String {
    format!("N'{}'", sqlserver_escape(value))
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── DROP ──────────────────────────────────────────────────────────────
    #[test]
    fn drops_postgres_table_with_schema() {
        assert_eq!(
            build_drop_object_sql(DropObjectSqlOptions {
                database_type: DatabaseType::Postgres,
                object_type: DatabaseObjectType::Table,
                schema: Some("public".into()),
                name: "events".into(),
            })
            .unwrap(),
            r#"DROP TABLE "public"."events";"#
        );
    }

    #[test]
    fn drops_mysql_view_bare_when_no_schema() {
        assert_eq!(
            build_drop_object_sql(DropObjectSqlOptions {
                database_type: DatabaseType::Mysql,
                object_type: DatabaseObjectType::View,
                schema: None,
                name: "active_users".into(),
            })
            .unwrap(),
            "DROP VIEW `active_users`;"
        );
    }

    // MySQL 的 schema browser 传入的 schema 即数据库名：必须参与 db.table 限定，
    // 否则 DROP/RENAME/TRUNCATE 会落到连接当前选中的库上，存在跨库误操作风险。
    #[test]
    fn drops_mysql_view_qualifies_with_database() {
        assert_eq!(
            build_drop_object_sql(DropObjectSqlOptions {
                database_type: DatabaseType::Mysql,
                object_type: DatabaseObjectType::View,
                schema: Some("mydb".into()),
                name: "active_users".into(),
            })
            .unwrap(),
            "DROP VIEW `mydb`.`active_users`;"
        );
    }

    #[test]
    fn drops_clickhouse_table_qualifies_with_database() {
        assert_eq!(
            build_drop_object_sql(DropObjectSqlOptions {
                database_type: DatabaseType::Clickhouse,
                object_type: DatabaseObjectType::Table,
                schema: Some("analytics".into()),
                name: "events".into(),
            })
            .unwrap(),
            r#"DROP TABLE "analytics"."events";"#
        );
    }

    #[test]
    fn drops_sqlserver_procedure_brackets() {
        assert_eq!(
            build_drop_object_sql(DropObjectSqlOptions {
                database_type: DatabaseType::Sqlserver,
                object_type: DatabaseObjectType::Procedure,
                schema: Some("dbo".into()),
                name: "refresh_cache".into(),
            })
            .unwrap(),
            "DROP PROCEDURE [dbo].[refresh_cache];"
        );
    }

    #[test]
    fn drop_quotes_injection_in_name() {
        assert_eq!(
            build_drop_object_sql(DropObjectSqlOptions {
                database_type: DatabaseType::Postgres,
                object_type: DatabaseObjectType::Table,
                schema: None,
                name: r#"a"b"#.into(),
            })
            .unwrap(),
            r#"DROP TABLE "a""b";"#
        );
    }

    #[test]
    fn drop_rejects_redis_and_mongo() {
        for db in [DatabaseType::Redis, DatabaseType::Mongodb, DatabaseType::Elasticsearch] {
            assert!(build_drop_object_sql(DropObjectSqlOptions {
                database_type: db,
                object_type: DatabaseObjectType::Table,
                schema: None,
                name: "x".into(),
            })
            .is_err());
        }
    }

    // ── DROP TABLE CHILD OBJECT (index / FK / trigger / column) ─────────────
    fn child(
        db: DatabaseType,
        object_type: TableChildObjectType,
        schema: Option<&str>,
        table: &str,
        name: &str,
    ) -> Result<String, String> {
        build_drop_table_child_object_sql(DropTableChildObjectSqlOptions {
            database_type: db,
            object_type,
            schema: schema.map(str::to_string),
            table_name: table.into(),
            name: name.into(),
        })
    }

    #[test]
    fn drops_column_via_alter_table() {
        assert_eq!(
            child(DatabaseType::Postgres, TableChildObjectType::Column, Some("public"), "orders", "status").unwrap(),
            r#"ALTER TABLE "public"."orders" DROP COLUMN "status";"#
        );
    }

    #[test]
    fn drops_mysql_index_with_on_table() {
        assert_eq!(
            child(DatabaseType::Mysql, TableChildObjectType::Index, None, "orders", "idx_orders_status").unwrap(),
            "DROP INDEX `idx_orders_status` ON `orders`;"
        );
    }

    #[test]
    fn drops_mysql_index_qualifies_table_with_database() {
        // MySQL 的 schema 即库名：DROP INDEX i ON `db`.`t`，避免落到当前库。
        assert_eq!(
            child(DatabaseType::Mysql, TableChildObjectType::Index, Some("mydb"), "orders", "idx_status").unwrap(),
            "DROP INDEX `idx_status` ON `mydb`.`orders`;"
        );
    }

    #[test]
    fn drops_sqlserver_index_with_on_table() {
        assert_eq!(
            child(DatabaseType::Sqlserver, TableChildObjectType::Index, Some("dbo"), "orders", "ix_status").unwrap(),
            "DROP INDEX [ix_status] ON [dbo].[orders];"
        );
    }

    #[test]
    fn drops_postgres_index_schema_qualified_no_table() {
        assert_eq!(
            child(DatabaseType::Postgres, TableChildObjectType::Index, Some("public"), "orders", "idx_orders_status").unwrap(),
            r#"DROP INDEX "public"."idx_orders_status";"#
        );
    }

    #[test]
    fn drops_sqlite_index_bare() {
        assert_eq!(
            child(DatabaseType::Sqlite, TableChildObjectType::Index, None, "orders", "idx_status").unwrap(),
            r#"DROP INDEX "idx_status";"#
        );
    }

    #[test]
    fn drop_index_rejects_clickhouse() {
        assert!(child(DatabaseType::Clickhouse, TableChildObjectType::Index, None, "t", "i").is_err());
    }

    #[test]
    fn drops_mysql_foreign_key() {
        assert_eq!(
            child(DatabaseType::Mysql, TableChildObjectType::ForeignKey, None, "orders", "fk_orders_user").unwrap(),
            "ALTER TABLE `orders` DROP FOREIGN KEY `fk_orders_user`;"
        );
    }

    #[test]
    fn drops_postgres_foreign_key_as_constraint() {
        assert_eq!(
            child(DatabaseType::Postgres, TableChildObjectType::ForeignKey, Some("public"), "orders", "fk_orders_user").unwrap(),
            r#"ALTER TABLE "public"."orders" DROP CONSTRAINT "fk_orders_user";"#
        );
    }

    #[test]
    fn drops_sqlserver_foreign_key_as_constraint() {
        assert_eq!(
            child(DatabaseType::Sqlserver, TableChildObjectType::ForeignKey, Some("dbo"), "orders", "fk_orders_user").unwrap(),
            "ALTER TABLE [dbo].[orders] DROP CONSTRAINT [fk_orders_user];"
        );
    }

    #[test]
    fn drop_foreign_key_rejects_sqlite() {
        assert!(child(DatabaseType::Sqlite, TableChildObjectType::ForeignKey, None, "t", "fk").is_err());
        assert!(child(DatabaseType::Rqlite, TableChildObjectType::ForeignKey, None, "t", "fk").is_err());
    }

    #[test]
    fn drops_postgres_trigger_on_table() {
        assert_eq!(
            child(DatabaseType::Postgres, TableChildObjectType::Trigger, Some("public"), "orders", "orders_audit").unwrap(),
            r#"DROP TRIGGER "orders_audit" ON "public"."orders";"#
        );
    }

    #[test]
    fn drops_sqlserver_trigger_bare() {
        assert_eq!(
            child(DatabaseType::Sqlserver, TableChildObjectType::Trigger, Some("dbo"), "orders", "trg_audit").unwrap(),
            "DROP TRIGGER [trg_audit];"
        );
    }

    #[test]
    fn drops_mysql_trigger_qualified_with_database() {
        assert_eq!(
            child(DatabaseType::Mysql, TableChildObjectType::Trigger, Some("mydb"), "orders", "trg_audit").unwrap(),
            "DROP TRIGGER `mydb`.`trg_audit`;"
        );
    }

    #[test]
    fn drops_sqlite_trigger_bare() {
        assert_eq!(
            child(DatabaseType::Sqlite, TableChildObjectType::Trigger, None, "orders", "trg_audit").unwrap(),
            r#"DROP TRIGGER "trg_audit";"#
        );
    }

    #[test]
    fn drop_trigger_rejects_clickhouse() {
        assert!(child(DatabaseType::Clickhouse, TableChildObjectType::Trigger, None, "t", "trg").is_err());
    }

    #[test]
    fn drop_child_rejects_non_sql_engines() {
        for db in [DatabaseType::Redis, DatabaseType::Mongodb, DatabaseType::Elasticsearch] {
            assert!(child(db, TableChildObjectType::Index, None, "t", "i").is_err());
        }
    }

    #[test]
    fn drop_child_quotes_injection_in_name() {
        assert_eq!(
            child(DatabaseType::Postgres, TableChildObjectType::Index, None, "t", r#"a"b"#).unwrap(),
            r#"DROP INDEX "a""b";"#
        );
    }

    // ── TRUNCATE ──────────────────────────────────────────────────────────
    #[test]
    fn truncates_postgres_table() {
        assert_eq!(
            build_truncate_table_sql(TableAdminSqlOptions {
                database_type: DatabaseType::Postgres,
                schema: Some("public".into()),
                table_name: "events".into(),
            })
            .unwrap(),
            r#"TRUNCATE TABLE "public"."events";"#
        );
    }

    #[test]
    fn truncates_sqlite_falls_back_to_delete() {
        assert_eq!(
            build_truncate_table_sql(TableAdminSqlOptions {
                database_type: DatabaseType::Sqlite,
                schema: None,
                table_name: "events".into(),
            })
            .unwrap(),
            r#"DELETE FROM "events";"#
        );
    }

    #[test]
    fn truncates_duckdb_falls_back_to_delete() {
        assert_eq!(
            build_truncate_table_sql(TableAdminSqlOptions {
                database_type: DatabaseType::Duckdb,
                schema: None,
                table_name: "events".into(),
            })
            .unwrap(),
            r#"DELETE FROM "events";"#
        );
    }

    #[test]
    fn truncates_clickhouse_uses_truncate() {
        assert_eq!(
            build_truncate_table_sql(TableAdminSqlOptions {
                database_type: DatabaseType::Clickhouse,
                schema: None,
                table_name: "events".into(),
            })
            .unwrap(),
            r#"TRUNCATE TABLE "events";"#
        );
    }

    #[test]
    fn truncates_mysql_qualifies_with_database() {
        assert_eq!(
            build_truncate_table_sql(TableAdminSqlOptions {
                database_type: DatabaseType::Mysql,
                schema: Some("mydb".into()),
                table_name: "events".into(),
            })
            .unwrap(),
            "TRUNCATE TABLE `mydb`.`events`;"
        );
    }

    #[test]
    fn truncate_rejects_redis() {
        assert!(build_truncate_table_sql(TableAdminSqlOptions {
            database_type: DatabaseType::Redis,
            schema: None,
            table_name: "x".into(),
        })
        .is_err());
    }

    // ── RENAME ────────────────────────────────────────────────────────────
    #[test]
    fn renames_mysql_table() {
        assert_eq!(
            build_rename_object_sql(RenameObjectSqlOptions {
                database_type: DatabaseType::Mysql,
                object_type: DatabaseObjectType::Table,
                schema: None,
                old_name: "users".into(),
                new_name: "app users".into(),
            })
            .unwrap(),
            "RENAME TABLE `users` TO `app users`;"
        );
    }

    #[test]
    fn renames_mysql_table_qualifies_old_with_database() {
        // 旧名带库限定，新名为裸标识符（RENAME 不跨库）。
        assert_eq!(
            build_rename_object_sql(RenameObjectSqlOptions {
                database_type: DatabaseType::Mysql,
                object_type: DatabaseObjectType::Table,
                schema: Some("mydb".into()),
                old_name: "users".into(),
                new_name: "app_users".into(),
            })
            .unwrap(),
            "RENAME TABLE `mydb`.`users` TO `app_users`;"
        );
    }

    #[test]
    fn renames_postgres_table_with_schema() {
        assert_eq!(
            build_rename_object_sql(RenameObjectSqlOptions {
                database_type: DatabaseType::Postgres,
                object_type: DatabaseObjectType::Table,
                schema: Some("public".into()),
                old_name: "orders".into(),
                new_name: "archived orders".into(),
            })
            .unwrap(),
            r#"ALTER TABLE "public"."orders" RENAME TO "archived orders";"#
        );
    }

    #[test]
    fn renames_postgres_view() {
        assert_eq!(
            build_rename_object_sql(RenameObjectSqlOptions {
                database_type: DatabaseType::Postgres,
                object_type: DatabaseObjectType::View,
                schema: Some("public".into()),
                old_name: "active_users".into(),
                new_name: "enabled_users".into(),
            })
            .unwrap(),
            r#"ALTER VIEW "public"."active_users" RENAME TO "enabled_users";"#
        );
    }

    #[test]
    fn renames_sqlite_table_only() {
        assert_eq!(
            build_rename_object_sql(RenameObjectSqlOptions {
                database_type: DatabaseType::Sqlite,
                object_type: DatabaseObjectType::Table,
                schema: None,
                old_name: "t1".into(),
                new_name: "t2".into(),
            })
            .unwrap(),
            r#"ALTER TABLE "t1" RENAME TO "t2";"#
        );
        // SQLite 不支持视图重命名 → Err。
        assert!(build_rename_object_sql(RenameObjectSqlOptions {
            database_type: DatabaseType::Sqlite,
            object_type: DatabaseObjectType::View,
            schema: None,
            old_name: "v1".into(),
            new_name: "v2".into(),
        })
        .is_err());
    }

    // 复现 codex 阻断项：schema / old_name 含单引号（如 O'Brien）时，sp_rename 的目标
    // 字符串必须仍是合法的 N'...'（单引号成对转义）。
    #[test]
    fn renames_sqlserver_escapes_single_quote_in_schema_and_name() {
        assert_eq!(
            build_rename_object_sql(RenameObjectSqlOptions {
                database_type: DatabaseType::Sqlserver,
                object_type: DatabaseObjectType::Table,
                schema: Some("O'Brien".into()),
                old_name: "ord'ers".into(),
                new_name: "arch'ive".into(),
            })
            .unwrap(),
            "EXEC sp_rename N'O''Brien.ord''ers', N'arch''ive', N'OBJECT';"
        );
    }

    #[test]
    fn renames_sqlserver_function_via_sp_rename() {
        assert_eq!(
            build_rename_object_sql(RenameObjectSqlOptions {
                database_type: DatabaseType::Sqlserver,
                object_type: DatabaseObjectType::Function,
                schema: Some("dbo".into()),
                old_name: "fn_total".into(),
                new_name: "fn_order_total".into(),
            })
            .unwrap(),
            "EXEC sp_rename N'dbo.fn_total', N'fn_order_total', N'OBJECT';"
        );
    }

    #[test]
    fn renames_jdbc_table_pg_like() {
        assert_eq!(
            build_rename_object_sql(RenameObjectSqlOptions {
                database_type: DatabaseType::Jdbc,
                object_type: DatabaseObjectType::Table,
                schema: Some("HR".into()),
                old_name: "EMPLOYEES".into(),
                new_name: "STAFF".into(),
            })
            .unwrap(),
            r#"ALTER TABLE "HR"."EMPLOYEES" RENAME TO "STAFF";"#
        );
    }

    #[test]
    fn rename_rejects_mysql_procedure() {
        assert!(!supports_object_rename(DatabaseType::Mysql, DatabaseObjectType::Procedure));
        assert!(build_rename_object_sql(RenameObjectSqlOptions {
            database_type: DatabaseType::Mysql,
            object_type: DatabaseObjectType::Procedure,
            schema: None,
            old_name: "p".into(),
            new_name: "p2".into(),
        })
        .unwrap_err()
        .contains("Renaming PROCEDURE is not supported"));
    }

    #[test]
    fn rename_rejects_redis() {
        assert!(!supports_object_rename(DatabaseType::Redis, DatabaseObjectType::Table));
    }

    // ── DUPLICATE STRUCTURE ─────────────────────────────────────────────────
    #[test]
    fn duplicates_mysql_with_like() {
        assert_eq!(
            build_duplicate_table_structure_sql(DuplicateTableStructureSqlOptions {
                database_type: DatabaseType::Mysql,
                schema: None,
                source_name: "users".into(),
                target_name: "users_copy".into(),
            })
            .unwrap(),
            "CREATE TABLE `users_copy` LIKE `users`;"
        );
    }

    #[test]
    fn duplicates_mysql_qualifies_with_database() {
        assert_eq!(
            build_duplicate_table_structure_sql(DuplicateTableStructureSqlOptions {
                database_type: DatabaseType::Mysql,
                schema: Some("mydb".into()),
                source_name: "users".into(),
                target_name: "users_copy".into(),
            })
            .unwrap(),
            "CREATE TABLE `mydb`.`users_copy` LIKE `mydb`.`users`;"
        );
    }

    #[test]
    fn duplicates_postgres_like_including_all() {
        assert_eq!(
            build_duplicate_table_structure_sql(DuplicateTableStructureSqlOptions {
                database_type: DatabaseType::Postgres,
                schema: Some("public".into()),
                source_name: "users".into(),
                target_name: "users_copy".into(),
            })
            .unwrap(),
            r#"CREATE TABLE "public"."users_copy" (LIKE "public"."users" INCLUDING ALL);"#
        );
    }

    #[test]
    fn duplicates_sqlserver_select_into() {
        assert_eq!(
            build_duplicate_table_structure_sql(DuplicateTableStructureSqlOptions {
                database_type: DatabaseType::Sqlserver,
                schema: Some("dbo".into()),
                source_name: "users".into(),
                target_name: "users_copy".into(),
            })
            .unwrap(),
            "SELECT TOP 0 * INTO [dbo].[users_copy] FROM [dbo].[users];"
        );
    }

    #[test]
    fn duplicates_sqlite_ctas_where_zero() {
        assert_eq!(
            build_duplicate_table_structure_sql(DuplicateTableStructureSqlOptions {
                database_type: DatabaseType::Sqlite,
                schema: None,
                source_name: "users".into(),
                target_name: "users_copy".into(),
            })
            .unwrap(),
            r#"CREATE TABLE "users_copy" AS SELECT * FROM "users" WHERE 0;"#
        );
    }

    #[test]
    fn duplicate_rejects_mongo() {
        assert!(build_duplicate_table_structure_sql(DuplicateTableStructureSqlOptions {
            database_type: DatabaseType::Mongodb,
            schema: None,
            source_name: "a".into(),
            target_name: "b".into(),
        })
        .is_err());
    }

    // ── WU-09: Constraint/Partition child drops & 11 new management builders ──

    #[test]
    fn drops_constraint_and_partition_across_dialects() {
        assert_eq!(
            child(DatabaseType::Postgres, TableChildObjectType::Constraint, Some("public"), "orders", "chk_total").unwrap(),
            r#"ALTER TABLE "public"."orders" DROP CONSTRAINT "chk_total";"#
        );
        assert!(child(DatabaseType::Sqlite, TableChildObjectType::Constraint, None, "orders", "chk_total").is_err());
        assert_eq!(
            child(DatabaseType::Postgres, TableChildObjectType::Partition, Some("public"), "events", "events_2026_01").unwrap(),
            r#"DROP TABLE "public"."events_2026_01";"#
        );
        assert_eq!(
            child(DatabaseType::Mysql, TableChildObjectType::Partition, Some("app"), "events", "p2026").unwrap(),
            "ALTER TABLE `app`.`events` DROP PARTITION `p2026`;"
        );
        assert_eq!(
            child(DatabaseType::Clickhouse, TableChildObjectType::Partition, Some("analytics"), "events", "202601").unwrap(),
            r#"ALTER TABLE "analytics"."events" DROP PARTITION '202601';"#
        );
        assert!(child(DatabaseType::Sqlite, TableChildObjectType::Partition, None, "events", "p1").is_err());
    }

    #[test]
    fn drops_materialized_view_and_sequence() {
        assert_eq!(
            build_drop_object_sql(DropObjectSqlOptions {
                database_type: DatabaseType::Postgres,
                object_type: DatabaseObjectType::MaterializedView,
                schema: Some("public".into()),
                name: "mv_sales".into(),
            })
            .unwrap(),
            r#"DROP MATERIALIZED VIEW "public"."mv_sales";"#
        );
        assert_eq!(
            build_drop_object_sql(DropObjectSqlOptions {
                database_type: DatabaseType::Postgres,
                object_type: DatabaseObjectType::Sequence,
                schema: Some("public".into()),
                name: "order_seq".into(),
            })
            .unwrap(),
            r#"DROP SEQUENCE "public"."order_seq";"#
        );
    }

    #[test]
    fn create_drop_alter_database_sql() {
        assert_eq!(
            build_create_database_sql(CreateDatabaseSqlOptions {
                database_type: DatabaseType::Mysql,
                name: "billing".into(),
                charset: Some("utf8mb4".into()),
                collation: Some("utf8mb4_unicode_ci".into()),
                owner: None,
            })
            .unwrap(),
            "CREATE DATABASE `billing` CHARACTER SET utf8mb4 COLLATE utf8mb4_unicode_ci;"
        );
        assert_eq!(
            build_create_database_sql(CreateDatabaseSqlOptions {
                database_type: DatabaseType::Postgres,
                name: "analytics".into(),
                charset: Some("UTF8".into()),
                collation: None,
                owner: Some("app_user".into()),
            })
            .unwrap(),
            r#"CREATE DATABASE "analytics" OWNER "app_user" ENCODING 'UTF8';"#
        );
        assert!(build_create_database_sql(CreateDatabaseSqlOptions {
            database_type: DatabaseType::Sqlite,
            name: "foo".into(),
            charset: None,
            collation: None,
            owner: None,
        })
        .is_err());
        assert_eq!(
            build_drop_database_sql(DropDatabaseSqlOptions {
                database_type: DatabaseType::Postgres,
                name: "old_db".into(),
                if_exists: true,
            })
            .unwrap(),
            r#"DROP DATABASE IF EXISTS "old_db";"#
        );
        assert_eq!(
            build_alter_database_sql(AlterDatabaseSqlOptions {
                database_type: DatabaseType::Postgres,
                name: "db1".into(),
                new_name: Some("db2".into()),
                charset: None,
                collation: None,
                owner: None,
            })
            .unwrap(),
            r#"ALTER DATABASE "db1" RENAME TO "db2";"#
        );
        assert_eq!(
            build_alter_database_sql(AlterDatabaseSqlOptions {
                database_type: DatabaseType::Sqlserver,
                name: "db1".into(),
                new_name: Some("db2".into()),
                charset: None,
                collation: None,
                owner: None,
            })
            .unwrap(),
            "ALTER DATABASE [db1] MODIFY NAME = [db2];"
        );
        assert_eq!(
            build_alter_database_sql(AlterDatabaseSqlOptions {
                database_type: DatabaseType::Mysql,
                name: "db1".into(),
                new_name: None,
                charset: Some("utf8mb4".into()),
                collation: None,
                owner: None,
            })
            .unwrap(),
            "ALTER DATABASE `db1` CHARACTER SET utf8mb4;"
        );
    }

    #[test]
    fn attach_database_enforces_web_memory_only_redline() {
        assert_eq!(
            build_attach_database_sql(
                AttachDatabaseSqlOptions {
                    database_type: DatabaseType::Sqlite,
                    path: "/tmp/archive.db".into(),
                    alias: "archive".into(),
                    read_only: false,
                },
                false,
            )
            .unwrap(),
            r#"ATTACH DATABASE '/tmp/archive.db' AS "archive";"#
        );
        assert_eq!(
            build_attach_database_sql(
                AttachDatabaseSqlOptions {
                    database_type: DatabaseType::Duckdb,
                    path: "/tmp/analytics.duckdb".into(),
                    alias: "an".into(),
                    read_only: true,
                },
                false,
            )
            .unwrap(),
            r#"ATTACH '/tmp/analytics.duckdb' AS "an" (READ_ONLY);"#
        );
        // Web mode MUST reject catio.db or any host path, and allow :memory:
        for bad in ["catio.db", "./catio.db", "../catio.db", "/etc/passwd", "file:catio.db"] {
            assert!(
                build_attach_database_sql(
                    AttachDatabaseSqlOptions {
                        database_type: DatabaseType::Sqlite,
                        path: bad.into(),
                        alias: "pwn".into(),
                        read_only: false,
                    },
                    true,
                )
                .is_err(),
                "web mode must reject {bad}"
            );
        }
        assert_eq!(
            build_attach_database_sql(
                AttachDatabaseSqlOptions {
                    database_type: DatabaseType::Sqlite,
                    path: ":memory:".into(),
                    alias: "scratch".into(),
                    read_only: false,
                },
                true,
            )
            .unwrap(),
            r#"ATTACH DATABASE ':memory:' AS "scratch";"#
        );
        // Non-embedded engines cannot ATTACH
        assert!(build_attach_database_sql(
            AttachDatabaseSqlOptions {
                database_type: DatabaseType::Postgres,
                path: ":memory:".into(),
                alias: "x".into(),
                read_only: false,
            },
            false,
        )
        .is_err());
    }

    #[test]
    fn create_and_drop_schema_sql() {
        assert_eq!(
            build_create_schema_sql(CreateSchemaSqlOptions {
                database_type: DatabaseType::Postgres,
                name: "reporting".into(),
                if_not_exists: true,
                authorization: Some("analyst".into()),
            })
            .unwrap(),
            r#"CREATE SCHEMA IF NOT EXISTS "reporting" AUTHORIZATION "analyst";"#
        );
        assert_eq!(
            build_drop_schema_sql(DropSchemaSqlOptions {
                database_type: DatabaseType::Postgres,
                name: "reporting".into(),
                if_exists: true,
                cascade: true,
            })
            .unwrap(),
            r#"DROP SCHEMA IF EXISTS "reporting" CASCADE;"#
        );
        assert!(build_create_schema_sql(CreateSchemaSqlOptions {
            database_type: DatabaseType::Sqlite,
            name: "s".into(),
            if_not_exists: false,
            authorization: None,
        })
        .is_err());
    }

    #[test]
    fn empty_table_is_distinct_from_truncate_and_duplicate_with_data_works() {
        assert_eq!(
            build_empty_table_sql(TableAdminSqlOptions {
                database_type: DatabaseType::Postgres,
                schema: Some("public".into()),
                table_name: "orders".into(),
            })
            .unwrap(),
            r#"DELETE FROM "public"."orders";"#
        );
        assert_eq!(
            build_empty_table_sql(TableAdminSqlOptions {
                database_type: DatabaseType::Clickhouse,
                schema: Some("analytics".into()),
                table_name: "events".into(),
            })
            .unwrap(),
            r#"ALTER TABLE "analytics"."events" DELETE WHERE 1 = 1;"#
        );
        assert_eq!(
            build_duplicate_table_with_data_sql(DuplicateTableStructureSqlOptions {
                database_type: DatabaseType::Postgres,
                schema: Some("public".into()),
                source_name: "orders".into(),
                target_name: "orders_bak".into(),
            })
            .unwrap(),
            r#"CREATE TABLE "public"."orders_bak" AS SELECT * FROM "public"."orders";"#
        );
        assert_eq!(
            build_duplicate_table_with_data_sql(DuplicateTableStructureSqlOptions {
                database_type: DatabaseType::Sqlserver,
                schema: Some("dbo".into()),
                source_name: "orders".into(),
                target_name: "orders_bak".into(),
            })
            .unwrap(),
            "SELECT * INTO [dbo].[orders_bak] FROM [dbo].[orders];"
        );
    }

    #[test]
    fn refresh_mview_vacuum_and_execute_procedure_sql() {
        assert_eq!(
            build_refresh_materialized_view_sql(RefreshMaterializedViewSqlOptions {
                database_type: DatabaseType::Postgres,
                schema: Some("public".into()),
                name: "mv_daily".into(),
                concurrently: true,
            })
            .unwrap(),
            r#"REFRESH MATERIALIZED VIEW CONCURRENTLY "public"."mv_daily";"#
        );
        assert!(build_refresh_materialized_view_sql(RefreshMaterializedViewSqlOptions {
            database_type: DatabaseType::Sqlite,
            schema: None,
            name: "mv_daily".into(),
            concurrently: false,
        })
        .is_err());

        assert_eq!(
            build_vacuum_table_sql(VacuumTableSqlOptions {
                database_type: DatabaseType::Postgres,
                schema: Some("public".into()),
                table_name: Some("orders".into()),
                full: true,
                analyze: true,
            })
            .unwrap(),
            r#"VACUUM (FULL, ANALYZE) "public"."orders";"#
        );
        assert_eq!(
            build_vacuum_table_sql(VacuumTableSqlOptions {
                database_type: DatabaseType::Mysql,
                schema: Some("shop".into()),
                table_name: Some("orders".into()),
                full: false,
                analyze: false,
            })
            .unwrap(),
            "OPTIMIZE TABLE `shop`.`orders`;"
        );
        assert_eq!(
            build_vacuum_table_sql(VacuumTableSqlOptions {
                database_type: DatabaseType::Sqlite,
                schema: None,
                table_name: Some("orders".into()),
                full: false,
                analyze: false,
            })
            .unwrap(),
            "VACUUM;"
        );

        assert_eq!(
            build_execute_procedure_sql(ExecuteProcedureSqlOptions {
                database_type: DatabaseType::Postgres,
                schema: Some("public".into()),
                name: "recalc_totals".into(),
                kind: Some("procedure".into()),
                params: vec![
                    ProcedureParamValue { name: Some("org_id".into()), value: serde_json::json!(42), sql_type: None },
                    ProcedureParamValue { name: Some("tag".into()), value: serde_json::json!("vip's"), sql_type: None },
                ],
            })
            .unwrap(),
            r#"CALL "public"."recalc_totals"(42, 'vip''s');"#
        );
        assert_eq!(
            build_execute_procedure_sql(ExecuteProcedureSqlOptions {
                database_type: DatabaseType::Postgres,
                schema: Some("public".into()),
                name: "calc_tax".into(),
                kind: Some("function".into()),
                params: vec![ProcedureParamValue { name: None, value: serde_json::json!(100), sql_type: None }],
            })
            .unwrap(),
            r#"SELECT * FROM "public"."calc_tax"(100);"#
        );
        assert_eq!(
            build_execute_procedure_sql(ExecuteProcedureSqlOptions {
                database_type: DatabaseType::Sqlserver,
                schema: Some("dbo".into()),
                name: "sp_archive".into(),
                kind: Some("procedure".into()),
                params: vec![ProcedureParamValue { name: Some("days".into()), value: serde_json::json!(30), sql_type: None }],
            })
            .unwrap(),
            "EXEC [dbo].[sp_archive] @days = 30;"
        );
    }
}
