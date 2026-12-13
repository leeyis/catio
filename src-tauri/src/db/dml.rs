use std::collections::{BTreeMap, HashSet};
use crate::db::{DatabaseType, DbError};
use crate::db::dialect::{
    qualified_table_for_profile, quote_ident_for_profile, quote_literal,
};
use crate::db::driver::EditRequest;
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub struct CellEdit {
    pub column: String,
    pub new_value: Value,
}

/// Backward-compatible ANSI/PostgreSQL literal helper. Engine-aware callers must
/// use value_to_sql_for so SQL Server booleans/Unicode and MySQL escapes round-trip.
pub fn value_to_sql(v: &Value) -> String { value_to_sql_for(DatabaseType::Postgres, v) }

pub fn value_to_sql_for(db: DatabaseType, value: &Value) -> String {
    match value {
        Value::Null => "NULL".into(),
        Value::Bool(b) if db == DatabaseType::Sqlserver => if *b { "1" } else { "0" }.into(),
        Value::Bool(b) => if *b { "TRUE" } else { "FALSE" }.into(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => string_literal(db, s),
        other => string_literal(db, &other.to_string()),
    }
}

fn string_literal(db: DatabaseType, s: &str) -> String {
    match db {
        DatabaseType::Mysql if s.contains(['\\', '\0']) => {
            // Hex text is independent of NO_BACKSLASH_ESCAPES and cannot terminate the
            // literal. Preserve readable SQL for ordinary strings without backslashes.
            let hex: String = s.as_bytes().iter().map(|b| format!("{b:02x}")).collect();
            format!("CONVERT(X'{hex}' USING utf8mb4)")
        }
        DatabaseType::Postgres if s.contains('\\') => format!("E{}", quote_literal(&s.replace('\\', "\\\\"))),
        DatabaseType::Clickhouse if s.contains(['\\', '\0']) => {
            let hex: String = s.as_bytes().iter().map(|b| format!("{b:02x}")).collect();
            format!("unhex('{hex}')")
        }
        DatabaseType::Sqlserver => format!("N{}", quote_literal(s)),
        _ => quote_literal(s),
    }
}

fn predicate_for_profile(
    db: DatabaseType,
    driver_profile: Option<&str>,
    key: &[(String, Value)],
) -> String {
    key.iter().map(|(column, value)| {
        let col = quote_ident_for_profile(db, driver_profile, column);
        if value.is_null() { format!("{col} IS NULL") }
        else { format!("{col} = {}", value_to_sql_for(db, value)) }
    }).collect::<Vec<_>>().join(" AND ")
}

pub fn build_update(db: DatabaseType, schema: Option<&str>, table: &str,
    pk: &[(String, Value)], edits: &[CellEdit]) -> String {
    build_update_for_profile(db, None, true, schema, table, pk, edits)
}

pub fn build_update_for_profile(
    db: DatabaseType,
    driver_profile: Option<&str>,
    has_schemas: bool,
    schema: Option<&str>,
    table: &str,
    pk: &[(String, Value)],
    edits: &[CellEdit],
) -> String {
    let table = qualified_table_for_profile(db, driver_profile, has_schemas, schema, table);
    let set = edits.iter().map(|e| {
        format!(
            "{} = {}",
            quote_ident_for_profile(db, driver_profile, &e.column),
            value_to_sql_for(db, &e.new_value)
        )
    }).collect::<Vec<_>>().join(", ");
    format!("UPDATE {table} SET {set} WHERE {}", predicate_for_profile(db, driver_profile, pk))
}

pub fn build_delete(db: DatabaseType, schema: Option<&str>, table: &str, pk: &[(String, Value)]) -> String {
    build_delete_for_profile(db, None, true, schema, table, pk)
}

pub fn build_delete_for_profile(
    db: DatabaseType,
    driver_profile: Option<&str>,
    has_schemas: bool,
    schema: Option<&str>,
    table: &str,
    pk: &[(String, Value)],
) -> String {
    let table = qualified_table_for_profile(db, driver_profile, has_schemas, schema, table);
    format!("DELETE FROM {table} WHERE {}", predicate_for_profile(db, driver_profile, pk))
}

pub fn build_insert(db: DatabaseType, schema: Option<&str>, table: &str, cells: &[CellEdit]) -> String {
    build_insert_for_profile(db, None, true, schema, table, cells)
}

pub fn build_insert_for_profile(
    db: DatabaseType,
    driver_profile: Option<&str>,
    has_schemas: bool,
    schema: Option<&str>,
    table: &str,
    cells: &[CellEdit],
) -> String {
    let table = qualified_table_for_profile(db, driver_profile, has_schemas, schema, table);
    let cols = cells
        .iter()
        .map(|c| quote_ident_for_profile(db, driver_profile, &c.column))
        .collect::<Vec<_>>()
        .join(", ");
    let values = cells
        .iter()
        .map(|c| value_to_sql_for(db, &c.new_value))
        .collect::<Vec<_>>()
        .join(", ");
    format!("INSERT INTO {table} ({cols}) VALUES ({values})")
}

// ── WU-05: Optimistic locking predicates (NULL / float / BLOB safe) ──────────

fn format_epsilon(eps: f64) -> String {
    if (1e-12..1e9).contains(&eps) {
        let s = format!("{eps:.12}");
        let trimmed = s.trim_end_matches('0').trim_end_matches('.');
        if trimmed.is_empty() { "0.000000000001".into() } else { trimmed.to_string() }
    } else {
        format!("{eps:e}")
    }
}

/// Build an optimistic-lock SQL predicate for one original cell value:
/// - `NULL` -> `col IS NULL`
/// - binary (`BLOB`/`BYTEA`) -> `col = <dialect binary literal>`
/// - floating-point number -> `ABS(col - <val>) <= <eps>` (resilient to IEEE-754 display rounding)
/// - integer/string/bool -> `col = <sql literal>`
pub fn optimistic_cell_predicate(
    db: DatabaseType,
    column: &str,
    value: &Value,
    binary: bool,
) -> Result<String, DbError> {
    optimistic_cell_predicate_for_profile(db, None, column, value, binary)
}

pub fn optimistic_cell_predicate_for_profile(
    db: DatabaseType,
    driver_profile: Option<&str>,
    column: &str,
    value: &Value,
    binary: bool,
) -> Result<String, DbError> {
    let col = quote_ident_for_profile(db, driver_profile, column);
    if value.is_null() {
        return Ok(format!("{col} IS NULL"));
    }
    if binary {
        return Ok(format!(
            "{col} = {}",
            crate::db::typed_value::sql_value(db, value, true)?
        ));
    }
    if let Value::Number(n) = value {
        if !n.is_i64() && !n.is_u64() {
            if let Some(f) = n.as_f64().filter(|f| f.is_finite()) {
                let eps = (f.abs() * 1e-9).max(1e-12);
                return Ok(format!("ABS({col} - {n}) <= {}", format_epsilon(eps)));
            }
        }
    }
    Ok(format!("{col} = {}", value_to_sql_for(db, value)))
}

/// Build optimistic-locking WHERE predicates for `original_cells`, skipping columns already constrained by `pk_cols`.
pub fn build_optimistic_predicate(
    db: DatabaseType,
    original_cells: &[(String, Value)],
    binary_cols: &HashSet<String>,
    pk_cols: &HashSet<&str>,
) -> Result<Vec<String>, DbError> {
    build_optimistic_predicate_for_profile(db, None, original_cells, binary_cols, pk_cols)
}

pub fn build_optimistic_predicate_for_profile(
    db: DatabaseType,
    driver_profile: Option<&str>,
    original_cells: &[(String, Value)],
    binary_cols: &HashSet<String>,
    pk_cols: &HashSet<&str>,
) -> Result<Vec<String>, DbError> {
    let mut out = Vec::new();
    let mut seen = HashSet::<&str>::new();
    for (col, val) in original_cells {
        if pk_cols.contains(col.as_str()) || !seen.insert(col.as_str()) {
            continue;
        }
        out.push(optimistic_cell_predicate_for_profile(
            db,
            driver_profile,
            col,
            val,
            binary_cols.contains(col),
        )?);
    }
    Ok(out)
}

// ── WU-05: Query editability analysis (single-table & JOIN writeback) ────────

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct EditableTableTarget {
    pub alias: String,
    pub schema: Option<String>,
    pub table: String,
    pub pk_columns: Vec<String>,
    pub pk_result_indexes: Vec<usize>,
    pub row_id_column: Option<String>,
    pub row_id_result_index: Option<usize>,
    pub editable: bool,
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct EditableColumnMapping {
    pub result_index: usize,
    pub output_name: String,
    pub table_alias: Option<String>,
    pub schema: Option<String>,
    pub table: Option<String>,
    pub column_name: Option<String>,
    pub editable: bool,
    pub is_pk: bool,
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct QueryEditabilityAnalysis {
    pub editable: bool,
    pub is_join: bool,
    pub reason: Option<String>,
    pub tables: Vec<EditableTableTarget>,
    pub columns: Vec<EditableColumnMapping>,
}

/// One cell edit in a query result row, used to group JOIN edits by owning base table.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RowCellChange {
    pub result_index: usize,
    pub column_name: String,
    pub original_value: Value,
    pub new_value: Value,
    #[serde(default)]
    pub is_binary: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ParsedTableRef {
    pub schema: Option<String>,
    pub table: String,
    pub alias: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ParsedSelectItem {
    AllStar,
    TableStar { qualifier: String },
    QualifiedColumn { qualifier: String, column: String, output_name: String },
    BareColumn { column: String, output_name: String },
    Expression { output_name: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ParsedSelectQuery {
    pub editable_shape: bool,
    pub reason: Option<String>,
    pub tables: Vec<ParsedTableRef>,
    pub items: Vec<ParsedSelectItem>,
}

#[derive(Debug, Clone)]
struct SqlTok {
    text: String,
    quoted: bool,
    depth: usize,
}

fn unquote_ident(raw: &str) -> String {
    let s = raw.trim();
    if s.len() >= 2 {
        if s.starts_with('"') && s.ends_with('"') {
            return s[1..s.len() - 1].replace("\"\"", "\"");
        }
        if s.starts_with('`') && s.ends_with('`') {
            return s[1..s.len() - 1].replace("``", "`");
        }
        if s.starts_with('[') && s.ends_with(']') {
            return s[1..s.len() - 1].replace("]]", "]");
        }
    }
    s.to_string()
}

fn tokenize_select(db: DatabaseType, sql: &str) -> Result<Vec<SqlTok>, DbError> {
    let b = sql.as_bytes();
    let mut i = 0usize;
    let mut depth = 0usize;
    let mut out = Vec::new();
    while i < b.len() {
        if b[i].is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if b[i..].starts_with(b"--") || (db == DatabaseType::Mysql && b[i] == b'#') {
            while i < b.len() && b[i] != b'\n' { i += 1; }
            continue;
        }
        if b[i..].starts_with(b"/*") {
            i += 2;
            let mut nest = 1usize;
            while i < b.len() && nest > 0 {
                if b[i..].starts_with(b"/*") { nest += 1; i += 2; }
                else if b[i..].starts_with(b"*/") { nest -= 1; i += 2; }
                else { i += 1; }
            }
            if nest != 0 {
                return Err(DbError::QueryFailed("Unterminated block comment".into()));
            }
            continue;
        }
        if matches!(b[i], b'"' | b'`' | b'[') {
            let start = i;
            let open = b[i];
            let close = if open == b'[' { b']' } else { open };
            i += 1;
            let mut closed = false;
            while i < b.len() {
                if b[i] == close {
                    i += 1;
                    if i < b.len() && b[i] == close { i += 1; continue; }
                    closed = true;
                    break;
                }
                i += 1;
            }
            if !closed {
                return Err(DbError::QueryFailed("Unterminated identifier quote".into()));
            }
            out.push(SqlTok {
                text: unquote_ident(&sql[start..i]),
                quoted: true,
                depth,
            });
            continue;
        }
        if b[i] == b'\'' {
            let start = i;
            i += 1;
            let mut closed = false;
            while i < b.len() {
                if db == DatabaseType::Mysql && b[i] == b'\\' {
                    i = (i + 2).min(b.len());
                    continue;
                }
                if b[i] == b'\'' {
                    i += 1;
                    if i < b.len() && b[i] == b'\'' { i += 1; continue; }
                    closed = true;
                    break;
                }
                i += 1;
            }
            if !closed {
                return Err(DbError::QueryFailed("Unterminated string literal".into()));
            }
            out.push(SqlTok { text: sql[start..i].to_string(), quoted: false, depth });
            continue;
        }
        if b[i] == b'(' {
            out.push(SqlTok { text: "(".into(), quoted: false, depth });
            depth += 1;
            i += 1;
            continue;
        }
        if b[i] == b')' {
            depth = depth.checked_sub(1).ok_or_else(|| DbError::QueryFailed("Unbalanced ')'".into()))?;
            out.push(SqlTok { text: ")".into(), quoted: false, depth });
            i += 1;
            continue;
        }
        if matches!(b[i], b',' | b'.' | b'*' | b';') {
            out.push(SqlTok {
                text: (b[i] as char).to_string(),
                quoted: false,
                depth,
            });
            i += 1;
            continue;
        }
        if b[i].is_ascii_alphanumeric() || b[i] == b'_' || b[i] == b'$' {
            let start = i;
            while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_' || b[i] == b'$') {
                i += 1;
            }
            out.push(SqlTok { text: sql[start..i].to_string(), quoted: false, depth });
            continue;
        }
        // Other operator tokens (e.g. +, -, /, =, <, >)
        let start = i;
        i += 1;
        out.push(SqlTok { text: sql[start..i].to_string(), quoted: false, depth });
    }
    if depth != 0 {
        return Err(DbError::QueryFailed("Unbalanced '('".into()));
    }
    // Trim trailing semicolons
    while out.last().is_some_and(|t| !t.quoted && t.text == ";") {
        out.pop();
    }
    Ok(out)
}

fn is_kw(tok: &SqlTok, kw: &str) -> bool {
    !tok.quoted && tok.text.eq_ignore_ascii_case(kw)
}

fn is_ident_tok(tok: &SqlTok) -> bool {
    if tok.quoted {
        return !tok.text.is_empty();
    }
    let Some(first) = tok.text.as_bytes().first() else { return false };
    first.is_ascii_alphabetic() || *first == b'_'
}

fn is_clause_boundary_kw(tok: &SqlTok) -> bool {
    !tok.quoted
        && matches!(
            tok.text.to_ascii_uppercase().as_str(),
            "WHERE" | "GROUP" | "HAVING" | "ORDER" | "LIMIT" | "OFFSET" | "FETCH" | "FOR"
                | "WINDOW" | "UNION" | "INTERSECT" | "EXCEPT" | "ON" | "USING" | "JOIN"
                | "INNER" | "LEFT" | "RIGHT" | "FULL" | "CROSS" | "NATURAL" | "OUTER" | "SET"
        )
}

fn parse_select_item(tokens: &[SqlTok]) -> ParsedSelectItem {
    if tokens.is_empty() {
        return ParsedSelectItem::Expression { output_name: String::new() };
    }
    if tokens.len() == 1 && !tokens[0].quoted && tokens[0].text == "*" {
        return ParsedSelectItem::AllStar;
    }
    if tokens.len() == 3
        && is_ident_tok(&tokens[0])
        && !tokens[1].quoted
        && tokens[1].text == "."
        && !tokens[2].quoted
        && tokens[2].text == "*"
    {
        return ParsedSelectItem::TableStar { qualifier: tokens[0].text.clone() };
    }
    // Extract optional trailing `[AS] alias` at depth 0
    let (expr_slice, explicit_alias): (&[SqlTok], Option<String>) =
        if tokens.len() >= 3
            && tokens[tokens.len() - 2].depth == 0
            && is_kw(&tokens[tokens.len() - 2], "AS")
            && is_ident_tok(&tokens[tokens.len() - 1])
        {
            (&tokens[..tokens.len() - 2], Some(tokens[tokens.len() - 1].text.clone()))
        } else if tokens.len() >= 2
            && tokens[tokens.len() - 1].depth == 0
            && is_ident_tok(&tokens[tokens.len() - 1])
            && !is_clause_boundary_kw(&tokens[tokens.len() - 1])
            && !(tokens.len() == 3 && !tokens[1].quoted && tokens[1].text == ".")
            && !tokens[tokens.len() - 2].quoted
            && tokens[tokens.len() - 2].text != "."
            && (tokens[tokens.len() - 2].text == ")" || is_ident_tok(&tokens[tokens.len() - 2]))
        {
            (&tokens[..tokens.len() - 1], Some(tokens[tokens.len() - 1].text.clone()))
        } else {
            (tokens, None)
        };

    if expr_slice.len() == 1 && is_ident_tok(&expr_slice[0]) {
        let col = expr_slice[0].text.clone();
        return ParsedSelectItem::BareColumn {
            output_name: explicit_alias.unwrap_or_else(|| col.clone()),
            column: col,
        };
    }
    if expr_slice.len() == 3
        && is_ident_tok(&expr_slice[0])
        && !expr_slice[1].quoted
        && expr_slice[1].text == "."
        && is_ident_tok(&expr_slice[2])
    {
        let qualifier = expr_slice[0].text.clone();
        let column = expr_slice[2].text.clone();
        return ParsedSelectItem::QualifiedColumn {
            output_name: explicit_alias.unwrap_or_else(|| column.clone()),
            qualifier,
            column,
        };
    }
    let output_name = explicit_alias.unwrap_or_else(|| {
        tokens.iter().map(|t| t.text.as_str()).collect::<Vec<_>>().join("")
    });
    ParsedSelectItem::Expression { output_name }
}

fn parse_table_ref_at(tokens: &[SqlTok], pos: &mut usize) -> Option<ParsedTableRef> {
    if *pos >= tokens.len() || tokens[*pos].text == "(" || !is_ident_tok(&tokens[*pos]) {
        return None;
    }
    let first = tokens[*pos].text.clone();
    *pos += 1;
    let (schema, table) = if *pos + 1 < tokens.len()
        && !tokens[*pos].quoted
        && tokens[*pos].text == "."
        && is_ident_tok(&tokens[*pos + 1])
    {
        let tbl = tokens[*pos + 1].text.clone();
        *pos += 2;
        (Some(first), tbl)
    } else {
        (None, first)
    };
    let mut alias = table.clone();
    if *pos < tokens.len() && tokens[*pos].depth == 0 {
        if is_kw(&tokens[*pos], "AS") && *pos + 1 < tokens.len() && is_ident_tok(&tokens[*pos + 1]) {
            alias = tokens[*pos + 1].text.clone();
            *pos += 2;
        } else if is_ident_tok(&tokens[*pos]) && !is_clause_boundary_kw(&tokens[*pos]) {
            alias = tokens[*pos].text.clone();
            *pos += 1;
        }
    }
    Some(ParsedTableRef { schema, table, alias })
}

/// Pure SQL parser that extracts SELECT projection mappings and FROM/JOIN base tables.
pub(crate) fn parse_select_editability(db: DatabaseType, sql: &str) -> ParsedSelectQuery {
    let fail = |msg: &str| ParsedSelectQuery {
        editable_shape: false,
        reason: Some(msg.to_string()),
        tables: Vec::new(),
        items: Vec::new(),
    };
    if crate::db::pagination::read_query(db, sql).is_err() {
        return fail("Only single read-only SELECT queries can be analyzed for editability");
    }
    let risk = crate::db::sql::risk::classify_sql_risk(db, sql);
    if !risk.is_read_only || risk.statement_count != 1 {
        return fail("Only single read-only SELECT statements are editable");
    }
    let tokens = match tokenize_select(db, sql) {
        Ok(t) if !t.is_empty() => t,
        _ => return fail("Unable to parse SELECT query"),
    };
    if !is_kw(&tokens[0], "SELECT") {
        return fail("Only direct SELECT queries (not CTEs or VALUES) support direct result writeback");
    }

    // Disallow top-level set operations, GROUP BY, HAVING, DISTINCT.
    for (idx, tok) in tokens.iter().enumerate() {
        if tok.depth != 0 { continue; }
        if is_kw(tok, "UNION") || is_kw(tok, "INTERSECT") || is_kw(tok, "EXCEPT") {
            return fail("Queries with UNION/INTERSECT/EXCEPT are read-only");
        }
        if is_kw(tok, "GROUP") || is_kw(tok, "HAVING") {
            return fail("Aggregated queries (GROUP BY / HAVING) are read-only");
        }
        if idx == 1 && is_kw(tok, "DISTINCT") {
            return fail("SELECT DISTINCT queries are read-only");
        }
    }

    let Some(from_idx) = tokens.iter().position(|t| t.depth == 0 && is_kw(t, "FROM")) else {
        return fail("SELECT query has no FROM table");
    };
    if from_idx <= 1 {
        return fail("SELECT projection list is empty");
    }

    // Parse SELECT items split by depth-0 commas.
    let mut items = Vec::new();
    let mut start = 1usize;
    for i in 1..from_idx {
        if tokens[i].depth == 0 && !tokens[i].quoted && tokens[i].text == "," {
            items.push(parse_select_item(&tokens[start..i]));
            start = i + 1;
        }
    }
    if start < from_idx {
        items.push(parse_select_item(&tokens[start..from_idx]));
    }

    // Find end of FROM/JOIN clause.
    let mut from_end = tokens.len();
    for i in (from_idx + 1)..tokens.len() {
        if tokens[i].depth == 0
            && !tokens[i].quoted
            && matches!(
                tokens[i].text.to_ascii_uppercase().as_str(),
                "WHERE" | "ORDER" | "LIMIT" | "OFFSET" | "FETCH" | "FOR" | "WINDOW"
            )
        {
            from_end = i;
            break;
        }
    }

    let from_slice = &tokens[(from_idx + 1)..from_end];
    let mut tables = Vec::new();
    let mut pos = 0usize;
    let Some(first_table) = parse_table_ref_at(from_slice, &mut pos) else {
        return fail("FROM source is not a direct base table (subqueries are read-only)");
    };
    tables.push(first_table);

    while pos < from_slice.len() {
        if from_slice[pos].depth != 0 {
            pos += 1;
            continue;
        }
        if !from_slice[pos].quoted && from_slice[pos].text == "," {
            pos += 1;
            let Some(next_tbl) = parse_table_ref_at(from_slice, &mut pos) else {
                return fail("Derived subquery in FROM clause is read-only");
            };
            tables.push(next_tbl);
            continue;
        }
        if is_kw(&from_slice[pos], "JOIN") {
            pos += 1;
            let Some(next_tbl) = parse_table_ref_at(from_slice, &mut pos) else {
                return fail("JOIN target is a derived subquery (read-only)");
            };
            tables.push(next_tbl);
            continue;
        }
        pos += 1;
    }

    ParsedSelectQuery {
        editable_shape: true,
        reason: None,
        tables,
        items,
    }
}

/// Group edited cells on one query result row by owning base table into atomic per-table `EditRequest`s,
/// preserving optimistic-locking `original_cells` and binary metadata.
pub fn group_join_edits_by_table(
    analysis: &QueryEditabilityAnalysis,
    row_values: &[Value],
    changes: &[RowCellChange],
) -> Result<Vec<EditRequest>, DbError> {
    if !analysis.editable {
        return Err(DbError::Unsupported(
            analysis
                .reason
                .clone()
                .unwrap_or_else(|| "Query result is not editable".into()),
        ));
    }
    if changes.is_empty() {
        return Ok(Vec::new());
    }

    // Group changes by table_alias in deterministic order of tables in analysis.
    let mut by_alias: BTreeMap<usize, Vec<&RowCellChange>> = BTreeMap::new();
    for ch in changes {
        let mapping = analysis
            .columns
            .iter()
            .find(|c| c.result_index == ch.result_index)
            .ok_or_else(|| {
                DbError::QueryFailed(format!(
                    "Column index {} is out of bounds for query editability mapping",
                    ch.result_index
                ))
            })?;
        if !mapping.editable {
            return Err(DbError::Unsupported(
                mapping
                    .reason
                    .clone()
                    .unwrap_or_else(|| format!("Column '{}' is not editable", mapping.output_name)),
            ));
        }
        let alias = mapping.table_alias.as_deref().ok_or_else(|| {
            DbError::Unsupported(format!("Column '{}' has no base table mapping", mapping.output_name))
        })?;
        let table_idx = analysis
            .tables
            .iter()
            .position(|t| t.alias.eq_ignore_ascii_case(alias))
            .ok_or_else(|| {
                DbError::QueryFailed(format!("Base table alias '{alias}' missing from analysis"))
            })?;
        by_alias.entry(table_idx).or_default().push(ch);
    }

    let mut reqs = Vec::with_capacity(by_alias.len());
    for (table_idx, table_changes) in by_alias {
        let target = &analysis.tables[table_idx];
        if !target.editable {
            return Err(DbError::Unsupported(
                target
                    .reason
                    .clone()
                    .unwrap_or_else(|| format!("Base table '{}' is not editable", target.table)),
            ));
        }
        let mut pk: Vec<(String, Value)> = Vec::new();
        if !target.pk_columns.is_empty() && target.pk_columns.len() == target.pk_result_indexes.len() {
            for (pk_col, &res_idx) in target.pk_columns.iter().zip(target.pk_result_indexes.iter()) {
                let val = row_values.get(res_idx).cloned().unwrap_or(Value::Null);
                if val.is_null() {
                    return Err(DbError::Unsupported(format!(
                        "Cannot update base table '{}': primary key '{}' is NULL on this joined row",
                        target.table, pk_col
                    )));
                }
                pk.push((pk_col.clone(), val));
            }
        } else if let (Some(rid_col), Some(rid_idx)) = (&target.row_id_column, target.row_id_result_index) {
            let val = row_values.get(rid_idx).cloned().unwrap_or(Value::Null);
            if val.is_null() {
                return Err(DbError::Unsupported(format!(
                    "Cannot update base table '{}': virtual row id '{}' is NULL on this row",
                    target.table, rid_col
                )));
            }
            pk.push((rid_col.clone(), val));
        } else {
            return Err(DbError::Unsupported(format!(
                "Base table '{}' has no key columns in SELECT result",
                target.table
            )));
        }

        let mut cells = Vec::with_capacity(table_changes.len());
        let mut original_cells = Vec::with_capacity(table_changes.len());
        let mut binary_columns = Vec::new();
        let mut binary_original_columns = Vec::new();
        for ch in table_changes {
            let mapping = analysis
                .columns
                .iter()
                .find(|c| c.result_index == ch.result_index)
                .unwrap();
            let base_col = mapping
                .column_name
                .clone()
                .unwrap_or_else(|| ch.column_name.clone());
            cells.push((base_col.clone(), ch.new_value.clone()));
            original_cells.push((base_col.clone(), ch.original_value.clone()));
            if ch.is_binary {
                if !binary_columns.contains(&base_col) {
                    binary_columns.push(base_col.clone());
                }
                if !binary_original_columns.contains(&base_col) {
                    binary_original_columns.push(base_col);
                }
            }
        }

        reqs.push(EditRequest {
            schema: target.schema.clone(),
            table: target.table.clone(),
            kind: "update".into(),
            pk,
            cells,
            binary_columns,
            binary_pk_columns: Some(Vec::new()),
            original_cells,
            binary_original_columns,
        });
    }

    Ok(reqs)
}

// ── WU-05: Parameterized / injection-safe Conditional Batch Update ───────────

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConditionalFilterClause {
    pub column: String,
    /// Closed allowlist: "eq" | "neq" | "gt" | "gte" | "lt" | "lte" | "like" | "not_like" | "is_null" | "is_not_null" | "in"
    pub operator: String,
    #[serde(default)]
    pub value: Option<Value>,
    #[serde(default)]
    pub values: Vec<Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConditionalUpdateRequest {
    pub schema: Option<String>,
    pub table: String,
    pub updates: Vec<(String, Value)>,
    #[serde(default)]
    pub binary_columns: Vec<String>,
    #[serde(default)]
    pub filters: Vec<ConditionalFilterClause>,
    #[serde(default)]
    pub conjunction: Option<String>,
    #[serde(default)]
    pub where_clause: Option<String>,
    #[serde(default)]
    pub dry_run: bool,
    #[serde(default)]
    pub expected_max_rows: Option<u64>,
    #[serde(default)]
    pub allow_unfiltered: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConditionalUpdateResult {
    pub sql: String,
    pub dry_run: bool,
    pub matched_rows: u64,
    pub affected_rows: u64,
}

fn validate_ident_name(name: &str, label: &str) -> Result<(), DbError> {
    if name.trim().is_empty() || name.contains('\0') {
        return Err(DbError::QueryFailed(format!("Invalid {label} identifier")));
    }
    Ok(())
}

/// Build injection-safe `(count_sql, update_sql)` for a conditional batch update.
/// Structured filter clauses use strict closed-allowlist operators + dialect literal escaping;
/// optional `where_clause` is strictly validated through `pagination::read_query` and `sql::risk`.
pub fn build_conditional_update_sql(
    db: DatabaseType,
    req: &ConditionalUpdateRequest,
) -> Result<(String, String), DbError> {
    build_conditional_update_sql_for_profile(db, None, true, req)
}

pub fn build_conditional_update_sql_for_profile(
    db: DatabaseType,
    driver_profile: Option<&str>,
    has_schemas: bool,
    req: &ConditionalUpdateRequest,
) -> Result<(String, String), DbError> {
    if matches!(
        db,
        DatabaseType::Mongodb | DatabaseType::Redis | DatabaseType::Elasticsearch | DatabaseType::Clickhouse
    ) {
        return Err(DbError::Unsupported(
            "Conditional SQL batch update is not supported for this engine".into(),
        ));
    }
    validate_ident_name(&req.table, "table")?;
    if req.updates.is_empty() {
        return Err(DbError::QueryFailed("Conditional update requires at least one SET column".into()));
    }
    let mut bin_set = HashSet::new();
    for b in &req.binary_columns {
        if !bin_set.insert(b.clone()) || !req.updates.iter().any(|(c, _)| c == b) {
            return Err(DbError::QueryFailed(
                "Binary column metadata must reference each supplied update column at most once".into(),
            ));
        }
    }

    let schema = req.schema.as_deref().map(str::trim).filter(|s| !s.is_empty());
    let target = qualified_table_for_profile(db, driver_profile, has_schemas, schema, &req.table);

    let mut set_parts = Vec::with_capacity(req.updates.len());
    for (col, val) in &req.updates {
        validate_ident_name(col, "update column")?;
        let lit = crate::db::typed_value::sql_value(db, val, bin_set.contains(col))?;
        set_parts.push(format!("{} = {lit}", quote_ident_for_profile(db, driver_profile, col)));
    }

    let conj = match req.conjunction.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        None => "AND",
        Some(c) if c.eq_ignore_ascii_case("AND") => "AND",
        Some(c) if c.eq_ignore_ascii_case("OR") => "OR",
        Some(other) => {
            return Err(DbError::QueryFailed(format!(
                "Invalid filter conjunction '{other}'; expected AND or OR"
            )));
        }
    };

    let mut structured_parts = Vec::with_capacity(req.filters.len());
    for f in &req.filters {
        validate_ident_name(&f.column, "filter column")?;
        let col = quote_ident_for_profile(db, driver_profile, &f.column);
        let op = f.operator.trim().to_ascii_lowercase();
        let expr = match op.as_str() {
            "is_null" => format!("{col} IS NULL"),
            "is_not_null" => format!("{col} IS NOT NULL"),
            "eq" => match &f.value {
                None | Some(Value::Null) => format!("{col} IS NULL"),
                Some(v) => format!("{col} = {}", value_to_sql_for(db, v)),
            },
            "neq" => match &f.value {
                None | Some(Value::Null) => format!("{col} IS NOT NULL"),
                Some(v) => format!("{col} <> {}", value_to_sql_for(db, v)),
            },
            "gt" | "gte" | "lt" | "lte" | "like" | "not_like" => {
                let Some(val) = f.value.as_ref().filter(|v| !v.is_null()) else {
                    return Err(DbError::QueryFailed(format!(
                        "Filter operator '{op}' requires a non-null value"
                    )));
                };
                let sql_op = match op.as_str() {
                    "gt" => ">",
                    "gte" => ">=",
                    "lt" => "<",
                    "lte" => "<=",
                    "like" => "LIKE",
                    "not_like" => "NOT LIKE",
                    _ => unreachable!(),
                };
                format!("{col} {sql_op} {}", value_to_sql_for(db, val))
            }
            "in" => {
                if f.values.is_empty() {
                    return Err(DbError::QueryFailed("Filter operator 'in' requires at least one value".into()));
                }
                let list = f
                    .values
                    .iter()
                    .map(|v| value_to_sql_for(db, v))
                    .collect::<Vec<_>>()
                    .join(", ");
                format!("{col} IN ({list})")
            }
            other => {
                return Err(DbError::QueryFailed(format!(
                    "Unsupported conditional filter operator '{other}'"
                )));
            }
        };
        structured_parts.push(expr);
    }

    let mut where_groups = Vec::new();
    if !structured_parts.is_empty() {
        let joined = structured_parts.join(&format!(" {conj} "));
        where_groups.push(if structured_parts.len() > 1 {
            format!("({joined})")
        } else {
            joined
        });
    }

    if let Some(raw_where) = req.where_clause.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        // Anti-injection gate: validate the raw WHERE fragment as a single read-only SELECT probe.
        let probe = format!("SELECT 1 FROM {target} WHERE ({raw_where})");
        crate::db::pagination::read_query(db, &probe).map_err(|_| {
            DbError::QueryFailed(
                "Unsafe or invalid WHERE clause rejected (multi-statement, mutating, or unbalanced SQL is forbidden)".into(),
            )
        })?;
        let risk = crate::db::sql::risk::classify_sql_risk(db, &probe);
        if !risk.is_read_only || risk.statement_count != 1 {
            return Err(DbError::QueryFailed(
                "Unsafe WHERE clause rejected by SQL risk classifier".into(),
            ));
        }
        where_groups.push(format!("({raw_where})"));
    }

    if where_groups.is_empty() && !req.allow_unfiltered {
        return Err(DbError::QueryFailed(
            "Conditional update requires at least one filter condition unless allowUnfiltered is explicitly confirmed".into(),
        ));
    }

    let where_part = if where_groups.is_empty() {
        String::new()
    } else {
        format!(" WHERE {}", where_groups.join(" AND "))
    };
    let count_sql = format!("SELECT COUNT(*) FROM {target}{where_part}");
    let update_sql = format!("UPDATE {target} SET {}{where_part}", set_parts.join(", "));
    Ok((count_sql, update_sql))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn update_pg() {
        let sql = build_update(DatabaseType::Postgres, Some("public"), "orders", &[("id".into(), json!(7))],
            &[CellEdit { column: "status".into(), new_value: json!("shipped") }]);
        assert_eq!(sql, r#"UPDATE "public"."orders" SET "status" = 'shipped' WHERE "id" = 7"#);
    }
    #[test]
    fn delete_mysql_no_schema() {
        assert_eq!(build_delete(DatabaseType::Mysql, None, "t", &[("id".into(), json!(1))]), "DELETE FROM `t` WHERE `id` = 1");
    }
    #[test]
    fn insert_escapes_quotes() {
        let sql = build_insert(DatabaseType::Postgres, None, "t", &[CellEdit { column: "name".into(), new_value: json!("O'Brien") }]);
        assert_eq!(sql, r#"INSERT INTO "t" ("name") VALUES ('O''Brien')"#);
    }
    #[test]
    fn null_value_and_null_predicate_are_distinct() {
        assert_eq!(value_to_sql(&Value::Null), "NULL");
        assert_eq!(build_delete(DatabaseType::Sqlite, None, "t", &[("k".into(), Value::Null)]), "DELETE FROM \"t\" WHERE \"k\" IS NULL");
    }
    #[test]
    fn sqlserver_unicode_and_boolean_literals() {
        assert_eq!(value_to_sql_for(DatabaseType::Sqlserver, &json!("中文'")), "N'中文'''" );
        assert_eq!(value_to_sql_for(DatabaseType::Sqlserver, &json!(true)), "1");
    }
    #[test]
    fn mysql_backslash_is_mode_independent() {
        assert_eq!(value_to_sql_for(DatabaseType::Mysql, &json!("a\\'")), "CONVERT(X'615c27' USING utf8mb4)");
        assert_eq!(value_to_sql_for(DatabaseType::Postgres, &json!("a\\b")), "E'a\\\\b'");
    }

    // ── WU-05 unit tests ─────────────────────────────────────────────────────

    #[test]
    fn optimistic_lock_handles_null_float_blob_and_composite_pk() {
        let req = EditRequest {
            schema: Some("public".into()),
            table: "items".into(),
            kind: "update".into(),
            pk: vec![("tenant_id".into(), json!(3)), ("item_id".into(), json!(9))],
            cells: vec![
                ("note".into(), json!("updated")),
                ("price".into(), json!(24.5)),
                ("raw".into(), json!("0xbeef")),
            ],
            binary_columns: vec!["raw".into()],
            binary_pk_columns: Some(vec![]),
            original_cells: vec![
                ("tenant_id".into(), json!(3)), // duplicate of PK -> must not repeat
                ("note".into(), Value::Null),
                ("price".into(), json!(19.99)),
                ("raw".into(), json!("0xdead")),
            ],
            binary_original_columns: vec!["raw".into()],
        };
        let sql = crate::db::typed_value::edit_sql(DatabaseType::Postgres, &req).unwrap();
        assert!(sql.contains(r#"WHERE "tenant_id" = 3 AND "item_id" = 9"#), "composite PK: {sql}");
        assert!(sql.contains(r#"AND "note" IS NULL"#), "NULL predicate: {sql}");
        assert!(sql.contains(r#"AND ABS("price" - 19.99) <="#), "float tolerance predicate: {sql}");
        assert!(sql.contains(r#"AND "raw" = decode('dead', 'hex')"#), "BLOB predicate: {sql}");
        assert_eq!(sql.matches(r#""tenant_id" = 3"#).count(), 1, "PK must not duplicate: {sql}");
    }

    #[test]
    fn parse_and_group_join_edits_by_base_table() {
        let sql = "SELECT o.id AS order_id, o.status, c.id AS customer_id, c.name, o.qty * 2 AS dbl \
                   FROM public.orders o LEFT JOIN public.customers c ON o.customer_id = c.id";
        let parsed = parse_select_editability(DatabaseType::Postgres, sql);
        assert!(parsed.editable_shape);
        assert_eq!(parsed.tables.len(), 2);
        assert_eq!(parsed.tables[0].table, "orders");
        assert_eq!(parsed.tables[0].alias, "o");
        assert_eq!(parsed.tables[1].table, "customers");
        assert_eq!(parsed.tables[1].alias, "c");
        assert_eq!(parsed.items.len(), 5);
        assert!(matches!(parsed.items[4], ParsedSelectItem::Expression { .. }));

        let analysis = QueryEditabilityAnalysis {
            editable: true,
            is_join: true,
            reason: None,
            tables: vec![
                EditableTableTarget {
                    alias: "o".into(),
                    schema: Some("public".into()),
                    table: "orders".into(),
                    pk_columns: vec!["id".into()],
                    pk_result_indexes: vec![0],
                    row_id_column: None,
                    row_id_result_index: None,
                    editable: true,
                    reason: None,
                },
                EditableTableTarget {
                    alias: "c".into(),
                    schema: Some("public".into()),
                    table: "customers".into(),
                    pk_columns: vec!["id".into()],
                    pk_result_indexes: vec![2],
                    row_id_column: None,
                    row_id_result_index: None,
                    editable: true,
                    reason: None,
                },
            ],
            columns: vec![
                EditableColumnMapping { result_index: 0, output_name: "order_id".into(), table_alias: Some("o".into()), schema: Some("public".into()), table: Some("orders".into()), column_name: Some("id".into()), editable: true, is_pk: true, reason: None },
                EditableColumnMapping { result_index: 1, output_name: "status".into(), table_alias: Some("o".into()), schema: Some("public".into()), table: Some("orders".into()), column_name: Some("status".into()), editable: true, is_pk: false, reason: None },
                EditableColumnMapping { result_index: 2, output_name: "customer_id".into(), table_alias: Some("c".into()), schema: Some("public".into()), table: Some("customers".into()), column_name: Some("id".into()), editable: true, is_pk: true, reason: None },
                EditableColumnMapping { result_index: 3, output_name: "name".into(), table_alias: Some("c".into()), schema: Some("public".into()), table: Some("customers".into()), column_name: Some("name".into()), editable: true, is_pk: false, reason: None },
                EditableColumnMapping { result_index: 4, output_name: "dbl".into(), table_alias: None, schema: None, table: None, column_name: None, editable: false, is_pk: false, reason: Some("computed expression".into()) },
            ],
        };

        let row = vec![json!(100), json!("open"), json!(10), json!("Alice"), json!(20)];
        let reqs = group_join_edits_by_table(
            &analysis,
            &row,
            &[
                RowCellChange { result_index: 1, column_name: "status".into(), original_value: json!("open"), new_value: json!("paid"), is_binary: false },
                RowCellChange { result_index: 3, column_name: "name".into(), original_value: json!("Alice"), new_value: json!("Alicia"), is_binary: false },
            ],
        )
        .unwrap();
        assert_eq!(reqs.len(), 2);
        assert_eq!(reqs[0].table, "orders");
        assert_eq!(reqs[0].pk, vec![("id".into(), json!(100))]);
        assert_eq!(reqs[0].original_cells, vec![("status".into(), json!("open"))]);
        assert_eq!(reqs[1].table, "customers");
        assert_eq!(reqs[1].pk, vec![("id".into(), json!(10))]);
        assert_eq!(reqs[1].original_cells, vec![("name".into(), json!("Alice"))]);

        // Computed column edit must be refused
        assert!(group_join_edits_by_table(
            &analysis,
            &row,
            &[RowCellChange { result_index: 4, column_name: "dbl".into(), original_value: json!(20), new_value: json!(30), is_binary: false }],
        ).is_err());

        // Non-editable shapes (GROUP BY / UNION / DISTINCT) are rejected
        assert!(!parse_select_editability(DatabaseType::Postgres, "SELECT status, COUNT(*) FROM orders GROUP BY status").editable_shape);
        assert!(!parse_select_editability(DatabaseType::Postgres, "SELECT DISTINCT status FROM orders").editable_shape);
        assert!(!parse_select_editability(DatabaseType::Postgres, "SELECT id FROM a UNION SELECT id FROM b").editable_shape);
    }

    #[test]
    fn conditional_update_builds_escaped_sql_and_blocks_injection() {
        let req = ConditionalUpdateRequest {
            schema: Some("public".into()),
            table: "orders".into(),
            updates: vec![("status".into(), json!("O'Brien's"))],
            binary_columns: vec![],
            filters: vec![
                ConditionalFilterClause { column: "status".into(), operator: "eq".into(), value: Some(json!("pending' OR 1=1--")), values: vec![] },
                ConditionalFilterClause { column: "deleted_at".into(), operator: "is_null".into(), value: None, values: vec![] },
            ],
            conjunction: Some("AND".into()),
            where_clause: None,
            dry_run: true,
            expected_max_rows: None,
            allow_unfiltered: false,
        };
        let (count_sql, update_sql) = build_conditional_update_sql(DatabaseType::Postgres, &req).unwrap();
        assert_eq!(
            update_sql,
            r#"UPDATE "public"."orders" SET "status" = 'O''Brien''s' WHERE ("status" = 'pending'' OR 1=1--' AND "deleted_at" IS NULL)"#
        );
        assert!(count_sql.starts_with(r#"SELECT COUNT(*) FROM "public"."orders" WHERE"#));

        // Rejects unfiltered update unless allow_unfiltered = true
        let mut unfiltered = req.clone();
        unfiltered.filters.clear();
        assert!(build_conditional_update_sql(DatabaseType::Postgres, &unfiltered).is_err());

        // Rejects unknown operator injection
        let mut bad_op = req.clone();
        bad_op.filters[0].operator = "= 1; DROP TABLE orders --".into();
        assert!(build_conditional_update_sql(DatabaseType::Postgres, &bad_op).is_err());

        // Rejects stacked SQL injection inside where_clause
        let mut bad_where = req;
        bad_where.where_clause = Some("1=1; DELETE FROM orders".into());
        assert!(build_conditional_update_sql(DatabaseType::Postgres, &bad_where).is_err());
    }

    #[test]
    fn profile_aware_dml_handles_firebird_access_hive_tdengine_and_iotdb() {
        assert_eq!(
            build_update_for_profile(
                DatabaseType::Jdbc, Some("firebird"), false, Some("/data/catio.fdb"), "ITEMS",
                &[("ID".into(), json!(1))],
                &[CellEdit { column: "NAME".into(), new_value: json!("v2") }],
            ),
            r#"UPDATE "ITEMS" SET "NAME" = 'v2' WHERE "ID" = 1"#
        );
        assert_eq!(
            build_update_for_profile(
                DatabaseType::Jdbc, Some("access"), false, Some("PUBLIC"), "items",
                &[("id".into(), json!(1))],
                &[CellEdit { column: "name".into(), new_value: json!("v2") }],
            ),
            "UPDATE [items] SET [name] = 'v2' WHERE [id] = 1"
        );
        assert_eq!(
            build_insert_for_profile(
                DatabaseType::Jdbc, Some("hive"), true, Some("default"), "items",
                &[CellEdit { column: "id".into(), new_value: json!(1) }],
            ),
            "INSERT INTO `default`.`items` (`id`) VALUES (1)"
        );
        assert_eq!(
            build_delete_for_profile(
                DatabaseType::Jdbc, Some("tdengine"), true, Some("catio"), "meters",
                &[("ts".into(), json!(100))],
            ),
            "DELETE FROM `catio`.`meters` WHERE `ts` = 100"
        );
        assert_eq!(
            build_insert_for_profile(
                DatabaseType::Jdbc, Some("iotdb"), true, Some("root.catio"), "d1",
                &[CellEdit { column: "s1".into(), new_value: json!(42) }],
            ),
            "INSERT INTO root.catio.d1 (s1) VALUES (42)"
        );
    }
}
