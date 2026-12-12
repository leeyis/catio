//! SQLite Safe Table Rebuild Pipeline (`WU-10`).
//!
//! Protocol iron laws (any violation is a P0 defect):
//! 1. On an exclusive physical connection lock, OUTSIDE any transaction, read the original
//!    `PRAGMA foreign_keys` value and execute `PRAGMA foreign_keys = OFF` (inside a transaction,
//!    `PRAGMA foreign_keys = OFF` is a silent NO-OP in SQLite!).
//! 2. `BEGIN IMMEDIATE` -> `CREATE TABLE <tmp>` -> `INSERT INTO <tmp> (<non_gen_cols>) SELECT ... FROM <old>`
//!    -> `DROP TABLE <old>` (NEVER `ALTER TABLE <old> RENAME TO ...`, because SQLite 3.26+ rewrites
//!    child tables' `REFERENCES` clauses!) -> `ALTER TABLE <tmp> RENAME TO <old>` -> recreate all
//!    surviving indexes and triggers.
//! 3. Execute `PRAGMA "<schema>".foreign_key_check` and read ALL returned rows; assert 0 rows!
//!    If ANY violation row exists, immediately `ROLLBACK` and return a detailed error listing the
//!    violating `(table, rowid, parent, fkid)` rows.
//! 4. `COMMIT`.
//! 5. An RAII Guard unconditionally restores `PRAGMA foreign_keys` to its original value OUTSIDE any
//!    transaction on normal return, error return, OR panic!

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use rusqlite::Connection;
use tokio_util::sync::CancellationToken;

use crate::db::driver::Driver;
use crate::db::query_session::{TransactionAction, TransactionState};
use crate::db::sql::identifiers::{quote_ident_for_dialect, unquote_ident};
use crate::db::sql::table_alter::{
    ConstraintSpec, ForeignKeySpec, IndexSpec, ModifyColumnSpec, TableStructureChangePlan,
};
use crate::db::sql::types::SqlDialect;
use crate::db::DbError;

/// Introspected full SQLite table definition (including generated columns, composite PKs,
/// `WITHOUT ROWID`, `STRICT`, composite FKs, explicit indexes, triggers, and views).
#[derive(Debug, Clone, Default)]
pub struct SqliteTableSnapshot {
    pub schema: String,
    pub table: String,
    pub raw_table_sql: String,
    pub columns: Vec<SqliteColumnMeta>,
    pub foreign_keys: Vec<SqliteFkGroup>,
    pub check_constraints: Vec<SqliteConstraintMeta>,
    pub unique_constraints: Vec<SqliteConstraintMeta>,
    pub indexes: Vec<SqliteMasterEntry>,
    pub triggers: Vec<SqliteMasterEntry>,
    pub dependent_views: Vec<SqliteMasterEntry>,
    pub without_rowid: bool,
    pub strict: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SqliteColumnMeta {
    pub name: String,
    pub data_type: String,
    pub not_null: bool,
    pub default_expr: Option<String>,
    /// 1-based ordinal inside PRIMARY KEY (`0` if not part of PK).
    pub pk_ordinal: i32,
    pub autoincrement: bool,
    /// `hidden` from `PRAGMA table_xinfo`: 0 = normal, 2 = VIRTUAL generated, 3 = STORED generated.
    pub hidden: i32,
    /// Exact `GENERATED ALWAYS AS (...) VIRTUAL|STORED` clause if generated column.
    pub generated_clause: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SqliteFkGroup {
    pub id: i64,
    pub name: Option<String>,
    pub from_columns: Vec<String>,
    pub ref_table: String,
    pub to_columns: Vec<String>,
    pub on_delete: String,
    pub on_update: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SqliteConstraintMeta {
    pub name: Option<String>,
    pub sql_fragment: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SqliteMasterEntry {
    pub name: String,
    pub sql: String,
    /// Column names referenced by an explicit index (empty for triggers/views).
    pub indexed_columns: Vec<String>,
}

/// Complete, ordered SQLite rebuild plan ready for preview or execution.
#[derive(Debug, Clone)]
pub struct SqliteRebuildPlan {
    pub schema: String,
    pub table: String,
    pub temp_table: String,
    pub create_temp_table_sql: String,
    pub copy_data_sql: Option<String>,
    /// Dependent views temporarily dropped before `DROP TABLE old` + `ALTER TABLE tmp RENAME TO old`
    /// (required on SQLite 3.25+ where `ALTER TABLE RENAME` parses all views before rename completes),
    /// then recreated and validated inside the same transaction.
    pub drop_view_sqls: Vec<String>,
    pub drop_old_table_sql: String,
    pub rename_temp_table_sql: String,
    pub recreate_index_sqls: Vec<String>,
    pub recreate_trigger_sqls: Vec<String>,
    pub recreate_view_sqls: Vec<(String, String)>,
    pub fk_check_sql: String,
    pub warnings: Vec<String>,
}

impl SqliteRebuildPlan {
    /// Human-readable ordered statements for preview display (showing the exact protocol sequence).
    pub fn preview_statements(&self) -> Vec<String> {
        let mut out = vec![
            "PRAGMA foreign_keys = OFF;".to_string(),
            "BEGIN IMMEDIATE;".to_string(),
            ensure_semi(&self.create_temp_table_sql),
        ];
        if let Some(copy) = &self.copy_data_sql {
            out.push(ensure_semi(copy));
        }
        for dv in &self.drop_view_sqls {
            out.push(ensure_semi(dv));
        }
        out.push(ensure_semi(&self.drop_old_table_sql));
        out.push(ensure_semi(&self.rename_temp_table_sql));
        for ix in &self.recreate_index_sqls {
            out.push(ensure_semi(ix));
        }
        for tr in &self.recreate_trigger_sqls {
            out.push(ensure_semi(tr));
        }
        for (_, vw_sql) in &self.recreate_view_sqls {
            out.push(ensure_semi(vw_sql));
        }
        out.push(ensure_semi(&self.fk_check_sql));
        out.push("COMMIT;".to_string());
        out.push("PRAGMA foreign_keys = ON;".to_string());
        out
    }
}

/// Receipt returned after a successful SQLite safe table rebuild.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SqliteRebuildReceipt {
    pub statements_executed: usize,
    pub indexes_recreated: usize,
    pub triggers_recreated: usize,
    pub original_foreign_keys: bool,
}

/// Synchronous RAII Guard guaranteeing `PRAGMA foreign_keys` is restored OUTSIDE any transaction
/// even on error or unwind panic.
pub struct ForeignKeysPragmaGuard<'a> {
    conn: &'a Connection,
    original_enabled: bool,
    restored: bool,
}

impl<'a> ForeignKeysPragmaGuard<'a> {
    /// Read current `PRAGMA foreign_keys`, assert we are OUTSIDE any transaction, and disable it.
    pub fn disable_outside_tx(conn: &'a Connection) -> Result<Self, DbError> {
        if !conn.is_autocommit() {
            return Err(DbError::QueryFailed(
                "SQLite PRAGMA foreign_keys = OFF must execute outside any active transaction"
                    .into(),
            ));
        }
        let original_val: i64 = conn
            .query_row("PRAGMA foreign_keys", [], |r| r.get(0))
            .map_err(|e| DbError::QueryFailed(e.to_string()))?;
        let original_enabled = original_val != 0;

        conn.execute_batch("PRAGMA foreign_keys = OFF;")
            .map_err(|e| DbError::QueryFailed(e.to_string()))?;

        // Assert SQLite actually turned foreign_keys OFF (proving we were outside a tx).
        let after_val: i64 = conn
            .query_row("PRAGMA foreign_keys", [], |r| r.get(0))
            .map_err(|e| DbError::QueryFailed(e.to_string()))?;
        if after_val != 0 {
            return Err(DbError::QueryFailed(
                "Failed to disable PRAGMA foreign_keys outside transaction".into(),
            ));
        }

        Ok(Self {
            conn,
            original_enabled,
            restored: false,
        })
    }

    pub fn original_enabled(&self) -> bool {
        self.original_enabled
    }

    /// Explicitly restore `PRAGMA foreign_keys` outside any transaction.
    pub fn restore(mut self) -> Result<(), DbError> {
        if !self.conn.is_autocommit() {
            let _ = self.conn.execute_batch("ROLLBACK;");
        }
        let val = if self.original_enabled { "ON" } else { "OFF" };
        self.conn
            .execute_batch(&format!("PRAGMA foreign_keys = {val};"))
            .map_err(|e| DbError::QueryFailed(e.to_string()))?;
        self.restored = true;
        Ok(())
    }
}

impl Drop for ForeignKeysPragmaGuard<'_> {
    fn drop(&mut self) {
        if !self.restored {
            if !self.conn.is_autocommit() {
                let _ = self.conn.execute_batch("ROLLBACK;");
            }
            let val = if self.original_enabled { "ON" } else { "OFF" };
            let _ = self
                .conn
                .execute_batch(&format!("PRAGMA foreign_keys = {val};"));
            self.restored = true;
        }
    }
}

/// Async RAII Guard for forked `Driver` sessions: ensures `ROLLBACK` (if in tx),
/// outside-tx `PRAGMA foreign_keys` restoration, and `close_query_session()` on normal exit,
/// error return, cancellation, or unwind panic!
struct AsyncForeignKeysGuard {
    session: Arc<dyn Driver>,
    original_enabled: bool,
    in_tx: bool,
    restored: bool,
}

impl AsyncForeignKeysGuard {
    async fn disable_outside_tx(session: Arc<dyn Driver>) -> Result<Self, DbError> {
        let tx_state = session.transaction_state().await?;
        if tx_state == TransactionState::Active {
            return Err(DbError::QueryFailed(
                "SQLite PRAGMA foreign_keys = OFF must execute outside any active transaction"
                    .into(),
            ));
        }
        let prev = session.query("PRAGMA foreign_keys", 1).await?;
        let original_enabled = parse_sqlite_bool_cell(
            prev.rows.first().and_then(|r| r.first()),
        );

        session.query("PRAGMA foreign_keys = OFF", 0).await?;
        let verify = session.query("PRAGMA foreign_keys", 1).await?;
        if parse_sqlite_bool_cell(verify.rows.first().and_then(|r| r.first())) {
            return Err(DbError::QueryFailed(
                "Failed to disable PRAGMA foreign_keys outside transaction".into(),
            ));
        }

        Ok(Self {
            session,
            original_enabled,
            in_tx: false,
            restored: false,
        })
    }

