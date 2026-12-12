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

use serde::{Deserialize, Serialize};

pub use crate::db::sql::splitter::{
    split_sql_statements_for_database, SqlStatementSplitter,
};
pub use crate::db::sql::types::SqlParsingOptions;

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
        };
        let v = serde_json::to_value(p).unwrap();
        assert_eq!(v["executionId"], "e1");
        assert_eq!(v["statementIndex"], 1);
        assert_eq!(v["status"], "statementDone");
        assert!(v.get("execution_id").is_none());
    }
}
