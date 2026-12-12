use crate::db::DatabaseType;
use crate::db::sql::dialect_profile::profile_for_dialect;
use crate::db::sql::types::{QuoteStyle, SqlDialect};

/// Dialect-aware identifier quoting (PG/SQLite/Oracle `"x"`, MySQL `` `x` ``, SQL Server `[x]`).
pub fn quote_ident_for_dialect(dialect: SqlDialect, ident: &str) -> String {
    match profile_for_dialect(dialect).quote_style {
        QuoteStyle::Backtick => format!("`{}`", ident.replace('`', "``")),
        QuoteStyle::Bracket => format!("[{}]", ident.replace(']', "]]")),
        QuoteStyle::DoubleQuote => format!("\"{}\"", ident.replace('"', "\"\"")),
    }
}

/// DatabaseType convenience wrapper for identifier quoting.
pub fn quote_ident(db: DatabaseType, ident: &str) -> String {
    quote_ident_for_dialect(SqlDialect::from_database_type(db, None), ident)
}

/// SQL single-quoted string literal escaping (doubles embedded `'`).
pub fn quote_literal(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

/// Dialect-correct, identifier-quoted qualified table name. Qualifies with schema only
/// when the engine has schema namespaces AND a non-empty schema was supplied.
pub fn qualified_table(
    db: DatabaseType,
    has_schemas: bool,
    schema: Option<&str>,
    table: &str,
) -> String {
    match schema {
        Some(s) if has_schemas && !s.is_empty() => {
            format!("{}.{}", quote_ident(db, s), quote_ident(db, table))
        }
        _ => quote_ident(db, table),
    }
}

/// Strip matching `"..."`, `` `...` ``, or `[...]` identifier wrappers and unescape doubled
/// closing delimiters. Plain identifiers are returned trimmed as-is.
pub fn unquote_ident(ident: &str) -> String {
    let trimmed = ident.trim();
    if trimmed.len() >= 2 {
        if trimmed.starts_with('"') && trimmed.ends_with('"') {
            return trimmed[1..trimmed.len() - 1].replace("\"\"", "\"");
        }
        if trimmed.starts_with('`') && trimmed.ends_with('`') {
            return trimmed[1..trimmed.len() - 1].replace("``", "`");
        }
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            return trimmed[1..trimmed.len() - 1].replace("]]", "]");
        }
    }
    trimmed.to_string()
}

/// True when `ident` is a simple ASCII SQL identifier safe without quoting.
pub fn is_valid_unquoted_ident(ident: &str) -> bool {
    let mut chars = ident.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quotes_and_unquotes_per_dialect() {
        assert_eq!(quote_ident(DatabaseType::Postgres, r#"a"b"#), r#""a""b""#);
        assert_eq!(unquote_ident(r#""a""b""#), r#"a"b"#);

        assert_eq!(quote_ident(DatabaseType::Mysql, "a`b"), "`a``b`");
        assert_eq!(unquote_ident("`a``b`"), "a`b");

        assert_eq!(quote_ident(DatabaseType::Sqlserver, "a]b"), "[a]]b]");
        assert_eq!(unquote_ident("[a]]b]"), "a]b");
    }

    #[test]
    fn validates_unquoted_identifiers() {
        assert!(is_valid_unquoted_ident("orders_2026"));
        assert!(is_valid_unquoted_ident("_id"));
        assert!(!is_valid_unquoted_ident(""));
        assert!(!is_valid_unquoted_ident("1abc"));
        assert!(!is_valid_unquoted_ident("my table"));
        assert!(!is_valid_unquoted_ident("a;DROP"));
    }
}