    fn set_in_tx(&mut self, in_tx: bool) {
        self.in_tx = in_tx;
    }

    fn original_enabled(&self) -> bool {
        self.original_enabled
    }

    async fn rollback_and_restore(mut self) {
        if self.in_tx {
            let _ = self
                .session
                .transaction_command(TransactionAction::Rollback, CancellationToken::new())
                .await;
            self.in_tx = false;
        }
        let val = if self.original_enabled { "ON" } else { "OFF" };
        let _ = self
            .session
            .query(&format!("PRAGMA foreign_keys = {val}"), 0)
            .await;
        let _ = self.session.close_query_session().await;
        self.restored = true;
    }

    async fn restore_and_close(mut self) -> Result<(), DbError> {
        if self.in_tx {
            let _ = self
                .session
                .transaction_command(TransactionAction::Rollback, CancellationToken::new())
                .await;
            self.in_tx = false;
        }
        let val = if self.original_enabled { "ON" } else { "OFF" };
        let res = self
            .session
            .query(&format!("PRAGMA foreign_keys = {val}"), 0)
            .await;
        let _ = self.session.close_query_session().await;
        self.restored = true;
        res.map(|_| ())
    }
}

impl Drop for AsyncForeignKeysGuard {
    fn drop(&mut self) {
        if !self.restored {
            self.restored = true;
            let session = self.session.clone();
            let in_tx = self.in_tx;
            let orig = self.original_enabled;
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(async move {
                    if in_tx {
                        let _ = session
                            .transaction_command(TransactionAction::Rollback, CancellationToken::new())
                            .await;
                    }
                    let val = if orig { "ON" } else { "OFF" };
                    let _ = session
                        .query(&format!("PRAGMA foreign_keys = {val}"), 0)
                        .await;
                    let _ = session.close_query_session().await;
                });
            }
        }
    }
}

fn ensure_semi(sql: &str) -> String {
    let trimmed = sql.trim();
    if trimmed.ends_with(';') {
        trimmed.to_string()
    } else {
        format!("{trimmed};")
    }
}

fn parse_sqlite_bool_cell(val: Option<&serde_json::Value>) -> bool {
    match val {
        Some(serde_json::Value::Number(n)) => n.as_i64().unwrap_or(0) != 0,
        Some(serde_json::Value::Bool(b)) => *b,
        Some(serde_json::Value::String(s)) => {
            let t = s.trim();
            t == "1" || t.eq_ignore_ascii_case("true") || t.eq_ignore_ascii_case("on")
        }
        _ => false,
    }
}

fn json_str(val: Option<&serde_json::Value>) -> String {
    match val {
        Some(serde_json::Value::String(s)) => s.clone(),
        Some(serde_json::Value::Null) | None => String::new(),
        Some(other) => other.to_string(),
    }
}

fn json_opt_str(val: Option<&serde_json::Value>) -> Option<String> {
    match val {
        Some(serde_json::Value::String(s)) => Some(s.clone()),
        Some(serde_json::Value::Null) | None => None,
        Some(other) => Some(other.to_string()),
    }
}

fn json_i64(val: Option<&serde_json::Value>) -> i64 {
    match val {
        Some(serde_json::Value::Number(n)) => n.as_i64().unwrap_or(0),
        Some(serde_json::Value::String(s)) => s.trim().parse::<i64>().unwrap_or(0),
        _ => 0,
    }
}

fn q_sqlite(ident: &str) -> String {
    quote_ident_for_dialect(SqlDialect::Sqlite, ident)
}

fn q_sqlite_table(schema: &str, table: &str) -> String {
    let ns = if schema.trim().is_empty() { "main" } else { schema.trim() };
    format!("{}.{}", q_sqlite(ns), q_sqlite(table))
}

/// Parsed extras extracted from raw `CREATE TABLE` DDL stored in `sqlite_master`.
#[derive(Debug, Default)]
struct ParsedSqliteTableDdl {
    col_autoincrement: HashSet<String>,
    col_generated: HashMap<String, String>,
    check_constraints: Vec<SqliteConstraintMeta>,
    unique_constraints: Vec<SqliteConstraintMeta>,
    without_rowid: bool,
    strict: bool,
}

fn strip_leading_sql_comments(mut s: &str) -> &str {
    loop {
        s = s.trim_start();
        if let Some(rest) = s.strip_prefix("--") {
            s = rest.split_once('\n').map(|(_, tail)| tail).unwrap_or("");
        } else if let Some(rest) = s.strip_prefix("/*") {
            s = rest.split_once("*/").map(|(_, tail)| tail).unwrap_or("");
        } else {
            return s;
        }
    }
}

