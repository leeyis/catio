use crate::db::DatabaseType;
use crate::db::driver::TableStructure;
use crate::db::sql::identifiers;
use crate::db::sql::types::SqlDialect;

/// Engine-specific physical virtual row locator strategy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VirtualRowIdKind {
    /// PostgreSQL tuple locator (`ctid AS __ctid, *`).
    PostgresCtid,
    /// SQLite implicit rowid (`_rowid_ AS __rowid, *`). Never valid on `WITHOUT ROWID` tables.
    SqliteRowId,
    /// Oracle physical ROWID using legal aliased wildcard syntax (`t.ROWID AS __rowid, t.* FROM <qualified> t`).
    OracleRowId,
}

/// Resolve the virtual physical row locator kind for an engine/profile pair.
pub fn virtual_row_id_kind(db: DatabaseType, driver_profile: Option<&str>) -> Option<VirtualRowIdKind> {
    match SqlDialect::from_database_type(db, driver_profile) {
        SqlDialect::Postgres => Some(VirtualRowIdKind::PostgresCtid),
        SqlDialect::Sqlite => Some(VirtualRowIdKind::SqliteRowId),
        SqlDialect::Oracle => Some(VirtualRowIdKind::OracleRowId),
        _ => None,
    }
}

/// True if `name` is an internal hidden row-identity column injected by table preview (`__ctid` or `__rowid`).
pub fn is_internal_row_identity_column(name: &str) -> bool {
    matches!(name, "__ctid" | "__rowid")
}

/// Extract verified unique-index key column lists from table metadata.
/// Only `unique == true` indexes whose columns all exist on the table and are `nullable == false`
/// (and non-expression) qualify as safe virtual row keys.
pub fn verified_unique_key_candidates(structure: &TableStructure) -> Vec<Vec<String>> {
    let mut seen = std::collections::HashSet::<String>::new();
    let mut out = Vec::new();
    for idx in &structure.indexes {
        if !idx.unique {
            continue;
        }
        let cols: Vec<String> = idx
            .columns
            .split(',')
            .map(|raw| {
                let s = raw.trim();
                let s = s
                    .strip_suffix(" ASC")
                    .or_else(|| s.strip_suffix(" DESC"))
                    .or_else(|| s.strip_suffix(" asc"))
                    .or_else(|| s.strip_suffix(" desc"))
                    .unwrap_or(s)
                    .trim();
                s.trim_matches(|c| matches!(c, '"' | '`' | '[' | ']')).to_string()
            })
            .filter(|s| !s.is_empty())
            .collect();
        if cols.is_empty() {
            continue;
        }
        let valid = cols.iter().all(|name| {
            !name.contains('(')
                && !name.contains(')')
                && structure
                    .columns
                    .iter()
                    .find(|c| c.name == *name)
                    .is_some_and(|c| !c.nullable)
        });
        if !valid {
            continue;
        }
        let sig = cols.join("\u{1f}");
        if seen.insert(sig) {
            out.push(cols);
        }
    }
    out
}

/// 标识符引用。照搬 dbx sql_dialect.rs：PG/SQLite 用 "x"，MySQL 用 `x`，SQLServer 用 [x]。
pub fn quote_ident(db: DatabaseType, ident: &str) -> String {
    identifiers::quote_ident(db, ident)
}

/// SQL 字符串字面量转义（单引号加倍）。
pub fn quote_literal(s: &str) -> String {
    identifiers::quote_literal(s)
}

/// 给 SELECT 包一层分页。多数引擎用 LIMIT/OFFSET；SQLServer 用 OFFSET/FETCH。
pub fn paginate(db: DatabaseType, sql: &str, limit: u32, offset: u32) -> String {
    match db {
        DatabaseType::Sqlserver => {
            format!("{sql} OFFSET {offset} ROWS FETCH NEXT {limit} ROWS ONLY")
        }
        _ => format!("{sql} LIMIT {limit} OFFSET {offset}"),
    }
}

/// Dialect-correct, identifier-quoted qualified table name. Qualifies with the
/// schema only when the engine has schema namespaces AND a non-empty schema was
/// given; otherwise returns the bare quoted table.
pub fn qualified_table(db: DatabaseType, has_schemas: bool, schema: Option<&str>, table: &str) -> String {
    identifiers::qualified_table(db, has_schemas, schema, table)
}

