use crate::db::DatabaseType;
use crate::db::sql::types::{QuoteStyle, SqlDialect, SqlParsingOptions};

/// Declarative per-dialect SQL profile used by splitter, identifier quoting, risk analysis,
/// and downstream DDL/DML generators.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DialectProfile {
    pub dialect: SqlDialect,
    pub quote_style: QuoteStyle,
    pub supports_schemas: bool,
    pub supports_dollar_quotes: bool,
    pub supports_hash_line_comments: bool,
    pub supports_backslash_escapes: bool,
    pub supports_oracle_q_quotes: bool,
    pub supports_mssql_go: bool,
    pub supports_bracket_identifiers: bool,
    pub supports_returning: bool,
    pub supports_transactional_ddl: bool,
    pub row_identity_expr: Option<&'static str>,
    pub default_schema: Option<&'static str>,
}

impl DialectProfile {
    pub fn parsing_options(self) -> SqlParsingOptions {
        SqlParsingOptions {
            supports_hash_line_comments: self.supports_hash_line_comments,
            supports_backslash_escapes: self.supports_backslash_escapes,
            supports_oracle_q_quotes: self.supports_oracle_q_quotes,
            supports_mssql_go: self.supports_mssql_go,
            supports_bracket_identifiers: self.supports_bracket_identifiers,
            supports_nested_block_comments: matches!(self.dialect, SqlDialect::Postgres),
            supports_pg_escape_strings: matches!(self.dialect, SqlDialect::Postgres),
        }
    }
}

pub fn profile_for_dialect(dialect: SqlDialect) -> DialectProfile {
    match dialect {
        SqlDialect::Postgres => DialectProfile {
            dialect,
            quote_style: QuoteStyle::DoubleQuote,
            supports_schemas: true,
            supports_dollar_quotes: true,
            supports_hash_line_comments: false,
            supports_backslash_escapes: false,
            supports_oracle_q_quotes: false,
            supports_mssql_go: false,
            supports_bracket_identifiers: false,
            supports_returning: true,
            supports_transactional_ddl: true,
            row_identity_expr: Some("ctid"),
            default_schema: Some("public"),
        },
        SqlDialect::Mysql => DialectProfile {
            dialect,
            quote_style: QuoteStyle::Backtick,
            supports_schemas: false,
            supports_dollar_quotes: false,
            supports_hash_line_comments: true,
            supports_backslash_escapes: true,
            supports_oracle_q_quotes: false,
            supports_mssql_go: false,
            supports_bracket_identifiers: false,
            supports_returning: false,
            supports_transactional_ddl: false,
            row_identity_expr: None,
            default_schema: None,
        },
        SqlDialect::Sqlite => DialectProfile {
            dialect,
            quote_style: QuoteStyle::DoubleQuote,
            supports_schemas: false,
            supports_dollar_quotes: false,
            supports_hash_line_comments: false,
            supports_backslash_escapes: false,
            supports_oracle_q_quotes: false,
            supports_mssql_go: false,
            supports_bracket_identifiers: false,
            supports_returning: true,
            supports_transactional_ddl: true,
            row_identity_expr: Some("_rowid_"),
            default_schema: Some("main"),
        },
        SqlDialect::Duckdb => DialectProfile {
            dialect,
            quote_style: QuoteStyle::DoubleQuote,
            supports_schemas: true,
            supports_dollar_quotes: true,
            supports_hash_line_comments: false,
            supports_backslash_escapes: false,
            supports_oracle_q_quotes: false,
            supports_mssql_go: false,
            supports_bracket_identifiers: false,
            supports_returning: true,
            supports_transactional_ddl: true,
            row_identity_expr: None,
            default_schema: Some("main"),
        },
        SqlDialect::Sqlserver => DialectProfile {
            dialect,
            quote_style: QuoteStyle::Bracket,
            supports_schemas: true,
            supports_dollar_quotes: false,
            supports_hash_line_comments: false,
            supports_backslash_escapes: false,
            supports_oracle_q_quotes: false,
            supports_mssql_go: true,
            supports_bracket_identifiers: true,
            supports_returning: false,
            supports_transactional_ddl: true,
            row_identity_expr: None,
            default_schema: Some("dbo"),
        },
        SqlDialect::Clickhouse => DialectProfile {
            dialect,
            quote_style: QuoteStyle::DoubleQuote,
            supports_schemas: false,
            supports_dollar_quotes: false,
            supports_hash_line_comments: false,
            supports_backslash_escapes: false,
            supports_oracle_q_quotes: false,
            supports_mssql_go: false,
            supports_bracket_identifiers: false,
            supports_returning: false,
            supports_transactional_ddl: false,
            row_identity_expr: None,
            default_schema: Some("default"),
        },
        SqlDialect::Oracle => DialectProfile {
            dialect,
            quote_style: QuoteStyle::DoubleQuote,
            supports_schemas: true,
            supports_dollar_quotes: false,
            supports_hash_line_comments: false,
            supports_backslash_escapes: false,
            supports_oracle_q_quotes: true,
            supports_mssql_go: false,
            supports_bracket_identifiers: false,
            supports_returning: true,
            supports_transactional_ddl: false,
            row_identity_expr: Some("ROWID"),
            default_schema: None,
        },
        SqlDialect::Generic => DialectProfile {
            dialect,
            quote_style: QuoteStyle::DoubleQuote,
            supports_schemas: true,
            supports_dollar_quotes: true,
            supports_hash_line_comments: false,
            supports_backslash_escapes: false,
            supports_oracle_q_quotes: true,
            supports_mssql_go: false,
            supports_bracket_identifiers: false,
            supports_returning: false,
            supports_transactional_ddl: false,
            row_identity_expr: None,
            default_schema: None,
        },
    }
}

pub fn profile_for_database_type(db_type: DatabaseType) -> DialectProfile {
    profile_for_dialect(SqlDialect::from_database_type(db_type, None))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profiles_match_dialect_conventions() {
        let pg = profile_for_database_type(DatabaseType::Postgres);
        assert_eq!(pg.quote_style, QuoteStyle::DoubleQuote);
        assert_eq!(pg.row_identity_expr, Some("ctid"));
        assert!(pg.supports_dollar_quotes && pg.supports_transactional_ddl);

        let mysql = profile_for_database_type(DatabaseType::Mysql);
        assert_eq!(mysql.quote_style, QuoteStyle::Backtick);
        assert!(mysql.supports_hash_line_comments && mysql.supports_backslash_escapes);
        assert!(!mysql.supports_transactional_ddl);

        let mssql = profile_for_database_type(DatabaseType::Sqlserver);
        assert_eq!(mssql.quote_style, QuoteStyle::Bracket);
        assert!(mssql.supports_mssql_go && mssql.supports_bracket_identifiers);

        let ora = profile_for_dialect(SqlDialect::Oracle);
        assert!(ora.supports_oracle_q_quotes);
        assert_eq!(ora.row_identity_expr, Some("ROWID"));

        let sqlite = profile_for_database_type(DatabaseType::Sqlite);
        assert_eq!(sqlite.row_identity_expr, Some("_rowid_"));
    }
}