/// Find the outermost `(...)` body of a `CREATE TABLE ... (...) <options>` statement.
fn split_create_table_body(ddl: &str) -> Option<(&str, &str)> {
    let bytes = ddl.as_bytes();
    let mut i = 0usize;
    let mut in_single = false;
    let mut in_double = false;
    let mut in_backtick = false;
    let mut in_bracket = false;
    let mut in_line_comment = false;
    let mut in_block_comment = false;
    let mut depth = 0usize;
    let mut start_paren = None;

    while i < bytes.len() {
        let b = bytes[i];
        let next = bytes.get(i + 1).copied();
        if in_line_comment {
            if b == b'\n' {
                in_line_comment = false;
            }
            i += 1;
            continue;
        }
        if in_block_comment {
            if b == b'*' && next == Some(b'/') {
                in_block_comment = false;
                i += 2;
                continue;
            }
            i += 1;
            continue;
        }
        if in_single {
            if b == b'\'' {
                if next == Some(b'\'') {
                    i += 2;
                    continue;
                }
                in_single = false;
            }
            i += 1;
            continue;
        }
        if in_double {
            if b == b'"' {
                if next == Some(b'"') {
                    i += 2;
                    continue;
                }
                in_double = false;
            }
            i += 1;
            continue;
        }
        if in_backtick {
            if b == b'`' {
                if next == Some(b'`') {
                    i += 2;
                    continue;
                }
                in_backtick = false;
            }
            i += 1;
            continue;
        }
        if in_bracket {
            if b == b']' {
                in_bracket = false;
            }
            i += 1;
            continue;
        }
        match b {
            b'-' if next == Some(b'-') => {
                in_line_comment = true;
                i += 2;
                continue;
            }
            b'/' if next == Some(b'*') => {
                in_block_comment = true;
                i += 2;
                continue;
            }
            b'\'' => in_single = true,
            b'"' => in_double = true,
            b'`' => in_backtick = true,
            b'[' => in_bracket = true,
            b'(' => {
                if depth == 0 {
                    start_paren = Some(i);
                }
                depth += 1;
            }
            b')' => {
                if depth > 0 {
                    depth -= 1;
                    if depth == 0 {
                        let open = start_paren?;
                        return Some((&ddl[open + 1..i], &ddl[i + 1..]));
                    }
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

/// Split top-level comma-separated items inside a `CREATE TABLE (...)` body.
fn split_top_level_items(body: &str) -> Vec<String> {
    let bytes = body.as_bytes();
    let mut items = Vec::new();
    let mut start = 0usize;
    let mut i = 0usize;
    let mut depth = 0usize;
    let mut in_single = false;
    let mut in_double = false;
    let mut in_backtick = false;
    let mut in_bracket = false;
    let mut in_line_comment = false;
    let mut in_block_comment = false;

    while i < bytes.len() {
        let b = bytes[i];
        let next = bytes.get(i + 1).copied();
        if in_line_comment {
            if b == b'\n' {
                in_line_comment = false;
            }
            i += 1;
            continue;
        }
        if in_block_comment {
            if b == b'*' && next == Some(b'/') {
                in_block_comment = false;
                i += 2;
                continue;
            }
            i += 1;
            continue;
        }
        if in_single {
            if b == b'\'' {
                if next == Some(b'\'') {
                    i += 2;
                    continue;
                }
                in_single = false;
            }
            i += 1;
            continue;
        }
        if in_double {
            if b == b'"' {
                if next == Some(b'"') {
                    i += 2;
                    continue;
                }
                in_double = false;
            }
            i += 1;
            continue;
        }
        if in_backtick {
            if b == b'`' {
                if next == Some(b'`') {
                    i += 2;
                    continue;
                }
                in_backtick = false;
            }
            i += 1;
            continue;
        }
        if in_bracket {
            if b == b']' {
                in_bracket = false;
            }
            i += 1;
            continue;
        }
        match b {
            b'-' if next == Some(b'-') => {
                in_line_comment = true;
                i += 2;
                continue;
            }
            b'/' if next == Some(b'*') => {
                in_block_comment = true;
                i += 2;
                continue;
            }
            b'\'' => in_single = true,
            b'"' => in_double = true,
            b'`' => in_backtick = true,
            b'[' => in_bracket = true,
            b'(' => depth += 1,
            b')' => depth = depth.saturating_sub(1),
            b',' if depth == 0 => {
                let seg = body[start..i].trim();
                if !seg.is_empty() {
                    items.push(seg.to_string());
                }
                start = i + 1;
            }
            _ => {}
        }
        i += 1;
    }
    let tail = body[start..].trim();
    if !tail.is_empty() {
        items.push(tail.to_string());
    }
    items
}

/// Extract the first SQL identifier token (quoted or bare) and remaining slice.
fn take_leading_ident(s: &str) -> Option<(String, &str)> {
    let s = strip_leading_sql_comments(s);
    if s.is_empty() {
        return None;
    }
    let bytes = s.as_bytes();
    match bytes[0] {
        b'"' | b'`' => {
            let q = bytes[0];
            let mut i = 1;
            while i < bytes.len() {
                if bytes[i] == q {
                    if bytes.get(i + 1) == Some(&q) {
                        i += 2;
                        continue;
                    }
                    return Some((unquote_ident(&s[..=i]), &s[i + 1..]));
                }
                i += 1;
            }
            None
        }
        b'[' => {
            let end = s.find(']')?;
            Some((unquote_ident(&s[..=end]), &s[end + 1..]))
        }
        _ => {
            let end = s
                .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '$'))
                .unwrap_or(s.len());
            if end == 0 {
                None
            } else {
                Some((s[..end].to_string(), &s[end..]))
            }
        }
    }
}

/// Find a keyword token outside quotes/parens at depth 0, returning its byte start offset.
fn find_keyword_at_depth0(s: &str, keyword: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    let kw_upper = keyword.to_ascii_uppercase();
    let kw_len = kw_upper.len();
    let mut i = 0usize;
    let mut depth = 0usize;
    let mut in_single = false;
    let mut in_double = false;
    let mut in_backtick = false;
    let mut in_bracket = false;

    while i < bytes.len() {
        let b = bytes[i];
        let next = bytes.get(i + 1).copied();
        if in_single {
            if b == b'\'' {
                if next == Some(b'\'') {
                    i += 2;
                    continue;
                }
                in_single = false;
            }
            i += 1;
            continue;
        }
        if in_double {
            if b == b'"' {
                if next == Some(b'"') {
                    i += 2;
                    continue;
                }
                in_double = false;
            }
            i += 1;
            continue;
        }
        if in_backtick {
            if b == b'`' {
                if next == Some(b'`') {
                    i += 2;
                    continue;
                }
                in_backtick = false;
            }
            i += 1;
            continue;
        }
        if in_bracket {
            if b == b']' {
                in_bracket = false;
            }
            i += 1;
            continue;
        }
        match b {
            b'\'' => {
                in_single = true;
                i += 1;
                continue;
            }
            b'"' => {
                in_double = true;
                i += 1;
                continue;
            }
            b'`' => {
                in_backtick = true;
                i += 1;
                continue;
            }
            b'[' => {
                in_bracket = true;
                i += 1;
                continue;
            }
            b'(' => {
                depth += 1;
                i += 1;
                continue;
            }
            b')' => {
                depth = depth.saturating_sub(1);
                i += 1;
                continue;
            }
            _ => {}
        }
        if depth == 0 && i + kw_len <= bytes.len() {
            let prev_ok = i == 0 || !(bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_');
            let next_ok = i + kw_len == bytes.len()
                || !(bytes[i + kw_len].is_ascii_alphanumeric() || bytes[i + kw_len] == b'_');
            if prev_ok && next_ok && s[i..i + kw_len].eq_ignore_ascii_case(&kw_upper) {
                return Some(i);
            }
        }
        i += 1;
    }
    None
}

/// Extract balanced `(...)` starting at the first `(` in `s`, returning `(inside_and_parens, tail)`.
fn take_balanced_parens(s: &str) -> Option<(&str, &str)> {
    let trimmed = s.trim_start();
    if !trimmed.starts_with('(') {
        return None;
    }
    let bytes = trimmed.as_bytes();
    let mut depth = 0usize;
    let mut in_single = false;
    let mut in_double = false;
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        let next = bytes.get(i + 1).copied();
        if in_single {
            if b == b'\'' {
                if next == Some(b'\'') {
                    i += 2;
                    continue;
                }
                in_single = false;
            }
            i += 1;
            continue;
        }
        if in_double {
            if b == b'"' {
                if next == Some(b'"') {
                    i += 2;
                    continue;
                }
                in_double = false;
            }
            i += 1;
            continue;
        }
        match b {
            b'\'' => in_single = true,
            b'"' => in_double = true,
            b'(' => depth += 1,
            b')' => {
                depth -= 1;
                if depth == 0 {
                    return Some((&trimmed[..=i], &trimmed[i + 1..]));
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

/// Extract `GENERATED ALWAYS AS (...) [STORED|VIRTUAL]` or `AS (...) [STORED|VIRTUAL]` from a column definition.
fn extract_generated_clause(col_rest: &str) -> Option<String> {
    let start_idx = if let Some(pos) = find_keyword_at_depth0(col_rest, "GENERATED") {
        pos
    } else if let Some(pos) = find_keyword_at_depth0(col_rest, "AS") {
        // Ensure `AS` is followed by `(`
        let after_as = col_rest[pos + 2..].trim_start();
        if !after_as.starts_with('(') {
            return None;
        }
        pos
    } else {
        return None;
    };

    let sub = &col_rest[start_idx..];
    let as_pos = find_keyword_at_depth0(sub, "AS")?;
    let after_as = sub[as_pos + 2..].trim_start();
    let (expr_parens, tail) = take_balanced_parens(after_as)?;
    let tail_trimmed = tail.trim_start();
    let storage = if tail_trimmed.len() >= 6
        && tail_trimmed[..6].eq_ignore_ascii_case("STORED")
        && (tail_trimmed.len() == 6 || !tail_trimmed.as_bytes()[6].is_ascii_alphanumeric())
    {
        "STORED"
    } else {
        "VIRTUAL"
    };
    Some(format!("GENERATED ALWAYS AS {expr_parens} {storage}"))
}

fn parse_sqlite_table_ddl(raw_ddl: &str) -> ParsedSqliteTableDdl {
    let mut parsed = ParsedSqliteTableDdl::default();
    let Some((body, trailing)) = split_create_table_body(raw_ddl) else {
        return parsed;
    };

    // Parse trailing options (WITHOUT ROWID, STRICT)
    let trail_up = trailing.to_ascii_uppercase();
    if trail_up.contains("WITHOUT ROWID") {
        parsed.without_rowid = true;
    }
    if find_keyword_at_depth0(trailing, "STRICT").is_some() {
        parsed.strict = true;
    }

    for item in split_top_level_items(body) {
        let clean = strip_leading_sql_comments(&item);
        let Some((first_kw, rest)) = take_leading_ident(clean) else {
            continue;
        };
        let first_upper = first_kw.to_ascii_uppercase();

        // Table-level constraints
        if matches!(
            first_upper.as_str(),
            "CONSTRAINT" | "PRIMARY" | "UNIQUE" | "CHECK" | "FOREIGN"
        ) {
            let (con_name, con_body) = if first_upper == "CONSTRAINT" {
                match take_leading_ident(rest) {
                    Some((cname, tail)) => (Some(cname), strip_leading_sql_comments(tail)),
                    None => (None, rest),
                }
            } else {
                (None, clean)
            };
            let Some((kind_kw, _)) = take_leading_ident(con_body) else {
                continue;
            };
            let kind_up = kind_kw.to_ascii_uppercase();
            if kind_up == "CHECK" {
                parsed.check_constraints.push(SqliteConstraintMeta {
                    name: con_name,
                    sql_fragment: clean.to_string(),
                });
            } else if kind_up == "UNIQUE" {
                parsed.unique_constraints.push(SqliteConstraintMeta {
                    name: con_name,
                    sql_fragment: clean.to_string(),
                });
            }
            continue;
        }

        // Column definition
        let col_name_lower = first_kw.to_ascii_lowercase();
        if find_keyword_at_depth0(rest, "AUTOINCREMENT").is_some() {
            parsed.col_autoincrement.insert(col_name_lower.clone());
        }
        if let Some(gen_clause) = extract_generated_clause(rest) {
            parsed.col_generated.insert(col_name_lower.clone(), gen_clause);
        }
        // Extract inline column-level CHECK (...) constraints
        if let Some(chk_pos) = find_keyword_at_depth0(rest, "CHECK") {
            let after_chk = &rest[chk_pos + 5..];
            if let Some((expr_parens, _)) = take_balanced_parens(after_chk) {
                // Check if preceded by `CONSTRAINT <name>`
                let before = rest[..chk_pos].trim_end();
                let mut con_name = None;
                if let Some(cpos) = find_keyword_at_depth0(before, "CONSTRAINT") {
                    if let Some((cname, tail)) = take_leading_ident(&before[cpos + 10..]) {
                        if tail.trim().is_empty() {
                            con_name = Some(cname);
                        }
                    }
                }
                let frag = match &con_name {
                    Some(n) => format!("CONSTRAINT {} CHECK {expr_parens}", q_sqlite(n)),
                    None => format!("CHECK {expr_parens}"),
                };
                parsed.check_constraints.push(SqliteConstraintMeta {
                    name: con_name,
                    sql_fragment: frag,
                });
            }
        }
        // Extract inline column-level UNIQUE (if not primary key)
        if find_keyword_at_depth0(rest, "UNIQUE").is_some()
            && find_keyword_at_depth0(rest, "PRIMARY").is_none()
        {
            parsed.unique_constraints.push(SqliteConstraintMeta {
                name: None,
                sql_fragment: format!("UNIQUE ({})", q_sqlite(&first_kw)),
            });
        }
    }

    parsed
}

/// Introspect a SQLite table directly from an exclusive `rusqlite::Connection`.
pub fn introspect_sqlite_table_on_conn(
    conn: &Connection,
    schema: &str,
    table: &str,
) -> Result<SqliteTableSnapshot, DbError> {
    let ns = if schema.trim().is_empty() { "main" } else { schema.trim() };
    let q_ns = q_sqlite(ns);
    let q_tbl = q_sqlite(table);

    let raw_table_sql: String = conn
        .query_row(
            &format!("SELECT sql FROM {q_ns}.sqlite_master WHERE type = 'table' AND name = ?1"),
            [table],
            |row| row.get::<_, Option<String>>(0),
        )
        .map_err(|e| DbError::NotFound(format!("SQLite table `{ns}.{table}` not found: {e}")))?
        .ok_or_else(|| DbError::NotFound(format!("SQLite table `{ns}.{table}` has no DDL")))?;

    let parsed = parse_sqlite_table_ddl(&raw_table_sql);

    // PRAGMA table_xinfo includes VIRTUAL (hidden=2) and STORED (hidden=3) generated columns.
    let mut xinfo_stmt = conn
        .prepare(&format!("PRAGMA {q_ns}.table_xinfo({q_tbl})"))
        .map_err(|e| DbError::QueryFailed(e.to_string()))?;
    let columns: Vec<SqliteColumnMeta> = xinfo_stmt
        .query_map([], |row| {
            let name: String = row.get("name")?;
            let data_type: String = row.get::<_, Option<String>>("type")?.unwrap_or_default();
            let not_null: i32 = row.get("notnull")?;
            let default_expr: Option<String> = row.get("dflt_value")?;
            let pk_ordinal: i32 = row.get("pk")?;
            let hidden: i32 = row.get("hidden").unwrap_or(0);
            Ok((name, data_type, not_null != 0, default_expr, pk_ordinal, hidden))
        })
        .map_err(|e| DbError::QueryFailed(e.to_string()))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| DbError::QueryFailed(e.to_string()))?
        .into_iter()
        .filter(|(_, _, _, _, _, hidden)| *hidden != 1) // skip internal hidden cols, keep normal (0) & generated (2,3)
        .map(|(name, data_type, not_null, default_expr, pk_ordinal, hidden)| {
            let low = name.to_ascii_lowercase();
            SqliteColumnMeta {
                autoincrement: parsed.col_autoincrement.contains(&low),
                generated_clause: parsed.col_generated.get(&low).cloned(),
                name,
                data_type,
                not_null,
                default_expr,
                pk_ordinal,
                hidden,
            }
        })
        .collect();

    // Foreign keys grouped by id and ordered by seq (supports composite FKs)
    let mut fk_stmt = conn
        .prepare(&format!("PRAGMA {q_ns}.foreign_key_list({q_tbl})"))
        .map_err(|e| DbError::QueryFailed(e.to_string()))?;
    let fk_raw: Vec<(i64, i64, String, String, Option<String>, String, String)> = fk_stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, i64>("id")?,
                row.get::<_, i64>("seq")?,
                row.get::<_, String>("table")?,
                row.get::<_, String>("from")?,
                row.get::<_, Option<String>>("to")?,
                row.get::<_, String>("on_update").unwrap_or_else(|_| "NO ACTION".into()),
                row.get::<_, String>("on_delete").unwrap_or_else(|_| "NO ACTION".into()),
            ))
        })
        .map_err(|e| DbError::QueryFailed(e.to_string()))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| DbError::QueryFailed(e.to_string()))?;

    let mut fk_groups_map: BTreeMap<i64, Vec<(i64, String, String, Option<String>, String, String)>> =
        BTreeMap::new();
    for (id, seq, ref_tbl, from_c, to_c, on_upd, on_del) in fk_raw {
        fk_groups_map
            .entry(id)
            .or_default()
            .push((seq, ref_tbl, from_c, to_c, on_upd, on_del));
    }
    let mut foreign_keys = Vec::new();
    for (id, mut rows) in fk_groups_map {
        rows.sort_by_key(|r| r.0);
        let ref_table = rows[0].1.clone();
        let on_update = rows[0].4.clone();
        let on_delete = rows[0].5.clone();
        let from_columns: Vec<String> = rows.iter().map(|r| r.2.clone()).collect();
        let to_columns: Vec<String> = rows.iter().filter_map(|r| r.3.clone()).collect();
        foreign_keys.push(SqliteFkGroup {
            id,
            name: None,
            from_columns,
            ref_table,
            to_columns,
            on_delete,
            on_update,
        });
    }

    // Explicit indexes
    let mut idx_stmt = conn
        .prepare(&format!(
            "SELECT name, sql FROM {q_ns}.sqlite_master WHERE type = 'index' AND tbl_name = ?1 AND sql IS NOT NULL ORDER BY name"
        ))
        .map_err(|e| DbError::QueryFailed(e.to_string()))?;
    let raw_indexes: Vec<(String, String)> = idx_stmt
        .query_map([table], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
        .map_err(|e| DbError::QueryFailed(e.to_string()))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| DbError::QueryFailed(e.to_string()))?;

    let mut indexes = Vec::new();
    for (name, sql) in raw_indexes {
        let mut indexed_columns = Vec::new();
        if let Ok(mut xi) = conn.prepare(&format!("PRAGMA {q_ns}.index_xinfo({})", q_sqlite(&name))) {
            if let Ok(rows) = xi.query_map([], |r| {
                Ok((
                    r.get::<_, Option<String>>("name")?,
                    r.get::<_, i32>("key").unwrap_or(1),
                ))
            }) {
                for (cname_opt, is_key) in rows.flatten() {
                    if is_key != 0 {
                        if let Some(cn) = cname_opt {
                            indexed_columns.push(cn);
                        }
                    }
                }
            }
        }
        indexes.push(SqliteMasterEntry {
            name,
            sql,
            indexed_columns,
        });
    }

    // Explicit triggers
    let mut trg_stmt = conn
        .prepare(&format!(
            "SELECT name, sql FROM {q_ns}.sqlite_master WHERE type = 'trigger' AND tbl_name = ?1 AND sql IS NOT NULL ORDER BY name"
        ))
        .map_err(|e| DbError::QueryFailed(e.to_string()))?;
    let triggers: Vec<SqliteMasterEntry> = trg_stmt
        .query_map([table], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
        .map_err(|e| DbError::QueryFailed(e.to_string()))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| DbError::QueryFailed(e.to_string()))?
        .into_iter()
        .map(|(name, sql)| SqliteMasterEntry {
            name,
            sql,
            indexed_columns: vec![],
        })
        .collect();

    // Views that transitively reference this table (ordered by creation `rowid ASC`).
    let mut view_stmt = conn
        .prepare(&format!(
            "SELECT name, sql FROM {q_ns}.sqlite_master WHERE type = 'view' AND sql IS NOT NULL ORDER BY rowid ASC"
        ))
        .map_err(|e| DbError::QueryFailed(e.to_string()))?;
    let all_views: Vec<(String, String)> = view_stmt
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
        .map_err(|e| DbError::QueryFailed(e.to_string()))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| DbError::QueryFailed(e.to_string()))?;
    let dependent_views = collect_transitive_dependent_views(table, &all_views);

    Ok(SqliteTableSnapshot {
        schema: ns.to_string(),
        table: table.to_string(),
        raw_table_sql,
        columns,
        foreign_keys,
        check_constraints: parsed.check_constraints,
        unique_constraints: parsed.unique_constraints,
        indexes,
        triggers,
        dependent_views,
        without_rowid: parsed.without_rowid,
        strict: parsed.strict,
    })
}

/// Introspect a SQLite table through any `Driver` (used by `db_preview_table_alter` / `db_apply_table_alter`).
pub async fn introspect_sqlite_table_on_driver(
    drv: &dyn Driver,
    schema: &str,
    table: &str,
) -> Result<SqliteTableSnapshot, DbError> {
    let ns = if schema.trim().is_empty() { "main" } else { schema.trim() };
    let q_ns = q_sqlite(ns);
    let q_tbl = q_sqlite(table);
    let lit_tbl = format!("'{}'", table.replace('\'', "''"));

    let tbl_res = drv
        .query(
            &format!("SELECT sql FROM {q_ns}.sqlite_master WHERE type = 'table' AND name = {lit_tbl}"),
            1,
        )
        .await?;
    let raw_table_sql = tbl_res
        .rows
        .first()
        .and_then(|r| json_opt_str(r.first()))
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| DbError::NotFound(format!("SQLite table `{ns}.{table}` not found")))?;

    let parsed = parse_sqlite_table_ddl(&raw_table_sql);

    let xinfo = drv
        .query(&format!("PRAGMA {q_ns}.table_xinfo({q_tbl})"), 1024)
        .await?;
    let mut columns = Vec::new();
    for row in &xinfo.rows {
        // table_xinfo columns: 0=cid, 1=name, 2=type, 3=notnull, 4=dflt_value, 5=pk, 6=hidden
        let hidden = json_i64(row.get(6)) as i32;
        if hidden == 1 {
            continue;
        }
        let name = json_str(row.get(1));
        let low = name.to_ascii_lowercase();
        columns.push(SqliteColumnMeta {
            autoincrement: parsed.col_autoincrement.contains(&low),
            generated_clause: parsed.col_generated.get(&low).cloned(),
            name,
            data_type: json_str(row.get(2)),
            not_null: json_i64(row.get(3)) != 0,
            default_expr: json_opt_str(row.get(4)),
            pk_ordinal: json_i64(row.get(5)) as i32,
            hidden,
        });
    }

    let fk_res = drv
        .query(&format!("PRAGMA {q_ns}.foreign_key_list({q_tbl})"), 1024)
        .await?;
    let mut fk_groups_map: BTreeMap<i64, Vec<(i64, String, String, Option<String>, String, String)>> =
        BTreeMap::new();
    for row in &fk_res.rows {
        // foreign_key_list: 0=id, 1=seq, 2=table, 3=from, 4=to, 5=on_update, 6=on_delete, 7=match
        let id = json_i64(row.first());
        let seq = json_i64(row.get(1));
        let ref_tbl = json_str(row.get(2));
        let from_c = json_str(row.get(3));
        let to_c = json_opt_str(row.get(4));
        let on_upd = json_opt_str(row.get(5)).unwrap_or_else(|| "NO ACTION".into());
        let on_del = json_opt_str(row.get(6)).unwrap_or_else(|| "NO ACTION".into());
        fk_groups_map
            .entry(id)
            .or_default()
            .push((seq, ref_tbl, from_c, to_c, on_upd, on_del));
    }
    let mut foreign_keys = Vec::new();
    for (id, mut rows) in fk_groups_map {
        rows.sort_by_key(|r| r.0);
        let ref_table = rows[0].1.clone();
        let on_update = rows[0].4.clone();
        let on_delete = rows[0].5.clone();
        foreign_keys.push(SqliteFkGroup {
            id,
            name: None,
            from_columns: rows.iter().map(|r| r.2.clone()).collect(),
            ref_table,
            to_columns: rows.iter().filter_map(|r| r.3.clone()).collect(),
            on_delete,
            on_update,
        });
    }

    let idx_res = drv
        .query(
            &format!(
                "SELECT name, sql FROM {q_ns}.sqlite_master WHERE type = 'index' AND tbl_name = {lit_tbl} AND sql IS NOT NULL ORDER BY name"
            ),
            512,
        )
        .await?;
    let mut indexes = Vec::new();
    for row in &idx_res.rows {
        let name = json_str(row.first());
        let sql = json_str(row.get(1));
        let mut indexed_columns = Vec::new();
        if let Ok(xi) = drv
            .query(&format!("PRAGMA {q_ns}.index_xinfo({})", q_sqlite(&name)), 128)
            .await
        {
            // index_xinfo: 0=seqno, 1=cid, 2=name, 3=desc, 4=coll, 5=key
            for xr in &xi.rows {
                if json_i64(xr.get(5)) != 0 {
                    if let Some(cn) = json_opt_str(xr.get(2)) {
                        indexed_columns.push(cn);
                    }
                }
            }
        }
        indexes.push(SqliteMasterEntry {
            name,
            sql,
            indexed_columns,
        });
    }

    let trg_res = drv
        .query(
            &format!(
                "SELECT name, sql FROM {q_ns}.sqlite_master WHERE type = 'trigger' AND tbl_name = {lit_tbl} AND sql IS NOT NULL ORDER BY name"
            ),
            512,
        )
        .await?;
    let triggers: Vec<SqliteMasterEntry> = trg_res
        .rows
        .iter()
        .map(|row| SqliteMasterEntry {
            name: json_str(row.first()),
            sql: json_str(row.get(1)),
            indexed_columns: vec![],
        })
        .collect();

    let view_res = drv
        .query(
            &format!(
                "SELECT name, sql FROM {q_ns}.sqlite_master WHERE type = 'view' AND sql IS NOT NULL ORDER BY rowid ASC"
            ),
            512,
        )
        .await?;
    let all_views: Vec<(String, String)> = view_res
        .rows
        .iter()
        .map(|row| (json_str(row.first()), json_str(row.get(1))))
        .collect();
    let dependent_views = collect_transitive_dependent_views(table, &all_views);

    Ok(SqliteTableSnapshot {
        schema: ns.to_string(),
        table: table.to_string(),
        raw_table_sql,
        columns,
        foreign_keys,
        check_constraints: parsed.check_constraints,
        unique_constraints: parsed.unique_constraints,
        indexes,
        triggers,
        dependent_views,
        without_rowid: parsed.without_rowid,
        strict: parsed.strict,
    })
}

