//! SQL 文件批量执行的可单测纯逻辑（对齐 dbx crates/dbx-core/src/sql.rs 的语句切分 +
//! sql_file_import.rs 的「逐句执行 + 进度 + 错误恢复」编排语义）。
//!
//! 本模块只放**纯函数 / 纯数据**（重点 TDD）:
//!   - `SqlStatementSplitter`：流式语句切分器，正确处理单/双引号、反引号、行/块注释、
//!     PG 的 `$$ ... $$` dollar-quote、MySQL 的 `#` 行注释，以及 `;` 分隔符。
//!   - `statement_summary`：把多行语句压成单行短摘要，供进度展示。
//!   - `decide_statement_error`：单条语句失败后的「继续 / 中止」决策（continue_on_error）。
//!
//! 真实「逐句走驱动 query 执行 + 发进度事件 + 取消」的 I/O 编排在 commands.rs 接线
//! （照搬 scan 的 CancellationToken + app.emit、db_import_table 的逐批执行），需真机验证。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

pub use crate::db::sql::splitter::{
    split_sql_statements_for_database, SqlStatementSplitter,
};
pub use crate::db::sql::types::SqlParsingOptions;

/// Maximum nested `\i` / `SOURCE` include depth allowed in Desktop mode.
pub const MAX_INCLUDE_DEPTH: usize = 8;
/// Maximum failure entries captured into the structured failure log.
pub const MAX_SQL_FAILURE_LOG_ENTRIES: usize = 1000;

/// SQL 文件大小上限（200 MiB，对齐 dbx sql_file.rs 的 200 MB 保护）。
/// Chunked preparation now uses a private disk spool; retain this ceiling to bound
/// preparation time and disk usage. Individual statements have a separate 8 MiB bound.
pub const MAX_SQL_FILE_BYTES: usize = 200 * 1024 * 1024;

/// 在读盘前校验 SQL 文件大小，超过 MAX_SQL_FILE_BYTES 直接报错（防 OOM）。
pub fn check_sql_file_size(len: usize) -> Result<(), String> {
    if len > MAX_SQL_FILE_BYTES {
        let cap_mb = MAX_SQL_FILE_BYTES / (1024 * 1024);
        let got_mb = len / (1024 * 1024);
        return Err(format!(
            "SQL 文件过大（{got_mb} MB），超过上限 {cap_mb} MB；请拆分文件后再执行"
        ));
    }
    Ok(())
}

/// 把语句压成单行、限长的摘要（供进度展示）。
pub fn statement_summary(statement: &str) -> String {
    const MAX_LEN: usize = 120;
    let mut out=String::new(); let mut count=0;
    'words: for word in statement.split_whitespace() {
        if !out.is_empty() { if count==MAX_LEN {break;} out.push(' ');count+=1; }
        for ch in word.chars() { if count==MAX_LEN {break 'words;} out.push(ch);count+=1; }
    }
    out
}

// ── 执行编排用的纯数据 / 纯决策 ────────────────────────────────────────────

/// 前端发起 SQL 文件执行的请求。`continue_on_error` 决定单句失败后继续还是中止。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SqlFileRequest {
    pub execution_id: String,
    pub conn_id: String,
    pub file_path: String,
    pub continue_on_error: bool,
    #[serde(default)]
    pub expected_fingerprint: Option<String>,
    /// Optional table allowlist for single/multi-table selective dump restore.
    #[serde(default)]
    pub selected_tables: Option<Vec<String>>,
    /// Optional WU-13 OperationRegistry ID for unified data-jobs tracking & cancel.
    #[serde(default)]
    pub operation_id: Option<String>,
}

/// One file item inside a sequential multi-file SQL execution batch.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SqlFileBatchItem {
    pub file_path: String,
    #[serde(default)]
    pub expected_fingerprint: Option<String>,
}

/// Multi-file sequential SQL execution request (Desktop path-based).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SqlFilesRequest {
    pub execution_id: String,
    pub conn_id: String,
    pub files: Vec<SqlFileBatchItem>,
    pub continue_on_error: bool,
    #[serde(default)]
    pub selected_tables: Option<Vec<String>>,
    #[serde(default)]
    pub operation_id: Option<String>,
}

/// Recorded statement failure entry for SQL file failure log export.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SqlFileFailureEntry {
    pub file_name: String,
    pub statement_index: usize,
    pub statement_summary: String,
    pub error: String,
}

/// Per-file receipt inside a multi-file SQL execution result.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SqlFileItemReceipt {
    pub file_name: String,
    pub status: SqlFileStatus,
    pub total: usize,
    pub success_count: usize,
    pub failure_count: usize,
    pub affected_rows: u64,
    pub elapsed_ms: u128,
    pub error: Option<String>,
}