/// 服务端表查询的拼接(对齐 dbx 网格的 whereFilterInput/orderByInput)。
///
/// 生成 `SELECT [ctid AS __ctid, ]* FROM <qualified> [WHERE <where>] [ORDER BY <order>]`
/// 后用方言 `paginate` 包裹分页(SQLServer 用 OFFSET/FETCH,其余 LIMIT/OFFSET)。
/// `where_clause`/`order_by` 为用户输入的 SQL 片段(与 SQL 控制台同信任级别):空白片段
/// 不拼对应子句。`with_ctid=true` 时(Postgres 无主键行定位)前置 `ctid AS __ctid`,与
/// 默认 `table_data` 一致。
pub fn build_table_query_sql(
    db: DatabaseType,
    has_schemas: bool,
    schema: Option<&str>,
    table: &str,
    where_clause: Option<&str>,
    order_by: Option<&str>,
    limit: u32,
    offset: u32,
    with_ctid: bool,
) -> String {
    let sql = build_table_select_sql(db, has_schemas, schema, table, where_clause, order_by, with_ctid);
    paginate(db, &sql, limit, offset)
}

/// Unpaged table SQL shared by preview and filtered preview. Paging is planned separately.
pub fn build_table_select_sql(
    db: DatabaseType, has_schemas: bool, schema: Option<&str>, table: &str,
    where_clause: Option<&str>, order_by: Option<&str>, with_ctid: bool,
) -> String {
    build_table_select_sql_for_profile(db, None, has_schemas, schema, table, where_clause, order_by, with_ctid)
}

