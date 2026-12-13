//! Fail-closed SQL and non-SQL engine operation risk classifier.
//!
//! Used by read-only guards (`GuardedDriver`), MCP query tools, and SQL console preflight checks.
//! Any unclosed lexical construct, MySQL executable comment (`/*!...*/`), writable CTE,
//! multi-statement write smuggling, or unrecognized command fails closed as non-read-only.

use serde::{Deserialize, Serialize};

use crate::db::DatabaseType;
use crate::db::sql::splitter::SqlStatementSplitter;
use crate::db::sql::types::{SqlDialect, SqlParsingOptions};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SqlRiskLevel {
    ReadOnly = 0,
    SafeWrite = 1,
    Ddl = 2,
    HighRiskWrite = 3,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SqlRiskAssessment {
    pub level: SqlRiskLevel,
    pub is_read_only: bool,
    pub is_ddl: bool,
    pub is_destructive: bool,
    pub statement_count: usize,
    pub reason: String,
}

impl SqlRiskAssessment {
    fn read_only(statement_count: usize, reason: impl Into<String>) -> Self {
        Self {
            level: SqlRiskLevel::ReadOnly,
            is_read_only: true,
            is_ddl: false,
            is_destructive: false,
            statement_count,
            reason: reason.into(),
        }
    }

    fn safe_write(statement_count: usize, reason: impl Into<String>) -> Self {
        Self {
            level: SqlRiskLevel::SafeWrite,
            is_read_only: false,
            is_ddl: false,
            is_destructive: false,
            statement_count,
            reason: reason.into(),
        }
    }

    fn ddl(statement_count: usize, is_destructive: bool, reason: impl Into<String>) -> Self {
        Self {
            level: SqlRiskLevel::Ddl,
            is_read_only: false,
            is_ddl: true,
            is_destructive,
            statement_count,
            reason: reason.into(),
        }
    }

    fn high_risk(statement_count: usize, is_ddl: bool, reason: impl Into<String>) -> Self {
        Self {
            level: SqlRiskLevel::HighRiskWrite,
            is_read_only: false,
            is_ddl,
            is_destructive: true,
            statement_count,
            reason: reason.into(),
        }
    }
}

/// Dispatch risk classification by engine family (SQL vs Redis vs MongoDB vs Elasticsearch).
/// Designed for direct reuse by `GuardedDriver` in `WU-02`.
pub fn classify_engine_operation(db: DatabaseType, input: &str) -> SqlRiskAssessment {
    match db {
        DatabaseType::Redis => classify_redis_command(input),
        DatabaseType::Mongodb => classify_mongo_query(input),
        DatabaseType::Elasticsearch => classify_elasticsearch_request(input),
        _ => classify_sql_risk(db, input),
    }
}

/// Classify a SQL script (single or multi-statement) fail-closed by database protocol family.
pub fn classify_sql_risk(db: DatabaseType, sql: &str) -> SqlRiskAssessment {
    classify_sql_risk_for_dialect(SqlDialect::from_database_type(db, None), sql)
}

/// Classify a SQL script fail-closed for a specific `SqlDialect`.
pub fn classify_sql_risk_for_dialect(dialect: SqlDialect, sql: &str) -> SqlRiskAssessment {
    let options = SqlParsingOptions::for_dialect(dialect);
    let mut splitter = SqlStatementSplitter::with_options(options);
    let mut statements = splitter.push_chunk(sql);
    let (tail, unclosed) = splitter.finish_with_status();
    statements.extend(tail);

    if unclosed {
        return SqlRiskAssessment::high_risk(
            statements.len().max(1),
            false,
            "unclosed quote, comment, or literal delimiter (fail-closed)",
        );
    }

    if statements.is_empty() {
        // Still guard against MySQL executable comment payloads hidden in comment-only input.
        if contains_executable_comment(sql, options) {
            return SqlRiskAssessment::high_risk(
                1,
                false,
                "executable SQL comment is blocked in read-only mode",
            );
        }
        return SqlRiskAssessment::read_only(0, "empty or comment-only SQL");
    }

    let total = statements.len();
    let mut worst = SqlRiskAssessment::read_only(total, "read-only query");
    for stmt in &statements {
        let single = classify_single_statement(stmt, options);
        if single.level > worst.level
            || (single.level == worst.level && single.is_destructive && !worst.is_destructive)
            || (single.level == worst.level && single.is_ddl && !worst.is_ddl)
        {
            worst = SqlRiskAssessment {
                statement_count: total,
                ..single
            };
        }
    }
    worst
}

/// True iff every statement in `sql` is classified strictly read-only.
pub fn is_read_only_sql(db: DatabaseType, sql: &str) -> bool {
    classify_sql_risk(db, sql).is_read_only
}

/// True iff `sql` contains exactly one executable statement and it is strictly read-only.
pub fn is_read_only_single_statement(db: DatabaseType, sql: &str) -> bool {
    let assessment = classify_sql_risk(db, sql);
    assessment.is_read_only && assessment.statement_count == 1
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TokenKind {
    Word,
    QuotedIdent,
    LParen,
    RParen,
    Assign,
    Dot,
    Comma,
    OtherPunct,
}

#[derive(Debug, Clone)]
struct LexToken {
    upper: String,
    depth: usize,
    kind: TokenKind,
}

fn contains_executable_comment(sql: &str, options: SqlParsingOptions) -> bool {
    let _ = options;
    let b = sql.as_bytes();
    let mut i = 0;
    while i + 2 < b.len() {
        if b[i] == b'/' && b[i + 1] == b'*' {
            if b[i + 2] == b'!' || (i + 3 < b.len() && b[i + 2] == b'M' && b[i + 3] == b'!') {
                return true;
            }
        }
        i += 1;
    }
    false
}

/// Tokenize a single SQL statement, skipping strings/quoted-identifiers/comments while
/// rejecting unclosed constructs and MySQL `/*!...*/` executable comments fail-closed.
fn tokenize_sql_keywords(sql: &str, options: SqlParsingOptions) -> Result<Vec<LexToken>, &'static str> {
    let chars: Vec<char> = sql.chars().collect();
    let mut i = 0usize;
    let mut depth = 0usize;
    let mut tokens = Vec::new();
    let mut prev: Option<char> = None;

    while i < chars.len() {
        let ch = chars[i];
        let next = chars.get(i + 1).copied();

        if ch.is_whitespace() {
            prev = Some(ch);
            i += 1;
            continue;
        }

        // Line comments
        if (ch == '-' && next == Some('-')) || (options.supports_hash_line_comments && ch == '#') {
            while i < chars.len() && chars[i] != '\n' {
                i += 1;
            }
            prev = Some('\n');
            continue;
        }

        // Block comments (reject MySQL executable comments `/*!` and `/*M!` fail-closed;
        // nest only on dialects supporting nested block comments, i.e. PostgreSQL).
        if ch == '/' && next == Some('*') {
            let third = chars.get(i + 2).copied();
            let fourth = chars.get(i + 3).copied();
            if third == Some('!') || (third == Some('M') && fourth == Some('!')) {
                return Err("executable SQL comment is blocked (fail-closed)");
            }
            i += 2;
            let mut nesting = 1usize;
            while i < chars.len() && nesting > 0 {
                if options.supports_nested_block_comments
                    && chars[i] == '/'
                    && chars.get(i + 1) == Some(&'*')
                {
                    nesting += 1;
                    i += 2;
                } else if chars[i] == '*' && chars.get(i + 1) == Some(&'/') {
                    nesting -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            if nesting != 0 {
                return Err("unclosed block comment (fail-closed)");
            }
            prev = Some('/');
            continue;
        }

        // Oracle `q'<delim>...<close_delim>'`
        if options.supports_oracle_q_quotes
            && matches!(ch, 'q' | 'Q')
            && prev.map_or(true, |p| !(p.is_ascii_alphanumeric() || p == '_' || p == '$'))
            && next == Some('\'')
            && chars.get(i + 2).is_some_and(|c| !c.is_whitespace())
        {
            let close = match chars[i + 2] {
                '[' => ']',
                '(' => ')',
                '{' => '}',
                '<' => '>',
                other => other,
            };
            i += 3;
            let mut closed = false;
            while i < chars.len() {
                if chars[i] == close && chars.get(i + 1) == Some(&'\'') {
                    i += 2;
                    closed = true;
                    break;
                }
                i += 1;
            }
            if !closed {
                return Err("unclosed Oracle q-quote literal (fail-closed)");
            }
            prev = Some('\'');
            continue;
        }

        // Dollar-quoted strings (`$$...$$` / `$tag$...$tag$`)
        if ch == '$' {
            let mut end = i + 1;
            if chars.get(end) == Some(&'$') {
                end += 1;
            } else if chars.get(end).is_some_and(|c| c.is_ascii_alphabetic() || *c == '_') {
                end += 1;
                while end < chars.len() && (chars[end].is_ascii_alphanumeric() || chars[end] == '_') {
                    end += 1;
                }
                if chars.get(end) == Some(&'$') {
                    end += 1;
                } else {
                    end = i;
                }
            } else {
                end = i;
            }
            if end > i {
                let tag: Vec<char> = chars[i..end].to_vec();
                i = end;
                let mut closed = false;
                while i + tag.len() <= chars.len() {
                    if chars[i..i + tag.len()] == tag[..] {
                        i += tag.len();
                        closed = true;
                        break;
                    }
                    i += 1;
                }
                if !closed {
                    return Err("unclosed dollar-quoted string (fail-closed)");
                }
                prev = Some('$');
                continue;
            }
        }

        // Quoted strings / identifiers
        if matches!(ch, '\'' | '"' | '`') || (options.supports_bracket_identifiers && ch == '[') {
            let quote = ch;
            let close = if quote == '[' { ']' } else { quote };
            let is_pg_escape_prefix = options.supports_pg_escape_strings
                && quote == '\''
                && i >= 1
                && matches!(chars[i - 1], 'e' | 'E')
                && (i < 2
                    || !(chars[i - 2].is_ascii_alphanumeric()
                        || chars[i - 2] == '_'
                        || chars[i - 2] == '$'));
            let escapes = (options.supports_backslash_escapes && matches!(quote, '\'' | '"'))
                || is_pg_escape_prefix;
            i += 1;
            let mut content = String::new();
            let mut closed = false;
            while i < chars.len() {
                if escapes && chars[i] == '\\' {
                    if let Some(&escaped) = chars.get(i + 1) {
                        content.push(escaped);
                    }
                    i = (i + 2).min(chars.len());
                    continue;
                }
                if chars[i] == close {
                    i += 1;
                    if i < chars.len() && chars[i] == close {
                        content.push(close);
                        i += 1;
                        continue;
                    }
                    closed = true;
                    break;
                }
                content.push(chars[i]);
                i += 1;
            }
            if !closed {
                return Err("unclosed quoted literal or identifier (fail-closed)");
            }
            if quote != '\'' {
                tokens.push(LexToken {
                    upper: content.to_ascii_uppercase(),
                    depth,
                    kind: TokenKind::QuotedIdent,
                });
            }
            prev = Some(close);
            continue;
        }

        if ch == '(' {
            tokens.push(LexToken {
                upper: "(".to_string(),
                depth,
                kind: TokenKind::LParen,
            });
            depth += 1;
            prev = Some(ch);
            i += 1;
            continue;
        }
        if ch == ')' {
            depth = depth.checked_sub(1).ok_or("unbalanced parentheses (fail-closed)")?;
            tokens.push(LexToken {
                upper: ")".to_string(),
                depth,
                kind: TokenKind::RParen,
            });
            prev = Some(ch);
            i += 1;
            continue;
        }
        if ch == '=' {
            tokens.push(LexToken {
                upper: "=".to_string(),
                depth,
                kind: TokenKind::Assign,
            });
            prev = Some(ch);
            i += 1;
            continue;
        }
        if ch == '.' {
            tokens.push(LexToken {
                upper: ".".to_string(),
                depth,
                kind: TokenKind::Dot,
            });
            prev = Some(ch);
            i += 1;
            continue;
        }
        if ch == ',' {
            tokens.push(LexToken {
                upper: ",".to_string(),
                depth,
                kind: TokenKind::Comma,
            });
            prev = Some(ch);
            i += 1;
            continue;
        }

        if ch.is_ascii_alphabetic() || ch == '_' {
            let start = i;
            while i < chars.len()
                && (chars[i].is_ascii_alphanumeric() || chars[i] == '_' || chars[i] == '$')
            {
                i += 1;
            }
            let word: String = chars[start..i].iter().collect();
            prev = chars.get(i - 1).copied();
            tokens.push(LexToken {
                upper: word.to_ascii_uppercase(),
                depth,
                kind: TokenKind::Word,
            });
            continue;
        }

        tokens.push(LexToken {
            upper: ch.to_string(),
            depth,
            kind: TokenKind::OtherPunct,
        });
        prev = Some(ch);
        i += 1;
    }

    if depth != 0 {
        return Err("unbalanced parentheses (fail-closed)");
    }
    Ok(tokens)
}

const WRITE_KEYWORDS: &[&str] = &[
    "INSERT",
    "UPDATE",
    "DELETE",
    "MERGE",
    "REPLACE",
    "UPSERT",
    "CREATE",
    "ALTER",
    "DROP",
    "TRUNCATE",
    "RENAME",
    "CALL",
    "EXEC",
    "EXECUTE",
    "DO",
    "COPY",
    "LOAD",
    "IMPORT",
    "GRANT",
    "REVOKE",
    "VACUUM",
    "REINDEX",
    "ATTACH",
    "DETACH",
    "LOCK",
    "REFRESH",
    "SET",
    "BEGIN",
    "COMMIT",
    "ROLLBACK",
    "SAVEPOINT",
    "INTO",
];

/// Pure scalar functions whose names collide with SQL write keywords when followed by `(`.
/// Never includes `EXEC`/`EXECUTE`/`CALL`/`DO`/`LOAD`/`COPY`/`ATTACH`/`VACUUM`.
const SAFE_SCALAR_FUNCTIONS: &[&str] = &["REPLACE", "TRUNCATE"];

/// SQLite PRAGMAs that are strictly read-only even when invoked with arguments `PRAGMA x(arg)`.
const SQLITE_READ_ONLY_ARG_PRAGMAS: &[&str] = &[
    "TABLE_INFO",
    "TABLE_XINFO",
    "TABLE_LIST",
    "INDEX_LIST",
    "INDEX_INFO",
    "INDEX_XINFO",
    "FOREIGN_KEY_LIST",
    "FOREIGN_KEY_CHECK",
    "DATABASE_LIST",
    "COMPILE_OPTIONS",
    "COLLATION_LIST",
    "FUNCTION_LIST",
    "MODULE_LIST",
    "PRAGMA_LIST",
    "INTEGRITY_CHECK",
    "QUICK_CHECK",
    "SCHEMA_VERSION",
    "DATA_VERSION",
];

/// SQLite PRAGMAs that are strictly read-only ONLY when invoked bare (no `=` and no `(...)`).
const SQLITE_READ_ONLY_NOARG_PRAGMAS: &[&str] = &[
    "FOREIGN_KEYS",
    "JOURNAL_MODE",
    "USER_VERSION",
    "APPLICATION_ID",
    "AUTO_VACUUM",
    "AUTOMATIC_INDEX",
    "BUSY_TIMEOUT",
    "CACHE_SIZE",
    "CACHE_SPILL",
    "CELL_SIZE_CHECK",
    "CHECKPOINT_FULLFSYNC",
    "DEFER_FOREIGN_KEYS",
    "ENCODING",
    "FREELIST_COUNT",
    "FULLFSYNC",
    "HARD_HEAP_LIMIT",
    "IGNORE_CHECK_CONSTRAINTS",
    "JOURNAL_SIZE_LIMIT",
    "LEGACY_ALTER_TABLE",
    "LOCKING_MODE",
    "MAX_PAGE_COUNT",
    "MMAP_SIZE",
    "PAGE_COUNT",
    "PAGE_SIZE",
    "QUERY_ONLY",
    "READ_UNCOMMITTED",
    "RECURSIVE_TRIGGERS",
    "REVERSE_UNORDERED_SELECTS",
    "SECURE_DELETE",
    "SOFT_HEAP_LIMIT",
    "SYNCHRONOUS",
    "TEMP_STORE",
    "THREADS",
    "TRUSTED_SCHEMA",
    "WAL_AUTOCHECKPOINT",
    "ANALYSIS_LIMIT",
];

/// Context-aware scan for mutating clauses inside `SELECT`/`WITH`/`TABLE`/`VALUES`/`EXPLAIN`.
/// Ignores scalar function calls (`REPLACE(...)`, `TRUNCATE(...)`), `CHARACTER SET` / `CHAR SET`
/// clauses, and qualified/aliased column identifiers (`.col`, `AS alias`), while still catching
/// `SELECT ... INTO`, writable CTEs `(DELETE/UPDATE/INSERT/MERGE ...)`, and locking reads
/// (`FOR UPDATE` / `FOR SHARE` / `LOCK IN SHARE MODE`).
fn find_mutating_assessment_in_query(
    tokens: &[LexToken],
    start: usize,
) -> Option<SqlRiskAssessment> {
    let slice = &tokens[start..];
    let words: Vec<&LexToken> = slice.iter().filter(|t| t.kind == TokenKind::Word).collect();

    for (idx, tok) in slice.iter().enumerate() {
        if tok.kind != TokenKind::Word {
            continue;
        }
        let m = tok.upper.as_str();
        if !WRITE_KEYWORDS.contains(&m) {
            continue;
        }
        let prev = idx.checked_sub(1).and_then(|p| slice.get(p));
        let next = slice.get(idx + 1);

        // 1. Qualified identifier (`t.update`, `t.replace`, `t.set`) or alias (`AS replace`).
        if matches!(prev.map(|t| t.kind), Some(TokenKind::Dot)) {
            continue;
        }
        if prev.is_some_and(|t| t.kind == TokenKind::Word && t.upper == "AS") {
            continue;
        }

        // 2. Scalar function call (`SELECT REPLACE(name, 'a', 'b')`, `SELECT TRUNCATE(x, 2)`).
        if SAFE_SCALAR_FUNCTIONS.contains(&m)
            && matches!(next.map(|t| t.kind), Some(TokenKind::LParen))
        {
            continue;
        }

        // 3. `CHARACTER SET <charset>` / `CHAR SET <charset>` type/cast syntax.
        if m == "SET"
            && prev.is_some_and(|t| {
                t.kind == TokenKind::Word && matches!(t.upper.as_str(), "CHARACTER" | "CHAR")
            })
        {
            continue;
        }

        // 4. Locking read `FOR [NO KEY] UPDATE` / `LOCK IN SHARE MODE` (handled as SafeWrite below).
        if m == "UPDATE"
            && (prev.is_some_and(|t| t.kind == TokenKind::Word && t.upper == "FOR")
                || (idx >= 3
                    && slice[idx - 3].kind == TokenKind::Word
                    && slice[idx - 3].upper == "FOR"
                    && slice[idx - 2].kind == TokenKind::Word
                    && slice[idx - 2].upper == "NO"
                    && slice[idx - 1].kind == TokenKind::Word
                    && slice[idx - 1].upper == "KEY"))
        {
            return Some(SqlRiskAssessment::safe_write(
                1,
                "locking SELECT ... FOR UPDATE/SHARE",
            ));
        }
        if m == "LOCK"
            && next.is_some_and(|t| t.kind == TokenKind::Word && t.upper == "IN")
        {
            return Some(SqlRiskAssessment::safe_write(
                1,
                "locking SELECT ... LOCK IN SHARE MODE",
            ));
        }

        return Some(match m {
            "DROP" | "TRUNCATE" | "GRANT" | "REVOKE" => SqlRiskAssessment::high_risk(
                1,
                matches!(m, "DROP" | "TRUNCATE"),
                format!("statement contains high-risk keyword {m}"),
            ),
            "CREATE" | "ALTER" | "RENAME" => {
                SqlRiskAssessment::ddl(1, false, format!("statement contains DDL keyword {m}"))
            }
            "DELETE" | "UPDATE" => {
                let has_where = words.iter().any(|t| t.upper == "WHERE");
                if has_where {
                    SqlRiskAssessment::safe_write(
                        1,
                        format!("writable CTE / statement with {m} ... WHERE"),
                    )
                } else {
                    SqlRiskAssessment::high_risk(
                        1,
                        false,
                        format!("writable CTE / statement with unguarded {m} (missing WHERE)"),
                    )
                }
            }
            "INSERT" | "MERGE" | "REPLACE" | "UPSERT" => SqlRiskAssessment::safe_write(
                1,
                format!("writable CTE / statement contains {m}"),
            ),
            _ => SqlRiskAssessment::high_risk(
                1,
                false,
                format!("mutating or side-effect keyword {m} in query"),
            ),
        });
    }

    // Reject locking reads (`SELECT ... FOR UPDATE` / `FOR SHARE` / `FOR KEY SHARE` / `FOR NO KEY UPDATE`).
    for pair in words.windows(2) {
        if pair[0].upper == "FOR"
            && matches!(pair[1].upper.as_str(), "UPDATE" | "SHARE" | "NO" | "KEY")
        {
            return Some(SqlRiskAssessment::safe_write(
                1,
                "locking SELECT ... FOR UPDATE/SHARE",
            ));
        }
    }
    None
}

fn classify_sqlite_pragma(tokens: &[LexToken]) -> SqlRiskAssessment {
    if tokens.iter().any(|t| t.kind == TokenKind::Assign) {
        return SqlRiskAssessment::safe_write(1, "PRAGMA assignment mutates database/session state");
    }
    // Expect `PRAGMA [schema.]name [(...)]`
    let rest = &tokens[1..];
    if rest.is_empty() {
        return SqlRiskAssessment::safe_write(1, "incomplete PRAGMA statement (fail-closed)");
    }
    let (name_tok, tail) = if rest.len() >= 3
        && matches!(rest[0].kind, TokenKind::Word | TokenKind::QuotedIdent)
        && rest[1].kind == TokenKind::Dot
        && matches!(rest[2].kind, TokenKind::Word | TokenKind::QuotedIdent)
    {
        (&rest[2], &rest[3..])
    } else if matches!(rest[0].kind, TokenKind::Word | TokenKind::QuotedIdent) {
        (&rest[0], &rest[1..])
    } else {
        return SqlRiskAssessment::safe_write(1, "unrecognized PRAGMA syntax (fail-closed)");
    };

    let name = name_tok.upper.as_str();
    if tail.is_empty() {
        if SQLITE_READ_ONLY_ARG_PRAGMAS.contains(&name)
            || SQLITE_READ_ONLY_NOARG_PRAGMAS.contains(&name)
        {
            SqlRiskAssessment::read_only(1, format!("read-only PRAGMA {name}"))
        } else {
            SqlRiskAssessment::safe_write(1, format!("mutating or non-allowlisted PRAGMA {name}"))
        }
    } else if tail.first().is_some_and(|t| t.kind == TokenKind::LParen)
        && tail.last().is_some_and(|t| t.kind == TokenKind::RParen)
    {
        if SQLITE_READ_ONLY_ARG_PRAGMAS.contains(&name) {
            SqlRiskAssessment::read_only(1, format!("read-only PRAGMA {name}(...)"))
        } else {
            SqlRiskAssessment::safe_write(
                1,
                format!("parameterized PRAGMA {name}(...) mutates database/session state"),
            )
        }
    } else {
        SqlRiskAssessment::safe_write(1, format!("PRAGMA {name} with arguments mutates state"))
    }
}

/// Validates a single SQL statement inside `ConnectArgs.init_script` on a read-only protected
/// connection. Permits ONLY:
/// - strictly read-only queries (`SELECT`, read-only `PRAGMA`, `SHOW`, `VALUES`),
/// - session-scoped `USE <ident>`,
/// - session-scoped `SET ...` (blocking `GLOBAL`/`PERSIST`/`SYSTEM`, write keywords, and
///   disabling read-only mode via `READ WRITE` / `default_transaction_read_only = off`).
pub fn validate_read_only_init_statement(dialect: SqlDialect, stmt: &str) -> Result<(), String> {
    let options = SqlParsingOptions::for_dialect(dialect);
    let tokens = tokenize_sql_keywords(stmt, options).map_err(|e| e.to_string())?;
    let first = match tokens.first() {
        Some(t) if t.kind == TokenKind::Word => t,
        Some(_) => return Err("unexpected leading token in init_script".into()),
        None => return Ok(()),
    };
    let single = classify_single_statement(stmt, options);
    if single.is_read_only {
        return Ok(());
    }
    match first.upper.as_str() {
        "USE" => {
            if tokens.iter().any(|t| matches!(t.kind, TokenKind::Assign | TokenKind::LParen | TokenKind::RParen)) {
                return Err("complex USE statement is blocked in read-only init_script".into());
            }
            let ident_count = tokens
                .iter()
                .skip(1)
                .filter(|t| matches!(t.kind, TokenKind::Word | TokenKind::QuotedIdent))
                .count();
            if (1..=2).contains(&ident_count) {
                Ok(())
            } else {
                Err("invalid USE statement in read-only init_script".into())
            }
        }
        "SET" => {
            let words: Vec<&str> = tokens
                .iter()
                .filter(|t| t.kind == TokenKind::Word)
                .map(|t| t.upper.as_str())
                .collect();
            for w in words.iter().skip(1) {
                if matches!(
                    *w,
                    "GLOBAL"
                        | "PERSIST"
                        | "PERSIST_ONLY"
                        | "SYSTEM"
                        | "ROLE"
                        | "AUTHORIZATION"
                        | "INSERT"
                        | "UPDATE"
                        | "DELETE"
                        | "MERGE"
                        | "REPLACE"
                        | "UPSERT"
                        | "CREATE"
                        | "ALTER"
                        | "DROP"
                        | "TRUNCATE"
                        | "RENAME"
                        | "CALL"
                        | "EXEC"
                        | "EXECUTE"
                        | "DO"
                        | "COPY"
                        | "LOAD"
                        | "IMPORT"
                        | "GRANT"
                        | "REVOKE"
                        | "VACUUM"
                        | "REINDEX"
                        | "ATTACH"
                        | "DETACH"
                        | "LOCK"
                        | "REFRESH"
                        | "INTO"
                ) {
                    return Err(format!(
                        "unsafe keyword '{w}' in SET statement is blocked in read-only init_script"
                    ));
                }
            }
            for pair in words.windows(2) {
                if pair[0] == "READ" && pair[1] == "WRITE" {
                    return Err("SET READ WRITE is blocked in read-only init_script".into());
                }
            }
            if words.contains(&"DEFAULT_TRANSACTION_READ_ONLY")
                && !(words.contains(&"ON") || words.contains(&"TRUE"))
            {
                return Err(
                    "disabling default_transaction_read_only is blocked in read-only init_script"
                        .into(),
                );
            }
            Ok(())
        }
        _ => Err(format!(
            "init_script statement blocked on read-only connection: {}",
            single.reason
        )),
    }
}

const CYPHER_HIGH_RISK_KEYWORDS: &[&str] = &[
    "DELETE",
    "DETACH",
    "NODETACH",
    "DROP",
    "CALL",
    "LOAD",
    "GRANT",
    "DENY",
    "REVOKE",
    "TERMINATE",
    "STOP",
    "DEALLOCATE",
    "TRUNCATE",
    "EXEC",
    "EXECUTE",
];

const CYPHER_DDL_KEYWORDS: &[&str] = &["CREATE", "ALTER", "RENAME"];

const CYPHER_WRITE_KEYWORDS: &[&str] = &[
    "MERGE",
    "SET",
    "REMOVE",
    "FOREACH",
    "INSERT",
    "UPDATE",
    "IMPORT",
    "COPY",
    "START",
    "ENABLE",
    "DISABLE",
    "REALLOCATE",
    "PROFILE",
];

/// Detect if a statement begins (after whitespace / Cypher `//` / `/* */` comments) with a
/// Cypher read-query starter (`MATCH`, `OPTIONAL`, `RETURN`, `UNWIND`) or a Cypher `//` comment.
fn is_cypher_candidate(stmt: &str) -> bool {
    let chars: Vec<char> = stmt.chars().collect();
    let mut i = 0usize;
    let mut saw_slash_comment = false;
    while i < chars.len() {
        let ch = chars[i];
        let next = chars.get(i + 1).copied();
        if ch.is_whitespace() {
            i += 1;
            continue;
        }
        if ch == '/' && next == Some('/') {
            saw_slash_comment = true;
            while i < chars.len() && chars[i] != '\n' {
                i += 1;
            }
            continue;
        }
        if ch == '/' && next == Some('*') {
            let third = chars.get(i + 2).copied();
            let fourth = chars.get(i + 3).copied();
            if third == Some('!') || (third == Some('M') && fourth == Some('!')) {
                return false;
            }
            i += 2;
            while i + 1 < chars.len() && !(chars[i] == '*' && chars[i + 1] == '/') {
                i += 1;
            }
            if i + 1 >= chars.len() {
                return false;
            }
            i += 2;
            continue;
        }
        if ch.is_ascii_alphabetic() || ch == '_' {
            let start = i;
            while i < chars.len()
                && (chars[i].is_ascii_alphanumeric() || chars[i] == '_' || chars[i] == '$')
            {
                i += 1;
            }
            let word: String = chars[start..i].iter().collect();
            return matches!(
                word.to_ascii_uppercase().as_str(),
                "MATCH" | "OPTIONAL" | "RETURN" | "UNWIND"
            ) || saw_slash_comment;
        }
        return saw_slash_comment;
    }
    saw_slash_comment
}

/// Dedicated Cypher lexer: recognizes `//` line comments and `/* ... */` block comments,
/// treats `--` as graph pattern punctuation (NEVER a comment, preventing `--` bypasses),
/// skips single/double-quoted string literals with backslash escapes, emits backtick
/// identifiers as `QuotedIdent`, and enforces balanced `()`, `[]`, `{}` delimiters fail-closed.
fn tokenize_cypher_keywords(stmt: &str) -> Result<Vec<LexToken>, &'static str> {
    let chars: Vec<char> = stmt.chars().collect();
    let mut i = 0usize;
    let mut delim_stack: Vec<char> = Vec::new();
    let mut tokens = Vec::new();

    while i < chars.len() {
        let ch = chars[i];
        let next = chars.get(i + 1).copied();

        if ch.is_whitespace() {
            i += 1;
            continue;
        }

        // Cypher `//` line comment
        if ch == '/' && next == Some('/') {
            while i < chars.len() && chars[i] != '\n' {
                i += 1;
            }
            continue;
        }

        // Block comment (reject MySQL executable comments fail-closed)
        if ch == '/' && next == Some('*') {
            let third = chars.get(i + 2).copied();
            let fourth = chars.get(i + 3).copied();
            if third == Some('!') || (third == Some('M') && fourth == Some('!')) {
                return Err("executable comment in Cypher is blocked (fail-closed)");
            }
            i += 2;
            let mut closed = false;
            while i + 1 < chars.len() {
                if chars[i] == '*' && chars[i + 1] == '/' {
                    i += 2;
                    closed = true;
                    break;
                }
                i += 1;
            }
            if !closed {
                return Err("unclosed Cypher block comment (fail-closed)");
            }
            continue;
        }

        // Cypher string literals ('...' or "...") with backslash escape support
        if matches!(ch, '\'' | '"') {
            let quote = ch;
            i += 1;
            let mut closed = false;
            while i < chars.len() {
                if chars[i] == '\\' {
                    if i + 1 >= chars.len() {
                        return Err("unclosed Cypher string literal (fail-closed)");
                    }
                    i += 2;
                    continue;
                }
                if chars[i] == quote {
                    i += 1;
                    closed = true;
                    break;
                }
                i += 1;
            }
            if !closed {
                return Err("unclosed Cypher string literal (fail-closed)");
            }
            continue;
        }

        // Backtick-quoted Cypher identifier (`...`, doubled backtick escapes literal backtick)
        if ch == '`' {
            i += 1;
            let mut content = String::new();
            let mut closed = false;
            while i < chars.len() {
                if chars[i] == '`' {
                    i += 1;
                    if i < chars.len() && chars[i] == '`' {
                        content.push('`');
                        i += 1;
                        continue;
                    }
                    closed = true;
                    break;
                }
                content.push(chars[i]);
                i += 1;
            }
            if !closed {
                return Err("unclosed Cypher backtick identifier (fail-closed)");
            }
            tokens.push(LexToken {
                upper: content.to_ascii_uppercase(),
                depth: delim_stack.len(),
                kind: TokenKind::QuotedIdent,
            });
            continue;
        }

        let depth = delim_stack.len();
        match ch {
            '(' | '[' | '{' => {
                let kind = if ch == '(' { TokenKind::LParen } else { TokenKind::OtherPunct };
                tokens.push(LexToken { upper: ch.to_string(), depth, kind });
                delim_stack.push(ch);
                i += 1;
                continue;
            }
            ')' | ']' | '}' => {
                let expected = match ch {
                    ')' => '(',
                    ']' => '[',
                    _ => '{',
                };
                if delim_stack.pop() != Some(expected) {
                    return Err("unbalanced Cypher delimiter (fail-closed)");
                }
                let kind = if ch == ')' { TokenKind::RParen } else { TokenKind::OtherPunct };
                tokens.push(LexToken {
                    upper: ch.to_string(),
                    depth: delim_stack.len(),
                    kind,
                });
                i += 1;
                continue;
            }
            '=' => {
                tokens.push(LexToken { upper: "=".into(), depth, kind: TokenKind::Assign });
                i += 1;
                continue;
            }
            '.' => {
                tokens.push(LexToken { upper: ".".into(), depth, kind: TokenKind::Dot });
                i += 1;
                continue;
            }
            ',' => {
                tokens.push(LexToken { upper: ",".into(), depth, kind: TokenKind::Comma });
                i += 1;
                continue;
            }
            _ => {}
        }

        if ch.is_ascii_alphabetic() || ch == '_' {
            let start = i;
            while i < chars.len()
                && (chars[i].is_ascii_alphanumeric() || chars[i] == '_' || chars[i] == '$')
            {
                i += 1;
            }
            let word: String = chars[start..i].iter().collect();
            tokens.push(LexToken {
                upper: word.to_ascii_uppercase(),
                depth,
                kind: TokenKind::Word,
            });
            continue;
        }

        tokens.push(LexToken {
            upper: ch.to_string(),
            depth,
            kind: TokenKind::OtherPunct,
        });
        i += 1;
    }

    if !delim_stack.is_empty() {
        return Err("unbalanced Cypher delimiter (fail-closed)");
    }
    Ok(tokens)
}

/// Fail-closed classifier for Cypher statements (Neo4j JDBC).
/// Permits ONLY statements starting with `MATCH`, `OPTIONAL MATCH`, `RETURN`, or `UNWIND`
/// that contain a top-level `RETURN` clause and ZERO mutating/DDL/side-effect keywords.
fn classify_cypher_statement(stmt: &str) -> SqlRiskAssessment {
    let mut tokens = match tokenize_cypher_keywords(stmt) {
        Ok(t) => t,
        Err(reason) => return SqlRiskAssessment::high_risk(1, false, reason),
    };

    while tokens
        .last()
        .is_some_and(|t| t.kind == TokenKind::OtherPunct && t.upper == ";")
    {
        tokens.pop();
    }
    if tokens
        .iter()
        .any(|t| t.kind == TokenKind::OtherPunct && t.upper == ";")
    {
        return SqlRiskAssessment::high_risk(
            1,
            false,
            "multi-statement Cypher input is blocked (fail-closed)",
        );
    }

    if tokens.is_empty() {
        return SqlRiskAssessment::read_only(0, "empty or comment-only Cypher");
    }

    // Check every token for write / DDL / side-effect keywords first (skipping property
    // accesses after `.` and aliases after `AS`; whole-word token match prevents false
    // positives on identifiers like `created_at` or `offset`).
    for (idx, tok) in tokens.iter().enumerate() {
        if tok.kind != TokenKind::Word {
            continue;
        }
        let prev = idx.checked_sub(1).and_then(|p| tokens.get(p));
        if matches!(prev.map(|t| t.kind), Some(TokenKind::Dot)) {
            continue;
        }
        if prev.is_some_and(|t| t.kind == TokenKind::Word && t.upper == "AS") {
            continue;
        }
        let w = tok.upper.as_str();
        if CYPHER_HIGH_RISK_KEYWORDS.contains(&w) {
            return SqlRiskAssessment::high_risk(
                1,
                matches!(w, "DROP" | "TRUNCATE"),
                format!("Cypher statement contains high-risk or side-effect keyword {w}"),
            );
        }
        if CYPHER_DDL_KEYWORDS.contains(&w) {
            return SqlRiskAssessment::ddl(
                1,
                false,
                format!("Cypher statement contains write/DDL keyword {w}"),
            );
        }
        if CYPHER_WRITE_KEYWORDS.contains(&w) {
            return SqlRiskAssessment::safe_write(
                1,
                format!("Cypher statement contains mutating keyword {w}"),
            );
        }
    }

    // Require an explicit read-only Cypher starting clause.
    let first = &tokens[0];
    if first.kind != TokenKind::Word {
        return SqlRiskAssessment::high_risk(
            1,
            false,
            "unrecognized leading token in Cypher statement (fail-closed)",
        );
    }
    let starter = match first.upper.as_str() {
        "MATCH" => "MATCH",
        "RETURN" => "RETURN",
        "UNWIND" => "UNWIND",
        "OPTIONAL" => {
            if tokens
                .get(1)
                .is_some_and(|t| t.kind == TokenKind::Word && t.upper == "MATCH")
            {
                "OPTIONAL MATCH"
            } else {
                return SqlRiskAssessment::high_risk(
                    1,
                    false,
                    "OPTIONAL must be followed by MATCH in read-only Cypher (fail-closed)",
                );
            }
        }
        other => {
            return SqlRiskAssessment::high_risk(
                1,
                false,
                format!("unrecognized Cypher verb '{other}' (fail-closed)"),
            );
        }
    };

    // Must contain a genuine top-level RETURN clause (not `.return` or `AS return`).
    let has_return = tokens.iter().enumerate().any(|(idx, tok)| {
        if tok.kind != TokenKind::Word || tok.depth != 0 || tok.upper != "RETURN" {
            return false;
        }
        let prev = idx.checked_sub(1).and_then(|p| tokens.get(p));
        !matches!(prev.map(|t| t.kind), Some(TokenKind::Dot))
            && !prev.is_some_and(|t| t.kind == TokenKind::Word && t.upper == "AS")
    });
    if !has_return {
        return SqlRiskAssessment::high_risk(
            1,
            false,
            "Cypher read-only query must contain a RETURN clause (fail-closed)",
        );
    }

    SqlRiskAssessment::read_only(1, format!("read-only Cypher {starter} query"))
}

fn classify_single_statement(stmt: &str, options: SqlParsingOptions) -> SqlRiskAssessment {
    if is_cypher_candidate(stmt) {
        return classify_cypher_statement(stmt);
    }
    let tokens = match tokenize_sql_keywords(stmt, options) {
        Ok(t) => t,
        Err(reason) => return SqlRiskAssessment::high_risk(1, false, reason),
    };
    let words: Vec<&LexToken> = tokens.iter().filter(|t| t.kind == TokenKind::Word).collect();
    let Some(first) = words.first() else {
        return SqlRiskAssessment::read_only(1, "no executable tokens");
    };
    let kw = first.upper.as_str();

    match kw {
        "SELECT" | "TABLE" | "VALUES" | "WITH" => {
            if let Some(risk) = find_mutating_assessment_in_query(&tokens, 0) {
                return risk;
            }
            SqlRiskAssessment::read_only(1, format!("read-only {kw} query"))
        }
        "SHOW" | "DESCRIBE" | "DESC" | "HELP" => {
            SqlRiskAssessment::read_only(1, format!("metadata inspection ({kw})"))
        }
        "EXPLAIN" => {
            // `EXPLAIN ANALYZE` actually executes the inner statement!
            let is_analyze = words.iter().any(|t| t.upper == "ANALYZE" || t.upper == "ANALYSE");
            let has_write = find_mutating_assessment_in_query(&tokens, 1).is_some();
            if is_analyze && has_write {
                SqlRiskAssessment::high_risk(1, false, "EXPLAIN ANALYZE on mutating statement executes writes")
            } else if has_write {
                SqlRiskAssessment::safe_write(1, "EXPLAIN over mutating statement (fail-closed)")
            } else {
                SqlRiskAssessment::read_only(1, "read-only EXPLAIN")
            }
        }
        "PRAGMA" => classify_sqlite_pragma(&tokens),
        "INSERT" | "REPLACE" | "MERGE" | "UPSERT" => {
            SqlRiskAssessment::safe_write(1, format!("DML write ({kw})"))
        }
        "UPDATE" | "DELETE" => {
            let has_top_level_where = words.iter().any(|t| t.depth == 0 && t.upper == "WHERE");
            if has_top_level_where {
                SqlRiskAssessment::safe_write(1, format!("scoped {kw} with WHERE clause"))
            } else {
                SqlRiskAssessment::high_risk(1, false, format!("unscoped {kw} without WHERE clause"))
            }
        }
        "CREATE" | "ALTER" | "RENAME" | "COMMENT" | "ANALYZE" | "VACUUM" | "REINDEX" | "REFRESH"
        | "ATTACH" | "DETACH" => {
            let destructive = kw == "ALTER" && words.iter().any(|t| t.upper == "DROP");
            SqlRiskAssessment::ddl(1, destructive, format!("DDL / admin statement ({kw})"))
        }
        "DROP" | "TRUNCATE" => {
            SqlRiskAssessment::high_risk(1, true, format!("destructive DDL ({kw})"))
        }
        "BEGIN" | "START" | "COMMIT" | "ROLLBACK" | "SAVEPOINT" | "RELEASE" | "USE" | "SET" => {
            SqlRiskAssessment::safe_write(1, format!("transaction or session state change ({kw})"))
        }
        "GRANT" | "REVOKE" | "CALL" | "EXEC" | "EXECUTE" | "DO" | "COPY" | "LOAD" | "KILL"
        | "SHUTDOWN" | "LOCK" | "UNLOCK" => {
            SqlRiskAssessment::high_risk(1, false, format!("high-risk or side-effecting statement ({kw})"))
        }
        other => {
            // Fail-closed for any unknown SQL verb.
            SqlRiskAssessment::high_risk(1, false, format!("unrecognized SQL verb '{other}' (fail-closed)"))
        }
    }
}

// ── Non-SQL Engine Write-Risk Helpers (reused by WU-02 GuardedDriver) ────────

const REDIS_READ_ONLY_COMMANDS: &[&str] = &[
    "GET", "MGET", "STRLEN", "GETRANGE", "SUBSTR", "EXISTS", "TYPE", "TTL", "PTTL", "EXPIRETIME",
    "PEXPIRETIME", "KEYS", "SCAN", "DBSIZE", "INFO", "PING", "ECHO", "TIME", "SELECT", "LLEN",
    "LRANGE", "LINDEX", "LPOS", "HGET", "HMGET", "HGETALL", "HKEYS", "HVALS", "HLEN", "HEXISTS",
    "HSCAN", "HSTRLEN", "HRANDFIELD", "SCARD", "SMEMBERS", "SISMEMBER", "SMISMEMBER",
    "SRANDMEMBER", "SSCAN", "SINTER", "SUNION", "SDIFF", "ZCARD", "ZRANGE", "ZREVRANGE",
    "ZRANGEBYSCORE", "ZREVRANGEBYSCORE", "ZRANGEBYLEX", "ZSCORE", "ZMSCORE", "ZRANK", "ZREVRANK",
    "ZCOUNT", "ZLEXCOUNT", "ZSCAN", "XLEN", "XRANGE", "XREVRANGE", "BITCOUNT", "GETBIT", "BITPOS",
    "PFCOUNT", "GEOPOS", "GEODIST", "GEOHASH", "GEOSEARCH", "JSON.GET", "JSON.TYPE",
    "JSON.STRLEN", "JSON.OBJKEYS", "JSON.OBJLEN", "JSON.ARRLEN", "FT.SEARCH", "FT.INFO",
    "FT._LIST", "DUMP", "RANDOMKEY",
];

const REDIS_HIGH_RISK_COMMANDS: &[&str] = &[
    "FLUSHDB", "FLUSHALL", "DEL", "UNLINK", "EVAL", "EVALSHA", "FCALL", "SHUTDOWN", "MIGRATE",
    "RESTORE", "SWAPDB", "SLAVEOF", "REPLICAOF", "DEBUG", "MODULE", "SCRIPT",
];

/// Fail-closed risk classification for a Redis command line.
pub fn classify_redis_command(input: &str) -> SqlRiskAssessment {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return SqlRiskAssessment::read_only(0, "empty Redis input");
    }
    let parts: Vec<String> = trimmed
        .split_whitespace()
        .take(2)
        .map(|s| s.to_ascii_uppercase())
        .collect();
    let cmd = parts[0].as_str();
    let sub = parts.get(1).map(|s| s.as_str());

    // Two-word read-only subcommands
    let two_word_ro = matches!(
        (cmd, sub),
        ("CLIENT", Some("LIST" | "ID" | "INFO" | "GETNAME"))
            | ("CONFIG", Some("GET"))
            | ("ACL", Some("LIST" | "WHOAMI" | "USERS" | "GETUSER" | "LOG" | "CAT"))
            | ("CLUSTER", Some("INFO" | "NODES" | "SLOTS" | "SHARDS"))
            | ("OBJECT", Some("ENCODING" | "IDLETIME" | "REFCOUNT" | "FREQ"))
            | ("MEMORY", Some("USAGE" | "STATS" | "DOCTOR"))
            | ("SLOWLOG", Some("GET" | "LEN"))
            | ("COMMAND", Some("COUNT" | "INFO" | "LIST" | "DOCS"))
            | ("PUBSUB", Some("CHANNELS" | "NUMSUB" | "NUMPAT"))
            | ("XINFO", Some("STREAM" | "GROUPS" | "CONSUMERS"))
    );
    if two_word_ro || REDIS_READ_ONLY_COMMANDS.contains(&cmd) {
        return SqlRiskAssessment::read_only(1, format!("read-only Redis command {cmd}"));
    }
    if REDIS_HIGH_RISK_COMMANDS.contains(&cmd)
        || matches!((cmd, sub), ("CONFIG", Some("SET" | "RESETSTAT")) | ("ACL", Some("SETUSER" | "DELUSER")))
    {
        return SqlRiskAssessment::high_risk(1, false, format!("high-risk Redis command {cmd}"));
    }
    // Fail-closed: SET/HSET/EXPIRE and unknown commands are mutations.
    SqlRiskAssessment::safe_write(1, format!("mutating or unknown Redis command {cmd}"))
}

/// Fail-closed risk classification for a MongoDB shell/JSON command.
/// Rejects write methods, DDL methods, and `aggregate` pipelines containing `$out` or `$merge`.
pub fn classify_mongo_query(input: &str) -> SqlRiskAssessment {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return SqlRiskAssessment::read_only(0, "empty MongoDB query");
    }
    let lower = trimmed.to_ascii_lowercase();

    // Check aggregate pipeline stages that write collections (`$out`, `$merge`).
    if lower.contains("$out") || lower.contains("$merge") {
        return SqlRiskAssessment::high_risk(
            1,
            false,
            "MongoDB aggregate pipeline contains $out or $merge write stage",
        );
    }

    // Explicit destructive / write methods
    for destructive in [
        "dropdatabase",
        ".drop(",
        "dropindex",
        "dropindexes",
        "deletemany",
        "remove(",
        "renamecollection",
        "\"drop\"",
        "\"dropdatabase\"",
    ] {
        if lower.contains(destructive) {
            return SqlRiskAssessment::high_risk(
                1,
                destructive.contains("drop") || destructive.contains("rename"),
                format!("destructive MongoDB operation ({destructive})"),
            );
        }
    }

    for mutating in [
        "insertone",
        "insertmany",
        ".insert(",
        "updateone",
        "updatemany",
        ".update(",
        "replaceone",
        "deleteone",
        "findoneandupdate",
        "findoneandreplace",
        "findoneanddelete",
        "findandmodify",
        "bulkwrite",
        "createindex",
        "createcollection",
        "\"insert\"",
        "\"update\"",
        "\"delete\"",
        "\"findandmodify\"",
    ] {
        if lower.contains(mutating) {
            return SqlRiskAssessment::safe_write(
                1,
                format!("mutating MongoDB operation ({mutating})"),
            );
        }
    }

    // Read-only allowlist (fail-closed!)
    for ro in [
        ".find(",
        ".findone(",
        ".count(",
        ".countdocuments(",
        ".estimateddocumentcount(",
        ".distinct(",
        ".aggregate(",
        ".stats(",
        ".getindexes(",
        "listcollections",
        "listdatabases",
        "\"find\"",
        "\"aggregate\"",
        "\"count\"",
        "\"distinct\"",
        "\"ping\"",
        "\"serverstatus\"",
    ] {
        if lower.contains(ro) {
            return SqlRiskAssessment::read_only(1, format!("read-only MongoDB query ({ro})"));
        }
    }

    SqlRiskAssessment::high_risk(1, false, "unrecognized MongoDB command (fail-closed)")
}