/// Combined receipt returned by `db_run_sql_files` / `db_run_sql_files_bytes`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SqlFilesReceipt {
    pub execution_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operation_id: Option<String>,
    pub status: SqlFileStatus,
    pub total_files: usize,
    pub completed_files: usize,
    pub total_statements: usize,
    pub success_count: usize,
    pub failure_count: usize,
    pub affected_rows: u64,
    pub elapsed_ms: u128,
    pub file_receipts: Vec<SqlFileItemReceipt>,
    pub failures: Vec<SqlFileFailureEntry>,
    pub failures_truncated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_log: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_log_download_token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_log_download_url: Option<String>,
    pub error: Option<String>,
}

/// 进度事件状态（序列化为 camelCase 供前端判别）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SqlFileStatus {
    Started,
    Running,
    StatementDone,
    StatementFailed,
    Done,
    Error,
    Cancelled,
}

/// 单次进度推送（每条语句开始/完成/失败、整体完成/出错/取消时各发一次）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SqlFileProgress {
    pub execution_id: String,
    pub status: SqlFileStatus,
    /// 已处理到第几条语句（1-based，整体事件可为 0）。
    pub statement_index: usize,
    pub total: usize,
    pub success_count: usize,
    pub failure_count: usize,
    pub affected_rows: u64,
    pub elapsed_ms: u128,
    pub statement_summary: String,
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phase: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bytes_read: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_file: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_index: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_files: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_log: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_log_download_token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_log_download_url: Option<String>,
}

/// 单条语句失败后的决策（纯函数，便于 TDD「继续 / 中止」分支）。
#[derive(Debug, PartialEq, Eq)]
pub struct StatementErrorDecision {
    /// 累加后的失败计数。
    pub failure_count: usize,
    /// 是否中止整个批量执行（continue_on_error=false 时为 true）。
    pub abort: bool,
}

/// 给定当前失败计数 + 是否「出错继续」策略，决定失败计数与是否中止。
/// continue_on_error=true → 失败 +1 且继续；false → 失败 +1 且中止。
pub fn decide_statement_error(failure_count: usize, continue_on_error: bool) -> StatementErrorDecision {
    StatementErrorDecision { failure_count: failure_count + 1, abort: !continue_on_error }
}

// ── WU-14: Include directive parsing & sandboxed path resolution ─────────────

/// Parse a top-level SQL include directive (`\i`, `\ir`, `\.`, or `SOURCE <path>`).
/// Returns `Some(raw_target_path)` only when the line is an actual include directive
/// outside comments.
pub fn parse_include_directive(line: &str) -> Option<String> {
    let trimmed = line.trim();
    if trimmed.is_empty()
        || trimmed.starts_with("--")
        || trimmed.starts_with('#')
        || trimmed.starts_with("/*")
    {
        return None;
    }

    let rest = if let Some(after) = trimmed.strip_prefix(r"\ir") {
        if !after.starts_with(char::is_whitespace) {
            return None;
        }
        after.trim()
    } else if let Some(after) = trimmed.strip_prefix(r"\i") {
        if !after.starts_with(char::is_whitespace) {
            return None;
        }
        after.trim()
    } else if let Some(after) = trimmed.strip_prefix(r"\.") {
        if !after.starts_with(char::is_whitespace) {
            return None;
        }
        after.trim()
    } else if trimmed.len() >= 7 && trimmed[..6].eq_ignore_ascii_case("source") {
        let after = &trimmed[6..];
        if !after.starts_with(char::is_whitespace) {
            return None;
        }
        after.trim()
    } else {
        return None;
    };

    if rest.is_empty() {
        return None;
    }

    let path = if (rest.starts_with('\'') || rest.starts_with('"')) && rest.len() >= 2 {
        let quote = rest.as_bytes()[0] as char;
        let inner = &rest[1..];
        let close = inner.find(quote)?;
        let trailing = inner[close + 1..].trim();
        if !trailing.is_empty() && trailing != ";" {
            return None;
        }
        inner[..close].trim()
    } else {
        rest.trim_end_matches(';').trim()
    };

    if path.is_empty() {
        None
    } else {
        Some(path.to_string())
    }
}

