//! Native DDL formatting, storage-clause filtering, metadata reconstruction fallback,
//! object dependency introspection, and table statistics (`WU-09`).

use std::collections::HashSet;

use crate::db::capabilities::capabilities_for;
use crate::db::dialect::{qualified_table, quote_ident, quote_literal};
use crate::db::driver::{
    ColumnDef, ConstraintDef, Driver, IndexColumnDef, ObjectDependency, TableStats, TableStructure,
    NativeDdlResult,
};
use crate::db::{DatabaseType, DbError};

/// Reconstruct a best-effort CREATE TABLE DDL from introspected `TableStructure`.
/// Explicitly marks `source = "reconstructed"` with a clear warning.
pub fn reconstruct_table_ddl(
    db: DatabaseType,
    schema: Option<&str>,
    table: &str,
    st: &TableStructure,
    include_storage: bool,
) -> NativeDdlResult {
    let has_schemas = matches!(db, DatabaseType::Mysql | DatabaseType::Clickhouse)
        || capabilities_for(db).schemas;
    let qtable = qualified_table(db, has_schemas, schema, table);

    let mut body: Vec<String> = Vec::new();
    let pk_cols: Vec<String> = st
        .columns
        .iter()
        .filter(|c| c.key.eq_ignore_ascii_case("PK"))
        .map(|c| quote_ident(db, &c.name))
        .collect();

    for col in &st.columns {
        let mut line = format!("  {} {}", quote_ident(db, &col.name), col.type_name);
        if !col.nullable {
            line.push_str(" NOT NULL");
        }
        if let Some(def) = col.default.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            line.push_str(&format!(" DEFAULT {def}"));
        }
        if db == DatabaseType::Mysql && !col.comment.trim().is_empty() {
            line.push_str(&format!(" COMMENT {}", quote_literal(col.comment.trim())));
        }
        body.push(line);
    }

    if !pk_cols.is_empty() {
        body.push(format!("  PRIMARY KEY ({})", pk_cols.join(", ")));
    }

    for fk in &st.fks {
        let mut parts = fk.references.split('.');
        let (ref_tbl, ref_col) = match (parts.next(), parts.next(), parts.next()) {
            (Some(rs), Some(rt), Some(rc)) => (qualified_table(db, has_schemas, Some(rs), rt), rc),
            (Some(rt), Some(rc), None) => (quote_ident(db, rt), rc),
            _ => (quote_ident(db, &fk.references), ""),
        };
        let prefix = match fk.constraint_name.as_deref().filter(|s| !s.is_empty()) {
            Some(cn) => format!("CONSTRAINT {} ", quote_ident(db, cn)),
            None => String::new(),
        };
        let mut line = if ref_col.is_empty() {
            format!("  {prefix}FOREIGN KEY ({}) REFERENCES {ref_tbl}", quote_ident(db, &fk.column))
        } else {
            format!(
                "  {prefix}FOREIGN KEY ({}) REFERENCES {ref_tbl} ({})",
                quote_ident(db, &fk.column),
                quote_ident(db, ref_col)
            )
        };
        if !fk.on_delete.is_empty() && !fk.on_delete.eq_ignore_ascii_case("NO ACTION") {
            line.push_str(&format!(" ON DELETE {}", fk.on_delete));
        }
        if !fk.on_update.is_empty() && !fk.on_update.eq_ignore_ascii_case("NO ACTION") {
            line.push_str(&format!(" ON UPDATE {}", fk.on_update));
        }
        body.push(line);
    }

    for con in &st.constraints {
        if con.kind.eq_ignore_ascii_case("PRIMARY KEY") {
            continue;
        }
        let cname = if con.name.is_empty() {
            String::new()
        } else {
            format!("CONSTRAINT {} ", quote_ident(db, &con.name))
        };
        if con.kind.eq_ignore_ascii_case("CHECK") && !con.expression.trim().is_empty() {
            let expr = con.expression.trim();
            let wrapped = if expr.starts_with('(') && expr.ends_with(')') {
                expr.to_string()
            } else {
                format!("({expr})")
            };
            body.push(format!("  {cname}CHECK {wrapped}"));
        } else if con.kind.eq_ignore_ascii_case("UNIQUE") {
            let expr = if !con.columns.is_empty() {
                format!(
                    "({})",
                    con.columns
                        .iter()
                        .map(|c| quote_ident(db, c))
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            } else {
                con.expression.clone()
            };
            if !expr.is_empty() {
                body.push(format!("  {cname}UNIQUE {expr}"));
            }
        } else if !con.expression.trim().is_empty() {
            body.push(format!("  {cname}{} {}", con.kind, con.expression.trim()));
        }
    }

    let mut ddl = format!("CREATE TABLE {qtable} (\n{}\n)", body.join(",\n"));

    if let Some(opts) = &st.options {
        if let Some(part) = opts.partition_by.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            ddl.push_str(&format!(" PARTITION BY {part}"));
        }
        if include_storage {
            match db {
                DatabaseType::Mysql => {
                    if let Some(eng) = opts.engine.as_deref().filter(|s| !s.is_empty()) {
                        ddl.push_str(&format!(" ENGINE={eng}"));
                    }
                    if let Some(cs) = opts.charset.as_deref().filter(|s| !s.is_empty()) {
                        ddl.push_str(&format!(" DEFAULT CHARSET={cs}"));
                    }
                    if let Some(col) = opts.collation.as_deref().filter(|s| !s.is_empty()) {
                        ddl.push_str(&format!(" COLLATE={col}"));
                    }
                    if let Some(ai) = opts.auto_increment.as_deref().filter(|s| !s.is_empty()) {
                        ddl.push_str(&format!(" AUTO_INCREMENT={ai}"));
                    }
                }
                DatabaseType::Postgres => {
                    if !opts.storage_parameters.is_empty() {
                        ddl.push_str(&format!("\nWITH ({})", opts.storage_parameters.join(", ")));
                    }
                    if let Some(ts) = opts.tablespace.as_deref().filter(|s| !s.is_empty()) {
                        ddl.push_str(&format!(" TABLESPACE {}", quote_ident(db, ts)));
                    }
                }
                DatabaseType::Sqlserver => {
                    if let Some(fg) = opts.tablespace.as_deref().filter(|s| !s.is_empty()) {
                        ddl.push_str(&format!(" ON {}", quote_ident(db, fg)));
                    }
                }
                _ => {
                    if !opts.storage_parameters.is_empty() {
                        ddl.push_str(&format!(" {}", opts.storage_parameters.join(", ")));
                    }
                }
            }
        }
    }

    if db == DatabaseType::Mysql && !st.comment.trim().is_empty() {
        ddl.push_str(&format!(" COMMENT={}", quote_literal(st.comment.trim())));
    }
    ddl.push(';');

    // Non-PK indexes
    for ix in &st.indexes {
        if ix.name.eq_ignore_ascii_case("PRIMARY")
            || ix.name.ends_with("_pkey")
            || ix.columns.trim().is_empty()
        {
            continue;
        }
        let uniq = if ix.unique { "UNIQUE " } else { "" };
        let mut stmt = format!(
            "\nCREATE {uniq}INDEX {} ON {qtable} ({})",
            quote_ident(db, &ix.name),
            ix.columns
        );
        if let Some(pred) = ix.predicate.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            stmt.push_str(&format!(" WHERE {pred}"));
        }
        stmt.push(';');
        ddl.push_str(&stmt);
    }

    // Comments (PG / DuckDB / Oracle / JDBC)
    if db != DatabaseType::Mysql && db != DatabaseType::Sqlite && db != DatabaseType::Rqlite {
        if !st.comment.trim().is_empty() {
            ddl.push_str(&format!(
                "\nCOMMENT ON TABLE {qtable} IS {};",
                quote_literal(st.comment.trim())
            ));
        }
        for col in &st.columns {
            if !col.comment.trim().is_empty() {
                ddl.push_str(&format!(
                    "\nCOMMENT ON COLUMN {qtable}.{} IS {};",
                    quote_ident(db, &col.name),
                    quote_literal(col.comment.trim())
                ));
            }
        }
    }

    NativeDdlResult {
        source: "reconstructed".into(),
        ddl,
        warnings: vec![
            "DDL was reconstructed from introspected metadata rather than native database catalog DDL.".into(),
        ],
        engine_detail: None,
    }
}

