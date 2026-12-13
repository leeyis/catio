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
        // Partial unique indexes (`WHERE ...`) do NOT guarantee global uniqueness across all rows.
        if idx.predicate.as_deref().is_some_and(|p| !p.trim().is_empty()) {
            continue;
        }
        let cols: Vec<String> = if !idx.column_defs.is_empty() {
            if idx.column_defs.iter().any(|cd| cd.expression.is_some() || cd.nullable == Some(true)) {
                continue;
            }
            idx.column_defs
                .iter()
                .map(|cd| cd.name.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect()
        } else {
            idx.columns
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
                .collect()
        };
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

/// Profile-aware identifier quoting (refining `DatabaseType::Jdbc` for Hive/TDengine/Access/IoTDB).
pub fn quote_ident_for_profile(
    db: DatabaseType,
    driver_profile: Option<&str>,
    ident: &str,
) -> String {
    identifiers::quote_ident_for_profile(db, driver_profile, ident)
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

/// Profile-aware qualified table name (handles Hive/TDengine backticks, Access brackets,
/// Firebird/Access schemaless omission, and IoTDB unquoted tree paths).
pub fn qualified_table_for_profile(
    db: DatabaseType,
    driver_profile: Option<&str>,
    has_schemas: bool,
    schema: Option<&str>,
    table: &str,
) -> String {
    identifiers::qualified_table_for_profile(db, driver_profile, has_schemas, schema, table)
}

/// Profile-aware variant of `build_table_query_sql`.
#[allow(clippy::too_many_arguments)]
pub fn build_table_query_sql_for_profile(
    db: DatabaseType,
    driver_profile: Option<&str>,
    has_schemas: bool,
    schema: Option<&str>,
    table: &str,
    where_clause: Option<&str>,
    order_by: Option<&str>,
    limit: u32,
    offset: u32,
    with_row_identity: bool,
) -> String {
    let sql = build_table_select_sql_for_profile(
        db,
        driver_profile,
        has_schemas,
        schema,
        table,
        where_clause,
        order_by,
        with_row_identity,
    );
    paginate(db, &sql, limit, offset)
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
    let qualified = qualified_table_for_profile(db, driver_profile, has_schemas, schema, table);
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

/// Hard upper bound for distinct column value buckets returned to the DataGrid filter popover.
pub const MAX_DISTINCT_VALUES_LIMIT: u32 = 200;

/// Build a dialect-safe, injection-checked SQL query returning distinct values and counts
/// (including the `NULL` bucket) for `column` in `schema.table`, capped at `MAX_DISTINCT_VALUES_LIMIT` (200).
/// Requests `effective_limit + 1` rows so the caller can detect truncation accurately.
pub fn build_column_distinct_values_sql(
    db: DatabaseType,
    has_schemas: bool,
    schema: Option<&str>,
    table: &str,
    column: &str,
    where_clause: Option<&str>,
    limit: u32,
) -> Result<(String, u32), crate::db::DbError> {
    build_column_distinct_values_sql_for_profile(
        db,
        None,
        has_schemas,
        schema,
        table,
        column,
        where_clause,
        limit,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn build_column_distinct_values_sql_for_profile(
    db: DatabaseType,
    driver_profile: Option<&str>,
    has_schemas: bool,
    schema: Option<&str>,
    table: &str,
    column: &str,
    where_clause: Option<&str>,
    limit: u32,
) -> Result<(String, u32), crate::db::DbError> {
    use crate::db::DbError;
    if matches!(
        db,
        DatabaseType::Mongodb | DatabaseType::Redis | DatabaseType::Elasticsearch
    ) {
        return Err(DbError::Unsupported(
            "Column distinct values require a SQL engine".into(),
        ));
    }
    if table.trim().is_empty() || column.trim().is_empty() {
        return Err(DbError::QueryFailed(
            "Table and column names are required".into(),
        ));
    }
    let effective_limit = if limit == 0 {
        MAX_DISTINCT_VALUES_LIMIT
    } else {
        limit.min(MAX_DISTINCT_VALUES_LIMIT)
    };
    let fetch_limit = effective_limit + 1;
    let safe_where = match where_clause.map(str::trim).filter(|w| !w.is_empty()) {
        Some(raw) => Some(crate::db::pagination::validate_read_where_clause(db, raw)?),
        None => None,
    };
    let qualified = qualified_table_for_profile(db, driver_profile, has_schemas, schema, table);
    let col = quote_ident_for_profile(db, driver_profile, column);
    let mut base = format!(
        "SELECT {col} AS __catio_val, COUNT(*) AS __catio_cnt FROM {qualified}"
    );
    if let Some(w) = safe_where {
        base.push_str(&format!(" WHERE ({w})"));
    }
    base.push_str(&format!(" GROUP BY {col} ORDER BY COUNT(*) DESC, {col} ASC"));

    let sql = if db == DatabaseType::Jdbc {
        base
    } else {
        paginate(db, &base, fetch_limit, 0)
    };
    Ok((sql, effective_limit))
}

/// Build a dialect-safe single-row SELECT query to preview a referenced foreign-key row.
/// Supports single and composite foreign keys via `key_pairs` (`[(ref_column, value)]`).
pub fn build_fk_preview_sql(
    db: DatabaseType,
    has_schemas: bool,
    ref_schema: Option<&str>,
    ref_table: &str,
    key_pairs: &[(String, serde_json::Value)],
) -> Result<String, crate::db::DbError> {
    build_fk_preview_sql_for_profile(db, None, has_schemas, ref_schema, ref_table, key_pairs)
}

pub fn build_fk_preview_sql_for_profile(
    db: DatabaseType,
    driver_profile: Option<&str>,
    has_schemas: bool,
    ref_schema: Option<&str>,
    ref_table: &str,
    key_pairs: &[(String, serde_json::Value)],
) -> Result<String, crate::db::DbError> {
    use crate::db::DbError;
    if matches!(
        db,
        DatabaseType::Mongodb | DatabaseType::Redis | DatabaseType::Elasticsearch
    ) {
        return Err(DbError::Unsupported(
            "Foreign key preview requires a SQL engine".into(),
        ));
    }
    if ref_table.trim().is_empty() {
        return Err(DbError::QueryFailed("Referenced table is required".into()));
    }
    if key_pairs.is_empty() {
        return Err(DbError::QueryFailed(
            "At least one foreign-key column/value pair is required".into(),
        ));
    }
    let mut predicates = Vec::with_capacity(key_pairs.len());
    for (col, val) in key_pairs {
        if col.trim().is_empty() {
            return Err(DbError::QueryFailed(
                "Foreign-key column name cannot be empty".into(),
            ));
        }
        let quoted_col = quote_ident_for_profile(db, driver_profile, col);
        if val.is_null() {
            predicates.push(format!("{quoted_col} IS NULL"));
        } else {
            let literal = crate::db::dml::value_to_sql_for(db, val);
            predicates.push(format!("{quoted_col} = {literal}"));
        }
    }
    let qualified = qualified_table_for_profile(db, driver_profile, has_schemas, ref_schema, ref_table);
    let where_part = predicates.join(" AND ");
    let sql = match db {
        DatabaseType::Sqlserver => format!("SELECT TOP (1) * FROM {qualified} WHERE {where_part}"),
        DatabaseType::Jdbc => format!("SELECT * FROM {qualified} WHERE {where_part}"),
        _ => format!("SELECT * FROM {qualified} WHERE {where_part} LIMIT 1"),
    };
    Ok(sql)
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
                IndexDef { name: "idx_non_unique".into(), columns: "org_id".into(), unique: false, method: "btree".into(), ..Default::default() },
                IndexDef { name: "uq_nullable".into(), columns: "email".into(), unique: true, method: "btree".into(), ..Default::default() },
                IndexDef { name: "uq_expr".into(), columns: "lower(code)".into(), unique: true, method: "btree".into(), ..Default::default() },
                IndexDef { name: "uq_partial".into(), columns: "org_id, code".into(), unique: true, method: "btree".into(), predicate: Some("code <> ''".into()), ..Default::default() },
                IndexDef { name: "uq_org_code".into(), columns: "org_id, code ASC".into(), unique: true, method: "btree".into(), ..Default::default() },
            ],
            fks: vec![],
            triggers: vec![],
            ..Default::default()
        };
        assert_eq!(
            verified_unique_key_candidates(&st),
            vec![vec!["org_id".to_string(), "code".to_string()]]
        );
    }

    // ── WU-06: Distinct values & FK preview SQL builders ─────────────────────
    #[test]
    fn distinct_values_sql_caps_limit_quotes_ident_and_rejects_injection() {
        let (sql, eff) = build_column_distinct_values_sql(
            DatabaseType::Postgres,
            true,
            Some("public"),
            "orders",
            "status",
            Some("amount > 10"),
            500,
        )
        .unwrap();
        assert_eq!(eff, MAX_DISTINCT_VALUES_LIMIT);
        assert!(sql.contains(r#"SELECT "status" AS __catio_val, COUNT(*) AS __catio_cnt FROM "public"."orders" WHERE (amount > 10) GROUP BY "status""#), "{sql}");
        assert!(sql.contains("LIMIT 201 OFFSET 0"), "{sql}");

        let (mysql_sql, mysql_eff) = build_column_distinct_values_sql(
            DatabaseType::Mysql,
            true,
            Some("shop"),
            "orders",
            "weird`col",
            None,
            0,
        )
        .unwrap();
        assert_eq!(mysql_eff, MAX_DISTINCT_VALUES_LIMIT);
        assert!(mysql_sql.contains("`weird``col`"), "{mysql_sql}");

        let (mssql_sql, _) = build_column_distinct_values_sql(
            DatabaseType::Sqlserver,
            true,
            Some("dbo"),
            "orders",
            "status",
            None,
            25,
        )
        .unwrap();
        assert!(mssql_sql.contains("FETCH NEXT 26 ROWS ONLY"), "{mssql_sql}");

        for bad_where in [
            "1=1; DROP TABLE orders",
            "1=1 -- comment",
            "1=1 UNION SELECT 1",
            "1=1 /* comment */",
            "1=1; UPDATE orders SET status='x'",
        ] {
            assert!(
                build_column_distinct_values_sql(
                    DatabaseType::Postgres,
                    true,
                    Some("public"),
                    "orders",
                    "status",
                    Some(bad_where),
                    50,
                )
                .is_err(),
                "must reject injection in where_clause: {bad_where}"
            );
        }

        assert!(build_column_distinct_values_sql(
            DatabaseType::Redis,
            false,
            None,
            "k",
            "v",
            None,
            20,
        )
        .is_err());
    }

    #[test]
    fn fk_preview_sql_supports_composite_keys_and_dialect_escaping() {
        let sql = build_fk_preview_sql(
            DatabaseType::Postgres,
            true,
            Some("public"),
            "customers",
            &[
                ("tenant_id".to_string(), serde_json::json!(7)),
                ("code".to_string(), serde_json::json!("O'Brien")),
            ],
        )
        .unwrap();
        assert_eq!(
            sql,
            r#"SELECT * FROM "public"."customers" WHERE "tenant_id" = 7 AND "code" = 'O''Brien' LIMIT 1"#
        );

        let mssql = build_fk_preview_sql(
            DatabaseType::Sqlserver,
            true,
            Some("dbo"),
            "customers",
            &[("id".to_string(), serde_json::json!(42))],
        )
        .unwrap();
        assert_eq!(mssql, "SELECT TOP (1) * FROM [dbo].[customers] WHERE [id] = 42");

        let jdbc = build_fk_preview_sql(
            DatabaseType::Jdbc,
            true,
            Some("HR"),
            "EMPLOYEES",
            &[("EMP_ID".to_string(), serde_json::json!(99))],
        )
        .unwrap();
        assert_eq!(jdbc, r#"SELECT * FROM "HR"."EMPLOYEES" WHERE "EMP_ID" = 99"#);

        assert!(build_fk_preview_sql(DatabaseType::Sqlite, true, Some("main"), "t", &[]).is_err());
    }

    #[test]
    fn table_select_uses_profile_aware_quoting_for_hive_tdengine_access_firebird_iotdb() {
        // Hive & TDengine require backticks
        assert_eq!(
            build_table_select_sql_for_profile(
                DatabaseType::Jdbc, Some("hive"), true, Some("default"), "items", None, None, false
            ),
            "SELECT * FROM `default`.`items`"
        );
        assert_eq!(
            build_table_select_sql_for_profile(
                DatabaseType::Jdbc, Some("tdengine"), true, Some("catio"), "meters", None, None, false
            ),
            "SELECT * FROM `catio`.`meters`"
        );
        // MS Access requires brackets and NO schema prefix
        assert_eq!(
            build_table_select_sql_for_profile(
                DatabaseType::Jdbc, Some("access"), false, Some("PUBLIC"), "items", None, None, false
            ),
            "SELECT * FROM [items]"
        );
        // Firebird has NO schema prefix (ANSI double quotes)
        assert_eq!(
            build_table_select_sql_for_profile(
                DatabaseType::Jdbc, Some("firebird"), false, Some("/data/catio.fdb"), "ITEMS", None, None, false
            ),
            r#"SELECT * FROM "ITEMS""#
        );
        // IoTDB tree path must not wrap root.catio / d1 in double quotes
        assert_eq!(
            build_table_select_sql_for_profile(
                DatabaseType::Jdbc, Some("iotdb"), true, Some("root.catio"), "d1", None, None, false
            ),
            "SELECT * FROM root.catio.d1"
        );
        // ANSI JDBC (Oracle, Informix, etc.) keeps double quotes
        assert_eq!(
            build_table_select_sql_for_profile(
                DatabaseType::Jdbc, Some("informix"), true, Some("informix"), "items", None, None, false
            ),
            r#"SELECT * FROM "informix"."items""#
        );
    }
}