fn format_sqlite_fk_spec(fk: &ForeignKeySpec) -> Result<String, DbError> {
    if fk.columns.is_empty() || fk.ref_table.trim().is_empty() {
        return Err(DbError::QueryFailed(
            "Foreign key requires local columns and referenced table".into(),
        ));
    }
    let from_cols = fk
        .columns
        .iter()
        .map(|c| q_sqlite(c.trim()))
        .collect::<Vec<_>>()
        .join(", ");
    let prefix = fk
        .name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|n| format!("CONSTRAINT {} ", q_sqlite(n)))
        .unwrap_or_default();
    let mut clause = if fk.ref_columns.is_empty() {
        format!(
            "{prefix}FOREIGN KEY ({from_cols}) REFERENCES {}",
            q_sqlite(fk.ref_table.trim())
        )
    } else {
        let to_cols = fk
            .ref_columns
            .iter()
            .map(|c| q_sqlite(c.trim()))
            .collect::<Vec<_>>()
            .join(", ");
        format!(
            "{prefix}FOREIGN KEY ({from_cols}) REFERENCES {} ({to_cols})",
            q_sqlite(fk.ref_table.trim())
        )
    };
    if let Some(od) = fk.on_delete.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        if !od.eq_ignore_ascii_case("NO ACTION") {
            clause.push_str(&format!(" ON DELETE {}", od.to_ascii_uppercase()));
        }
    }
    if let Some(ou) = fk.on_update.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        if !ou.eq_ignore_ascii_case("NO ACTION") {
            clause.push_str(&format!(" ON UPDATE {}", ou.to_ascii_uppercase()));
        }
    }
    Ok(clause)
}

