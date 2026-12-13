use serde::{Deserialize, Serialize};

use crate::db::DatabaseType;

/// Concrete SQL dialect, refining `DatabaseType::Jdbc` via `driver_profile` when available.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SqlDialect {
    Postgres,
    Mysql,
    Sqlite,
    Duckdb,
    Sqlserver,
    Clickhouse,
    Oracle,
    Generic,
}

impl SqlDialect {
    pub fn from_database_type(db_type: DatabaseType, driver_profile: Option<&str>) -> Self {
        match db_type {
            DatabaseType::Postgres => Self::Postgres,
            DatabaseType::Mysql => Self::Mysql,
            DatabaseType::Sqlite | DatabaseType::Rqlite => Self::Sqlite,
            DatabaseType::Duckdb => Self::Duckdb,
            DatabaseType::Sqlserver => Self::Sqlserver,
            DatabaseType::Clickhouse => Self::Clickhouse,
            DatabaseType::Jdbc => Self::from_jdbc_profile(driver_profile),
            DatabaseType::Mongodb | DatabaseType::Elasticsearch | DatabaseType::Redis => {
                Self::Generic
            }
        }
    }

    pub fn from_jdbc_profile(profile: Option<&str>) -> Self {
        let Some(raw) = profile else {
            return Self::Generic;
        };
        let p = raw.to_ascii_lowercase();
        if p.contains("oracle") || p == "dm" || p.contains("dameng") || p.contains("kingbase_ora") {
            Self::Oracle
        } else if p.contains("mysql")
            || p.contains("maria")
            || p.contains("tidb")
            || p.contains("doris")
            || p.contains("starrocks")
            || p.contains("oceanbase")
            || p.contains("hive")
            || p.contains("tdengine")
            || p == "taos"
        {
            Self::Mysql
        } else if p.contains("sqlserver")
            || p.contains("mssql")
            || p.contains("sybase")
            || p == "access"
            || p.contains("ucanaccess")
        {
            Self::Sqlserver
        } else if p.contains("postgres")
            || p.contains("gauss")
            || p.contains("kingbase")
            || p.contains("cockroach")
            || p.contains("greenplum")
        {
            Self::Postgres
        } else if p.contains("clickhouse") {
            Self::Clickhouse
        } else if p.contains("sqlite") {
            Self::Sqlite
        } else if p.contains("duckdb") {
            Self::Duckdb
        } else {
            Self::Generic
        }
    }

    pub fn is_relational_sql(db_type: DatabaseType) -> bool {
        !matches!(
            db_type,
            DatabaseType::Mongodb | DatabaseType::Elasticsearch | DatabaseType::Redis
        )
    }
}

/// Identifier quoting style used by a SQL dialect.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum QuoteStyle {
    /// ANSI `"ident"` (PostgreSQL, SQLite, DuckDB, Oracle, ClickHouse, generic JDBC).
    DoubleQuote,
    /// Backtick `` `ident` `` (MySQL / MariaDB / TiDB / Doris / StarRocks).
    Backtick,
    /// Square bracket `[ident]` (SQL Server / T-SQL).
    Bracket,
}

/// 方言相关的 SQL 流式切分与词法选项。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SqlParsingOptions {
    /// MySQL 系支持 `#` 行注释。
    pub supports_hash_line_comments: bool,
    /// 是否启用 backslash 字符串转义（MySQL 默认开启）。开启时按「连续反斜杠奇偶」
    /// 判定引号是否被转义：奇数 = 转义（引号不闭合），偶数 = 未转义（引号闭合）。
    pub supports_backslash_escapes: bool,
    /// Oracle / 达梦 / JDBC 系支持 `q'[...]'` / `Q'{...}'` 替代引号字面量。
    pub supports_oracle_q_quotes: bool,
    /// SQL Server (T-SQL) 支持独立行 `GO` 批分隔符。
    pub supports_mssql_go: bool,
    /// SQL Server (T-SQL) 支持 `[identifier]` 方括号标识符。
    pub supports_bracket_identifiers: bool,
    /// PostgreSQL 支持嵌套块注释 `/* outer /* inner */ outer */`。
    pub supports_nested_block_comments: bool,
    /// PostgreSQL 支持 `E'...'` / `e'...'` 扩展反斜杠转义字符串。
    pub supports_pg_escape_strings: bool,
}

impl SqlParsingOptions {
    pub fn for_database_type(db_type: DatabaseType) -> Self {
        Self {
            supports_hash_line_comments: matches!(db_type, DatabaseType::Mysql),
            supports_backslash_escapes: matches!(db_type, DatabaseType::Mysql),
            supports_oracle_q_quotes: matches!(db_type, DatabaseType::Jdbc),
            supports_mssql_go: matches!(db_type, DatabaseType::Sqlserver),
            supports_bracket_identifiers: matches!(db_type, DatabaseType::Sqlserver),
            supports_nested_block_comments: matches!(db_type, DatabaseType::Postgres),
            supports_pg_escape_strings: matches!(db_type, DatabaseType::Postgres),
        }
    }

    pub fn for_dialect(dialect: SqlDialect) -> Self {
        Self {
            supports_hash_line_comments: matches!(dialect, SqlDialect::Mysql),
            supports_backslash_escapes: matches!(dialect, SqlDialect::Mysql),
            supports_oracle_q_quotes: matches!(dialect, SqlDialect::Oracle | SqlDialect::Generic),
            supports_mssql_go: matches!(dialect, SqlDialect::Sqlserver),
            supports_bracket_identifiers: matches!(dialect, SqlDialect::Sqlserver),
            supports_nested_block_comments: matches!(dialect, SqlDialect::Postgres),
            supports_pg_escape_strings: matches!(dialect, SqlDialect::Postgres),
        }
    }
}