/// Strip engine-specific physical storage options from native DDL when `include_storage == false`.
pub fn strip_storage_clauses(db: DatabaseType, raw_ddl: &str) -> String {
    match db {
        DatabaseType::Mysql => strip_mysql_storage_options(raw_ddl),
        DatabaseType::Clickhouse => strip_clickhouse_storage_options(raw_ddl),
        DatabaseType::Sqlite | DatabaseType::Rqlite => strip_sqlite_storage_options(raw_ddl),
        DatabaseType::Postgres => strip_postgres_storage_options(raw_ddl),
        DatabaseType::Sqlserver => strip_sqlserver_storage_options(raw_ddl),
        _ => raw_ddl.trim().to_string(),
    }
}

/// Strip MySQL trailing table storage clauses (`ENGINE=...`, `AUTO_INCREMENT=...`,
/// `DEFAULT CHARSET=...`, `COLLATE=...`, `ROW_FORMAT=...`, `TABLESPACE=...`, `STATS_*`)
/// while preserving `COMMENT='...'` and `PARTITION BY ...`.
pub fn strip_mysql_storage_options(ddl: &str) -> String {
    let trimmed = ddl.trim();
    let has_semi = trimmed.ends_with(';');
    let body = trimmed.strip_suffix(';').unwrap_or(trimmed);

    // Find the closing ')' of the CREATE TABLE column/constraint list at paren depth 0.
    let mut depth = 0usize;
    let mut in_single = false;
    let mut in_backtick = false;
    let mut first_close = None;
    let chars: Vec<char> = body.chars().collect();
    let mut i = 0usize;
    while i < chars.len() {
        let c = chars[i];
        if in_single {
            if c == '\'' {
                if chars.get(i + 1) == Some(&'\'') {
                    i += 2;
                    continue;
                }
                in_single = false;
            }
        } else if in_backtick {
            if c == '`' {
                if chars.get(i + 1) == Some(&'`') {
                    i += 2;
                    continue;
                }
                in_backtick = false;
            }
        } else {
            match c {
                '\'' => in_single = true,
                '`' => in_backtick = true,
                '(' => depth += 1,
                ')' => {
                    if depth > 0 {
                        depth -= 1;
                        if depth == 0 && first_close.is_none() {
                            first_close = Some(i);
                            break;
                        }
                    }
                }
                _ => {}
            }
        }
        i += 1;
    }

    let Some(close_idx) = first_close else {
        return trimmed.to_string();
    };
    let head: String = chars[..=close_idx].iter().collect();
    let tail: String = chars[close_idx + 1..].iter().collect();

    // StarRocks / Apache Doris / SelectDB OLAP tables: preserve model keys
    // (`PRIMARY KEY`/`UNIQUE KEY`/`DUPLICATE KEY`/`AGGREGATE KEY`), comments,
    // `PARTITION BY`, and `DISTRIBUTED BY ...` bucketing, stripping ONLY the
    // trailing physical `PROPERTIES (...)` clause.
    if is_olap_mysql_tail(&tail) {
        let cleaned_tail = strip_olap_properties_clause(&tail);
        let mut out = head;
        if !cleaned_tail.is_empty() {
            if !cleaned_tail.starts_with([' ', '\n', '\r', '\t']) {
                out.push(' ');
            }
            out.push_str(&cleaned_tail);
        }
        let out = out.trim_end().to_string();
        return if has_semi { format!("{out};") } else { out };
    }

    // Preserve any PARTITION BY block at the end of `tail`.
    let tail_upper = tail.to_ascii_uppercase();
    let part_pos = tail_upper.find("/*!50100 PARTITION BY")
        .or_else(|| tail_upper.find("PARTITION BY"));
    let (opts_part, part_part) = match part_pos {
        Some(pos) => (&tail[..pos], &tail[pos..]),
        None => (tail.as_str(), ""),
    };

    // Preserve COMMENT='...' (with optional spaces around '=') while removing storage keys.
    let mut kept_opts = Vec::new();
    if let Some(comment_clause) = extract_mysql_table_comment(opts_part) {
        kept_opts.push(comment_clause);
    }

    let mut out = head;
    if !kept_opts.is_empty() {
        out.push(' ');
        out.push_str(&kept_opts.join(" "));
    }
    if !part_part.trim().is_empty() {
        out.push('\n');
        out.push_str(part_part.trim());
    }
    if has_semi {
        out.push(';');
    }
    out
}

/// Detect StarRocks / Doris / SelectDB OLAP table DDL tail (`ENGINE=OLAP` or `DISTRIBUTED BY`).
fn is_olap_mysql_tail(tail: &str) -> bool {
    let upper = tail.to_ascii_uppercase();
    if upper.contains("DISTRIBUTED BY") {
        return true;
    }
    let bytes = upper.as_bytes();
    let mut i = 0usize;
    while let Some(rel) = upper[i..].find("ENGINE") {
        let pos = i + rel;
        let before_ok = pos == 0 || !bytes[pos - 1].is_ascii_alphanumeric() && bytes[pos - 1] != b'_';
        let after_kw = pos + "ENGINE".len();
        if before_ok {
            let rest = upper[after_kw..].trim_start();
            if let Some(after_eq) = rest.strip_prefix('=') {
                let val = after_eq.trim_start();
                if let Some(rem) = val.strip_prefix("OLAP") {
                    if rem
                        .as_bytes()
                        .first()
                        .map_or(true, |b| !b.is_ascii_alphanumeric() && *b != b'_')
                    {
                        return true;
                    }
                }
            }
        }
        i = after_kw;
    }
    false
}