/// Fail-closed risk classification for Elasticsearch REST or ES SQL requests.
/// Allows only `GET`, `HEAD`, read-only SQL, and `POST` to `/_search`, `/_msearch`,
/// `/_count`, `/_sql`, `/_explain`, `/_analyze`, `/_validate/query`.
pub fn classify_elasticsearch_request(input: &str) -> SqlRiskAssessment {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return SqlRiskAssessment::read_only(0, "empty Elasticsearch input");
    }
    let first_line = trimmed.lines().next().unwrap_or("").trim();
    let mut parts = first_line.split_whitespace();
    let verb = parts.next().unwrap_or("").to_ascii_uppercase();
    let path = parts.next().unwrap_or("").split('?').next().unwrap_or("");

    match verb.as_str() {
        "GET" | "HEAD" => SqlRiskAssessment::read_only(1, format!("read-only Elasticsearch {verb}")),
        "SELECT" | "SHOW" | "DESCRIBE" | "DESC" => {
            classify_sql_risk_for_dialect(SqlDialect::Generic, trimmed)
        }
        "POST" => {
            let norm = path.trim_end_matches('/');
            let is_ro_post = matches!(
                norm,
                "/_search" | "/_msearch" | "/_count" | "/_sql" | "/_analyze" | "/_validate/query"
            ) || norm.ends_with("/_search")
                || norm.ends_with("/_msearch")
                || norm.ends_with("/_count")
                || norm.ends_with("/_sql")
                || norm.ends_with("/_explain")
                || norm.ends_with("/_analyze")
                || norm.ends_with("/_validate/query");
            if is_ro_post {
                SqlRiskAssessment::read_only(1, format!("read-only Elasticsearch POST {norm}"))
            } else if norm.contains("_delete_by_query") || norm.contains("_bulk") || norm.contains("_reindex") {
                SqlRiskAssessment::high_risk(1, false, format!("high-risk Elasticsearch POST {norm}"))
            } else {
                SqlRiskAssessment::safe_write(1, format!("mutating Elasticsearch POST {norm}"))
            }
        }
        "DELETE" => SqlRiskAssessment::high_risk(1, true, "destructive Elasticsearch DELETE"),
        "PUT" | "PATCH" => SqlRiskAssessment::safe_write(1, format!("mutating Elasticsearch {verb}")),
        _ => SqlRiskAssessment::high_risk(1, false, format!("unrecognized Elasticsearch operation '{verb}' (fail-closed)")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_read_only_queries() {
        for sql in [
            "SELECT * FROM orders WHERE id = 1",
            "WITH active AS (SELECT id FROM users) SELECT * FROM active",
            "SHOW TABLES",
            "EXPLAIN SELECT * FROM orders",
            "PRAGMA table_info(orders)",
            "VALUES (1, 'a')",
        ] {
            let r = classify_sql_risk(DatabaseType::Postgres, sql);
            assert!(r.is_read_only, "expected read-only for `{sql}`, got {r:?}");
            assert_eq!(r.level, SqlRiskLevel::ReadOnly);
        }
    }

    #[test]
    fn catches_writable_ctes_fail_closed() {
        let del_cte = "WITH purged AS (DELETE FROM orders RETURNING *) SELECT * FROM purged";
        let r = classify_sql_risk(DatabaseType::Postgres, del_cte);
        assert!(!r.is_read_only);
        assert_eq!(r.level, SqlRiskLevel::HighRiskWrite);

        let upd_cte = "WITH changed AS (UPDATE orders SET status = 'x' WHERE id = 1 RETURNING *) SELECT * FROM changed";
        let r2 = classify_sql_risk(DatabaseType::Postgres, upd_cte);
        assert!(!r2.is_read_only);
        assert_eq!(r2.level, SqlRiskLevel::SafeWrite);

        let ins_cte = "WITH ins AS (INSERT INTO logs(msg) VALUES ('hi') RETURNING id) SELECT * FROM ins";
        let r3 = classify_sql_risk(DatabaseType::Postgres, ins_cte);
        assert!(!r3.is_read_only);
        assert_eq!(r3.level, SqlRiskLevel::SafeWrite);
    }

    #[test]
    fn catches_multi_statement_smuggling() {
        let smuggled = "SELECT 1; DELETE FROM users";
        let r = classify_sql_risk(DatabaseType::Postgres, smuggled);
        assert!(!r.is_read_only);
        assert_eq!(r.statement_count, 2);
        assert_eq!(r.level, SqlRiskLevel::HighRiskWrite);
        assert!(!is_read_only_single_statement(DatabaseType::Postgres, "SELECT 1; SELECT 2"));
    }

    #[test]
    fn catches_comment_bypass_and_executable_comments() {
        let line_bypass = "-- SELECT 1\nDELETE FROM orders";
        assert!(!is_read_only_sql(DatabaseType::Postgres, line_bypass));

        let block_bypass = "/* SELECT 1 */ UPDATE orders SET amount = 0";
        let r = classify_sql_risk(DatabaseType::Postgres, block_bypass);
        assert!(!r.is_read_only);
        assert_eq!(r.level, SqlRiskLevel::HighRiskWrite);

        let mysql_exec_comment = "SELECT 1 /*!50000 ; DROP TABLE users */";
        let r2 = classify_sql_risk(DatabaseType::Mysql, mysql_exec_comment);
        assert!(!r2.is_read_only);
        assert_eq!(r2.level, SqlRiskLevel::HighRiskWrite);

        let unclosed = "SELECT 'unterminated";
        assert!(!is_read_only_sql(DatabaseType::Postgres, unclosed));
    }

    #[test]
    fn distinguishes_safe_write_high_risk_write_and_ddl() {
        let ins = classify_sql_risk(DatabaseType::Postgres, "INSERT INTO t VALUES (1)");
        assert_eq!(ins.level, SqlRiskLevel::SafeWrite);

        let scoped_upd = classify_sql_risk(DatabaseType::Postgres, "UPDATE t SET v = 1 WHERE id = 2");
        assert_eq!(scoped_upd.level, SqlRiskLevel::SafeWrite);

        let unscoped_upd = classify_sql_risk(DatabaseType::Postgres, "UPDATE t SET v = 1");
        assert_eq!(unscoped_upd.level, SqlRiskLevel::HighRiskWrite);

        let unscoped_del = classify_sql_risk(DatabaseType::Postgres, "DELETE FROM t");
        assert_eq!(unscoped_del.level, SqlRiskLevel::HighRiskWrite);

        let ddl = classify_sql_risk(DatabaseType::Postgres, "CREATE TABLE t (id INT)");
        assert_eq!(ddl.level, SqlRiskLevel::Ddl);
        assert!(ddl.is_ddl);

        let drop = classify_sql_risk(DatabaseType::Postgres, "DROP TABLE t");
        assert_eq!(drop.level, SqlRiskLevel::HighRiskWrite);
        assert!(drop.is_ddl && drop.is_destructive);

        let explain_analyze_del = classify_sql_risk(DatabaseType::Postgres, "EXPLAIN ANALYZE DELETE FROM t WHERE id = 1");
        assert!(!explain_analyze_del.is_read_only);
        assert_eq!(explain_analyze_del.level, SqlRiskLevel::HighRiskWrite);

        let pragma_write = classify_sql_risk(DatabaseType::Sqlite, "PRAGMA foreign_keys = OFF");
        assert!(!pragma_write.is_read_only);
    }

    #[test]
    fn ignores_write_keywords_inside_string_literals() {
        let sql = "SELECT 'DELETE FROM users; DROP TABLE orders' AS note FROM t";
        let r = classify_sql_risk(DatabaseType::Postgres, sql);
        assert!(r.is_read_only);
        assert_eq!(r.level, SqlRiskLevel::ReadOnly);
    }

    #[test]
    fn non_sql_engine_helpers_fail_closed() {
        // Redis
        assert!(classify_engine_operation(DatabaseType::Redis, "GET user:1").is_read_only);
        assert!(classify_engine_operation(DatabaseType::Redis, "CONFIG GET maxmemory").is_read_only);
        assert!(!classify_engine_operation(DatabaseType::Redis, "SET user:1 foo").is_read_only);
        assert_eq!(
            classify_engine_operation(DatabaseType::Redis, "FLUSHALL").level,
            SqlRiskLevel::HighRiskWrite
        );

        // MongoDB
        assert!(classify_engine_operation(DatabaseType::Mongodb, "db.orders.find({status: 'ok'})").is_read_only);
        assert!(classify_engine_operation(DatabaseType::Mongodb, "db.orders.aggregate([{$match: {a: 1}}])").is_read_only);
        assert!(!classify_engine_operation(DatabaseType::Mongodb, "db.orders.aggregate([{$out: 'copy'}])").is_read_only);
        assert!(!classify_engine_operation(DatabaseType::Mongodb, "db.orders.aggregate([{$merge: {into: 'copy'}}])").is_read_only);
        assert!(!classify_engine_operation(DatabaseType::Mongodb, "db.orders.deleteMany({})").is_read_only);

        // Elasticsearch
        assert!(classify_engine_operation(DatabaseType::Elasticsearch, "GET /orders/_search").is_read_only);
        assert!(classify_engine_operation(DatabaseType::Elasticsearch, "POST /orders/_search\n{}").is_read_only);
        assert!(classify_engine_operation(DatabaseType::Elasticsearch, "POST /_sql\n{\"query\":\"SELECT 1\"}").is_read_only);
        assert!(!classify_engine_operation(DatabaseType::Elasticsearch, "POST /_bulk\n{}").is_read_only);
        assert!(!classify_engine_operation(DatabaseType::Elasticsearch, "DELETE /orders").is_read_only);
    }

    #[test]
    fn select_scalar_replace_and_character_set_are_read_only_while_writes_blocked() {
        for (db, sql) in [
            (DatabaseType::Postgres, "SELECT REPLACE(name, 'a', 'b') FROM users"),
            (DatabaseType::Mysql, "SELECT REPLACE(name, 'a', 'b') FROM users"),
            (DatabaseType::Sqlite, "SELECT REPLACE(name, 'a', 'b') FROM users"),
            (DatabaseType::Mysql, "SELECT CAST(c AS CHAR CHARACTER SET utf8mb4) FROM t"),
            (DatabaseType::Postgres, "SELECT /*/ ; still comment */ 1;"),
            (DatabaseType::Mysql, "/* /* */ SELECT 1"),
            (DatabaseType::Postgres, "/* a /* b */ ; c */ SELECT 1;"),
            (DatabaseType::Postgres, "SELECT E'a\\';b';"),
            (DatabaseType::Sqlite, "PRAGMA table_info(orders)"),
            (DatabaseType::Sqlite, "PRAGMA foreign_keys"),
            (DatabaseType::Sqlite, "PRAGMA busy_timeout"),
        ] {
            let r = classify_sql_risk(db, sql);
            assert!(r.is_read_only, "expected ReadOnly for {db:?} `{sql}`, got {r:?}");
            assert_eq!(r.level, SqlRiskLevel::ReadOnly, "expected ReadOnly level for {db:?} `{sql}`, got {r:?}");
        }

        for (db, sql) in [
            (DatabaseType::Postgres, "WITH d AS (DELETE FROM t RETURNING *) SELECT * FROM d"),
            (DatabaseType::Postgres, "SELECT * INTO backup FROM t"),
            (DatabaseType::Mysql, "SELECT * INTO OUTFILE '/tmp/pwn.txt' FROM t"),
            (DatabaseType::Postgres, "SELECT * FROM t FOR UPDATE"),
            (DatabaseType::Mysql, "SELECT * FROM t LOCK IN SHARE MODE"),
            (DatabaseType::Sqlite, "PRAGMA foreign_keys(0)"),
            (DatabaseType::Sqlite, "PRAGMA wal_checkpoint(TRUNCATE)"),
            (DatabaseType::Sqlite, "PRAGMA incremental_vacuum(10)"),
            (DatabaseType::Sqlite, "PRAGMA optimize"),
            (DatabaseType::Sqlite, "PRAGMA foreign_keys = OFF"),
        ] {
            let r = classify_sql_risk(db, sql);
            assert!(!r.is_read_only, "expected non-ReadOnly for {db:?} `{sql}`, got {r:?}");
        }
    }

    #[test]
    fn classifies_read_only_cypher_and_blocks_cypher_writes() {
        for cypher in [
            "MATCH (n) RETURN n LIMIT 10",
            "OPTIONAL MATCH (n:User {note: 'CREATE DELETE SET REMOVE'}) RETURN n.created_at, n.offset LIMIT 5",
            "RETURN 1 AS one",
            "UNWIND [1, 2, 3] AS x RETURN x",
            "MATCH (a:Person)-[r:KNOWS]->(b:Person) WHERE a.created_at > '2024-01-01' RETURN a.name, b.name ORDER BY a.offset LIMIT 10",
            "MATCH (a)--(b) RETURN a, b",
            "// read-only graph lookup\nMATCH (n:Movie) WHERE n.title = \"DROP TABLE\" RETURN n.title, n.set, n.delete LIMIT 5",
            "MATCH (a) RETURN a UNION MATCH (b) RETURN b",
        ] {
            let r = classify_sql_risk(DatabaseType::Jdbc, cypher);
            assert!(r.is_read_only, "expected ReadOnly Cypher for `{cypher}`, got {r:?}");
            assert_eq!(r.level, SqlRiskLevel::ReadOnly, "for `{cypher}`");
        }

        for cypher in [
            "CREATE (n:Test {name: 'x'})",
            "CREATE (n:Test) RETURN n",
            "MERGE (n:Test {id: 1}) RETURN n",
            "MATCH (n) DETACH DELETE n",
            "MATCH (n) DETACH DELETE n RETURN count(n)",
            "MATCH (n) DELETE n RETURN n",
            "MATCH (n) SET n.a = 1",
            "MATCH (n) SET n.a = 1 RETURN n",
            "MATCH (n) SET n:Admin RETURN n",
            "MATCH (n) REMOVE n.a RETURN n",
            "MATCH (n) CREATE (m:X) RETURN m",
            "MATCH (n) MERGE (m:X) RETURN m",
            "MATCH (n) DROP INDEX idx_n RETURN n",
            "CALL dbms.components() YIELD name RETURN name",
            "MATCH (n) CALL { WITH n DELETE n } RETURN n",
            "LOAD CSV FROM 'file:///etc/passwd' AS row RETURN row",
            "MATCH (n) LOAD CSV FROM 'http://evil' AS row RETURN row",
            "UNWIND [1, 2] AS x FOREACH (i IN [x] | SET x.v = i) RETURN x",
            "MATCH (a)-->(b) DELETE a RETURN a",
            "MATCH (a) RETURN a\nUNION\nMATCH (b)-->(c) DELETE b RETURN b",
            "MATCH (n) // RETURN n\nDELETE n",
            "MATCH (n)",
            "MATCH (n) WHERE n.return = 1",
            "OPTIONAL SELECT 1",
            "MATCH (n) RETURN n; CREATE (m:Evil)",
            "MATCH (n) RETURN 'unterminated",
        ] {
            let r = classify_sql_risk(DatabaseType::Jdbc, cypher);
            assert!(!r.is_read_only, "expected Cypher write/unsafe to be blocked for `{cypher}`, got {r:?}");
        }
    }
}