/// Resolve an include target strictly inside `canonical_base_dir`.
///
/// Security invariants:
/// - `allow_includes == false` (Web server mode) ALWAYS rejects every include directive.
/// - Blocks `../`, Windows `..\`, Windows drive letters (`C:\`), UNC (`\\server\share`),
///   Unix absolute paths (`/etc/passwd`), NUL bytes, symlink escapes via `canonicalize()`,
///   circular includes (`a -> b -> a`), and depth > `MAX_INCLUDE_DEPTH` (8).
pub fn resolve_sandboxed_include_path(
    canonical_base_dir: &Path,
    current_dir: &Path,
    raw_target: &str,
    include_stack: &[PathBuf],
    allow_includes: bool,
) -> Result<PathBuf, String> {
    if !allow_includes {
        return Err("SQL include directives (\\i / SOURCE) are disabled in Web mode for security".into());
    }
    if include_stack.len() > MAX_INCLUDE_DEPTH {
        return Err(format!(
            "SQL include depth exceeds maximum allowed depth ({MAX_INCLUDE_DEPTH})"
        ));
    }

    let target = raw_target.trim();
    if target.is_empty() || target.contains('\0') {
        return Err("Invalid empty or NUL SQL include path".into());
    }

    // Reject UNC paths (`\\server\share` or `//server/share`), absolute Unix paths, and Windows drive prefixes (`C:\`, `C:foo`).
    let bytes = target.as_bytes();
    if target.starts_with(r"\\")
        || target.starts_with("//")
        || target.starts_with('/')
        || target.starts_with('\\')
        || (bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':')
        || Path::new(target).is_absolute()
    {
        return Err(format!(
            "Absolute, drive-prefixed, or UNC SQL include path is forbidden: {target}"
        ));
    }

    // Reject parent traversal across BOTH POSIX `/` and Windows `\` separators.
    let mut rel = PathBuf::new();
    for segment in target.split(['/', '\\']) {
        if segment.is_empty() || segment == "." {
            continue;
        }
        if segment == ".." {
            return Err(format!(
                "Parent directory traversal in SQL include path is forbidden: {target}"
            ));
        }
        if segment.contains(':') {
            return Err(format!(
                "Forbidden drive or stream specifier in SQL include path: {target}"
            ));
        }
        rel.push(segment);
    }
    if rel.as_os_str().is_empty() {
        return Err("SQL include path resolved to an empty path".into());
    }

    let candidate = current_dir.join(&rel);
    let canonical = std::fs::canonicalize(&candidate)
        .map_err(|e| format!("Cannot resolve SQL include '{target}': {e}"))?;
    if !canonical.starts_with(canonical_base_dir) {
        return Err(format!(
            "SQL include path escapes the base directory (symlink or traversal blocked): {target}"
        ));
    }
    let meta = std::fs::metadata(&canonical)
        .map_err(|e| format!("Cannot inspect SQL include '{target}': {e}"))?;
    if !meta.is_file() {
        return Err(format!("SQL include target must be a regular file: {target}"));
    }
    if include_stack.iter().any(|existing| existing == &canonical) {
        return Err(format!("Circular SQL include detected: {target}"));
    }
    Ok(canonical)
}

// ── WU-14: SQL Dump table inspection & selective single-table restore ────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DumpStatementKind {
    Create,
    Insert,
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SqlDumpTableInfo {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub schema: Option<String>,
    pub create_count: usize,
    pub insert_count: usize,
    pub other_count: usize,
    pub total_statements: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SqlFileTablesInspection {
    pub file_name: String,
    pub total_statements: usize,
    pub tables: Vec<SqlDumpTableInfo>,
    pub global_statements: usize,
}

fn strip_leading_sql_comments(mut s: &str) -> &str {
    loop {
        s = s.trim_start();
        if let Some(rest) = s.strip_prefix("--") {
            s = rest.find('\n').map(|i| &rest[i + 1..]).unwrap_or("");
        } else if let Some(rest) = s.strip_prefix('#') {
            s = rest.find('\n').map(|i| &rest[i + 1..]).unwrap_or("");
        } else if let Some(rest) = s.strip_prefix("/*") {
            s = rest.find("*/").map(|i| &rest[i + 2..]).unwrap_or("");
        } else {
            return s;
        }
    }
}

/// Tokenize leading SQL keywords/identifiers/dots (enough to inspect statement header).
fn tokenize_sql_head(sql: &str, max_tokens: usize) -> Vec<String> {
    let mut s = strip_leading_sql_comments(sql);
    let mut out = Vec::new();
    while !s.is_empty() && out.len() < max_tokens {
        s = strip_leading_sql_comments(s);
        if s.is_empty() {
            break;
        }
        let b = s.as_bytes()[0];
        if b == b'"' || b == b'`' || b == b'[' {
            let close = if b == b'[' { b']' } else { b };
            let bytes = s.as_bytes();
            let mut i = 1;
            let mut ident = String::new();
            while i < bytes.len() {
                if bytes[i] == close {
                    if close != b']' && i + 1 < bytes.len() && bytes[i + 1] == close {
                        ident.push(close as char);
                        i += 2;
                        continue;
                    }
                    i += 1;
                    break;
                }
                let ch = s[i..].chars().next().unwrap();
                ident.push(ch);
                i += ch.len_utf8();
            }
            out.push(ident);
            s = &s[i..];
        } else if b == b'.' {
            out.push(".".into());
            s = &s[1..];
        } else if b.is_ascii_alphanumeric() || b == b'_' || b == b'$' {
            let len = s
                .bytes()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == b'_' || *c == b'$')
                .count();
            out.push(s[..len].to_string());
            s = &s[len..];
        } else {
            break;
        }
    }
    out
}