/// Strip the trailing top-level `PROPERTIES (...)` block from StarRocks / Doris / SelectDB DDL,
/// respecting quoted strings and nested parentheses while preserving all structural clauses.
fn strip_olap_properties_clause(tail: &str) -> String {
    let chars: Vec<char> = tail.chars().collect();
    let mut depth = 0usize;
    let mut in_single = false;
    let mut in_double = false;
    let mut in_backtick = false;
    let mut last_props_span: Option<(usize, usize)> = None;
    let mut i = 0usize;

    while i < chars.len() {
        let ch = chars[i];
        if in_single {
            if ch == '\\' && i + 1 < chars.len() {
                i += 2;
                continue;
            }
            if ch == '\'' {
                if chars.get(i + 1) == Some(&'\'') {
                    i += 2;
                    continue;
                }
                in_single = false;
            }
            i += 1;
            continue;
        }
        if in_double {
            if ch == '\\' && i + 1 < chars.len() {
                i += 2;
                continue;
            }
            if ch == '"' {
                if chars.get(i + 1) == Some(&'"') {
                    i += 2;
                    continue;
                }
                in_double = false;
            }
            i += 1;
            continue;
        }
        if in_backtick {
            if ch == '`' {
                if chars.get(i + 1) == Some(&'`') {
                    i += 2;
                    continue;
                }
                in_backtick = false;
            }
            i += 1;
            continue;
        }

        match ch {
            '\'' => {
                in_single = true;
                i += 1;
            }
            '"' => {
                in_double = true;
                i += 1;
            }
            '`' => {
                in_backtick = true;
                i += 1;
            }
            '(' => {
                depth += 1;
                i += 1;
            }
            ')' => {
                depth = depth.saturating_sub(1);
                i += 1;
            }
            _ if depth == 0 && (ch.is_ascii_alphabetic() || ch == '_') => {
                let start = i;
                while i < chars.len() && (chars[i].is_ascii_alphanumeric() || chars[i] == '_') {
                    i += 1;
                }
                let word: String = chars[start..i].iter().collect();
                if word.eq_ignore_ascii_case("PROPERTIES") {
                    let mut j = i;
                    while j < chars.len() && chars[j].is_whitespace() {
                        j += 1;
                    }
                    if chars.get(j) == Some(&'(') {
                        let mut pdepth = 1usize;
                        let mut ps = false;
                        let mut pd = false;
                        let mut pb = false;
                        j += 1;
                        while j < chars.len() && pdepth > 0 {
                            let c2 = chars[j];
                            if ps {
                                if c2 == '\\' && j + 1 < chars.len() {
                                    j += 2;
                                    continue;
                                }
                                if c2 == '\'' {
                                    if chars.get(j + 1) == Some(&'\'') {
                                        j += 2;
                                        continue;
                                    }
                                    ps = false;
                                }
                            } else if pd {
                                if c2 == '\\' && j + 1 < chars.len() {
                                    j += 2;
                                    continue;
                                }
                                if c2 == '"' {
                                    if chars.get(j + 1) == Some(&'"') {
                                        j += 2;
                                        continue;
                                    }
                                    pd = false;
                                }
                            } else if pb {
                                if c2 == '`' {
                                    if chars.get(j + 1) == Some(&'`') {
                                        j += 2;
                                        continue;
                                    }
                                    pb = false;
                                }
                            } else {
                                match c2 {
                                    '\'' => ps = true,
                                    '"' => pd = true,
                                    '`' => pb = true,
                                    '(' => pdepth += 1,
                                    ')' => pdepth -= 1,
                                    _ => {}
                                }
                            }
                            j += 1;
                        }
                        if pdepth == 0 {
                            last_props_span = Some((start, j));
                            i = j;
                        }
                    }
                }
            }
            _ => i += 1,
        }
    }

    let Some((start, end)) = last_props_span else {
        return tail.trim_end().to_string();
    };
    let before: String = chars[..start].iter().collect();
    let after: String = chars[end..].iter().collect();
    let before_trimmed = before.trim_end();
    let after_trimmed = after.trim();
    if after_trimmed.is_empty() {
        before_trimmed.to_string()
    } else if before_trimmed.is_empty() {
        after_trimmed.to_string()
    } else {
        format!("{before_trimmed}\n{after_trimmed}")
    }
}

fn extract_mysql_table_comment(opts: &str) -> Option<String> {
    let upper = opts.to_ascii_uppercase();
    let pos = upper.find("COMMENT")?;
    let rest = &opts[pos..];
    let eq_pos = rest.find('=')?;
    let after_eq = rest[eq_pos + 1..].trim_start();
    if !after_eq.starts_with('\'') {
        return None;
    }
    let mut end = 1usize;
    let bytes = after_eq.as_bytes();
    while end < bytes.len() {
        if bytes[end] == b'\\' && end + 1 < bytes.len() {
            end += 2;
            continue;
        }
        if bytes[end] == b'\'' {
            if bytes.get(end + 1) == Some(&b'\'') {
                end += 2;
                continue;
            }
            return Some(format!("COMMENT={}", &after_eq[..=end]));
        }
        end += 1;
    }
    None
}

/// Strip trailing `SETTINGS ...` clause from ClickHouse `SHOW CREATE TABLE` output.
pub fn strip_clickhouse_storage_options(ddl: &str) -> String {
    let trimmed = ddl.trim();
    let has_semi = trimmed.ends_with(';');
    let body = trimmed.strip_suffix(';').unwrap_or(trimmed);
    let upper = body.to_ascii_uppercase();
    let out = if let Some(pos) = upper.rfind("\nSETTINGS ")
        .or_else(|| upper.rfind(" SETTINGS "))
    {
        body[..pos].trim_end().to_string()
    } else {
        body.to_string()
    };
    if has_semi { format!("{out};") } else { out }
}

/// Strip SQLite physical table storage modifier `WITHOUT ROWID` when `include_storage == false`.
pub fn strip_sqlite_storage_options(ddl: &str) -> String {
    let mut lines = Vec::new();
    for stmt in ddl.split('\n') {
        let cleaned = strip_token_ci(stmt, "WITHOUT ROWID");
        lines.push(cleaned);
    }
    lines.join("\n").trim().to_string()
}

fn strip_token_ci(input: &str, needle: &str) -> String {
    let upper = input.to_ascii_uppercase();
    let needle_upper = needle.to_ascii_uppercase();
    let Some(pos) = upper.find(&needle_upper) else {
        return input.to_string();
    };
    let before = input[..pos].trim_end_matches(|c: char| c.is_whitespace() || c == ',');
    let after = input[pos + needle.len()..].trim_start_matches(|c: char| c == ' ' || c == '\t');
    let after = if after.starts_with(',') {
        after[1..].trim_start()
    } else {
        after
    };
    if after.is_empty() {
        before.to_string()
    } else if after.starts_with(';') {
        format!("{before}{after}")
    } else {
        format!("{before} {after}")
    }
}

/// Strip Postgres `WITH (...)` and `TABLESPACE ...` lines when `include_storage == false`.
pub fn strip_postgres_storage_options(ddl: &str) -> String {
    let mut out = ddl.trim().to_string();
    for line_prefix in ["WITH (", "TABLESPACE "] {
        if let Some(pos) = out.to_ascii_uppercase().find(&format!("\n{line_prefix}")) {
            let after = &out[pos + 1..];
            if let Some(semi) = after.find(';') {
                let tail = &after[semi..];
                out = format!("{}{}", out[..pos].trim_end(), tail);
            }
        }
    }
    out
}

/// Strip SQL Server `ON [PRIMARY]` / `TEXTIMAGE_ON [...]` filegroup suffixes when `include_storage == false`.
pub fn strip_sqlserver_storage_options(ddl: &str) -> String {
    let mut out = ddl.trim().to_string();
    for marker in [" TEXTIMAGE_ON ", " ON ["] {
        if let Some(pos) = out.to_ascii_uppercase().find(marker) {
            let after = &out[pos..];
            if let Some(semi) = after.find(';') {
                out = format!("{}{}", out[..pos].trim_end(), &after[semi..]);
            } else {
                out = out[..pos].trim_end().to_string();
            }
        }
    }
    out
}