fn format_sqlite_constraint_spec(c: &ConstraintSpec) -> Result<String, DbError> {
    let kind = c.kind.trim().to_ascii_uppercase();
    let prefix = c
        .name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|n| format!("CONSTRAINT {} ", q_sqlite(n)))
        .unwrap_or_default();
    match kind.as_str() {
        "CHECK" => {
            let expr = c
                .expression
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| DbError::QueryFailed("CHECK constraint requires expression".into()))?;
            let wrapped = if expr.starts_with('(') && expr.ends_with(')') {
                expr.to_string()
            } else {
                format!("({expr})")
            };
            Ok(format!("{prefix}CHECK {wrapped}"))
        }
        "UNIQUE" => {
            let body = if !c.columns.is_empty() {
                format!(
                    "({})",
                    c.columns
                        .iter()
                        .map(|x| q_sqlite(x.trim()))
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            } else if let Some(expr) = c.expression.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                if expr.starts_with('(') && expr.ends_with(')') {
                    expr.to_string()
                } else {
                    format!("({expr})")
                }
            } else {
                return Err(DbError::QueryFailed("UNIQUE constraint requires columns".into()));
            };
            Ok(format!("{prefix}UNIQUE {body}"))
        }
        other => Err(DbError::QueryFailed(format!(
            "Unsupported SQLite constraint kind: {other}"
        ))),
    }
}

fn format_sqlite_index_spec(schema: &str, table: &str, ix: &IndexSpec) -> Result<String, DbError> {
    if ix.name.trim().is_empty() || ix.columns.is_empty() {
        return Err(DbError::QueryFailed(
            "Index requires name and columns".into(),
        ));
    }
    let uniq = if ix.unique { "UNIQUE " } else { "" };
    let cols = ix
        .columns
        .iter()
        .map(|c| q_sqlite(c.trim()))
        .collect::<Vec<_>>()
        .join(", ");
    let mut sql = format!(
        "CREATE {uniq}INDEX {} ON {} ({cols})",
        q_sqlite_table(schema, ix.name.trim()),
        q_sqlite(table)
    );
    if let Some(pred) = ix.predicate.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        let body = pred
            .strip_prefix("WHERE ")
            .or_else(|| pred.strip_prefix("where "))
            .unwrap_or(pred);
        sql.push_str(&format!(" WHERE {body}"));
    }
    Ok(sql)
}