fn parse_qualified_ident(tokens: &[String], idx: usize) -> Option<(Option<String>, String)> {
    let first = tokens.get(idx)?.trim();
    if first.is_empty() || first == "." {
        return None;
    }
    if tokens.get(idx + 1).map(String::as_str) == Some(".") {
        let second = tokens.get(idx + 2)?.trim();
        if second.is_empty() || second == "." {
            return None;
        }
        Some((Some(first.to_string()), second.to_string()))
    } else {
        Some((None, first.to_string()))
    }
}

/// Extract `(schema, table, kind)` from a SQL dump statement if it targets a concrete table.
pub fn extract_statement_table(sql: &str) -> Option<(Option<String>, String, DumpStatementKind)> {
    let tokens = tokenize_sql_head(sql, 12);
    let upper: Vec<String> = tokens.iter().map(|t| t.to_ascii_uppercase()).collect();
    let first = upper.first().map(String::as_str)?;

    match first {
        "CREATE" => {
            let mut i = 1;
            if upper.get(i).map(String::as_str) == Some("OR")
                && upper.get(i + 1).map(String::as_str) == Some("REPLACE")
            {
                i += 2;
            }
            while matches!(
                upper.get(i).map(String::as_str),
                Some("TEMP" | "TEMPORARY" | "UNLOGGED" | "GLOBAL" | "LOCAL")
            ) {
                i += 1;
            }
            if upper.get(i).map(String::as_str) == Some("TABLE") {
                i += 1;
                if upper.get(i).map(String::as_str) == Some("IF")
                    && upper.get(i + 1).map(String::as_str) == Some("NOT")
                    && upper.get(i + 2).map(String::as_str) == Some("EXISTS")
                {
                    i += 3;
                }
                let (schema, table) = parse_qualified_ident(&tokens, i)?;
                return Some((schema, table, DumpStatementKind::Create));
            }
            // CREATE [UNIQUE] INDEX [CONCURRENTLY] [IF NOT EXISTS] <idx> ON [ONLY] [schema.]table
            if upper.get(i).map(String::as_str) == Some("UNIQUE") {
                i += 1;
            }
            if upper.get(i).map(String::as_str) == Some("INDEX") {
                if let Some(on_pos) = upper.iter().skip(i + 1).position(|t| t == "ON") {
                    let mut target_i = i + 1 + on_pos + 1;
                    if upper.get(target_i).map(String::as_str) == Some("ONLY") {
                        target_i += 1;
                    }
                    let (schema, table) = parse_qualified_ident(&tokens, target_i)?;
                    return Some((schema, table, DumpStatementKind::Other));
                }
            }
            None
        }
        "INSERT" => {
            let mut i = 1;
            while matches!(
                upper.get(i).map(String::as_str),
                Some("OR" | "IGNORE" | "REPLACE" | "LOW_PRIORITY" | "HIGH_PRIORITY" | "DELAYED")
            ) {
                i += 1;
            }
            if upper.get(i).map(String::as_str) == Some("INTO") {
                i += 1;
            }
            let (schema, table) = parse_qualified_ident(&tokens, i)?;
            Some((schema, table, DumpStatementKind::Insert))
        }
        "REPLACE" => {
            let mut i = 1;
            if upper.get(i).map(String::as_str) == Some("INTO") {
                i += 1;
            }
            let (schema, table) = parse_qualified_ident(&tokens, i)?;
            Some((schema, table, DumpStatementKind::Insert))
        }
        "COPY" => {
            let (schema, table) = parse_qualified_ident(&tokens, 1)?;
            Some((schema, table, DumpStatementKind::Insert))
        }
        "DROP" => {
            if upper.get(1).map(String::as_str) != Some("TABLE") {
                return None;
            }
            let mut i = 2;
            if upper.get(i).map(String::as_str) == Some("IF")
                && upper.get(i + 1).map(String::as_str) == Some("EXISTS")
            {
                i += 2;
            }
            let (schema, table) = parse_qualified_ident(&tokens, i)?;
            Some((schema, table, DumpStatementKind::Other))
        }
        "ALTER" => {
            if upper.get(1).map(String::as_str) != Some("TABLE") {
                return None;
            }
            let mut i = 2;
            if upper.get(i).map(String::as_str) == Some("IF")
                && upper.get(i + 1).map(String::as_str) == Some("EXISTS")
            {
                i += 2;
            }
            if upper.get(i).map(String::as_str) == Some("ONLY") {
                i += 1;
            }
            let (schema, table) = parse_qualified_ident(&tokens, i)?;
            Some((schema, table, DumpStatementKind::Other))
        }
        "TRUNCATE" => {
            let mut i = 1;
            if upper.get(i).map(String::as_str) == Some("TABLE") {
                i += 1;
            }
            if upper.get(i).map(String::as_str) == Some("ONLY") {
                i += 1;
            }
            let (schema, table) = parse_qualified_ident(&tokens, i)?;
            Some((schema, table, DumpStatementKind::Other))
        }
        "DELETE" => {
            let mut i = 1;
            if upper.get(i).map(String::as_str) == Some("FROM") {
                i += 1;
            }
            if upper.get(i).map(String::as_str) == Some("ONLY") {
                i += 1;
            }
            let (schema, table) = parse_qualified_ident(&tokens, i)?;
            Some((schema, table, DumpStatementKind::Other))
        }
        "UPDATE" => {
            let mut i = 1;
            if upper.get(i).map(String::as_str) == Some("ONLY") {
                i += 1;
            }
            let (schema, table) = parse_qualified_ident(&tokens, i)?;
            Some((schema, table, DumpStatementKind::Other))
        }
        "LOCK" => {
            if upper.get(1).map(String::as_str) != Some("TABLES") {
                return None;
            }
            let (schema, table) = parse_qualified_ident(&tokens, 2)?;
            Some((schema, table, DumpStatementKind::Other))
        }
        _ => None,
    }
}