/// Extract CHECK constraints from a SQLite `CREATE TABLE` DDL string (handles nested parentheses & quoted strings).
pub fn extract_sqlite_check_constraints(ddl: &str) -> Vec<ConstraintDef> {
    let mut out = Vec::new();
    let chars: Vec<char> = ddl.chars().collect();
    let upper: Vec<char> = ddl.to_ascii_uppercase().chars().collect();
    let mut i = 0usize;
    let mut in_single = false;
    let mut in_double = false;
    let mut check_seq = 0usize;

    while i < chars.len() {
        let c = chars[i];
        if in_single {
            if c == '\'' {
                if chars.get(i + 1) == Some(&'\'') { i += 2; continue; }
                in_single = false;
            }
            i += 1;
            continue;
        }
        if in_double {
            if c == '"' {
                if chars.get(i + 1) == Some(&'"') { i += 2; continue; }
                in_double = false;
            }
            i += 1;
            continue;
        }
        if c == '\'' { in_single = true; i += 1; continue; }
        if c == '"' { in_double = true; i += 1; continue; }

        // Look for optional `CONSTRAINT <name> CHECK (...)` or bare `CHECK (...)`.
        let mut constraint_name: Option<String> = None;
        let saved_i = i;
        if match_keyword_at(&upper, i, "CONSTRAINT") {
            let mut j = i + "CONSTRAINT".len();
            while j < chars.len() && chars[j].is_whitespace() { j += 1; }
            if let Some((name, after_name)) = read_ident_at(&chars, j) {
                let mut k = after_name;
                while k < chars.len() && chars[k].is_whitespace() { k += 1; }
                if match_keyword_at(&upper, k, "CHECK") {
                    constraint_name = Some(name);
                    i = k;
                }
            }
        }

        if match_keyword_at(&upper, i, "CHECK") {
            let mut j = i + "CHECK".len();
            while j < chars.len() && chars[j].is_whitespace() { j += 1; }
            if j < chars.len() && chars[j] == '(' {
                if let Some((expr, after_close)) = read_balanced_parens(&chars, j) {
                    check_seq += 1;
                    out.push(ConstraintDef {
                        name: constraint_name.unwrap_or_else(|| format!("check_{check_seq}")),
                        kind: "CHECK".into(),
                        expression: expr.trim().to_string(),
                        columns: Vec::new(),
                        enforced: Some(true),
                    });
                    i = after_close;
                    continue;
                }
            }
            i = saved_i + 1;
            continue;
        }

        i += 1;
    }

    out
}

/// Extract the `WHERE <predicate>` clause from a SQLite `CREATE INDEX` DDL statement if partial.
pub fn extract_index_where_predicate(ddl: &str) -> Option<String> {
    let chars: Vec<char> = ddl.chars().collect();
    let upper: Vec<char> = ddl.to_ascii_uppercase().chars().collect();
    let mut depth = 0usize;
    let mut in_single = false;
    let mut in_double = false;
    let mut i = 0usize;
    while i < chars.len() {
        let c = chars[i];
        if in_single {
            if c == '\'' {
                if chars.get(i + 1) == Some(&'\'') { i += 2; continue; }
                in_single = false;
            }
        } else if in_double {
            if c == '"' {
                if chars.get(i + 1) == Some(&'"') { i += 2; continue; }
                in_double = false;
            }
        } else {
            match c {
                '\'' => in_single = true,
                '"' => in_double = true,
                '(' => depth += 1,
                ')' => depth = depth.saturating_sub(1),
                _ if depth == 0 && match_keyword_at(&upper, i, "WHERE") => {
                    let pred = ddl[i + "WHERE".len()..].trim().trim_end_matches(';').trim();
                    if !pred.is_empty() {
                        return Some(pred.to_string());
                    }
                }
                _ => {}
            }
        }
        i += 1;
    }
    None
}

/// Build structured `IndexColumnDef` list from a comma-separated column spec and known table columns.
pub fn build_index_column_defs(columns_csv: &str, table_columns: &[ColumnDef]) -> Vec<IndexColumnDef> {
    columns_csv
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|raw| {
            let upper = raw.to_ascii_uppercase();
            let (base, order) = if upper.ends_with(" DESC") {
                (&raw[..raw.len() - 5], Some("DESC".to_string()))
            } else if upper.ends_with(" ASC") {
                (&raw[..raw.len() - 4], Some("ASC".to_string()))
            } else {
                (raw, None)
            };
            let trimmed = base.trim();
            let unquoted = trimmed.trim_matches(|c| matches!(c, '"' | '`' | '[' | ']'));
            let is_expr = unquoted.contains('(') || unquoted.contains(')') || unquoted.contains(' ');
            if is_expr {
                IndexColumnDef {
                    name: unquoted.to_string(),
                    order,
                    nullable: None,
                    expression: Some(trimmed.to_string()),
                }
            } else {
                let nullable = table_columns
                    .iter()
                    .find(|c| c.name.eq_ignore_ascii_case(unquoted))
                    .map(|c| c.nullable);
                IndexColumnDef {
                    name: unquoted.to_string(),
                    order,
                    nullable,
                    expression: None,
                }
            }
        })
        .collect()
}

fn match_keyword_at(upper: &[char], idx: usize, kw: &str) -> bool {
    let kw_chars: Vec<char> = kw.chars().collect();
    if idx + kw_chars.len() > upper.len() {
        return false;
    }
    if idx > 0 && (upper[idx - 1].is_ascii_alphanumeric() || upper[idx - 1] == '_') {
        return false;
    }
    if upper[idx..idx + kw_chars.len()] != kw_chars[..] {
        return false;
    }
    if let Some(&after) = upper.get(idx + kw_chars.len()) {
        if after.is_ascii_alphanumeric() || after == '_' {
            return false;
        }
    }
    true
}

fn read_ident_at(chars: &[char], start: usize) -> Option<(String, usize)> {
    if start >= chars.len() {
        return None;
    }
    let q = chars[start];
    if matches!(q, '"' | '`' | '[') {
        let close = if q == '[' { ']' } else { q };
        let mut i = start + 1;
        let mut name = String::new();
        while i < chars.len() {
            if chars[i] == close {
                if close != ']' && chars.get(i + 1) == Some(&close) {
                    name.push(close);
                    i += 2;
                    continue;
                }
                return Some((name, i + 1));
            }
            name.push(chars[i]);
            i += 1;
        }
        None
    } else if chars[start].is_ascii_alphabetic() || chars[start] == '_' {
        let mut i = start;
        while i < chars.len() && (chars[i].is_ascii_alphanumeric() || chars[i] == '_') {
            i += 1;
        }
        Some((chars[start..i].iter().collect(), i))
    } else {
        None
    }
}