/// Pure function building a `SqliteRebuildPlan` from a table snapshot and a `TableStructureChangePlan`.
pub fn build_sqlite_rebuild_plan(
    snapshot: &SqliteTableSnapshot,
    plan: &TableStructureChangePlan,
    temp_suffix: &str,
) -> Result<SqliteRebuildPlan, DbError> {
    let ns = if snapshot.schema.trim().is_empty() {
        "main"
    } else {
        snapshot.schema.trim()
    };
    let table = snapshot.table.trim();
    let suffix = if temp_suffix.trim().is_empty() {
        "tmp"
    } else {
        temp_suffix.trim()
    };
    let temp_table = format!("__catio_rebuild_{table}_{suffix}");
    let q_old = q_sqlite_table(ns, table);
    let q_tmp = q_sqlite_table(ns, &temp_table);

    let mut warnings = Vec::new();
    let drop_set: HashSet<String> = plan
        .drop_columns
        .iter()
        .map(|c| c.trim().to_ascii_lowercase())
        .collect();
    let mod_map: HashMap<String, &ModifyColumnSpec> = plan
        .modify_columns
        .iter()
        .map(|m| (m.original_name.trim().to_ascii_lowercase(), m))
        .collect();

    // Track renames (old_lower -> new_name)
    let mut rename_map: HashMap<String, String> = HashMap::new();
    for m in &plan.modify_columns {
        if let Some(nn) = m.new_name.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            if !nn.eq_ignore_ascii_case(m.original_name.trim()) {
                rename_map.insert(m.original_name.trim().to_ascii_lowercase(), nn.to_string());
            }
        }
    }

    #[derive(Clone)]
    struct TargetCol {
        source_name: Option<String>,
        name: String,
        data_type: String,
        not_null: bool,
        default_expr: Option<String>,
        pk_ordinal: i32,
        autoincrement: bool,
        is_generated: bool,
        generated_clause: Option<String>,
    }

    let mut target_cols: Vec<TargetCol> = Vec::new();
    let mut next_pk_ord = snapshot
        .columns
        .iter()
        .map(|c| c.pk_ordinal)
        .max()
        .unwrap_or(0)
        + 1;

    for orig in &snapshot.columns {
        let low = orig.name.to_ascii_lowercase();
        if drop_set.contains(&low) {
            continue;
        }
        let m = mod_map.get(&low).copied();
        let name = m
            .and_then(|p| p.new_name.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&orig.name)
            .to_string();
        let data_type = m
            .and_then(|p| p.data_type.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&orig.data_type)
            .to_string();
        let not_null = m.and_then(|p| p.nullable).map(|n| !n).unwrap_or(orig.not_null);
        let default_expr = if m.is_some_and(|p| p.drop_default) {
            None
        } else if let Some(d) = m
            .and_then(|p| p.default.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(d.to_string())
        } else {
            orig.default_expr.clone()
        };
        let pk_ordinal = match m.and_then(|p| p.primary_key) {
            Some(true) => {
                if orig.pk_ordinal > 0 {
                    orig.pk_ordinal
                } else {
                    let ord = next_pk_ord;
                    next_pk_ord += 1;
                    ord
                }
            }
            Some(false) => 0,
            None => orig.pk_ordinal,
        };
        let is_generated = orig.hidden == 2 || orig.hidden == 3;
        target_cols.push(TargetCol {
            source_name: Some(orig.name.clone()),
            name,
            data_type,
            not_null,
            default_expr,
            pk_ordinal,
            autoincrement: orig.autoincrement && pk_ordinal > 0,
            is_generated,
            generated_clause: orig.generated_clause.clone(),
        });
    }

    for add in &plan.add_columns {
        let name = add.name.trim().to_string();
        let data_type = add.data_type.trim().to_string();
        if name.is_empty() || data_type.is_empty() {
            return Err(DbError::QueryFailed(
                "Added column requires non-empty name and data type".into(),
            ));
        }
        let pk_ordinal = if add.primary_key {
            let ord = next_pk_ord;
            next_pk_ord += 1;
            ord
        } else {
            0
        };
        let (is_generated, generated_clause) = match add
            .generated_expr
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(expr) => {
                let storage = if add.generated_stored.unwrap_or(false) {
                    "STORED"
                } else {
                    "VIRTUAL"
                };
                (true, Some(format!("GENERATED ALWAYS AS ({expr}) {storage}")))
            }
            None => (false, None),
        };
        target_cols.push(TargetCol {
            source_name: None,
            name,
            data_type,
            not_null: !add.nullable,
            default_expr: add
                .default
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            pk_ordinal,
            autoincrement: add.auto_increment && pk_ordinal > 0,
            is_generated,
            generated_clause,
        });
    }

    if target_cols.is_empty() {
        return Err(DbError::QueryFailed(
            "SQLite table rebuild must retain at least one column".into(),
        ));
    }

    // Apply requested column reorder
    if let Some(desired) = &plan.reorder_columns {
        if !desired.is_empty() {
            let mut by_lower: HashMap<String, TargetCol> = target_cols
                .into_iter()
                .map(|c| (c.name.to_ascii_lowercase(), c))
                .collect();
            let mut reordered = Vec::with_capacity(by_lower.len());
            for want in desired {
                if let Some(col) = by_lower.remove(&want.trim().to_ascii_lowercase()) {
                    reordered.push(col);
                }
            }
            // Append any unmentioned columns deterministically
            for (_, col) in by_lower {
                reordered.push(col);
            }
            target_cols = reordered;
        }
    }

    let without_rowid = plan
        .table_options_patch
        .as_ref()
        .and_then(|o| o.without_rowid)
        .unwrap_or(snapshot.without_rowid);
    let strict = plan
        .table_options_patch
        .as_ref()
        .and_then(|o| o.strict)
        .unwrap_or(snapshot.strict);

    // Ordered composite PK list (strictly sorted by `pk_ordinal`)
    let mut pk_entries: Vec<(i32, String)> = target_cols
        .iter()
        .filter(|c| c.pk_ordinal > 0)
        .map(|c| (c.pk_ordinal, c.name.clone()))
        .collect();
    pk_entries.sort_by_key(|(ord, _)| *ord);
    let pk_cols: Vec<String> = pk_entries.into_iter().map(|(_, n)| n).collect();

    if without_rowid && pk_cols.is_empty() {
        return Err(DbError::QueryFailed(
            "SQLite WITHOUT ROWID tables require a PRIMARY KEY".into(),
        ));
    }

    let inline_autoinc_col: Option<String> = if !without_rowid && pk_cols.len() == 1 {
        target_cols
            .iter()
            .find(|c| {
                c.name.eq_ignore_ascii_case(&pk_cols[0])
                    && c.autoincrement
                    && c.data_type.eq_ignore_ascii_case("INTEGER")
            })
            .map(|c| c.name.clone())
    } else {
        None
    };

    let mut body: Vec<String> = Vec::new();
    for c in &target_cols {
        let mut parts = vec![q_sqlite(&c.name)];
        if !c.data_type.is_empty() {
            parts.push(c.data_type.clone());
        }
        if let Some(gen_clause) = &c.generated_clause {
            parts.push(gen_clause.clone());
            if c.not_null {
                parts.push("NOT NULL".into());
            }
        } else if inline_autoinc_col
            .as_deref()
            .is_some_and(|n| n.eq_ignore_ascii_case(&c.name))
        {
            parts.push("PRIMARY KEY AUTOINCREMENT".into());
        } else {
            if c.not_null {
                parts.push("NOT NULL".into());
            }
            if let Some(def) = &c.default_expr {
                parts.push(format!("DEFAULT {def}"));
            }
        }
        body.push(format!("  {}", parts.join(" ")));
    }

    if !pk_cols.is_empty() && inline_autoinc_col.is_none() {
        let pk_list = pk_cols
            .iter()
            .map(|c| q_sqlite(c))
            .collect::<Vec<_>>()
            .join(", ");
        body.push(format!("  PRIMARY KEY ({pk_list})"));
    }

    // Surviving + added foreign keys (self-referencing FKs ALWAYS reference final `table`, never `temp_table`!)
    let drop_fk_set: HashSet<String> = plan
        .drop_fks
        .iter()
        .map(|s| s.trim().to_ascii_lowercase())
        .collect();
    for fk in &snapshot.foreign_keys {
        let dropped_by_name = fk
            .name
            .as_deref()
            .is_some_and(|n| drop_fk_set.contains(&n.to_ascii_lowercase()));
        let dropped_by_col = fk
            .from_columns
            .iter()
            .any(|c| drop_fk_set.contains(&c.to_ascii_lowercase()) || drop_set.contains(&c.to_ascii_lowercase()));
        if dropped_by_name || dropped_by_col {
            continue;
        }
        let mapped_from: Vec<String> = fk
            .from_columns
            .iter()
            .map(|c| {
                rename_map
                    .get(&c.to_ascii_lowercase())
                    .cloned()
                    .unwrap_or_else(|| c.clone())
            })
            .collect();
        // If this is a self-referencing FK and a referenced column was renamed, map `to_columns` too.
        let is_self_ref = fk.ref_table.eq_ignore_ascii_case(table);
        let mapped_to: Vec<String> = if is_self_ref {
            fk.to_columns
                .iter()
                .map(|c| {
                    rename_map
                        .get(&c.to_ascii_lowercase())
                        .cloned()
                        .unwrap_or_else(|| c.clone())
                })
                .collect()
        } else {
            fk.to_columns.clone()
        };
        let spec = ForeignKeySpec {
            name: fk.name.clone(),
            columns: mapped_from,
            ref_schema: None,
            ref_table: fk.ref_table.clone(),
            ref_columns: mapped_to,
            on_delete: Some(fk.on_delete.clone()),
            on_update: Some(fk.on_update.clone()),
        };
        body.push(format!("  {}", format_sqlite_fk_spec(&spec)?));
    }
    for fk in &plan.add_fks {
        body.push(format!("  {}", format_sqlite_fk_spec(fk)?));
    }

    // Surviving + added CHECK / UNIQUE constraints
    let drop_con_set: HashSet<String> = plan
        .drop_constraints
        .iter()
        .map(|s| s.trim().to_ascii_lowercase())
        .collect();
    for c in snapshot
        .check_constraints
        .iter()
        .chain(snapshot.unique_constraints.iter())
    {
        if c.name
            .as_deref()
            .is_some_and(|n| drop_con_set.contains(&n.to_ascii_lowercase()))
        {
            continue;
        }
        // Skip constraint if it explicitly mentions a dropped column (best-effort safety)
        let mentions_dropped = drop_set.iter().any(|dc| {
            find_keyword_at_depth0(&c.sql_fragment, dc).is_some()
        });
        if mentions_dropped {
            warnings.push(format!(
                "Omitted existing constraint `{}` referencing a dropped column.",
                c.name.as_deref().unwrap_or(&c.sql_fragment)
            ));
            continue;
        }
        body.push(format!("  {}", c.sql_fragment));
    }
    for c in &plan.add_constraints {
        body.push(format!("  {}", format_sqlite_constraint_spec(c)?));
    }

    let mut create_temp_table_sql = format!("CREATE TABLE {q_tmp} (\n{}\n)", body.join(",\n"));
    let mut tbl_opts = Vec::new();
    if without_rowid {
        tbl_opts.push("WITHOUT ROWID");
    }
    if strict {
        tbl_opts.push("STRICT");
    }
    if !tbl_opts.is_empty() {
        create_temp_table_sql.push(' ');
        create_temp_table_sql.push_str(&tbl_opts.join(", "));
    }

    // Copy data: EXCLUDE newly added columns AND EXCLUDE generated columns (VIRTUAL/STORED)!
    let copy_pairs: Vec<(&str, &str)> = target_cols
        .iter()
        .filter(|c| !c.is_generated)
        .filter_map(|c| Some((c.source_name.as_deref()?, c.name.as_str())))
        .collect();
    let copy_data_sql = if copy_pairs.is_empty() {
        None
    } else {
        let dst_cols = copy_pairs
            .iter()
            .map(|(_, d)| q_sqlite(d))
            .collect::<Vec<_>>()
            .join(", ");
        let src_cols = copy_pairs
            .iter()
            .map(|(s, _)| q_sqlite(s))
            .collect::<Vec<_>>()
            .join(", ");
        Some(format!(
            "INSERT INTO {q_tmp} ({dst_cols}) SELECT {src_cols} FROM {q_old}"
        ))
    };

    // IRON LAW: ALWAYS `DROP TABLE old` before `ALTER TABLE tmp RENAME TO old`!
    // NEVER `ALTER TABLE old RENAME TO ...` (SQLite 3.26+ rewrites child FK targets on rename!).
    let drop_old_table_sql = format!("DROP TABLE {q_old}");
    let rename_temp_table_sql = format!("ALTER TABLE {q_tmp} RENAME TO {}", q_sqlite(table));

    // Indexes to recreate
    let drop_idx_set: HashSet<String> = plan
        .drop_indexes
        .iter()
        .map(|s| s.trim().to_ascii_lowercase())
        .collect();
    let mut recreate_index_sqls = Vec::new();
    for ix in &snapshot.indexes {
        if drop_idx_set.contains(&ix.name.to_ascii_lowercase()) {
            continue;
        }
        if ix
            .indexed_columns
            .iter()
            .any(|c| drop_set.contains(&c.to_ascii_lowercase()))
        {
            warnings.push(format!(
                "Dropped index `{}` because it referenced a removed column.",
                ix.name
            ));
            continue;
        }
        recreate_index_sqls.push(ix.sql.trim().trim_end_matches(';').to_string());
    }
    for ix in &plan.add_indexes {
        recreate_index_sqls.push(format_sqlite_index_spec(ns, table, ix)?);
    }

    // Triggers to recreate
    let drop_trg_set: HashSet<String> = plan
        .drop_triggers
        .iter()
        .map(|s| s.trim().to_ascii_lowercase())
        .collect();
    let mut recreate_trigger_sqls = Vec::new();
    for tr in &snapshot.triggers {
        if drop_trg_set.contains(&tr.name.to_ascii_lowercase()) {
            continue;
        }
        recreate_trigger_sqls.push(tr.sql.trim().trim_end_matches(';').to_string());
    }
    for tr in &plan.add_triggers {
        let body = tr.body_sql.trim().trim_end_matches(';');
        if !body.is_empty() {
            recreate_trigger_sqls.push(body.to_string());
        }
    }

    // Dependent views: drop in reverse creation order before DROP TABLE + RENAME, then recreate & verify.
    let mut drop_view_sqls = Vec::new();
    let mut recreate_view_sqls = Vec::new();
    if !snapshot.dependent_views.is_empty() {
        let names = snapshot
            .dependent_views
            .iter()
            .map(|v| v.name.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        warnings.push(format!(
            "Dependent views ({names}) will be temporarily dropped, recreated, and validated within the rebuild transaction."
        ));
        for v in snapshot.dependent_views.iter().rev() {
            drop_view_sqls.push(format!("DROP VIEW IF EXISTS {}", q_sqlite_table(ns, &v.name)));
        }
        for v in &snapshot.dependent_views {
            recreate_view_sqls.push((
                v.name.clone(),
                v.sql.trim().trim_end_matches(';').to_string(),
            ));
        }
    }

    // Check ENTIRE schema (including child tables pointing to `table` and `table` itself!)
    let fk_check_sql = format!("PRAGMA {}.foreign_key_check", q_sqlite(ns));

    Ok(SqliteRebuildPlan {
        schema: ns.to_string(),
        table: table.to_string(),
        temp_table,
        create_temp_table_sql,
        copy_data_sql,
        drop_view_sqls,
        drop_old_table_sql,
        rename_temp_table_sql,
        recreate_index_sqls,
        recreate_trigger_sqls,
        recreate_view_sqls,
        fk_check_sql,
        warnings,
    })
}

