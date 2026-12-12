//! Pure SQL dialect, identifier, streaming splitter, and fail-closed risk classification primitives.
//!
//! Shared across SQL file execution, read-only guards (`GuardedDriver`), query analysis,
//! and schema/DDL generators.

pub mod dialect_profile;
pub mod identifiers;
pub mod risk;
pub mod splitter;
pub mod types;
pub mod table_alter;

pub use dialect_profile::{profile_for_database_type, profile_for_dialect, DialectProfile};
pub use identifiers::{
    is_valid_unquoted_ident, qualified_table, quote_ident, quote_ident_for_dialect, quote_literal,
    unquote_ident,
};
pub use risk::{
    classify_elasticsearch_request, classify_engine_operation, classify_mongo_query,
    classify_redis_command, classify_sql_risk, classify_sql_risk_for_dialect,
    is_read_only_single_statement, is_read_only_sql, SqlRiskAssessment, SqlRiskLevel,
};
pub use splitter::{
    has_executable_sql, split_sql_statements_for_database, split_sql_statements_for_dialect,
    SqlStatementSplitter,
};
pub use types::{QuoteStyle, SqlDialect, SqlParsingOptions};

pub mod schema_diff;