fn read_balanced_parens(chars: &[char], start: usize) -> Option<(String, usize)> {
    if chars.get(start) != Some(&'(') {
        return None;
    }
    let mut depth = 0usize;
    let mut in_single = false;
    let mut in_double = false;
    let mut i = start;
    while i < chars.len() {
        let c = chars[i];
        if in_single {
            if c == '\'' {
                if chars.get(i + 1) == Some(&'\'') { i += 2; continue; }
                in_single = false;
            }
        } else if in_double {
            if c == '"' {
                if chars.get(i + 1) == Some(&'"') { i += 2; continue; }
                in_double = false;
            }
        } else {
            match c {
                '\'' => in_single = true,
                '"' => in_double = true,
                '(' => depth += 1,
                ')' => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        return Some((chars[start..=i].iter().collect(), i + 1));
                    }
                }
                _ => {}
            }
        }
        i += 1;
    }
    None
}

/// Introspect incoming (`referenced_by`) and outgoing (`depends_on`) dependencies for a database object.
pub async fn object_dependencies_for(
    driver: &dyn Driver,
    schema: &str,
    name: &str,
    _object_type: Option<&str>,
) -> Result<Vec<ObjectDependency>, DbError> {
    let mut deps: Vec<ObjectDependency> = Vec::new();
    let mut seen: HashSet<(String, String, String, String)> = HashSet::new();
    let mut push_dep = |direction: &str, s: String, n: String, ty: &str, detail: Option<String>| {
        if n.is_empty() {
            return;
        }
        let key = (direction.to_string(), s.clone(), n.clone(), ty.to_string());
        if seen.insert(key) {
            deps.push(ObjectDependency {
                direction: direction.to_string(),
                schema: s,
                name: n,
                object_type: ty.to_string(),
                detail,
            });
        }
    };

    let eff_schema = if schema.is_empty() {
        match driver.db_type() {
            DatabaseType::Sqlite | DatabaseType::Duckdb | DatabaseType::Rqlite => "main",
            DatabaseType::Postgres => "public",
            DatabaseType::Sqlserver => "dbo",
            _ => "",
        }
    } else {
        schema
    };

    // 1. Engine-specific rich catalog queries (Postgres pg_depend, MySQL/SQLServer/SQLite views/triggers)
    match driver.db_type() {
        DatabaseType::Postgres => {
            let s_lit = quote_literal(eff_schema);
            let n_lit = quote_literal(name);
            // Views / materialized views referencing this table
            let ref_views_sql = format!(
                "SELECT DISTINCT dep_ns.nspname, dep_cl.relname, \
                 CASE dep_cl.relkind WHEN 'm' THEN 'MATERIALIZED VIEW' ELSE 'VIEW' END \
                 FROM pg_depend d \
                 JOIN pg_rewrite rw ON rw.oid = d.objid \
                 JOIN pg_class dep_cl ON dep_cl.oid = rw.ev_class \
                 JOIN pg_namespace dep_ns ON dep_ns.oid = dep_cl.relnamespace \
                 JOIN pg_class src_cl ON src_cl.oid = d.refobjid \
                 JOIN pg_namespace src_ns ON src_ns.oid = src_cl.relnamespace \
                 WHERE src_ns.nspname = {s_lit} AND src_cl.relname = {n_lit} \
                   AND dep_cl.oid <> src_cl.oid AND dep_cl.relkind IN ('v', 'm')"
            );
            if let Ok(res) = driver.query(&ref_views_sql, 200).await {
                for row in res.rows {
                    let ds = row.first().and_then(|v| v.as_str()).unwrap_or(eff_schema).to_string();
                    let dn = row.get(1).and_then(|v| v.as_str()).unwrap_or("").to_string();
                    let dt = row.get(2).and_then(|v| v.as_str()).unwrap_or("VIEW");
                    push_dep("referenced_by", ds, dn, dt, None);
                }
            }
        }
        DatabaseType::Sqlite | DatabaseType::Rqlite => {
            let ns = quote_ident(DatabaseType::Sqlite, eff_schema);
            let pattern = quote_literal(&format!("%{name}%"));
            let self_lit = quote_literal(name);
            let sql = format!(
                "SELECT type, name, sql FROM {ns}.sqlite_master \
                 WHERE type IN ('view', 'trigger') AND name <> {self_lit} \
                   AND sql IS NOT NULL AND lower(sql) LIKE lower({pattern}) \
                 ORDER BY type, name"
            );
            if let Ok(res) = driver.query(&sql, 200).await {
                for row in res.rows {
                    let ty = row.first().and_then(|v| v.as_str()).unwrap_or("VIEW").to_ascii_uppercase();
                    let dn = row.get(1).and_then(|v| v.as_str()).unwrap_or("").to_string();
                    push_dep("referenced_by", eff_schema.to_string(), dn, &ty, None);
                }
            }
        }
        DatabaseType::Duckdb => {
            let s_lit = quote_literal(eff_schema);
            let n_lit = quote_literal(name);
            let pattern = quote_literal(&format!("%{name}%"));
            let sql = format!(
                "SELECT schema_name, view_name FROM duckdb_views() \
                 WHERE NOT internal AND schema_name = {s_lit} AND view_name <> {n_lit} \
                   AND lower(sql) LIKE lower({pattern}) ORDER BY view_name"
            );
            if let Ok(res) = driver.query(&sql, 200).await {
                for row in res.rows {
                    let ds = row.first().and_then(|v| v.as_str()).unwrap_or(eff_schema).to_string();
                    let dn = row.get(1).and_then(|v| v.as_str()).unwrap_or("").to_string();
                    push_dep("referenced_by", ds, dn, "VIEW", None);
                }
            }
        }
        DatabaseType::Mysql => {
            let s_lit = quote_literal(eff_schema);
            let pattern = quote_literal(&format!("%{name}%"));
            let sql = format!(
                "SELECT TABLE_SCHEMA, TABLE_NAME FROM information_schema.VIEWS \
                 WHERE TABLE_SCHEMA = {s_lit} AND LOWER(VIEW_DEFINITION) LIKE LOWER({pattern}) \
                 ORDER BY TABLE_NAME"
            );
            if let Ok(res) = driver.query(&sql, 200).await {
                for row in res.rows {
                    let ds = row.first().and_then(|v| v.as_str()).unwrap_or(eff_schema).to_string();
                    let dn = row.get(1).and_then(|v| v.as_str()).unwrap_or("").to_string();
                    if !dn.eq_ignore_ascii_case(name) {
                        push_dep("referenced_by", ds, dn, "VIEW", None);
                    }
                }
            }
        }
        DatabaseType::Sqlserver => {
            let s_lit = quote_literal(eff_schema);
            let n_lit = quote_literal(name);
            let sql = format!(
                "SELECT OBJECT_SCHEMA_NAME(referencing_id), OBJECT_NAME(referencing_id), o.type_desc \
                 FROM sys.sql_expression_dependencies d \
                 JOIN sys.objects o ON o.object_id = d.referencing_id \
                 WHERE d.referenced_id = OBJECT_ID({s_lit} + '.' + {n_lit})"
            );
            if let Ok(res) = driver.query(&sql, 200).await {
                for row in res.rows {
                    let ds = row.first().and_then(|v| v.as_str()).unwrap_or(eff_schema).to_string();
                    let dn = row.get(1).and_then(|v| v.as_str()).unwrap_or("").to_string();
                    let dt = row.get(2).and_then(|v| v.as_str()).unwrap_or("OBJECT");
                    push_dep("referenced_by", ds, dn, dt, None);
                }
            }
        }
        _ => {}
    }

    // 2. Foreign-key dependencies (both directions) via ER relations + own table_structure
    if let Ok(rels) = driver.er_relations(eff_schema).await {
        for rel in rels {
            if rel.from.eq_ignore_ascii_case(name) {
                let to_s = rel.to_schema.clone().unwrap_or_else(|| eff_schema.to_string());
                let detail = rel
                    .constraint_id
                    .as_deref()
                    .map(|c| format!("{c} ({} -> {})", rel.from_col, rel.to_col));
                push_dep("depends_on", to_s, rel.to.clone(), "TABLE", detail);
            }
            if rel.to.eq_ignore_ascii_case(name) {
                let from_s = rel.from_schema.clone().unwrap_or_else(|| eff_schema.to_string());
                let detail = Some(format!(
                    "{} ({} -> {})",
                    rel.constraint_id.as_deref().unwrap_or("FK"),
                    rel.from_col,
                    rel.to_col
                ));
                push_dep("referenced_by", from_s, rel.from, "FOREIGN KEY", detail);
            }
        }
    }

    // 3. Triggers on this table (if not already captured)
    if let Ok(st) = driver.table_structure(eff_schema, name).await {
        for trg in st.triggers {
            let detail = match (&trg.timing, &trg.event) {
                (Some(t), Some(e)) => Some(format!("{t} {e}")),
                (Some(t), None) => Some(t.clone()),
                (None, Some(e)) => Some(e.clone()),
                _ => None,
            };
            push_dep("referenced_by", eff_schema.to_string(), trg.name, "TRIGGER", detail);
        }
    }

    Ok(deps)
}