/// Inspect a list of SQL dump statements to extract all referenced tables and statement counts.
pub fn inspect_dump_statements(file_name: &str, statements: &[String]) -> SqlFileTablesInspection {
    let mut map: BTreeMap<(String, String), SqlDumpTableInfo> = BTreeMap::new();
    let mut global_statements = 0usize;

    for stmt in statements {
        if let Some((schema, table, kind)) = extract_statement_table(stmt) {
            let key = (
                schema.as_deref().unwrap_or("").to_ascii_lowercase(),
                table.to_ascii_lowercase(),
            );
            let entry = map.entry(key).or_insert_with(|| SqlDumpTableInfo {
                name: table,
                schema,
                create_count: 0,
                insert_count: 0,
                other_count: 0,
                total_statements: 0,
            });
            match kind {
                DumpStatementKind::Create => entry.create_count += 1,
                DumpStatementKind::Insert => entry.insert_count += 1,
                DumpStatementKind::Other => entry.other_count += 1,
            }
            entry.total_statements += 1;
        } else {
            global_statements += 1;
        }
    }

    SqlFileTablesInspection {
        file_name: file_name.to_string(),
        total_statements: statements.len(),
        tables: map.into_values().collect(),
        global_statements,
    }
}

/// True if `stmt` should be executed when restoring `selected_tables` (empty/None = execute all).
pub fn statement_matches_selected_tables(stmt: &str, selected_tables: &[String]) -> bool {
    if selected_tables.is_empty() {
        return true;
    }
    let Some((schema, table, _)) = extract_statement_table(stmt) else {
        // Keep session/transaction directives (`SET`, `BEGIN`, `COMMIT`, `PRAGMA`, etc.)
        return true;
    };
    let qualified = schema
        .as_deref()
        .map(|s| format!("{s}.{table}"))
        .unwrap_or_else(|| table.clone());
    selected_tables.iter().any(|sel| {
        let trimmed = sel.trim();
        !trimmed.is_empty()
            && (trimmed.eq_ignore_ascii_case(&table) || trimmed.eq_ignore_ascii_case(&qualified))
    })
}

/// Filter SQL dump statements to only those belonging to `selected_tables` plus global directives.
pub fn filter_statements_for_tables(statements: &[String], selected_tables: &[String]) -> Vec<String> {
    if selected_tables.is_empty() {
        return statements.to_vec();
    }
    statements
        .iter()
        .filter(|s| statement_matches_selected_tables(s, selected_tables))
        .cloned()
        .collect()
}