/// Collect all views in creation order that directly or transitively reference `table`.
fn collect_transitive_dependent_views(
    table: &str,
    all_views: &[(String, String)],
) -> Vec<SqliteMasterEntry> {
    let mut targets: HashSet<String> = HashSet::new();
    targets.insert(table.to_ascii_lowercase());
    let mut matched_idx: HashSet<usize> = HashSet::new();
    loop {
        let mut progressed = false;
        for (idx, (name, sql)) in all_views.iter().enumerate() {
            if matched_idx.contains(&idx) {
                continue;
            }
            let low_sql = sql.to_ascii_lowercase();
            if targets.iter().any(|t| low_sql.contains(t)) {
                matched_idx.insert(idx);
                targets.insert(name.to_ascii_lowercase());
                progressed = true;
            }
        }
        if !progressed {
            break;
        }
    }
    all_views
        .iter()
        .enumerate()
        .filter(|(idx, _)| matched_idx.contains(idx))
        .map(|(_, (name, sql))| SqliteMasterEntry {
            name: name.clone(),
            sql: sql.clone(),
            indexed_columns: vec![],
        })
        .collect()
}

/// Execute the safe SQLite rebuild protocol on a direct `rusqlite::Connection` with RAII FK guard.
pub fn execute_rebuild_on_rusqlite_conn(
    conn: &Connection,
    plan: &SqliteRebuildPlan,
) -> Result<SqliteRebuildReceipt, DbError> {
    // Step 1 (OUTSIDE transaction): read original `PRAGMA foreign_keys` & disable it with RAII guard.
    let guard = ForeignKeysPragmaGuard::disable_outside_tx(conn)?;
    let original_foreign_keys = guard.original_enabled();

    // Step 2: `BEGIN IMMEDIATE` -> temp table -> copy -> DROP old -> RENAME tmp -> indexes & triggers.
    let mut executed = 0usize;
    let mut run_tx = || -> Result<usize, DbError> {
        conn.execute_batch("BEGIN IMMEDIATE;")
            .map_err(|e| DbError::QueryFailed(format!("BEGIN IMMEDIATE failed: {e}")))?;

        conn.execute_batch(&ensure_semi(&plan.create_temp_table_sql))
            .map_err(|e| DbError::QueryFailed(format!("CREATE temp table failed: {e}")))?;
        executed += 1;

        if let Some(copy_sql) = &plan.copy_data_sql {
            conn.execute_batch(&ensure_semi(copy_sql))
                .map_err(|e| DbError::QueryFailed(format!("Copy rows into temp table failed: {e}")))?;
            executed += 1;
        }

        for dv_sql in &plan.drop_view_sqls {
            conn.execute_batch(&ensure_semi(dv_sql))
                .map_err(|e| DbError::QueryFailed(format!("DROP dependent view failed: {e}")))?;
            executed += 1;
        }

        conn.execute_batch(&ensure_semi(&plan.drop_old_table_sql))
            .map_err(|e| DbError::QueryFailed(format!("DROP old table failed: {e}")))?;
        executed += 1;

        conn.execute_batch(&ensure_semi(&plan.rename_temp_table_sql))
            .map_err(|e| DbError::QueryFailed(format!("RENAME temp table failed: {e}")))?;
        executed += 1;

        for ix_sql in &plan.recreate_index_sqls {
            conn.execute_batch(&ensure_semi(ix_sql))
                .map_err(|e| DbError::QueryFailed(format!("Recreate index failed: {e}")))?;
            executed += 1;
        }

        for trg_sql in &plan.recreate_trigger_sqls {
            conn.execute_batch(&ensure_semi(trg_sql))
                .map_err(|e| DbError::QueryFailed(format!("Recreate trigger failed: {e}")))?;
            executed += 1;
        }

        for (v_name, v_sql) in &plan.recreate_view_sqls {
            conn.execute_batch(&ensure_semi(v_sql))
                .map_err(|e| DbError::QueryFailed(format!("Recreate dependent view `{v_name}` failed: {e}")))?;
            // Validate view compiles against rebuilt table before COMMIT.
            conn.prepare(&format!("SELECT * FROM {} LIMIT 0", q_sqlite_table(&plan.schema, v_name)))
                .map_err(|e| DbError::QueryFailed(format!("Dependent view `{v_name}` is invalid after rebuild: {e}")))?;
            executed += 1;
        }

        // Step 3: Query `PRAGMA "<schema>".foreign_key_check` and read ALL rows — assert 0 rows!
        let mut fk_stmt = conn
            .prepare(&plan.fk_check_sql)
            .map_err(|e| DbError::QueryFailed(format!("PRAGMA foreign_key_check prepare failed: {e}")))?;
        let violations: Vec<String> = fk_stmt
            .query_map([], |row| {
                let tbl: String = row.get::<_, String>(0)?;
                let rowid: Option<i64> = row.get::<_, Option<i64>>(1)?;
                let parent: String = row.get::<_, String>(2)?;
                let fkid: i64 = row.get::<_, i64>(3)?;
                Ok(format!(
                    "table={tbl}, rowid={}, parent={parent}, fkid={fkid}",
                    rowid.map(|v| v.to_string()).unwrap_or_else(|| "NULL".into())
                ))
            })
            .map_err(|e| DbError::QueryFailed(format!("PRAGMA foreign_key_check failed: {e}")))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| DbError::QueryFailed(format!("PRAGMA foreign_key_check row error: {e}")))?;
        drop(fk_stmt);

        if !violations.is_empty() {
            return Err(DbError::QueryFailed(format!(
                "SQLite PRAGMA foreign_key_check failed with {} violation(s) — rolled back: {}",
                violations.len(),
                violations.into_iter().take(10).collect::<Vec<_>>().join("; ")
            )));
        }

        // Step 4: COMMIT
        conn.execute_batch("COMMIT;")
            .map_err(|e| DbError::QueryFailed(format!("COMMIT failed: {e}")))?;
        Ok(executed)
    };

    match run_tx() {
        Ok(statements_executed) => {
            // Step 5: Unconditionally restore `PRAGMA foreign_keys` outside transaction.
            guard.restore()?;
            Ok(SqliteRebuildReceipt {
                statements_executed,
                indexes_recreated: plan.recreate_index_sqls.len(),
                triggers_recreated: plan.recreate_trigger_sqls.len(),
                original_foreign_keys,
            })
        }
        Err(err) => {
            // `guard.restore()` rolls back any open transaction AND restores `PRAGMA foreign_keys` outside tx.
            let _ = guard.restore();
            Err(err)
        }
    }
}