/// Introspect storage & row statistics for a table across supported engines.
pub async fn table_stats_for(
    driver: &dyn Driver,
    schema: &str,
    table: &str,
) -> Result<TableStats, DbError> {
    let eff_schema = if schema.is_empty() {
        match driver.db_type() {
            DatabaseType::Sqlite | DatabaseType::Duckdb | DatabaseType::Rqlite => "main",
            DatabaseType::Postgres => "public",
            DatabaseType::Sqlserver => "dbo",
            _ => "",
        }
    } else {
        schema
    };

    let mut stats = TableStats {
        schema: eff_schema.to_string(),
        table: table.to_string(),
        ..Default::default()
    };

    match driver.db_type() {
        DatabaseType::Postgres => {
            let s_lit = quote_literal(eff_schema);
            let t_lit = quote_literal(table);
            let sql = format!(
                "SELECT c.reltuples::bigint, \
                 pg_table_size(c.oid)::bigint, \
                 pg_indexes_size(c.oid)::bigint, \
                 pg_total_relation_size(c.oid)::bigint, \
                 obj_description(c.oid, 'pg_class') \
                 FROM pg_class c \
                 JOIN pg_namespace n ON n.oid = c.relnamespace \
                 WHERE n.nspname = {s_lit} AND c.relname = {t_lit} LIMIT 1"
            );
            if let Ok(res) = driver.query(&sql, 1).await {
                if let Some(row) = res.rows.first() {
                    stats.row_count_estimate = value_as_i64(row.first()).filter(|v| *v >= 0);
                    stats.table_size_bytes = value_as_i64(row.get(1));
                    stats.index_size_bytes = value_as_i64(row.get(2));
                    stats.total_size_bytes = value_as_i64(row.get(3));
                    stats.comment = row.get(4).and_then(|v| v.as_str()).map(str::to_string);
                }
            }
            stats.engine = Some("PostgreSQL".into());
        }
        DatabaseType::Mysql => {
            let s_lit = quote_literal(eff_schema);
            let t_lit = quote_literal(table);
            let sql = format!(
                "SELECT TABLE_ROWS, DATA_LENGTH, INDEX_LENGTH, ENGINE, TABLE_COMMENT, AUTO_INCREMENT \
                 FROM information_schema.TABLES \
                 WHERE TABLE_SCHEMA = {s_lit} AND TABLE_NAME = {t_lit} LIMIT 1"
            );
            if let Ok(res) = driver.query(&sql, 1).await {
                if let Some(row) = res.rows.first() {
                    stats.row_count_estimate = value_as_i64(row.first());
                    stats.table_size_bytes = value_as_i64(row.get(1));
                    stats.index_size_bytes = value_as_i64(row.get(2));
                    if let (Some(d), Some(i)) = (stats.table_size_bytes, stats.index_size_bytes) {
                        stats.total_size_bytes = Some(d + i);
                    }
                    stats.engine = row.get(3).and_then(|v| v.as_str()).map(str::to_string);
                    stats.comment = row.get(4).and_then(|v| v.as_str()).filter(|s| !s.is_empty()).map(str::to_string);
                    if let Some(ai) = value_as_i64(row.get(5)) {
                        stats.extra.push(("AUTO_INCREMENT".into(), ai.to_string()));
                    }
                }
            }
        }
        DatabaseType::Sqlite | DatabaseType::Rqlite => {
            let qtable = qualified_table(DatabaseType::Sqlite, true, Some(eff_schema), table);
            if let Ok(res) = driver.query(&format!("SELECT COUNT(*) FROM {qtable}"), 1).await {
                stats.row_count_estimate = res.rows.first().and_then(|r| value_as_i64(r.first()));
            }
            // Optional dbstat virtual table when compiled in
            let dbstat_sql = format!(
                "SELECT SUM(pgsize) FROM dbstat WHERE name = {}",
                quote_literal(table)
            );
            if let Ok(res) = driver.query(&dbstat_sql, 1).await {
                if let Some(sz) = res.rows.first().and_then(|r| value_as_i64(r.first())) {
                    stats.table_size_bytes = Some(sz);
                    stats.total_size_bytes = Some(sz);
                }
            }
            stats.engine = Some("SQLite".into());
        }
        DatabaseType::Duckdb => {
            let s_lit = quote_literal(eff_schema);
            let t_lit = quote_literal(table);
            let sql = format!(
                "SELECT estimated_size, comment FROM duckdb_tables() \
                 WHERE schema_name = {s_lit} AND table_name = {t_lit} LIMIT 1"
            );
            if let Ok(res) = driver.query(&sql, 1).await {
                if let Some(row) = res.rows.first() {
                    stats.row_count_estimate = value_as_i64(row.first());
                    stats.comment = row.get(1).and_then(|v| v.as_str()).filter(|s| !s.is_empty()).map(str::to_string);
                }
            }
            let qtable = qualified_table(DatabaseType::Duckdb, true, Some(eff_schema), table);
            if let Ok(res) = driver.query(&format!("SELECT COUNT(*) FROM {qtable}"), 1).await {
                if let Some(cnt) = res.rows.first().and_then(|r| value_as_i64(r.first())) {
                    stats.row_count_estimate = Some(cnt);
                }
            }
            stats.engine = Some("DuckDB".into());
        }
        DatabaseType::Clickhouse => {
            let s_lit = quote_literal(eff_schema);
            let t_lit = quote_literal(table);
            let sql = format!(
                "SELECT total_rows, total_bytes, engine, comment FROM system.tables \
                 WHERE database = {s_lit} AND name = {t_lit} LIMIT 1"
            );
            if let Ok(res) = driver.query(&sql, 1).await {
                if let Some(row) = res.rows.first() {
                    stats.row_count_estimate = value_as_i64(row.first());
                    stats.table_size_bytes = value_as_i64(row.get(1));
                    stats.total_size_bytes = stats.table_size_bytes;
                    stats.engine = row.get(2).and_then(|v| v.as_str()).map(str::to_string);
                    stats.comment = row.get(3).and_then(|v| v.as_str()).filter(|s| !s.is_empty()).map(str::to_string);
                }
            }
        }
        DatabaseType::Sqlserver => {
            let s_lit = quote_literal(eff_schema);
            let t_lit = quote_literal(table);
            let sql = format!(
                "SELECT SUM(p.rows), SUM(a.used_pages) * 8192, SUM(a.total_pages) * 8192 \
                 FROM sys.partitions p \
                 JOIN sys.allocation_units a ON p.partition_id = a.container_id \
                 WHERE p.object_id = OBJECT_ID({s_lit} + '.' + {t_lit}) AND p.index_id IN (0, 1)"
            );
            if let Ok(res) = driver.query(&sql, 1).await {
                if let Some(row) = res.rows.first() {
                    stats.row_count_estimate = value_as_i64(row.first());
                    stats.table_size_bytes = value_as_i64(row.get(1));
                    stats.total_size_bytes = value_as_i64(row.get(2));
                }
            }
            stats.engine = Some("SQL Server".into());
        }
        DatabaseType::Jdbc => {
            let qtable = qualified_table(DatabaseType::Jdbc, !eff_schema.is_empty(), Some(eff_schema), table);
            if let Ok(res) = driver.query(&format!("SELECT COUNT(*) FROM {qtable}"), 1).await {
                stats.row_count_estimate = res.rows.first().and_then(|r| value_as_i64(r.first()));
            }
            stats.engine = driver.driver_profile().map(str::to_string).or_else(|| Some("JDBC".into()));
        }
        _ => {}
    }

    if let Ok(st) = driver.table_structure(eff_schema, table).await {
        stats.extra.push(("Columns".into(), st.columns.len().to_string()));
        stats.extra.push(("Indexes".into(), st.indexes.len().to_string()));
        stats.extra.push(("Constraints".into(), st.constraints.len().to_string()));
        if !st.partitions.is_empty() {
            stats.extra.push(("Partitions".into(), st.partitions.len().to_string()));
        }
        if stats.comment.as_deref().unwrap_or("").is_empty() && !st.comment.is_empty() {
            stats.comment = Some(st.comment);
        }
    }

    Ok(stats)
}

