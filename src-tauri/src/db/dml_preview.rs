//! Read-only DML change preview (`UPDATE` / `DELETE` -> bounded `SELECT`) and
//! dialect-safe `SELECT *` wildcard expansion (`WU-07`).
//!
//! Safety invariants:
//! 1. Only single-statement, single-table `UPDATE` and `DELETE` are rewritten.
//! 2. Complex statements (`WITH` CTEs, multi-table `JOIN` / `USING` / comma-separated tables,
//!    `UPDATE ... FROM ...`, `INSERT`, `MERGE`, DDL, multi-statements, unclosed tokens)
//!    are explicitly rejected — NEVER executed.
//! 3. Both generated SQL strings (`count_sql` and `preview_sql`) are double-checked with
//!    `crate::db::sql::risk::is_read_only_single_statement` before any driver invocation.

use serde::{Deserialize, Serialize};

use crate::db::driver::Driver;
use crate::db::result::QueryResult;
use crate::db::sql::identifiers::quote_ident;
use crate::db::sql::risk::is_read_only_single_statement;
use crate::db::sql::splitter::SqlStatementSplitter;
use crate::db::sql::types::{SqlDialect, SqlParsingOptions};
use crate::db::{DatabaseType, DbError};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DmlPreviewPlan {
    pub operation: String,
    pub target_table: String,
    pub preview_sql: String,
    pub count_sql: String,
    pub where_clause: Option<String>,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DmlChangePreviewResult {
    pub operation: String,
    pub target_table: String,
    pub preview_sql: String,
    pub estimated_rows: u64,
    pub sample: QueryResult,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExpandWildcardResult {
    pub schema: Option<String>,
    pub table: String,
    pub columns: Vec<String>,
    pub column_list_sql: String,
}

#[derive(Debug, Clone)]
struct TopToken {
    raw: String,
    upper: String,
    start: usize,
    is_ident_or_word: bool,
}

/// Tokenize top-level SQL tokens (depth == 0 outside parentheses, strings, and comments).
/// Any nested parenthesized group `( ... )` is skipped as a single balanced region while
/// still keeping byte offsets exact so we can slice raw `WHERE` expressions verbatim.
fn tokenize_top_level(sql: &str) -> Result<Vec<TopToken>, DbError> {
    let bytes = sql.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut depth = 0usize;
    let mut tokens = Vec::new();

    while i < len {
        let b = bytes[i];
        let next = bytes.get(i + 1).copied();

        // Whitespace
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }

        // Line comment -- ...
        if b == b'-' && next == Some(b'-') {
            i += 2;
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }

        // Block comment /* ... */
        if b == b'/' && next == Some(b'*') {
            if bytes.get(i + 2) == Some(&b'!') {
                return Err(DbError::QueryFailed(
                    "Executable SQL comments cannot be safely rewritten for DML preview".into(),
                ));
            }
            i += 2;
            let mut cdepth = 1usize;
            while i < len && cdepth > 0 {
                if bytes[i] == b'/' && bytes.get(i + 1) == Some(&b'*') {
                    cdepth += 1;
                    i += 2;
                } else if bytes[i] == b'*' && bytes.get(i + 1) == Some(&b'/') {
                    cdepth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            if cdepth > 0 {
                return Err(DbError::QueryFailed("Unclosed block comment in SQL".into()));
            }
            continue;
        }

        // Single-quoted string
        if b == b'\'' {
            let start = i;
            let backslash = i > 0 && matches!(bytes[i - 1], b'e' | b'E');
            i += 1;
            let mut closed = false;
            while i < len {
                if backslash && bytes[i] == b'\\' && i + 1 < len {
                    i += 2;
                    continue;
                }
                if bytes[i] == b'\'' {
                    if bytes.get(i + 1) == Some(&b'\'') {
                        i += 2;
                        continue;
                    }
                    i += 1;
                    closed = true;
                    break;
                }
                i += 1;
            }
            if !closed {
                return Err(DbError::QueryFailed("Unclosed string literal in SQL".into()));
            }
            if depth == 0 {
                let raw = sql[start..i].to_string();
                tokens.push(TopToken {
                    upper: raw.to_ascii_uppercase(),
                    raw,
                    start,
                    is_ident_or_word: false,
                });
            }
            continue;
        }

        // Quoted identifier: "...", `...`, [...]
        if matches!(b, b'"' | b'`' | b'[') {
            let start = i;
            let close = if b == b'[' { b']' } else { b };
            i += 1;
            let mut closed = false;
            while i < len {
                if bytes[i] == close {
                    if close != b']' && bytes.get(i + 1) == Some(&close) {
                        i += 2;
                        continue;
                    }
                    i += 1;
                    closed = true;
                    break;
                }
                i += 1;
            }
            if !closed {
                return Err(DbError::QueryFailed("Unclosed quoted identifier in SQL".into()));
            }
            if depth == 0 {
                let raw = sql[start..i].to_string();
                tokens.push(TopToken {
                    upper: raw.to_ascii_uppercase(),
                    raw,
                    start,
                    is_ident_or_word: true,
                });
            }
            continue;
        }

        // Dollar-quoted string
        if b == b'$' {
            if let Some(tag_len) = match_dollar_tag(&sql[i..]) {
                let tag = &sql[i..i + tag_len];
                let after = i + tag_len;
                if let Some(rel_end) = sql[after..].find(tag) {
                    let end = after + rel_end + tag_len;
                    if depth == 0 {
                        let raw = sql[i..end].to_string();
                        tokens.push(TopToken {
                            upper: raw.to_ascii_uppercase(),
                            raw,
                            start: i,
                            is_ident_or_word: false,
                        });
                    }
                    i = end;
                    continue;
                } else {
                    return Err(DbError::QueryFailed("Unclosed dollar-quoted literal in SQL".into()));
                }
            }
        }

        // Parentheses
        if b == b'(' {
            if depth == 0 {
                tokens.push(TopToken {
                    raw: "(".into(),
                    upper: "(".into(),
                    start: i,
                    is_ident_or_word: false,
                });
            }
            depth += 1;
            i += 1;
            continue;
        }
        if b == b')' {
            if depth == 0 {
                return Err(DbError::QueryFailed("Unexpected closing parenthesis in SQL".into()));
            }
            depth -= 1;
            if depth == 0 {
                tokens.push(TopToken {
                    raw: ")".into(),
                    upper: ")".into(),
                    start: i,
                    is_ident_or_word: false,
                });
            }
            i += 1;
            continue;
        }

        if depth > 0 {
            i += 1;
            continue;
        }

        // Word / unquoted identifier (supports ASCII + UTF-8 identifiers)
        if b.is_ascii_alphabetic() || b == b'_' || b >= 0x80 {
            let start = i;
            while i < len {
                let ch = bytes[i];
                if ch.is_ascii_alphanumeric() || ch == b'_' || ch == b'$' || ch >= 0x80 {
                    i += 1;
                } else {
                    break;
                }
            }
            let raw = sql[start..i].to_string();
            tokens.push(TopToken {
                upper: raw.to_ascii_uppercase(),
                raw,
                start,
                is_ident_or_word: true,
            });
            continue;
        }

        // Single punctuation / operator token at top level
        let ch_len = sql[i..].chars().next().map(|c| c.len_utf8()).unwrap_or(1);
        let raw = sql[i..i + ch_len].to_string();
        tokens.push(TopToken {
            upper: raw.to_ascii_uppercase(),
            raw,
            start: i,
            is_ident_or_word: false,
        });
        i += ch_len;
    }

    if depth != 0 {
        return Err(DbError::QueryFailed("Unclosed parenthesis in SQL".into()));
    }

    Ok(tokens)
}

fn match_dollar_tag(s: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    if bytes.first() != Some(&b'$') {
        return None;
    }
    if bytes.get(1) == Some(&b'$') {
        return Some(2);
    }
    let second = *bytes.get(1)?;
    if !(second.is_ascii_alphabetic() || second == b'_') {
        return None;
    }
    let mut i = 2;
    while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
        i += 1;
    }
    if bytes.get(i) == Some(&b'$') {
        Some(i + 1)
    } else {
        None
    }
}

/// Parse a dotted table name (`table`, `schema.table`, `catalog.schema.table`) starting at `idx`.
/// Returns `(target_table_text, next_idx)`.
fn parse_table_name(tokens: &[TopToken], start: usize) -> Result<(String, usize), DbError> {
    let first = tokens
        .get(start)
        .filter(|t| t.is_ident_or_word)
        .ok_or_else(|| DbError::QueryFailed("Expected target table name".into()))?;
    let mut out = first.raw.clone();
    let mut idx = start + 1;
    let mut parts = 1usize;
    while tokens.get(idx).map(|t| t.raw.as_str()) == Some(".") {
        let next = tokens
            .get(idx + 1)
            .filter(|t| t.is_ident_or_word)
            .ok_or_else(|| DbError::QueryFailed("Incomplete qualified table name".into()))?;
        parts += 1;
        if parts > 3 {
            return Err(DbError::QueryFailed("Unsupported table qualifier depth".into()));
        }
        out.push('.');
        out.push_str(&next.raw);
        idx += 2;
    }
    Ok((out, idx))
}

fn is_join_or_multi_table_kw(upper: &str) -> bool {
    matches!(
        upper,
        "JOIN" | "INNER" | "LEFT" | "RIGHT" | "FULL" | "CROSS" | "NATURAL" | "OUTER" | "USING"
    )
}

fn is_alias_stop_kw(upper: &str) -> bool {
    matches!(
        upper,
        "SET" | "WHERE" | "ORDER" | "LIMIT" | "RETURNING" | "OFFSET" | "FETCH" | "FROM" | "USING"
    ) || is_join_or_multi_table_kw(upper)
}

/// Parse optional `[AS] <alias>` immediately after a table name.
fn parse_optional_alias(tokens: &[TopToken], start: usize) -> Result<(Option<String>, usize), DbError> {
    let Some(tok) = tokens.get(start) else {
        return Ok((None, start));
    };
    if tok.raw == "," {
        return Err(DbError::QueryFailed(
            "Multi-table DML statements cannot be safely rewritten for preview".into(),
        ));
    }
    if tok.upper == "AS" {
        let alias = tokens
            .get(start + 1)
            .filter(|t| t.is_ident_or_word && !is_alias_stop_kw(&t.upper))
            .ok_or_else(|| DbError::QueryFailed("Expected table alias after AS".into()))?;
        return Ok((Some(alias.raw.clone()), start + 2));
    }
    if tok.is_ident_or_word && !is_alias_stop_kw(&tok.upper) {
        return Ok((Some(tok.raw.clone()), start + 1));
    }
    Ok((None, start))
}

fn slice_where_clause(sql: &str, tokens: &[TopToken], where_idx: usize) -> Result<String, DbError> {
    let expr_start = tokens
        .get(where_idx + 1)
        .map(|t| t.start)
        .ok_or_else(|| DbError::QueryFailed("Empty WHERE clause".into()))?;

    let mut expr_end = sql.trim_end().trim_end_matches(';').len();
    for j in (where_idx + 1)..tokens.len() {
        let u = tokens[j].upper.as_str();
        if u == "ORDER" && tokens.get(j + 1).map(|t| t.upper.as_str()) == Some("BY") {
            expr_end = tokens[j].start;
            break;
        }
        if matches!(u, "LIMIT" | "RETURNING" | "OFFSET" | "FETCH") {
            expr_end = tokens[j].start;
            break;
        }
        if tokens[j].raw == ";" {
            expr_end = tokens[j].start;
            break;
        }
    }

    let trimmed = sql[expr_start..expr_end].trim();
    if trimmed.is_empty() {
        return Err(DbError::QueryFailed("Empty WHERE clause".into()));
    }
    Ok(trimmed.to_string())
}

fn build_bounded_select(db: DatabaseType, table_ref: &str, where_clause: Option<&str>, max_rows: u32) -> (String, String) {
    let limit = max_rows.clamp(1, 500);
    let where_part = match where_clause {
        Some(w) => format!(" WHERE {w}"),
        None => String::new(),
    };
    let count_sql = format!("SELECT COUNT(*) AS affected_rows FROM {table_ref}{where_part}");
    let preview_sql = match db {
        DatabaseType::Sqlserver => {
            format!("SELECT TOP ({limit}) * FROM {table_ref}{where_part}")
        }
        _ => {
            format!("SELECT * FROM {table_ref}{where_part} LIMIT {limit}")
        }
    };
    (count_sql, preview_sql)
}

/// Safely rewrite a single-table `UPDATE` or `DELETE` into an equivalent read-only
/// `SELECT` + `SELECT COUNT(*)` preview plan. Explicitly rejects complex / multi-table / CTE /
/// non-DML statements and double-verifies the generated SQL is strictly read-only.
pub fn rewrite_dml_to_preview_select(
    db: DatabaseType,
    sql: &str,
    max_rows: u32,
) -> Result<DmlPreviewPlan, DbError> {
    if matches!(
        db,
        DatabaseType::Redis | DatabaseType::Mongodb | DatabaseType::Elasticsearch
    ) {
        return Err(DbError::Unsupported(
            "DML change preview requires a SQL engine".into(),
        ));
    }

    let dialect = SqlDialect::from_database_type(db, None);
    let options = SqlParsingOptions::for_dialect(dialect);
    let mut splitter = SqlStatementSplitter::with_options(options);
    let mut stmts = splitter.push_chunk(sql);
    let (tail, unclosed) = splitter.finish_with_status();
    stmts.extend(tail);

    if unclosed {
        return Err(DbError::QueryFailed(
            "SQL contains an unclosed string, identifier, or comment".into(),
        ));
    }
    if stmts.len() != 1 {
        return Err(DbError::QueryFailed(
            "DML change preview supports exactly one single-table UPDATE or DELETE statement".into(),
        ));
    }

    let stmt = stmts[0].trim().trim_end_matches(';').trim();
    let tokens = tokenize_top_level(stmt)?;
    if tokens.is_empty() {
        return Err(DbError::QueryFailed("No SQL statement to preview".into()));
    }

    let head = tokens[0].upper.as_str();
    if head == "WITH" {
        return Err(DbError::QueryFailed(
            "CTE-prefixed UPDATE/DELETE statements cannot be safely rewritten for preview".into(),
        ));
    }

    let (operation, target_table, alias, where_clause) = match head {
        "DELETE" => {
            let mut idx = 1usize;
            if tokens.get(idx).map(|t| t.upper.as_str()) == Some("LOW_PRIORITY") {
                idx += 1;
            }
            if tokens.get(idx).map(|t| t.upper.as_str()) == Some("QUICK") {
                idx += 1;
            }
            if tokens.get(idx).map(|t| t.upper.as_str()) == Some("IGNORE") {
                idx += 1;
            }
            // Reject multi-table syntax like `DELETE t1 FROM t1 JOIN t2 ...`
            if tokens.get(idx).map(|t| t.upper.as_str()) != Some("FROM") {
                return Err(DbError::QueryFailed(
                    "Only single-table `DELETE FROM <table>` statements are supported for preview".into(),
                ));
            }
            idx += 1;
            if tokens.get(idx).map(|t| t.upper.as_str()) == Some("ONLY") {
                idx += 1;
            }
            let (table_name, after_table) = parse_table_name(&tokens, idx)?;
            let (alias, after_alias) = parse_optional_alias(&tokens, after_table)?;

            // Reject USING / JOIN / comma multi-table delete
            let mut where_idx = None;
            for j in after_alias..tokens.len() {
                let u = tokens[j].upper.as_str();
                if u == "WHERE" {
                    where_idx = Some(j);
                    break;
                }
                if tokens[j].raw == "," || is_join_or_multi_table_kw(u) {
                    return Err(DbError::QueryFailed(
                        "Multi-table DELETE (JOIN/USING) cannot be safely rewritten for preview".into(),
                    ));
                }
                if matches!(u, "ORDER" | "LIMIT" | "RETURNING") {
                    break;
                }
                // Any unexpected extra token before WHERE/ORDER/LIMIT
                return Err(DbError::QueryFailed(format!(
                    "Unsupported clause `{}` in DELETE preview",
                    tokens[j].raw
                )));
            }
            let where_clause = match where_idx {
                Some(wi) => Some(slice_where_clause(stmt, &tokens, wi)?),
                None => None,
            };
            ("DELETE".to_string(), table_name, alias, where_clause)
        }
        "UPDATE" => {
            let mut idx = 1usize;
            if matches!(
                tokens.get(idx).map(|t| t.upper.as_str()),
                Some("ONLY" | "LOW_PRIORITY" | "IGNORE")
            ) {
                idx += 1;
            }
            // Reject SQLite `UPDATE OR REPLACE ...`? Actually single-table OR ABORT/ROLLBACK/IGNORE/FAIL/REPLACE is still single table
            if tokens.get(idx).map(|t| t.upper.as_str()) == Some("OR") {
                idx += 2;
            }
            let (table_name, after_table) = parse_table_name(&tokens, idx)?;
            let (alias, after_alias) = parse_optional_alias(&tokens, after_table)?;

            if tokens.get(after_alias).map(|t| t.upper.as_str()) != Some("SET") {
                return Err(DbError::QueryFailed(
                    "Only single-table `UPDATE <table> SET ...` statements are supported for preview".into(),
                ));
            }

            // Scan after SET at top-level: reject `FROM` / `JOIN` (multi-table update), locate `WHERE`
            let mut where_idx = None;
            for j in (after_alias + 1)..tokens.len() {
                let u = tokens[j].upper.as_str();
                if u == "WHERE" {
                    where_idx = Some(j);
                    break;
                }
                if u == "FROM" || is_join_or_multi_table_kw(u) {
                    return Err(DbError::QueryFailed(
                        "Multi-table UPDATE (FROM/JOIN) cannot be safely rewritten for preview".into(),
                    ));
                }
                if matches!(u, "ORDER" | "LIMIT" | "RETURNING") {
                    break;
                }
            }
            let where_clause = match where_idx {
                Some(wi) => Some(slice_where_clause(stmt, &tokens, wi)?),
                None => None,
            };
            ("UPDATE".to_string(), table_name, alias, where_clause)
        }
        _ => {
            return Err(DbError::QueryFailed(
                "Only single-table UPDATE or DELETE statements are supported for change preview".into(),
            ));
        }
    };

    let table_ref = match alias {
        Some(ref a) => format!("{target_table} {a}"),
        None => target_table.clone(),
    };

    let mut warnings = Vec::new();
    if where_clause.is_none() {
        warnings.push("No WHERE clause — every row in the target table will be affected".into());
    }

    let (count_sql, preview_sql) =
        build_bounded_select(db, &table_ref, where_clause.as_deref(), max_rows);

    // Fail-closed safety double-check: rewritten SQL MUST be strictly single-statement read-only!
    if !is_read_only_single_statement(db, &count_sql)
        || !is_read_only_single_statement(db, &preview_sql)
    {
        return Err(DbError::QueryFailed(
            "Rewritten preview SQL failed read-only safety validation".into(),
        ));
    }

    Ok(DmlPreviewPlan {
        operation,
        target_table,
        preview_sql,
        count_sql,
        where_clause,
        warnings,
    })
}

/// Format an explicit, dialect-safely escaped column list for `SELECT *` expansion.
pub fn format_expanded_columns(
    db: DatabaseType,
    columns: &[String],
    table_alias: Option<&str>,
) -> String {
    let prefix = table_alias
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|a| format!("{}.", quote_ident(db, a)))
        .unwrap_or_default();
    columns
        .iter()
        .map(|c| format!("{prefix}{}", quote_ident(db, c)))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Execute read-only DML change preview against `drv` without ever issuing a write.
pub async fn preview_dml_changes_core(
    drv: &dyn Driver,
    sql: &str,
    namespace: Option<&str>,
    max_rows: u32,
) -> Result<DmlChangePreviewResult, DbError> {
    let plan = rewrite_dml_to_preview_select(drv.db_type(), sql, max_rows)?;
    let cancel = tokio_util::sync::CancellationToken::new();

    let count_res = drv
        .query_cancellable(&plan.count_sql, 1, namespace, cancel.clone())
        .await?;
    let estimated_rows = count_res
        .rows
        .first()
        .and_then(|r| r.first())
        .and_then(|v| {
            v.as_u64()
                .or_else(|| v.as_i64().and_then(|n| u64::try_from(n).ok()))
                .or_else(|| v.as_str().and_then(|s| s.parse::<u64>().ok()))
        })
        .unwrap_or(0);

    let sample = drv
        .query_cancellable(&plan.preview_sql, max_rows.clamp(1, 500), namespace, cancel)
        .await?;

    Ok(DmlChangePreviewResult {
        operation: plan.operation,
        target_table: plan.target_table,
        preview_sql: plan.preview_sql,
        estimated_rows,
        sample,
        warnings: plan.warnings,
    })
}

/// Introspect `schema.table` columns and format a dialect-safe explicit column list.
pub async fn expand_wildcard_core(
    drv: &dyn Driver,
    schema: Option<&str>,
    table: &str,
    table_alias: Option<&str>,
) -> Result<ExpandWildcardResult, DbError> {
    let clean_table = table.trim();
    if clean_table.is_empty() {
        return Err(DbError::QueryFailed("Table name is required to expand SELECT *".into()));
    }
    let clean_schema = schema.map(str::trim).filter(|s| !s.is_empty());
    let resolved_schema = match clean_schema {
        Some(s) => Some(s.to_string()),
        None => drv.default_namespace().await.ok().flatten(),
    };
    let structure = drv
        .table_structure(resolved_schema.as_deref().unwrap_or(""), clean_table)
        .await?;
    let columns: Vec<String> = structure.columns.into_iter().map(|c| c.name).collect();
    if columns.is_empty() {
        return Err(DbError::QueryFailed(format!(
            "No columns found for table `{clean_table}`"
        )));
    }
    let column_list_sql = format_expanded_columns(drv.db_type(), &columns, table_alias);
    Ok(ExpandWildcardResult {
        schema: resolved_schema,
        table: clean_table.to_string(),
        columns,
        column_list_sql,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::driver::ConnectArgs;
    use crate::db::drivers::sqlite::SqliteDriver;

    #[test]
    fn rewrites_single_table_update_and_delete_to_readonly_select() {
        let up = rewrite_dml_to_preview_select(
            DatabaseType::Postgres,
            "UPDATE public.orders o SET status = 'archived', amount = 0 WHERE o.amount >= 250 AND o.region = 'cn-east';",
            100,
        )
        .expect("single-table UPDATE should rewrite");
        assert_eq!(up.operation, "UPDATE");
        assert_eq!(up.target_table, "public.orders");
        assert!(up.warnings.is_empty());
        assert!(up.preview_sql.to_ascii_uppercase().starts_with("SELECT * FROM PUBLIC.ORDERS O WHERE"));
        assert!(up.preview_sql.contains("LIMIT 100"));
        assert!(is_read_only_single_statement(DatabaseType::Postgres, &up.preview_sql));
        assert!(is_read_only_single_statement(DatabaseType::Postgres, &up.count_sql));

        let del = rewrite_dml_to_preview_select(
            DatabaseType::Mysql,
            "DELETE FROM `orders` WHERE `status` = 'cancelled'",
            50,
        )
        .expect("single-table DELETE should rewrite");
        assert_eq!(del.operation, "DELETE");
        assert_eq!(del.target_table, "`orders`");
        assert!(del.preview_sql.contains("LIMIT 50"));

        let mssql = rewrite_dml_to_preview_select(
            DatabaseType::Sqlserver,
            "DELETE FROM [dbo].[orders] WHERE [id] > 10",
            25,
        )
        .expect("SQL Server DELETE should rewrite");
        assert!(mssql.preview_sql.to_ascii_uppercase().starts_with("SELECT TOP (25) * FROM"));
    }

    #[test]
    fn warns_when_where_clause_is_missing() {
        let plan = rewrite_dml_to_preview_select(
            DatabaseType::Sqlite,
            "DELETE FROM temp_logs",
            100,
        )
        .expect("DELETE without WHERE rewrites with warning");
        assert!(plan.where_clause.is_none());
        assert!(!plan.warnings.is_empty());
    }

    #[test]
    fn rejects_cte_multitable_join_using_multistatement_and_non_dml() {
        let rejected_cases = [
            "WITH cte AS (SELECT id FROM orders) UPDATE orders SET status = 'x' WHERE id IN (SELECT id FROM cte)",
            "UPDATE orders o JOIN customers c ON c.id = o.customer_id SET o.status = 'x'",
            "UPDATE orders SET status = 'x' FROM customers c WHERE c.id = orders.customer_id",
            "UPDATE a, b SET a.x = 1 WHERE a.id = b.id",
            "DELETE FROM orders USING customers WHERE orders.customer_id = customers.id",
            "DELETE o FROM orders o JOIN customers c ON o.customer_id = c.id",
            "DELETE FROM a, b WHERE a.id = b.id",
            "UPDATE orders SET status = 'x' WHERE id = 1; DROP TABLE orders;",
            "INSERT INTO orders(id) VALUES (1)",
            "SELECT * FROM orders",
            "DROP TABLE orders",
        ];
        for sql in rejected_cases {
            assert!(
                rewrite_dml_to_preview_select(DatabaseType::Postgres, sql, 50).is_err(),
                "expected rejection for: {sql}"
            );
        }
    }

    #[test]
    fn expands_wildcard_columns_with_dialect_escaping() {
        let cols = vec!["id".into(), "order date".into(), "select".into()];
        assert_eq!(
            format_expanded_columns(DatabaseType::Postgres, &cols, None),
            r#""id", "order date", "select""#
        );
        assert_eq!(
            format_expanded_columns(DatabaseType::Mysql, &cols, Some("o")),
            "`o`.`id`, `o`.`order date`, `o`.`select`"
        );
        assert_eq!(
            format_expanded_columns(DatabaseType::Sqlserver, &cols, None),
            "[id], [order date], [select]"
        );
    }

    #[tokio::test]
    async fn preview_dml_changes_on_sqlite_has_zero_side_effects() {
        let drv = SqliteDriver::connect(&ConnectArgs {
            db_type: DatabaseType::Sqlite,
            host: ":memory:".into(),
            ..Default::default()
        })
        .await
        .unwrap();
        drv.query("CREATE TABLE items(id INTEGER PRIMARY KEY, name TEXT, active INTEGER)", 0)
            .await
            .unwrap();
        drv.query("INSERT INTO items VALUES (1,'a',1),(2,'b',1),(3,'c',0)", 0)
            .await
            .unwrap();

        let preview = preview_dml_changes_core(
            &drv,
            "DELETE FROM items WHERE active = 1",
            None,
            10,
        )
        .await
        .expect("preview should succeed");
        assert_eq!(preview.operation, "DELETE");
        assert_eq!(preview.estimated_rows, 2);
        assert_eq!(preview.sample.rows.len(), 2);

        // Verify zero mutation occurred!
        let check = drv.query("SELECT COUNT(*) FROM items", 10).await.unwrap();
        assert_eq!(check.rows[0][0], serde_json::json!(3));

        // Verify wildcard expansion on real SQLite table
        let expanded = expand_wildcard_core(&drv, Some("main"), "items", None)
            .await
            .expect("expand wildcard should succeed");
        assert_eq!(expanded.columns, vec!["id", "name", "active"]);
        assert_eq!(expanded.column_list_sql, r#""id", "name", "active""#);
    }
}