/// Format collected SQL statement failures into an RFC 4180 CSV failure log for export/download.
pub fn format_failure_log(failures: &[SqlFileFailureEntry], truncated: bool) -> String {
    let mut wtr = csv::Writer::from_writer(Vec::new());
    let _ = wtr.write_record(["file_name", "statement_index", "statement_summary", "error"]);
    for item in failures {
        let _ = wtr.write_record([
            item.file_name.as_str(),
            &item.statement_index.to_string(),
            item.statement_summary.as_str(),
            item.error.as_str(),
        ]);
    }
    if truncated {
        let _ = wtr.write_record([
            "",
            "",
            "TRUNCATED",
            &format!("Failure log capped at {MAX_SQL_FAILURE_LOG_ENTRIES} entries"),
        ]);
    }
    String::from_utf8(wtr.into_inner().unwrap_or_default()).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::DatabaseType;

    fn split(sql: &str) -> Vec<String> {
        split_sql_statements_for_database(sql, DatabaseType::Postgres)
    }

    #[test]
    fn splits_multiple_simple_statements() {
        let out = split("SELECT 1; SELECT 2;\nSELECT 3");
        assert_eq!(out, vec!["SELECT 1", "SELECT 2", "SELECT 3"]);
    }

    #[test]
    fn semicolon_inside_string_literal_is_not_a_separator() {
        let out = split("INSERT INTO t VALUES ('a;b'); SELECT 1;");
        assert_eq!(out, vec!["INSERT INTO t VALUES ('a;b')", "SELECT 1"]);
    }

    #[test]
    fn line_comment_with_semicolon_is_ignored() {
        let out = split("SELECT 1; -- drop; everything;\nSELECT 2;");
        assert_eq!(out, vec!["SELECT 1", "-- drop; everything;\nSELECT 2"]);
    }

    #[test]
    fn block_comment_with_semicolon_is_ignored() {
        let out = split("SELECT 1 /* a; b; c */; SELECT 2;");
        assert_eq!(out, vec!["SELECT 1 /* a; b; c */", "SELECT 2"]);
    }

    #[test]
    fn pure_comment_and_whitespace_produce_no_statements() {
        assert!(split("-- just a comment\n   \n/* block */\n").is_empty());
    }

    #[test]
    fn dollar_quoted_body_keeps_inner_semicolons() {
        let sql = "CREATE FUNCTION f() RETURNS int AS $$ BEGIN RETURN 1; END; $$ LANGUAGE plpgsql; SELECT 1;";
        let out = split(sql);
        assert_eq!(out.len(), 2);
        assert!(out[0].contains("$$ BEGIN RETURN 1; END; $$"));
        assert_eq!(out[1], "SELECT 1");
    }

    #[test]
    fn named_dollar_tag_is_honored() {
        let sql = "DO $body$ BEGIN PERFORM 1; END $body$; SELECT 2;";
        let out = split(sql);
        assert_eq!(out.len(), 2);
        assert!(out[0].contains("$body$ BEGIN PERFORM 1; END $body$"));
        assert_eq!(out[1], "SELECT 2");
    }

    #[test]
    fn hash_comment_is_only_a_comment_for_mysql() {
        // MySQL: `#` 起行注释，分号被吞。
        let mysql = split_sql_statements_for_database("SELECT 1 # c; still comment\n; SELECT 2;", DatabaseType::Mysql);
        assert_eq!(mysql, vec!["SELECT 1 # c; still comment", "SELECT 2"]);
        // Postgres: `#` 不是注释，分号照常切分。
        let pg = split("SELECT 1 # not comment; SELECT 2;");
        assert_eq!(pg, vec!["SELECT 1 # not comment", "SELECT 2"]);
    }

    #[test]
    fn mysql_delimiter_command_changes_separator() {
        let sql = "DELIMITER //\nCREATE TRIGGER t BEGIN SELECT 1; SELECT 2; END//\nDELIMITER ;\nSELECT 3;";
        let out = split_sql_statements_for_database(sql, DatabaseType::Mysql);
        assert_eq!(out.len(), 2);
        assert!(out[0].contains("SELECT 1; SELECT 2; END"));
        assert_eq!(out[1], "SELECT 3");
    }

    fn fragmented(sql: &str, options: SqlParsingOptions) -> Vec<String> {
        let mut splitter = SqlStatementSplitter::with_options(options); let mut rows = Vec::new();
        for ch in sql.chars() { rows.extend(splitter.push_chunk(&ch.to_string())); }
        rows.extend(splitter.finish()); rows
    }
    #[test]
    fn comment_openers_are_preserved_across_every_chunk_boundary() {
        for source in ["SELECT 1 -- ; not another statement\n; SELECT 2;", "SELECT 1 /* ; not another statement */; SELECT 2;"] {
            assert_eq!(fragmented(source, SqlParsingOptions::default()), split(source));
        }
    }
    #[test]
    fn dollar_open_and_close_tags_are_preserved_across_every_chunk_boundary() {
        for source in ["DO $$ BEGIN PERFORM 1; END $$; SELECT 2;", "DO $body$ BEGIN PERFORM 1; END $body$; SELECT '中文';"] {
            let expected = split(source); assert_eq!(expected.len(), 2);
            assert_eq!(fragmented(source, SqlParsingOptions::default()), expected);
        }
    }
    #[test]
    fn mysql_custom_delimiters_and_escaped_strings_survive_single_character_chunks() {
        let source = "DELIMITER //\nCREATE TRIGGER t BEGIN SELECT '中;文'; SELECT 2; END//\nDELIMITER ;\nSELECT 3;";
        let options = SqlParsingOptions::for_database_type(DatabaseType::Mysql);
        assert_eq!(fragmented(source, options), split_sql_statements_for_database(source, DatabaseType::Mysql));
    }
    #[test]
    fn streaming_chunks_join_across_boundaries() {
        let mut s = SqlStatementSplitter::with_options(SqlParsingOptions::default());
        let mut out = s.push_chunk("SELECT 'a;");
        out.extend(s.push_chunk("b'; SELECT 2"));
        out.extend(s.finish());
        assert_eq!(out, vec!["SELECT 'a;b'", "SELECT 2"]);
    }

    #[test]
    fn statement_summary_collapses_whitespace_and_truncates() {
        assert_eq!(statement_summary("SELECT\n  1,\n  2"), "SELECT 1, 2");
        let long = "x".repeat(200);
        assert_eq!(statement_summary(&long).chars().count(), 120);
    }

    #[test]
    fn mysql_double_backslash_closes_string_literal() {
        // MySQL 默认开启 backslash 转义：`'a\\'` 是「双反斜杠 + 引号」，引号应结束字符串，
        // 因此后面的 `; SELECT 1;` 是两条语句。若按 `previous == '\\'` 误判为转义引号，
        // 整个字符串不会闭合，切分会出错。
        let out = split_sql_statements_for_database(
            r"INSERT INTO t VALUES ('a\\'); SELECT 1;",
            DatabaseType::Mysql,
        );
        assert_eq!(out, vec![r"INSERT INTO t VALUES ('a\\')", "SELECT 1"]);
    }

    #[test]
    fn mysql_escaped_quote_does_not_close_string_literal() {
        // `'a\'b'` 是「转义引号」，单引号不结束字符串；整体是一条语句里的一个字符串。
        let out = split_sql_statements_for_database(
            r"INSERT INTO t VALUES ('a\'b'); SELECT 1;",
            DatabaseType::Mysql,
        );
        assert_eq!(out, vec![r"INSERT INTO t VALUES ('a\'b')", "SELECT 1"]);
    }

    #[test]
    fn check_sql_file_size_rejects_oversize() {
        assert!(check_sql_file_size(MAX_SQL_FILE_BYTES).is_ok());
        assert!(check_sql_file_size(MAX_SQL_FILE_BYTES + 1).is_err());
        assert!(check_sql_file_size(0).is_ok());
    }

    #[test]
    fn decide_statement_error_continue_vs_abort() {
        assert_eq!(decide_statement_error(0, true), StatementErrorDecision { failure_count: 1, abort: false });
        assert_eq!(decide_statement_error(2, false), StatementErrorDecision { failure_count: 3, abort: true });
    }

    #[test]
    fn progress_serializes_camel_case() {
        let p = SqlFileProgress {
            execution_id: "e1".into(),
            status: SqlFileStatus::StatementDone,
            statement_index: 1,
            total: 3,
            success_count: 1,
            failure_count: 0,
            affected_rows: 5,
            elapsed_ms: 7,
            statement_summary: "select 1".into(),
            error: None, phase: None, bytes_read: None,
            current_file: None, file_index: None, total_files: None,
            failure_log: None, failure_log_download_token: None, failure_log_download_url: None,
        };
        let v = serde_json::to_value(p).unwrap();
        assert_eq!(v["executionId"], "e1");
        assert_eq!(v["statementIndex"], 1);
        assert_eq!(v["status"], "statementDone");
        assert!(v.get("execution_id").is_none());
    }

    // ── WU-14 L1 Tests ───────────────────────────────────────────────────────

    #[test]
    fn include_directive_parser_recognizes_psql_and_mysql_and_ignores_literals() {
        assert_eq!(parse_include_directive(r"\i sub/child.sql"), Some("sub/child.sql".into()));
        assert_eq!(parse_include_directive(r"\ir 'child with space.sql'"), Some("child with space.sql".into()));
        assert_eq!(parse_include_directive("SOURCE seed/data.sql;"), Some("seed/data.sql".into()));
        assert_eq!(parse_include_directive(r"\. init.sql"), Some("init.sql".into()));
        assert_eq!(parse_include_directive("SELECT '\\i not_an_include.sql';"), None);
        assert_eq!(parse_include_directive("-- SOURCE commented.sql"), None);
    }

    #[test]
    fn include_sandbox_resolves_relative_and_blocks_escapes_cycles_depth_and_web_mode() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let outside_file = outside.path().join("secret.sql");
        std::fs::write(&outside_file, "SELECT 'secret';").unwrap();

        let sub = root.path().join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        let child = sub.join("child.sql");
        std::fs::write(&child, "SELECT 2;").unwrap();

        let main_file = root.path().join("main.sql");
        std::fs::write(&main_file, "\\i sub/child.sql\n").unwrap();

        let base_canon = std::fs::canonicalize(root.path()).unwrap();
        let main_canon = std::fs::canonicalize(&main_file).unwrap();

        // Valid relative include inside base_dir succeeds when allow_includes = true
        let resolved = resolve_sandboxed_include_path(
            &base_canon,
            root.path(),
            "sub/child.sql",
            &[main_canon.clone()],
            true,
        )
        .unwrap();
        assert_eq!(resolved, std::fs::canonicalize(&child).unwrap());

        // Web mode (allow_includes = false) MUST reject even valid relative include
        assert!(resolve_sandboxed_include_path(
            &base_canon,
            root.path(),
            "sub/child.sql",
            &[main_canon.clone()],
            false,
        )
        .is_err());

        // Traversal, Windows backslash traversal, drive letter, UNC, absolute Unix path MUST be rejected
        for malicious in [
            "../secret.sql",
            r"..\secret.sql",
            r"sub\..\..\secret.sql",
            r"C:\Windows\win.ini",
            r"\\server\share\evil.sql",
            "//server/share/evil.sql",
            "/etc/passwd",
        ] {
            assert!(
                resolve_sandboxed_include_path(
                    &base_canon,
                    root.path(),
                    malicious,
                    &[main_canon.clone()],
                    true,
                )
                .is_err(),
                "must reject malicious include path: {malicious}"
            );
        }

        // Symlink escape outside base_dir MUST be rejected via canonicalize()
        #[cfg(unix)]
        {
            let link_path = root.path().join("escape_link.sql");
            std::os::unix::fs::symlink(&outside_file, &link_path).unwrap();
            assert!(resolve_sandboxed_include_path(
                &base_canon,
                root.path(),
                "escape_link.sql",
                &[main_canon.clone()],
                true,
            )
            .is_err());
        }

        // Circular reference (a -> b -> a) MUST be rejected
        let child_canon = std::fs::canonicalize(&child).unwrap();
        assert!(resolve_sandboxed_include_path(
            &base_canon,
            &sub,
            "child.sql",
            &[main_canon.clone(), child_canon],
            true,
        )
        .is_err());

        // Depth > 8 MUST be rejected
        let deep_stack: Vec<std::path::PathBuf> = (0..=MAX_INCLUDE_DEPTH)
            .map(|i| root.path().join(format!("d{i}.sql")))
            .collect();
        assert!(resolve_sandboxed_include_path(
            &base_canon,
            root.path(),
            "sub/child.sql",
            &deep_stack,
            true,
        )
        .is_err());
    }

    #[test]
    fn inspects_dump_tables_and_filters_single_table_restore() {
        let dump = "\
            SET client_encoding = 'UTF8';\n\
            CREATE TABLE \"public\".\"users\" (id INT PRIMARY KEY, name TEXT);\n\
            INSERT INTO \"public\".\"users\" VALUES (1, 'Ada');\n\
            CREATE TABLE \"public\".\"orders\" (id INT PRIMARY KEY, user_id INT);\n\
            INSERT INTO \"public\".\"orders\" VALUES (10, 1);\n\
            INSERT INTO \"public\".\"orders\" VALUES (11, 1);\n\
            CREATE INDEX idx_orders_user ON \"public\".\"orders\" (user_id);\n";
        let stmts = split_sql_statements_for_database(dump, DatabaseType::Postgres);
        let inspection = inspect_dump_statements("backup.sql", &stmts);
        assert_eq!(inspection.total_statements, 7);
        assert_eq!(inspection.global_statements, 1);
        assert_eq!(inspection.tables.len(), 2);
        let orders = inspection.tables.iter().find(|t| t.name == "orders").unwrap();
        assert_eq!(orders.schema.as_deref(), Some("public"));
        assert_eq!(orders.create_count, 1);
        assert_eq!(orders.insert_count, 2);
        assert_eq!(orders.other_count, 1);

        let filtered = filter_statements_for_tables(&stmts, &["orders".to_string()]);
        assert_eq!(filtered.len(), 5); // SET + CREATE orders + 2 INSERT orders + CREATE INDEX on orders
        assert!(filtered.iter().all(|s| !s.contains("\"users\"")));
    }
}