fn value_as_i64(v: Option<&serde_json::Value>) -> Option<i64> {
    let v = v?;
    v.as_i64()
        .or_else(|| v.as_u64().and_then(|u| i64::try_from(u).ok()))
        .or_else(|| v.as_str().and_then(|s| s.trim().parse::<i64>().ok()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::driver::{ColumnDef, ForeignKeyDef, IndexDef, TableOptions};

    #[test]
    fn mysql_storage_stripper_removes_engine_charset_and_keeps_comment_and_partition() {
        let raw = "CREATE TABLE `orders` (\n  `id` bigint NOT NULL,\n  `amount` decimal(12,2) NOT NULL,\n  CONSTRAINT `chk_amt` CHECK ((`amount` >= 0))\n) ENGINE=InnoDB AUTO_INCREMENT=1042 DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_0900_ai_ci COMMENT='订单主表'\n/*!50100 PARTITION BY RANGE (year(`created_at`)) (PARTITION p2026 VALUES LESS THAN (2027)) */;";
        let stripped = strip_mysql_storage_options(raw);
        assert!(stripped.contains("CHECK ((`amount` >= 0))"), "{stripped}");
        assert!(stripped.contains("COMMENT='订单主表'"), "{stripped}");
        assert!(stripped.contains("PARTITION BY RANGE"), "{stripped}");
        assert!(!stripped.contains("ENGINE=InnoDB"), "{stripped}");
        assert!(!stripped.contains("AUTO_INCREMENT=1042"), "{stripped}");
        assert!(!stripped.contains("DEFAULT CHARSET"), "{stripped}");
    }

    #[test]
    fn sqlite_check_and_partial_index_extractors_handle_nested_parens() {
        let ddl = r#"CREATE TABLE "orders" (
            id INTEGER PRIMARY KEY,
            amount REAL NOT NULL CONSTRAINT "chk_amount_pos" CHECK (amount >= 0 AND (amount < 1000000)),
            status TEXT CHECK (status IN ('open', 'paid', 'cancelled'))
        ) WITHOUT ROWID"#;
        let checks = extract_sqlite_check_constraints(ddl);
        assert_eq!(checks.len(), 2, "{checks:?}");
        assert_eq!(checks[0].name, "chk_amount_pos");
        assert_eq!(checks[0].kind, "CHECK");
        assert!(checks[0].expression.contains("amount >= 0"));
        assert_eq!(checks[1].name, "check_2");
        assert!(checks[1].expression.contains("'paid'"));

        let stripped = strip_sqlite_storage_options(ddl);
        assert!(!stripped.to_ascii_uppercase().contains("WITHOUT ROWID"), "{stripped}");
        assert!(stripped.contains("chk_amount_pos"), "{stripped}");

        let idx_ddl = r#"CREATE UNIQUE INDEX "uq_active_email" ON "users" ("email") WHERE "deleted_at" IS NULL;"#;
        assert_eq!(
            extract_index_where_predicate(idx_ddl).as_deref(),
            Some(r#""deleted_at" IS NULL"#)
        );
    }

    #[test]
    fn clickhouse_and_postgres_storage_strippers_toggle_storage_clauses() {
        let ch = "CREATE TABLE analytics.events (`id` UInt64) ENGINE = MergeTree() PARTITION BY toYYYYMM(ts) ORDER BY id SETTINGS index_granularity = 8192";
        let ch_stripped = strip_clickhouse_storage_options(ch);
        assert!(ch_stripped.contains("PARTITION BY toYYYYMM(ts)"), "{ch_stripped}");
        assert!(!ch_stripped.contains("SETTINGS index_granularity"), "{ch_stripped}");

        let pg = "CREATE TABLE \"public\".\"orders\" (\n  \"id\" bigint NOT NULL\n) PARTITION BY RANGE (created_at)\nWITH (fillfactor = 90)\nTABLESPACE pg_default;";
        let pg_stripped = strip_postgres_storage_options(pg);
        assert!(pg_stripped.contains("PARTITION BY RANGE"), "{pg_stripped}");
        assert!(!pg_stripped.contains("fillfactor"), "{pg_stripped}");
        assert!(!pg_stripped.contains("TABLESPACE"), "{pg_stripped}");
    }

    #[test]
    fn reconstructed_ddl_marks_source_and_honors_include_storage() {
        let st = TableStructure {
            comment: "Orders ledger".into(),
            columns: vec![
                ColumnDef { name: "id".into(), type_name: "bigint".into(), nullable: false, default: None, key: "PK".into(), comment: "PK".into() },
                ColumnDef { name: "amount".into(), type_name: "numeric(12,2)".into(), nullable: false, default: Some("0".into()), key: String::new(), comment: String::new() },
            ],
            indexes: vec![IndexDef {
                name: "idx_orders_amount".into(),
                columns: "amount".into(),
                unique: false,
                method: "btree".into(),
                column_defs: vec![],
                predicate: Some("amount > 0".into()),
            }],
            fks: vec![ForeignKeyDef {
                column: "id".into(),
                references: "public.customers.id".into(),
                on_delete: "RESTRICT".into(),
                on_update: "NO ACTION".into(),
                constraint_name: Some("fk_orders_cust".into()),
            }],
            triggers: vec![],
            constraints: vec![ConstraintDef {
                name: "chk_pos".into(),
                kind: "CHECK".into(),
                expression: "amount >= 0".into(),
                columns: vec!["amount".into()],
                enforced: Some(true),
            }],
            partitions: vec![],
            options: Some(TableOptions {
                tablespace: Some("pg_default".into()),
                partition_by: Some("RANGE (created_at)".into()),
                storage_parameters: vec!["fillfactor=90".into()],
                ..Default::default()
            }),
        };

        let with_st = reconstruct_table_ddl(DatabaseType::Postgres, Some("public"), "orders", &st, true);
        assert_eq!(with_st.source, "reconstructed");
        assert!(!with_st.warnings.is_empty());
        assert!(with_st.ddl.contains("CHECK (amount >= 0)"), "{}", with_st.ddl);
        assert!(with_st.ddl.contains("PARTITION BY RANGE (created_at)"), "{}", with_st.ddl);
        assert!(with_st.ddl.contains("WITH (fillfactor=90)"), "{}", with_st.ddl);
        assert!(with_st.ddl.contains("TABLESPACE \"pg_default\""), "{}", with_st.ddl);
        assert!(with_st.ddl.contains("COMMENT ON TABLE"), "{}", with_st.ddl);
        assert!(with_st.ddl.contains("WHERE amount > 0"), "{}", with_st.ddl);

        let no_st = reconstruct_table_ddl(DatabaseType::Postgres, Some("public"), "orders", &st, false);
        assert_eq!(no_st.source, "reconstructed");
        assert!(!no_st.ddl.contains("fillfactor"), "{}", no_st.ddl);
        assert!(!no_st.ddl.contains("TABLESPACE"), "{}", no_st.ddl);
    }

    #[test]
    fn build_index_column_defs_tracks_order_nullability_and_expressions() {
        let cols = vec![
            ColumnDef { name: "org_id".into(), type_name: "int".into(), nullable: false, default: None, key: String::new(), comment: String::new() },
            ColumnDef { name: "email".into(), type_name: "text".into(), nullable: true, default: None, key: String::new(), comment: String::new() },
        ];
        let defs = build_index_column_defs("org_id DESC, email ASC, lower(email)", &cols);
        assert_eq!(defs.len(), 3);
        assert_eq!(defs[0].name, "org_id");
        assert_eq!(defs[0].order.as_deref(), Some("DESC"));
        assert_eq!(defs[0].nullable, Some(false));
        assert_eq!(defs[0].expression, None);

        assert_eq!(defs[1].name, "email");
        assert_eq!(defs[1].order.as_deref(), Some("ASC"));
        assert_eq!(defs[1].nullable, Some(true));

        assert_eq!(defs[2].expression.as_deref(), Some("lower(email)"));
    }

    #[test]
    fn mysql_storage_stripper_preserves_olap_keys_and_distribution_while_stripping_properties() {
        let starrocks = concat!(
            "CREATE TABLE `users` (\n",
            "  `id` int(11) NOT NULL COMMENT \"\",\n",
            "  `name` varchar(64) NULL COMMENT \"\"\n",
            ") ENGINE=OLAP\n",
            "PRIMARY KEY(`id`)\n",
            "COMMENT \"user table\"\n",
            "DISTRIBUTED BY HASH(`id`) BUCKETS 1\n",
            "PROPERTIES (\n",
            "\"compression\" = \"LZ4\",\n",
            "\"replication_num\" = \"1\"\n",
            ");"
        );
        let stripped_sr = strip_mysql_storage_options(starrocks);
        assert!(stripped_sr.contains("PRIMARY KEY(`id`)"), "{stripped_sr}");
        assert!(stripped_sr.contains("DISTRIBUTED BY HASH(`id`) BUCKETS 1"), "{stripped_sr}");
        assert!(stripped_sr.contains("COMMENT \"user table\""), "{stripped_sr}");
        assert!(!stripped_sr.contains("PROPERTIES"), "{stripped_sr}");
        assert!(!stripped_sr.contains("replication_num"), "{stripped_sr}");
        assert!(stripped_sr.ends_with(';'), "{stripped_sr}");

        let doris = concat!(
            "CREATE TABLE `orders` (\n",
            "  `id` INT NOT NULL,\n",
            "  `dt` DATE NOT NULL\n",
            ") ENGINE=OLAP\n",
            "UNIQUE KEY(`id`, `dt`)\n",
            "PARTITION BY RANGE(`dt`) (PARTITION p2026 VALUES [(\"2026-01-01\"), (\"2027-01-01\")))\n",
            "DISTRIBUTED BY HASH(`id`) BUCKETS 4\n",
            "PROPERTIES (\n",
            "\"replication_allocation\" = \"tag.location.default: 1\",\n",
            "\"storage_format\" = \"V2\"\n",
            ");"
        );
        let stripped_doris = strip_mysql_storage_options(doris);
        assert!(stripped_doris.contains("UNIQUE KEY(`id`, `dt`)"), "{stripped_doris}");
        assert!(stripped_doris.contains("PARTITION BY RANGE(`dt`)"), "{stripped_doris}");
        assert!(stripped_doris.contains("DISTRIBUTED BY HASH(`id`) BUCKETS 4"), "{stripped_doris}");
        assert!(!stripped_doris.contains("PROPERTIES"), "{stripped_doris}");
        assert!(!stripped_doris.contains("storage_format"), "{stripped_doris}");

        let agg_and_dup = concat!(
            "CREATE TABLE `metrics` (\n",
            "  `ts` datetime NOT NULL,\n",
            "  `k` bigint NOT NULL\n",
            ")\n",
            "AGGREGATE KEY(`ts`, `k`)\n",
            "DISTRIBUTED BY RANDOM BUCKETS 2\n",
            "PROPERTIES (\"replication_num\" = \"1\")"
        );
        let stripped_agg = strip_mysql_storage_options(agg_and_dup);
        assert!(stripped_agg.contains("AGGREGATE KEY(`ts`, `k`)"), "{stripped_agg}");
        assert!(stripped_agg.contains("DISTRIBUTED BY RANDOM BUCKETS 2"), "{stripped_agg}");
        assert!(!stripped_agg.contains("PROPERTIES"), "{stripped_agg}");
        assert!(!stripped_agg.ends_with(';'), "{stripped_agg}");

        let dup = "CREATE TABLE `events` (`id` bigint NOT NULL) ENGINE=OLAP DUPLICATE KEY(`id`) DISTRIBUTED BY HASH(`id`) BUCKETS 1 PROPERTIES (\"replication_num\" = \"1\");";
        let stripped_dup = strip_mysql_storage_options(dup);
        assert!(stripped_dup.contains("DUPLICATE KEY(`id`)"), "{stripped_dup}");
        assert!(stripped_dup.contains("DISTRIBUTED BY HASH(`id`) BUCKETS 1"), "{stripped_dup}");
        assert!(!stripped_dup.contains("PROPERTIES"), "{stripped_dup}");
    }
}
