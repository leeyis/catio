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

/// Profile-aware identifier quoting. Refines `DatabaseType::Jdbc` via `driver_profile`:
/// - `hive` / `tdengine` → backticks `` `...` ``
/// - `access` / `ucanaccess` → brackets `[...]`
/// - `iotdb` → tree path segments kept unquoted when safe, else backtick-escaped per segment
/// - all other ANSI JDBC profiles → double quotes `"..."`
pub fn quote_ident_for_profile(
    db: DatabaseType,
    driver_profile: Option<&str>,
    ident: &str,
) -> String {
    if db == DatabaseType::Jdbc
        && driver_profile.is_some_and(|p| p.trim().eq_ignore_ascii_case("iotdb"))
    {
        return quote_iotdb_ident(ident);
    }
    quote_ident_for_dialect(SqlDialect::from_database_type(db, driver_profile), ident)
}

fn quote_iotdb_ident(ident: &str) -> String {
    if ident.is_empty() {
        return "``".to_string();
    }
    ident
        .split('.')
        .map(|seg| {
            if is_valid_unquoted_ident(seg) {
                seg.to_string()
            } else {
                format!("`{}`", seg.replace('`', "``"))
            }
        })
        .collect::<Vec<_>>()
        .join(".")
}

/// DatabaseType convenience wrapper for identifier quoting.
pub fn quote_ident(db: DatabaseType, ident: &str) -> String {
    quote_ident_for_dialect(SqlDialect::from_database_type(db, None), ident)
}

/// SQL single-quoted string literal escaping (doubles embedded `'`).
pub fn quote_literal(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

/// Profile-aware qualified table name. Omits schema prefix when `has_schemas` is false,
/// schema is empty, or the JDBC profile is schemaless (`firebird`, `access`).
pub fn qualified_table_for_profile(
    db: DatabaseType,
    driver_profile: Option<&str>,
    has_schemas: bool,
    schema: Option<&str>,
    table: &str,
) -> String {
    let effective_has_schemas = has_schemas
        && !(db == DatabaseType::Jdbc
            && crate::db::drivers::jdbc_config::is_schemaless_profile(driver_profile));
    let is_iotdb = db == DatabaseType::Jdbc
        && driver_profile.is_some_and(|p| p.trim().eq_ignore_ascii_case("iotdb"));
    match schema.map(str::trim).filter(|s| !s.is_empty()) {
        Some(s) if effective_has_schemas => {
            if is_iotdb {
                let prefix = format!("{s}.");
                if table.starts_with(&prefix) || table.eq_ignore_ascii_case(s) {
                    return quote_ident_for_profile(db, driver_profile, table);
                }
            }
            format!(
                "{}.{}",
                quote_ident_for_profile(db, driver_profile, s),
                quote_ident_for_profile(db, driver_profile, table)
            )
        }
        _ => quote_ident_for_profile(db, driver_profile, table),
    }
}

/// Dialect-correct, identifier-quoted qualified table name. Qualifies with schema only
/// when the engine has schema namespaces AND a non-empty schema was supplied.
pub fn qualified_table(
    db: DatabaseType,
    has_schemas: bool,
    schema: Option<&str>,
    table: &str,
) -> String {
    qualified_table_for_profile(db, None, has_schemas, schema, table)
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

    #[test]
    fn profile_aware_quoting_handles_hive_tdengine_access_firebird_iotdb_and_ansi_jdbc() {
        assert_eq!(
            qualified_table_for_profile(DatabaseType::Jdbc, Some("hive"), true, Some("default"), "items"),
            "`default`.`items`"
        );
        assert_eq!(
            qualified_table_for_profile(DatabaseType::Jdbc, Some("tdengine"), true, Some("catio"), "meters"),
            "`catio`.`meters`"
        );
        assert_eq!(
            qualified_table_for_profile(DatabaseType::Jdbc, Some("access"), true, Some("PUBLIC"), "items"),
            "[items]"
        );
        assert_eq!(
            qualified_table_for_profile(DatabaseType::Jdbc, Some("firebird"), true, Some("/var/lib/firebird/data/a.fdb"), "ITEMS"),
            r#""ITEMS""#
        );
        assert_eq!(
            qualified_table_for_profile(DatabaseType::Jdbc, Some("iotdb"), true, Some("root.catio"), "d1"),
            "root.catio.d1"
        );
        assert_eq!(
            qualified_table_for_profile(DatabaseType::Jdbc, Some("iotdb"), true, Some("root.catio"), "root.catio.d1"),
            "root.catio.d1"
        );
        assert_eq!(
            quote_ident_for_profile(DatabaseType::Jdbc, Some("iotdb"), "root.sg.100"),
            "root.sg.`100`"
        );
        for ansi in [
            "oracle", "informix", "trino", "exasol", "db2", "vertica",
            "saphana", "iris", "dameng", "yashandb", "xugu", "gbase8s", "cassandra", "kylin",
        ] {
            assert_eq!(
                qualified_table_for_profile(DatabaseType::Jdbc, Some(ansi), true, Some("app"), "orders"),
                r#""app"."orders""#,
                "profile {ansi} must use ANSI double quotes"
            );
        }
    }
}