/// Execute the safe SQLite rebuild protocol via `drv.fork_query_session()` (exclusive physical connection).
pub async fn execute_rebuild_on_driver(
    drv: Arc<dyn Driver>,
    plan: &SqliteRebuildPlan,
) -> Result<SqliteRebuildReceipt, DbError> {
    let session = drv.fork_query_session().await?;

    // Step 1 (OUTSIDE transaction): read original `PRAGMA foreign_keys` & set OFF with RAII guard.
    let mut guard = match AsyncForeignKeysGuard::disable_outside_tx(session.clone()).await {
        Ok(g) => g,
        Err(e) => {
            let _ = session.close_query_session().await;
            return Err(e);
        }
    };
    let original_foreign_keys = guard.original_enabled();

    // Step 2: `BEGIN IMMEDIATE` -> temp table -> copy -> DROP old -> RENAME tmp -> indexes & triggers.
    let mut executed = 0usize;
    let tx_outcome: Result<(), DbError> = async {
        session.query("BEGIN IMMEDIATE", 0).await?;
        guard.set_in_tx(true);

        session.query(&plan.create_temp_table_sql, 0).await?;
        executed += 1;

        if let Some(copy_sql) = &plan.copy_data_sql {
            session.query(copy_sql, 0).await?;
            executed += 1;
        }

        for dv_sql in &plan.drop_view_sqls {
            session.query(dv_sql, 0).await?;
            executed += 1;
        }

        session.query(&plan.drop_old_table_sql, 0).await?;
        executed += 1;

        session.query(&plan.rename_temp_table_sql, 0).await?;
        executed += 1;

        for ix_sql in &plan.recreate_index_sqls {
            session.query(ix_sql, 0).await?;
            executed += 1;
        }

        for trg_sql in &plan.recreate_trigger_sqls {
            session.query(trg_sql, 0).await?;
            executed += 1;
        }

        for (v_name, v_sql) in &plan.recreate_view_sqls {
            session.query(v_sql, 0).await?;
            session
                .query(
                    &format!("SELECT * FROM {} LIMIT 0", q_sqlite_table(&plan.schema, v_name)),
                    0,
                )
                .await
                .map_err(|e| {
                    DbError::QueryFailed(format!(
                        "Dependent view `{v_name}` is invalid after rebuild: {e}"
                    ))
                })?;
            executed += 1;
        }

        // Step 3: Query `PRAGMA "<schema>".foreign_key_check` and read result rows — assert 0 rows!
        let fk_check = session.query(&plan.fk_check_sql, 200).await?;
        if !fk_check.rows.is_empty() {
            let details: Vec<String> = fk_check
                .rows
                .iter()
                .take(10)
                .map(|r| {
                    format!(
                        "table={}, rowid={}, parent={}, fkid={}",
                        json_str(r.first()),
                        json_opt_str(r.get(1)).unwrap_or_else(|| "NULL".into()),
                        json_str(r.get(2)),
                        json_str(r.get(3))
                    )
                })
                .collect();
            return Err(DbError::QueryFailed(format!(
                "SQLite PRAGMA foreign_key_check failed with {} violation(s) — rolled back: {}",
                fk_check.rows.len(),
                details.join("; ")
            )));
        }

        // Step 4: COMMIT
        session.query("COMMIT", 0).await?;
        guard.set_in_tx(false);
        Ok(())
    }
    .await;

    match tx_outcome {
        Ok(()) => {
            // Step 5: Unconditionally restore `PRAGMA foreign_keys` outside transaction and close session.
            guard.restore_and_close().await?;
            Ok(SqliteRebuildReceipt {
                statements_executed: executed,
                indexes_recreated: plan.recreate_index_sqls.len(),
                triggers_recreated: plan.recreate_trigger_sqls.len(),
                original_foreign_keys,
            })
        }
        Err(err) => {
            guard.rollback_and_restore().await;
            Err(err)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::sql::table_alter::{CreateColumnSpec, ForeignKeySpec, ModifyColumnSpec};
    use std::sync::atomic::{AtomicBool, Ordering};

    fn fk_enabled(conn: &Connection) -> bool {
        let v: i64 = conn
            .query_row("PRAGMA foreign_keys", [], |r| r.get(0))
            .unwrap();
        v != 0
    }

    #[test]
    fn raii_guard_restores_foreign_keys_even_on_panic() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("PRAGMA foreign_keys = ON;").unwrap();
        assert!(fk_enabled(&conn));

        let entered = AtomicBool::new(false);
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = ForeignKeysPragmaGuard::disable_outside_tx(&conn).unwrap();
            entered.store(true, Ordering::SeqCst);
            assert!(!fk_enabled(&conn), "FK should be OFF during rebuild");
            conn.execute_batch("BEGIN IMMEDIATE; CREATE TABLE temp_panic_test(id INT);")
                .unwrap();
            panic!("simulated crash mid-rebuild");
        }));
        assert!(entered.load(Ordering::SeqCst), "must have acquired guard before panic");
        assert!(panicked.is_err());
        assert!(conn.is_autocommit(), "transaction must have been rolled back on panic");
        assert!(fk_enabled(&conn), "RAII guard must restore PRAGMA foreign_keys = ON outside tx after panic");
    }

    #[test]
    fn raii_guard_rejects_disable_inside_active_transaction() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("PRAGMA foreign_keys = ON; BEGIN IMMEDIATE;").unwrap();
        let err = ForeignKeysPragmaGuard::disable_outside_tx(&conn)
            .err()
            .expect("must refuse disabling foreign_keys inside transaction");
        assert!(err.to_string().contains("outside any active transaction"));
        conn.execute_batch("ROLLBACK;").unwrap();
        assert!(fk_enabled(&conn));
    }

    #[test]
    fn rebuild_drops_old_table_never_renames_old_and_preserves_child_fk_target() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "PRAGMA foreign_keys = ON;
             CREATE TABLE parents (id INTEGER PRIMARY KEY, code TEXT, note TEXT);
             CREATE INDEX idx_parents_code ON parents(code);
             CREATE TABLE children (id INTEGER PRIMARY KEY, parent_id INTEGER NOT NULL REFERENCES parents(id) ON DELETE CASCADE);
             INSERT INTO parents VALUES (1, 'A', 'hello');
             INSERT INTO children VALUES (10, 1);",
        )
        .unwrap();

        let snap = introspect_sqlite_table_on_conn(&conn, "main", "parents").unwrap();
        let change = TableStructureChangePlan {
            modify_columns: vec![ModifyColumnSpec {
                original_name: "code".into(),
                data_type: Some("VARCHAR(64)".into()),
                nullable: Some(false),
                ..Default::default()
            }],
            ..Default::default()
        };
        let plan = build_sqlite_rebuild_plan(&snap, &change, "test1").unwrap();
        // Iron law: must DROP old table, NEVER `ALTER TABLE "main"."parents" RENAME TO ...`
        assert!(plan.drop_old_table_sql.contains("DROP TABLE"));
        assert!(!plan.preview_statements().iter().any(|s| {
            let up = s.to_ascii_uppercase();
            up.contains("RENAME TO") && !up.contains(&plan.temp_table.to_ascii_uppercase())
        }));

        let receipt = execute_rebuild_on_rusqlite_conn(&conn, &plan).unwrap();
        assert_eq!(receipt.indexes_recreated, 1);
        assert!(fk_enabled(&conn));

        let child_sql: String = conn
            .query_row(
                "SELECT sql FROM sqlite_master WHERE type='table' AND name='children'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(child_sql.contains("REFERENCES parents(id)"), "child FK must still point to parents: {child_sql}");
    }

    #[test]
    fn rebuild_rolls_back_on_fk_violation_and_restores_fk_pragma() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "PRAGMA foreign_keys = ON;
             CREATE TABLE parents (id INTEGER PRIMARY KEY);
             CREATE TABLE items (id INTEGER PRIMARY KEY, parent_id INTEGER);
             INSERT INTO parents VALUES (1);
             INSERT INTO items VALUES (1, 1), (2, 999);",
        )
        .unwrap();

        let snap = introspect_sqlite_table_on_conn(&conn, "main", "items").unwrap();
        let change = TableStructureChangePlan {
            add_fks: vec![ForeignKeySpec {
                name: None,
                columns: vec!["parent_id".into()],
                ref_schema: None,
                ref_table: "parents".into(),
                ref_columns: vec!["id".into()],
                on_delete: Some("RESTRICT".into()),
                on_update: None,
            }],
            ..Default::default()
        };
        let plan = build_sqlite_rebuild_plan(&snap, &change, "fkfail").unwrap();
        let err = execute_rebuild_on_rusqlite_conn(&conn, &plan).unwrap_err();
        assert!(
            err.to_string().to_ascii_lowercase().contains("foreign_key_check"),
            "expected foreign_key_check failure detail, got: {err}"
        );
        assert!(fk_enabled(&conn), "PRAGMA foreign_keys must be restored to 1 after rollback");
        let cnt: i64 = conn.query_row("SELECT COUNT(*) FROM items", [], |r| r.get(0)).unwrap();
        assert_eq!(cnt, 2);
    }

    #[test]
    fn rebuild_preserves_without_rowid_strict_composite_pk_and_generated_columns() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "PRAGMA foreign_keys = ON;
             CREATE TABLE ledger (
                 tenant_id INTEGER NOT NULL,
                 entry_id INTEGER NOT NULL,
                 price REAL NOT NULL,
                 qty INTEGER NOT NULL,
                 total REAL GENERATED ALWAYS AS (price * qty) STORED,
                 PRIMARY KEY (tenant_id, entry_id)
             ) WITHOUT ROWID, STRICT;
             CREATE VIEW v_ledger_totals AS SELECT tenant_id, entry_id, total FROM ledger;
             INSERT INTO ledger (tenant_id, entry_id, price, qty) VALUES (1, 10, 12.5, 4), (1, 11, 3.0, 2);",
        )
        .unwrap();

        let snap = introspect_sqlite_table_on_conn(&conn, "main", "ledger").unwrap();
        assert!(snap.without_rowid);
        assert!(snap.strict);
        assert!(snap.columns.iter().any(|c| c.name == "total" && c.hidden == 3 && c.generated_clause.is_some()));

        let change = TableStructureChangePlan {
            add_columns: vec![CreateColumnSpec {
                name: "memo".into(),
                data_type: "TEXT".into(),
                nullable: true,
                ..Default::default()
            }],
            ..Default::default()
        };
        let plan = build_sqlite_rebuild_plan(&snap, &change, "strict1").unwrap();
        assert!(plan.create_temp_table_sql.contains("WITHOUT ROWID, STRICT"), "{}", plan.create_temp_table_sql);
        assert!(plan.create_temp_table_sql.contains("GENERATED ALWAYS AS (price * qty) STORED"), "{}", plan.create_temp_table_sql);
        assert!(!plan.copy_data_sql.as_ref().unwrap().contains("\"total\""), "generated column must be excluded from INSERT list");

        execute_rebuild_on_rusqlite_conn(&conn, &plan).unwrap();
        assert!(fk_enabled(&conn));

        let total: f64 = conn
            .query_row("SELECT total FROM v_ledger_totals WHERE tenant_id=1 AND entry_id=10", [], |r| r.get(0))
            .unwrap();
        assert!((total - 50.0).abs() < 1e-9);
    }
}