/// Profile-aware unpaged table SELECT builder supporting virtual physical row locators:
/// - Postgres: `SELECT ctid AS __ctid, * FROM <qualified>`
/// - SQLite: `SELECT _rowid_ AS __rowid, * FROM <qualified>`
/// - Oracle (JDBC profile `oracle`): `SELECT t.ROWID AS __rowid, t.* FROM <qualified> t`
pub fn build_table_select_sql_for_profile(
    db: DatabaseType,
    driver_profile: Option<&str>,
    has_schemas: bool,
    schema: Option<&str>,
    table: &str,
    where_clause: Option<&str>,
    order_by: Option<&str>,
    with_row_identity: bool,
) -> String {
    let qualified = qualified_table(db, has_schemas, schema, table);
    let mut sql = if with_row_identity {
        match virtual_row_id_kind(db, driver_profile) {
            Some(VirtualRowIdKind::PostgresCtid) => format!("SELECT ctid AS __ctid, * FROM {qualified}"),
            Some(VirtualRowIdKind::SqliteRowId) => format!("SELECT _rowid_ AS __rowid, * FROM {qualified}"),
            Some(VirtualRowIdKind::OracleRowId) => format!("SELECT t.ROWID AS __rowid, t.* FROM {qualified} t"),
            None => format!("SELECT * FROM {qualified}"),
        }
    } else {
        format!("SELECT * FROM {qualified}")
    };
    if let Some(w) = where_clause {
        let w = w.trim();
        if !w.is_empty() {
            sql.push_str(&format!(" WHERE {w}"));
        }
    }
    if let Some(o) = order_by {
        let o = o.trim();
        if !o.is_empty() {
            sql.push_str(&format!(" ORDER BY {o}"));
        }
    }
    sql
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn quotes_per_dialect() {
        assert_eq!(quote_ident(DatabaseType::Postgres, "tbl"), "\"tbl\"");
        assert_eq!(quote_ident(DatabaseType::Mysql, "tbl"), "`tbl`");
        assert_eq!(quote_ident(DatabaseType::Sqlserver, "tbl"), "[tbl]");
    }
    #[test]
    fn escapes_injection_in_ident() {
        assert_eq!(quote_ident(DatabaseType::Postgres, "a\"b"), "\"a\"\"b\"");
    }
    #[test]
    fn literal_escapes_quote() {
        assert_eq!(quote_literal("O'Brien"), "'O''Brien'");
    }
    #[test]
    fn sqlserver_pagination_differs() {
        assert!(paginate(DatabaseType::Sqlserver, "SELECT 1", 10, 5).contains("FETCH NEXT 10"));
        assert!(paginate(DatabaseType::Postgres, "SELECT 1", 10, 5).contains("LIMIT 10 OFFSET 5"));
    }
    #[test]
    fn pg_with_schema_is_quoted_and_qualified() {
        assert_eq!(qualified_table(DatabaseType::Postgres, true, Some("public"), "orders"), r#""public"."orders""#);
    }
    #[test]
    fn mysql_no_schema_is_bare_backtick() {
        assert_eq!(qualified_table(DatabaseType::Mysql, false, Some("ignored"), "orders"), "`orders`");
    }
    #[test]
    fn sqlserver_with_schema_uses_brackets() {
        assert_eq!(qualified_table(DatabaseType::Sqlserver, true, Some("dbo"), "orders"), "[dbo].[orders]");
    }
    #[test]
    fn pg_empty_schema_falls_back_to_bare() {
        assert_eq!(qualified_table(DatabaseType::Postgres, true, Some(""), "orders"), r#""orders""#);
    }

    // ── build_table_query_sql:服务端 WHERE / ORDER BY ────────────────────────────
    #[test]
    fn table_query_no_clauses_is_plain_select() {
        let sql = build_table_query_sql(
            DatabaseType::Postgres, true, Some("public"), "orders", None, None, 100, 0, false);
        assert_eq!(sql, r#"SELECT * FROM "public"."orders" LIMIT 100 OFFSET 0"#);
    }
    #[test]
    fn table_query_blank_clauses_omit_keywords() {
        // 空白(含纯空格)片段不应拼出 WHERE / ORDER BY。
        let sql = build_table_query_sql(
            DatabaseType::Mysql, false, None, "orders", Some("   "), Some(""), 50, 10, false);
        assert_eq!(sql, "SELECT * FROM `orders` LIMIT 50 OFFSET 10");
        assert!(!sql.contains("WHERE"));
        assert!(!sql.contains("ORDER BY"));
    }
    #[test]
    fn table_query_where_and_order_by_compose() {
        let sql = build_table_query_sql(
            DatabaseType::Mysql, false, None, "orders",
            Some("status = 'paid'"), Some("created_at DESC"), 100, 0, false);
        assert_eq!(
            sql,
            "SELECT * FROM `orders` WHERE status = 'paid' ORDER BY created_at DESC LIMIT 100 OFFSET 0",
        );
    }
    #[test]
    fn table_query_trims_clause_whitespace() {
        let sql = build_table_query_sql(
            DatabaseType::Postgres, true, Some("public"), "t",
            Some("  id > 5  "), Some("  id ASC  "), 10, 0, false);
        assert_eq!(sql, r#"SELECT * FROM "public"."t" WHERE id > 5 ORDER BY id ASC LIMIT 10 OFFSET 0"#);
    }
    #[test]
    fn table_query_sqlserver_uses_offset_fetch_with_clauses() {
        // SQLServer 分页用 OFFSET/FETCH,WHERE/ORDER BY 仍在分页之前。
        let sql = build_table_query_sql(
            DatabaseType::Sqlserver, true, Some("dbo"), "orders",
            Some("amount > 0"), Some("id"), 25, 50, false);
        assert_eq!(
            sql,
            "SELECT * FROM [dbo].[orders] WHERE amount > 0 ORDER BY id OFFSET 50 ROWS FETCH NEXT 25 ROWS ONLY",
        );
    }
    #[test]
    fn table_query_with_ctid_prepends_hidden_column() {
        // Postgres 无主键行定位:projection 前置 ctid AS __ctid,与默认 table_data 一致。
        let sql = build_table_query_sql(
            DatabaseType::Postgres, true, Some("public"), "orders",
            Some("id = 1"), None, 100, 0, true);
        assert_eq!(
            sql,
            r#"SELECT ctid AS __ctid, * FROM "public"."orders" WHERE id = 1 LIMIT 100 OFFSET 0"#,
        );
    }

    #[test]
    fn sqlite_and_oracle_virtual_row_identity_projections() {
        let sqlite_sql = build_table_select_sql(
            DatabaseType::Sqlite, true, Some("main"), "notes", None, None, true,
        );
        assert_eq!(sqlite_sql, r#"SELECT _rowid_ AS __rowid, * FROM "main"."notes""#);

        let oracle_sql = build_table_select_sql_for_profile(
            DatabaseType::Jdbc, Some("oracle"), true, Some("HR"), "EMPLOYEES",
            Some("DEPT_ID = 10"), Some("EMP_ID ASC"), true,
        );
        assert_eq!(
            oracle_sql,
            r#"SELECT t.ROWID AS __rowid, t.* FROM "HR"."EMPLOYEES" t WHERE DEPT_ID = 10 ORDER BY EMP_ID ASC"#,
        );
    }

    #[test]
    fn verified_unique_keys_exclude_nullable_and_expression_indexes() {
        use crate::db::driver::{ColumnDef, IndexDef, TableStructure};
        let st = TableStructure {
            comment: String::new(),
            columns: vec![
                ColumnDef { name: "org_id".into(), type_name: "int".into(), nullable: false, default: None, key: "".into(), comment: String::new() },
                ColumnDef { name: "code".into(), type_name: "text".into(), nullable: false, default: None, key: "".into(), comment: String::new() },
                ColumnDef { name: "email".into(), type_name: "text".into(), nullable: true, default: None, key: "UNI".into(), comment: String::new() },
            ],
            indexes: vec![
                IndexDef { name: "idx_non_unique".into(), columns: "org_id".into(), unique: false, method: "btree".into() },
                IndexDef { name: "uq_nullable".into(), columns: "email".into(), unique: true, method: "btree".into() },
                IndexDef { name: "uq_expr".into(), columns: "lower(code)".into(), unique: true, method: "btree".into() },
                IndexDef { name: "uq_org_code".into(), columns: "org_id, code ASC".into(), unique: true, method: "btree".into() },
            ],
            fks: vec![],
            triggers: vec![],
        };
        assert_eq!(
            verified_unique_key_candidates(&st),
            vec![vec!["org_id".to_string(), "code".to_string()]]
        );
    }
}
