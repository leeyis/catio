//! Dual-mode full-database search:
//! 1. `search_data` — bounded table row content search with per-table row budgets and cancellation.
//! 2. `search_structure` — cross-schema object & column metadata search with cancellation.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::db::{
    dialect::{qualified_table, quote_ident},
    dml::value_to_sql_for,
    driver::Driver,
    DatabaseType, DbError,
};

const MAX_DATA_SEARCH_TABLES: usize = 100;
const MAX_DATA_SEARCH_TOTAL_ROWS: usize = 2_000;
const MAX_SAMPLE_ROWS_PER_TABLE: usize = 20;
const MAX_STRUCTURE_HITS: usize = 500;
const SEARCH_TIMEOUT_SECS: u64 = 30;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DbSearchError {
    pub schema: String,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DbDataSearchHit {
    pub schema: String,
    pub table: String,
    pub matched_columns: Vec<String>,
    pub matched_rows: usize,
    pub columns: Vec<String>,
    pub sample_rows: Vec<Vec<Value>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DbDataSearchResult {
    pub keyword: String,
    pub schema: Option<String>,
    pub hits: Vec<DbDataSearchHit>,
    pub scanned_tables: usize,
    pub total_matched_rows: usize,
    pub truncated: bool,
    pub cancelled: bool,
    pub errors: Vec<DbSearchError>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DbStructureSearchHit {
    pub schema: String,
    pub object_name: String,
    pub object_kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub column_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DbStructureSearchResult {
    pub keyword: String,
    pub items: Vec<DbStructureSearchHit>,
    pub truncated: bool,
    pub cancelled: bool,
    pub errors: Vec<DbSearchError>,
}

/// Escape LIKE wildcards using portable `|` escape character so `%` and `_` match literally.
fn escape_like_pattern(keyword: &str) -> String {
    let mut out = String::with_capacity(keyword.len() + 4);
    out.push('%');
    for ch in keyword.to_lowercase().chars() {
        match ch {
            '|' | '%' | '_' => {
                out.push('|');
                out.push(ch);
            }
            other => out.push(other),
        }
    }
    out.push('%');
    out
}

fn build_column_predicate(engine: DatabaseType, col_name: &str, keyword: &str) -> String {
    let qcol = quote_ident(engine, col_name);
    match engine {
        DatabaseType::Clickhouse => {
            let lit = value_to_sql_for(engine, &Value::String(keyword.to_string()));
            format!("positionCaseInsensitive(toString({qcol}), {lit}) > 0")
        }
        DatabaseType::Mysql => {
            let pat = value_to_sql_for(engine, &Value::String(escape_like_pattern(keyword)));
            format!("LOWER(COALESCE(CAST({qcol} AS CHAR), '')) LIKE {pat} ESCAPE '|'")
        }
        DatabaseType::Duckdb => {
            let pat = value_to_sql_for(engine, &Value::String(escape_like_pattern(keyword)));
            format!("LOWER(COALESCE(CAST({qcol} AS VARCHAR), '')) LIKE {pat} ESCAPE '|'")
        }
        DatabaseType::Sqlserver => {
            let pat = value_to_sql_for(engine, &Value::String(escape_like_pattern(keyword)));
            format!("LOWER(COALESCE(CAST({qcol} AS NVARCHAR(MAX)), '')) LIKE {pat} ESCAPE '|'")
        }
        DatabaseType::Jdbc => {
            let pat = value_to_sql_for(engine, &Value::String(escape_like_pattern(keyword)));
            format!("LOWER(COALESCE(CAST({qcol} AS VARCHAR(4000)), '')) LIKE {pat} ESCAPE '|'")
        }
        // Postgres, Sqlite, Rqlite
        _ => {
            let pat = value_to_sql_for(engine, &Value::String(escape_like_pattern(keyword)));
            format!("LOWER(COALESCE(CAST({qcol} AS TEXT), '')) LIKE {pat} ESCAPE '|'")
        }
    }
}

fn build_table_search_sql(
    engine: DatabaseType,
    schema: Option<&str>,
    table: &str,
    columns: &[String],
    keyword: &str,
    limit: u32,
) -> String {
    let target = qualified_table(engine, true, schema.filter(|s| !s.trim().is_empty()), table);
    let col_list = columns
        .iter()
        .map(|c| quote_ident(engine, c))
        .collect::<Vec<_>>()
        .join(", ");
    let predicate = columns
        .iter()
        .map(|c| build_column_predicate(engine, c, keyword))
        .collect::<Vec<_>>()
        .join(" OR ");
    match engine {
        DatabaseType::Sqlserver => {
            format!("SELECT TOP ({limit}) {col_list} FROM {target} WHERE {predicate}")
        }
        _ => format!("SELECT {col_list} FROM {target} WHERE {predicate} LIMIT {limit}"),
    }
}

fn value_contains_keyword(val: &Value, needle_lower: &str) -> bool {
    match val {
        Value::Null => false,
        Value::String(s) => s.to_lowercase().contains(needle_lower),
        Value::Number(n) => n.to_string().to_lowercase().contains(needle_lower),
        Value::Bool(b) => b.to_string().contains(needle_lower),
        other => other.to_string().to_lowercase().contains(needle_lower),
    }
}

/// Bounded full-database row-content search across tables in `schema` (or explicit `tables`).
/// Honors `limit_per_table`, total row budget, timeout, and cooperative cancellation via `cancel`.
pub async fn search_data(
    driver: Arc<dyn Driver>,
    schema: Option<&str>,
    keyword: &str,
    tables: Option<&[String]>,
    limit_per_table: u32,
    cancel: CancellationToken,
) -> Result<DbDataSearchResult, DbError> {
    let engine = driver.db_type();
    if matches!(
        engine,
        DatabaseType::Redis | DatabaseType::Mongodb | DatabaseType::Elasticsearch
    ) {
        return Err(DbError::Unsupported(
            "Data content search requires a SQL database engine".into(),
        ));
    }

    let trimmed = keyword.trim();
    if trimmed.is_empty() {
        return Ok(DbDataSearchResult {
            keyword: String::new(),
            schema: schema.map(str::to_string),
            hits: Vec::new(),
            scanned_tables: 0,
            total_matched_rows: 0,
            truncated: false,
            cancelled: false,
            errors: Vec::new(),
        });
    }
    if trimmed.len() > 512 {
        return Err(DbError::QueryFailed("Search keyword is too long".into()));
    }

    if cancel.is_cancelled() {
        return Ok(DbDataSearchResult {
            keyword: trimmed.to_string(),
            schema: schema.map(str::to_string),
            hits: Vec::new(),
            scanned_tables: 0,
            total_matched_rows: 0,
            truncated: false,
            cancelled: true,
            errors: Vec::new(),
        });
    }

    let limit = limit_per_table.clamp(1, 500);
    let needle_lower = trimmed.to_lowercase();
    let deadline = tokio::time::sleep(Duration::from_secs(SEARCH_TIMEOUT_SECS));
    tokio::pin!(deadline);

    let resolved_schema = match schema.map(str::trim).filter(|s| !s.is_empty()) {
        Some(s) => s.to_string(),
        None => {
            let ns_opt = tokio::select! {
                _ = cancel.cancelled() => {
                    return Ok(DbDataSearchResult {
                        keyword: trimmed.to_string(),
                        schema: None,
                        hits: Vec::new(),
                        scanned_tables: 0,
                        total_matched_rows: 0,
                        truncated: false,
                        cancelled: true,
                        errors: Vec::new(),
                    });
                }
                _ = &mut deadline => {
                    return Ok(DbDataSearchResult {
                        keyword: trimmed.to_string(),
                        schema: None,
                        hits: Vec::new(),
                        scanned_tables: 0,
                        total_matched_rows: 0,
                        truncated: true,
                        cancelled: false,
                        errors: Vec::new(),
                    });
                }
                res = driver.default_namespace() => res.ok().flatten(),
            };
            if let Some(ns) = ns_opt.filter(|s| !s.trim().is_empty()) {
                ns
            } else {
                let schemas = tokio::select! {
                    _ = cancel.cancelled() => {
                        return Ok(DbDataSearchResult {
                            keyword: trimmed.to_string(),
                            schema: None,
                            hits: Vec::new(),
                            scanned_tables: 0,
                            total_matched_rows: 0,
                            truncated: false,
                            cancelled: true,
                            errors: Vec::new(),
                        });
                    }
                    res = driver.list_schemas() => res?,
                };
                schemas.into_iter().next().unwrap_or_default()
            }
        }
    };

    let mut truncated = false;
    let mut target_tables: Vec<String> = match tables.filter(|t| !t.is_empty()) {
        Some(explicit) => explicit
            .iter()
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty())
            .collect(),
        None => {
            let list = tokio::select! {
                _ = cancel.cancelled() => {
                    return Ok(DbDataSearchResult {
                        keyword: trimmed.to_string(),
                        schema: Some(resolved_schema),
                        hits: Vec::new(),
                        scanned_tables: 0,
                        total_matched_rows: 0,
                        truncated: false,
                        cancelled: true,
                        errors: Vec::new(),
                    });
                }
                _ = &mut deadline => {
                    return Ok(DbDataSearchResult {
                        keyword: trimmed.to_string(),
                        schema: Some(resolved_schema),
                        hits: Vec::new(),
                        scanned_tables: 0,
                        total_matched_rows: 0,
                        truncated: true,
                        cancelled: false,
                        errors: Vec::new(),
                    });
                }
                res = driver.list_tables(&resolved_schema) => res?,
            };
            list.into_iter().map(|t| t.name).collect()
        }
    };

    if target_tables.len() > MAX_DATA_SEARCH_TABLES {
        target_tables.truncate(MAX_DATA_SEARCH_TABLES);
        truncated = true;
    }

    let mut hits = Vec::new();
    let mut errors = Vec::new();
    let mut scanned_tables = 0usize;
    let mut total_matched_rows = 0usize;
    let mut cancelled = false;

    for table in target_tables {
        if cancel.is_cancelled() {
            cancelled = true;
            break;
        }
        if total_matched_rows >= MAX_DATA_SEARCH_TOTAL_ROWS {
            truncated = true;
            break;
        }

        let cols_res = tokio::select! {
            _ = cancel.cancelled() => {
                cancelled = true;
                break;
            }
            _ = &mut deadline => {
                truncated = true;
                break;
            }
            res = driver.column_names(&resolved_schema, &table) => res,
        };
        let cols = match cols_res {
            Ok(c) if !c.is_empty() => c,
            Ok(_) => continue,
            Err(e) => {
                errors.push(DbSearchError {
                    schema: format!("{resolved_schema}.{table}"),
                    message: e.to_string(),
                });
                continue;
            }
        };
        // Bound column predicates per table to avoid pathological SQL statements.
        let search_cols: Vec<String> = cols.into_iter().take(64).collect();
        let remaining_budget = (MAX_DATA_SEARCH_TOTAL_ROWS - total_matched_rows) as u32;
        let effective_limit = limit.min(remaining_budget.max(1));
        let sql = build_table_search_sql(
            engine,
            Some(&resolved_schema),
            &table,
            &search_cols,
            trimmed,
            effective_limit,
        );

        scanned_tables += 1;
        let query_res = tokio::select! {
            _ = cancel.cancelled() => {
                cancelled = true;
                break;
            }
            _ = &mut deadline => {
                truncated = true;
                break;
            }
            res = driver.query(&sql, effective_limit) => res,
        };

        match query_res {
            Ok(qr) => {
                if qr.rows.is_empty() {
                    continue;
                }
                if qr.truncated || qr.rows.len() as u32 >= effective_limit {
                    // Only flag truncated if we hit the total budget; per-table limit is expected.
                    if total_matched_rows + qr.rows.len() >= MAX_DATA_SEARCH_TOTAL_ROWS {
                        truncated = true;
                    }
                }
                let col_names: Vec<String> = if qr.columns.is_empty() {
                    search_cols.clone()
                } else {
                    qr.columns.iter().map(|c| c.name.clone()).collect()
                };
                let mut matched_col_set: Vec<String> = Vec::new();
                let mut seen_cols: HashSet<usize> = HashSet::new();
                for row in &qr.rows {
                    for (idx, val) in row.iter().enumerate() {
                        if !seen_cols.contains(&idx) && value_contains_keyword(val, &needle_lower) {
                            seen_cols.insert(idx);
                            if let Some(col_name) = col_names.get(idx) {
                                matched_col_set.push(col_name.clone());
                            }
                        }
                    }
                }
                let matched_rows = qr.rows.len();
                total_matched_rows += matched_rows;
                hits.push(DbDataSearchHit {
                    schema: resolved_schema.clone(),
                    table,
                    matched_columns: matched_col_set,
                    matched_rows,
                    columns: col_names,
                    sample_rows: qr.rows.into_iter().take(MAX_SAMPLE_ROWS_PER_TABLE).collect(),
                });
            }
            Err(e) => {
                errors.push(DbSearchError {
                    schema: format!("{resolved_schema}.{table}"),
                    message: e.to_string(),
                });
            }
        }
    }

    Ok(DbDataSearchResult {
        keyword: trimmed.to_string(),
        schema: Some(resolved_schema),
        hits,
        scanned_tables,
        total_matched_rows,
        truncated,
        cancelled,
        errors,
    })
}

/// Cross-schema object & column structure search with cooperative cancellation.
pub async fn search_structure(
    driver: Arc<dyn Driver>,
    schema: Option<&str>,
    keyword: &str,
    cancel: CancellationToken,
) -> Result<DbStructureSearchResult, DbError> {
    let trimmed = keyword.trim();
    if trimmed.is_empty() {
        return Ok(DbStructureSearchResult {
            keyword: String::new(),
            items: Vec::new(),
            truncated: false,
            cancelled: false,
            errors: Vec::new(),
        });
    }
    if trimmed.len() > 512 {
        return Err(DbError::QueryFailed("Search keyword is too long".into()));
    }
    if cancel.is_cancelled() {
        return Ok(DbStructureSearchResult {
            keyword: trimmed.to_string(),
            items: Vec::new(),
            truncated: false,
            cancelled: true,
            errors: Vec::new(),
        });
    }

    let needle = trimmed.to_lowercase();
    let deadline = tokio::time::sleep(Duration::from_secs(SEARCH_TIMEOUT_SECS));
    tokio::pin!(deadline);

    let schemas = match schema.map(str::trim).filter(|s| !s.is_empty()) {
        Some(s) => vec![s.to_string()],
        None => tokio::select! {
            _ = cancel.cancelled() => {
                return Ok(DbStructureSearchResult {
                    keyword: trimmed.to_string(),
                    items: Vec::new(),
                    truncated: false,
                    cancelled: true,
                    errors: Vec::new(),
                });
            }
            _ = &mut deadline => {
                return Ok(DbStructureSearchResult {
                    keyword: trimmed.to_string(),
                    items: Vec::new(),
                    truncated: true,
                    cancelled: false,
                    errors: Vec::new(),
                });
            }
            res = driver.list_schemas() => res?,
        },
    };

    let mut items: Vec<DbStructureSearchHit> = Vec::new();
    let mut errors: Vec<DbSearchError> = Vec::new();
    let mut truncated = false;
    let mut cancelled = false;

    for ns in schemas {
        if cancel.is_cancelled() {
            cancelled = true;
            break;
        }
        if items.len() >= MAX_STRUCTURE_HITS {
            truncated = true;
            break;
        }

        // 1. Tables, views, and functions in namespace
        let ns_res = tokio::select! {
            _ = cancel.cancelled() => {
                cancelled = true;
                break;
            }
            _ = &mut deadline => {
                truncated = true;
                break;
            }
            res = crate::db::metadata::namespace(driver.as_ref(), &ns) => res,
        };
        match ns_res {
            Ok(ns_objs) => {
                if let Some(err_msg) = ns_objs.functions_error {
                    errors.push(DbSearchError {
                        schema: ns.clone(),
                        message: err_msg,
                    });
                }
                for tbl in ns_objs.tables {
                    if tbl.name.to_lowercase().contains(&needle) {
                        if items.len() >= MAX_STRUCTURE_HITS {
                            truncated = true;
                            break;
                        }
                        items.push(DbStructureSearchHit {
                            schema: ns.clone(),
                            object_name: tbl.name,
                            object_kind: tbl.kind,
                            column_name: None,
                            data_type: None,
                            detail: tbl.rows_estimate.map(|r| format!("{r} rows")),
                        });
                    }
                }
                for func in ns_objs.functions {
                    if func.to_lowercase().contains(&needle) {
                        if items.len() >= MAX_STRUCTURE_HITS {
                            truncated = true;
                            break;
                        }
                        items.push(DbStructureSearchHit {
                            schema: ns.clone(),
                            object_name: func,
                            object_kind: "function".into(),
                            column_name: None,
                            data_type: None,
                            detail: None,
                        });
                    }
                }
            }
            Err(e) => {
                errors.push(DbSearchError {
                    schema: ns.clone(),
                    message: e.to_string(),
                });
                continue;
            }
        }

        if cancel.is_cancelled() {
            cancelled = true;
            break;
        }
        if items.len() >= MAX_STRUCTURE_HITS {
            truncated = true;
            break;
        }

        // 2. Columns across tables in namespace
        let col_res = tokio::select! {
            _ = cancel.cancelled() => {
                cancelled = true;
                break;
            }
            _ = &mut deadline => {
                truncated = true;
                break;
            }
            res = crate::db::metadata::columns(driver.as_ref(), &ns) => res,
        };
        match col_res {
            Ok(col_cat) => {
                if col_cat.truncated {
                    truncated = true;
                }
                for e in col_cat.errors {
                    errors.push(DbSearchError {
                        schema: e.schema,
                        message: e.message,
                    });
                }
                for (table_name, cols) in col_cat.tables {
                    for col_name in cols {
                        if col_name.to_lowercase().contains(&needle) {
                            if items.len() >= MAX_STRUCTURE_HITS {
                                truncated = true;
                                break;
                            }
                            items.push(DbStructureSearchHit {
                                schema: ns.clone(),
                                object_name: table_name.clone(),
                                object_kind: "column".into(),
                                column_name: Some(col_name),
                                data_type: None,
                                detail: Some(format!("{ns}.{table_name}")),
                            });
                        }
                    }
                    if truncated {
                        break;
                    }
                }
            }
            Err(e) => {
                errors.push(DbSearchError {
                    schema: ns,
                    message: e.to_string(),
                });
            }
        }
    }

    items.sort_by(|a, b| {
        (&a.schema, &a.object_kind, &a.object_name, &a.column_name).cmp(&(
            &b.schema,
            &b.object_kind,
            &b.object_name,
            &b.column_name,
        ))
    });

    Ok(DbStructureSearchResult {
        keyword: trimmed.to_string(),
        items,
        truncated,
        cancelled,
        errors,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::driver::{connect, ConnectArgs};
    use crate::db::DatabaseType;

    async fn sqlite_fixture() -> Arc<dyn Driver> {
        let drv = connect(&ConnectArgs {
            db_type: DatabaseType::Sqlite,
            host: ":memory:".into(),
            ..Default::default()
        })
        .await
        .unwrap();
        drv.query(
            "CREATE TABLE orders (id INTEGER PRIMARY KEY, note TEXT, region TEXT)",
            0,
        )
        .await
        .unwrap();
        drv.query(
            "CREATE TABLE audit_logs (id INTEGER PRIMARY KEY, detail TEXT)",
            0,
        )
        .await
        .unwrap();
        drv.query(
            "INSERT INTO orders (id, note, region) VALUES (1, 'VIP20 discount', 'us'), (2, 'normal 100%', 'eu'), (3, 'VIP20 priority', 'cn')",
            0,
        )
        .await
        .unwrap();
        drv.query(
            "INSERT INTO audit_logs (id, detail) VALUES (1, 'applied VIP20 voucher')",
            0,
        )
        .await
        .unwrap();
        Arc::from(drv)
    }

    #[tokio::test]
    async fn search_data_finds_hits_respects_budget_and_cancellation() {
        let drv = sqlite_fixture().await;
        let res = search_data(
            drv.clone(),
            Some("main"),
            "VIP20",
            None,
            1,
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert!(!res.cancelled);
        assert_eq!(res.hits.len(), 2);
        let orders_hit = res.hits.iter().find(|h| h.table == "orders").unwrap();
        assert_eq!(orders_hit.matched_rows, 1, "limit_per_table=1 must cap rows");
        assert!(orders_hit.matched_columns.contains(&"note".to_string()));

        // Literal `%` wildcard must not match unrelated rows.
        let pct = search_data(
            drv.clone(),
            Some("main"),
            "100%",
            Some(&["orders".to_string()]),
            10,
            CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(pct.hits.len(), 1);
        assert_eq!(pct.hits[0].matched_rows, 1);

        let cancel = CancellationToken::new();
        cancel.cancel();
        let cancelled = search_data(drv, Some("main"), "VIP20", None, 20, cancel)
            .await
            .unwrap();
        assert!(cancelled.cancelled);
        assert!(cancelled.hits.is_empty());
    }

    #[tokio::test]
    async fn search_structure_finds_tables_and_columns() {
        let drv = sqlite_fixture().await;
        let res = search_structure(drv.clone(), Some("main"), "region", CancellationToken::new())
            .await
            .unwrap();
        assert!(!res.cancelled);
        assert!(res
            .items
            .iter()
            .any(|it| it.object_name == "orders" && it.column_name.as_deref() == Some("region")));

        let tbl_res = search_structure(drv, None, "audit", CancellationToken::new())
            .await
            .unwrap();
        assert!(tbl_res
            .items
            .iter()
            .any(|it| it.object_name == "audit_logs" && it.object_kind == "table"));
    }
}
