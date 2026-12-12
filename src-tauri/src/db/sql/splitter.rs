//! 流式 SQL 语句切分器（对齐 dbx `SqlStatementSplitter`）。
//!
//! 跨 `push_chunk` 边界保留单/双引号、反引号、SQL Server `[...]` 标识符、行/块注释、
//! PostgreSQL `$$` / `$tag$` dollar-quote、MySQL `#` 行注释 / `DELIMITER` / 反斜杠转义、
//! Oracle `q'[...]'` 替代引号，以及 SQL Server `GO` 批分隔符状态。

use crate::db::DatabaseType;
use crate::db::sql::types::{SqlDialect, SqlParsingOptions};

/// 流式 SQL 语句切分器。
#[derive(Default)]
pub struct SqlStatementSplitter {
    buffer: String,
    // Incomplete comment openers, dollar-tag prefixes, oracle q-quote openers/closers,
    // and bracket escape sequences must survive chunk boundaries.
    pending_input: String,
    in_single_quote: bool,
    in_pg_escape_string: bool,
    in_double_quote: bool,
    in_backtick: bool,
    in_bracket_ident: bool,
    in_line_comment: bool,
    block_comment_depth: usize,
    dollar_quote_tag: Option<String>,
    oracle_quote_close: Option<char>,
    previous: Option<char>,
    custom_delimiter: Option<String>,
    options: SqlParsingOptions,
}

impl SqlStatementSplitter {
    pub fn with_options(options: SqlParsingOptions) -> Self {
        Self { options, ..Self::default() }
    }

    pub fn push_chunk(&mut self, chunk: &str) -> Vec<String> {
        if self.pending_input.is_empty() {
            return self.process_chunk(chunk, false);
        }
        let mut input = std::mem::take(&mut self.pending_input);
        input.push_str(chunk);
        self.process_chunk(&input, false)
    }

    /// True if the splitter is still inside an unclosed lexical construct (quote, comment,
    /// dollar-quote, oracle q-quote, or bracket identifier). Used for fail-closed risk checks.
    pub fn has_unclosed_state(&self) -> bool {
        self.in_single_quote
            || self.in_double_quote
            || self.in_backtick
            || self.in_bracket_ident
            || self.block_comment_depth > 0
            || self.dollar_quote_tag.is_some()
            || self.oracle_quote_close.is_some()
    }

    fn process_chunk(&mut self, chunk: &str, final_chunk: bool) -> Vec<String> {
        let mut statements = Vec::new();
        let chars = chunk.chars().collect::<Vec<_>>();
        let mut i = 0;

        while i < chars.len() {
            // 1. PostgreSQL dollar-quote 体内：原样吞字符，直到遇到收尾 tag。
            if let Some(tag) = &self.dollar_quote_tag {
                let tag_chars = tag.chars().collect::<Vec<_>>();
                if !final_chunk
                    && chars.len() - i < tag_chars.len()
                    && tag_chars.starts_with(&chars[i..])
                {
                    break;
                }
                if starts_with_chars(&chars, i, &tag_chars) {
                    for tag_ch in &tag_chars {
                        self.buffer.push(*tag_ch);
                        self.previous = Some(*tag_ch);
                    }
                    i += tag_chars.len();
                    self.dollar_quote_tag = None;
                    continue;
                }
                let ch = chars[i];
                self.buffer.push(ch);
                self.previous = Some(ch);
                i += 1;
                continue;
            }

            // 2. Oracle `q'<delim>...<close_delim>'` 体内：只有 `<close_delim>'` 才结束。
            if let Some(close_ch) = self.oracle_quote_close {
                let ch = chars[i];
                let next = chars.get(i + 1).copied();
                if !final_chunk && i + 1 == chars.len() && ch == close_ch {
                    break;
                }
                if ch == close_ch && next == Some('\'') {
                    self.buffer.push(ch);
                    self.buffer.push('\'');
                    self.previous = Some('\'');
                    self.oracle_quote_close = None;
                    i += 2;
                    continue;
                }
                self.buffer.push(ch);
                self.previous = Some(ch);
                i += 1;
                continue;
            }

            let ch = chars[i];
            let next = chars.get(i + 1).copied();

            // 3. SQL Server `[identifier]` 体内：`]]` 是转义右括号，单个 `]` 闭合。
            if self.in_bracket_ident {
                if !final_chunk && i + 1 == chars.len() && ch == ']' {
                    break;
                }
                if ch == ']' {
                    self.buffer.push(']');
                    if next == Some(']') {
                        self.buffer.push(']');
                        self.previous = Some(']');
                        i += 2;
                        continue;
                    }
                    self.in_bracket_ident = false;
                    self.previous = Some(']');
                    i += 1;
                    continue;
                }
                self.buffer.push(ch);
                self.previous = Some(ch);
                i += 1;
                continue;
            }

            // 4. 行注释体内
            if self.in_line_comment {
                self.buffer.push(ch);
                if ch == '\n' {
                    self.in_line_comment = false;
                    // `GO -- trailing comment\n` is still a valid T-SQL batch separator.
                    if self.options.supports_mssql_go && self.try_handle_mssql_go_line(&mut statements) {
                        i += 1;
                        continue;
                    }
                }
                self.previous = Some(ch);
                i += 1;
                continue;
            }

            // 5. 块注释体内（仅 PostgreSQL 支持嵌套 `/* ... /* ... */ ... */`，且 `/*` 双推避免 `/*/` 误闭合）
            if self.block_comment_depth > 0 {
                if !final_chunk
                    && i + 1 == chars.len()
                    && (ch == '*' || (self.options.supports_nested_block_comments && ch == '/'))
                {
                    break;
                }
                if self.options.supports_nested_block_comments && ch == '/' && next == Some('*') {
                    self.block_comment_depth += 1;
                    self.buffer.push('/');
                    self.buffer.push('*');
                    self.previous = None;
                    i += 2;
                    continue;
                }
                if ch == '*' && next == Some('/') {
                    self.block_comment_depth -= 1;
                    self.buffer.push('*');
                    self.buffer.push('/');
                    self.previous = Some('/');
                    i += 2;
                    continue;
                }
                self.buffer.push(ch);
                self.previous = Some(ch);
                i += 1;
                continue;
            }

            // 6. 顶层（不在任何引号/标识符/注释内）
            if !self.in_single_quote && !self.in_double_quote && !self.in_backtick {
                if !final_chunk && i + 1 == chars.len() && matches!(ch, '-' | '/') {
                    break;
                }
                if !final_chunk
                    && ch == '$'
                    && self.custom_delimiter.is_none()
                    && !self.on_delimiter_line()
                    && next.map_or(true, |c| c.is_ascii_alphabetic() || c == '_')
                    && chars[i + 1..]
                        .iter()
                        .all(|c| c.is_ascii_alphanumeric() || *c == '_')
                {
                    break;
                }

                // Oracle `q'<delim>...<close_delim>'` / `nq'<delim>...<close_delim>'` 探测与跨块缓冲
                if self.options.supports_oracle_q_quotes
                    && matches!(ch, 'q' | 'Q')
                    && self.can_start_oracle_q_quote()
                {
                    let remaining = chars.len() - i;
                    if !final_chunk
                        && (remaining == 1 || (remaining == 2 && chars[i + 1] == '\''))
                    {
                        break;
                    }
                    if remaining >= 3 && chars[i + 1] == '\'' && !chars[i + 2].is_whitespace() {
                        let delim = chars[i + 2];
                        self.buffer.push(ch);
                        self.buffer.push('\'');
                        self.buffer.push(delim);
                        self.previous = Some(delim);
                        self.oracle_quote_close = Some(oracle_closing_delim(delim));
                        i += 3;
                        continue;
                    }
                }

                if ch == '-' && next == Some('-') {
                    self.in_line_comment = true;
                    self.buffer.push(ch);
                    self.previous = Some(ch);
                    i += 1;
                    continue;
                }
                if self.options.supports_hash_line_comments && ch == '#' {
                    self.in_line_comment = true;
                    self.buffer.push(ch);
                    self.previous = Some(ch);
                    i += 1;
                    continue;
                }
                if ch == '/' && next == Some('*') {
                    self.block_comment_depth = 1;
                    self.buffer.push('/');
                    self.buffer.push('*');
                    self.previous = None;
                    i += 2;
                    continue;
                }
                if self.options.supports_bracket_identifiers && ch == '[' {
                    self.in_bracket_ident = true;
                    self.buffer.push(ch);
                    self.previous = Some(ch);
                    i += 1;
                    continue;
                }
                if let Some(tag) = dollar_quote_tag_at(&chars, i) {
                    if self.custom_delimiter.is_none() && !self.on_delimiter_line() {
                        for tag_ch in tag.chars() {
                            self.buffer.push(tag_ch);
                            self.previous = Some(tag_ch);
                        }
                        i += tag.chars().count();
                        self.dollar_quote_tag = Some(tag);
                        continue;
                    }
                }
            }

            if self.in_single_quote && ch == '\'' && !self.quote_is_escaped() {
                if !final_chunk && i + 1 == chars.len() {
                    break;
                }
                self.buffer.push('\'');
                if next == Some('\'') {
                    // Doubled `''` escape keeps single-quote (and PG E'...' escape mode) open.
                    self.buffer.push('\'');
                    self.previous = Some('\'');
                    i += 2;
                    continue;
                }
                self.in_single_quote = false;
                self.in_pg_escape_string = false;
                self.previous = Some('\'');
                i += 1;
                continue;
            }

            match ch {
                '\'' if !self.in_double_quote && !self.in_backtick && !self.quote_is_escaped() => {
                    self.in_single_quote = true;
                    self.in_pg_escape_string = self.options.supports_pg_escape_strings
                        && self.can_start_pg_escape_string();
                    self.buffer.push(ch);
                }
                '"' if !self.in_single_quote && !self.in_backtick && !self.quote_is_escaped() => {
                    self.in_double_quote = !self.in_double_quote;
                    self.buffer.push(ch);
                }
                '`' if !self.in_single_quote && !self.in_double_quote => {
                    self.in_backtick = !self.in_backtick;
                    self.buffer.push(ch);
                }
                ';' if !self.in_single_quote && !self.in_double_quote && !self.in_backtick => {
                    if self.custom_delimiter.is_some() {
                        self.buffer.push(ch);
                    } else {
                        self.push_current_statement(&mut statements);
                    }
                }
                _ => self.buffer.push(ch),
            }

            // 处理 MySQL `DELIMITER xx` 命令行、MSSQL `GO` 批分隔与自定义分隔符收尾。
            if !self.in_single_quote
                && !self.in_double_quote
                && !self.in_backtick
                && !self.in_bracket_ident
                && self.dollar_quote_tag.is_none()
                && self.oracle_quote_close.is_none()
            {
                if ch == '\n' {
                    let buf_end = self.buffer.len() - 1;
                    let last_line_start = self.buffer[..buf_end].rfind('\n').map_or(0, |p| p + 1);
                    let last_line = self.buffer[last_line_start..buf_end].trim();
                    if let Some(new_delim) = parse_delimiter_command(last_line) {
                        self.custom_delimiter = if new_delim == ";" {
                            None
                        } else {
                            Some(new_delim.to_string())
                        };
                        if last_line_start > 0 {
                            let before = self.buffer[..last_line_start].trim();
                            if has_executable_sql(before, self.options) {
                                statements.push(before.to_string());
                            }
                        }
                        self.buffer.clear();
                        self.previous = None;
                        i += 1;
                        continue;
                    }
                    if self.options.supports_mssql_go && self.try_handle_mssql_go_line(&mut statements) {
                        i += 1;
                        continue;
                    }
                }
                if let Some(delim) = self.custom_delimiter.clone() {
                    if self.buffer.ends_with(delim.as_str()) {
                        self.buffer.truncate(self.buffer.len() - delim.len());
                        self.push_current_statement(&mut statements);
                    }
                }
            }

            self.previous = Some(ch);
            i += 1;
        }

        self.pending_input.extend(chars[i..].iter().copied());
        statements
    }

    pub fn buffered_bytes(&self) -> usize {
        self.buffer.len() + self.pending_input.len()
    }

    /// Finish streaming and return `(statements, had_unclosed_state)`.
    pub fn finish_with_status(mut self) -> (Vec<String>, bool) {
        let pending = std::mem::take(&mut self.pending_input);
        let mut statements = self.process_chunk(&pending, true);
        let unclosed = self.has_unclosed_state();
        if !unclosed {
            let trimmed = self.buffer.trim();
            let last_line = trimmed.rsplit('\n').next().unwrap_or(trimmed).trim();
            if parse_delimiter_command(last_line).is_some()
                || (self.options.supports_mssql_go && parse_mssql_go_command(last_line))
            {
                let before = trimmed.rsplit_once('\n').map(|x| x.0).unwrap_or("").trim();
                if has_executable_sql(before, self.options) {
                    statements.push(before.to_string());
                }
                self.buffer.clear();
            } else if let Some(ref delim) = self.custom_delimiter {
                if self.buffer.ends_with(delim.as_str()) {
                    self.buffer.truncate(self.buffer.len() - delim.len());
                }
            }
        }
        self.push_current_statement(&mut statements);
        (statements, unclosed)
    }

    pub fn finish(self) -> Vec<String> {
        self.finish_with_status().0
    }

    fn try_handle_mssql_go_line(&mut self, statements: &mut Vec<String>) -> bool {
        if !self.buffer.ends_with('\n') {
            return false;
        }
        let buf_end = self.buffer.len() - 1;
        let last_line_start = self.buffer[..buf_end].rfind('\n').map_or(0, |p| p + 1);
        let last_line = self.buffer[last_line_start..buf_end].trim();
        if !parse_mssql_go_command(last_line) {
            return false;
        }
        if last_line_start > 0 {
            let before = self.buffer[..last_line_start].trim();
            if has_executable_sql(before, self.options) {
                statements.push(before.to_string());
            }
        }
        self.buffer.clear();
        self.previous = None;
        true
    }

    fn can_start_oracle_q_quote(&self) -> bool {
        match self.previous {
            None => true,
            Some(prev) if !is_sql_ident_char(prev) => true,
            // Support NCHAR `nq'[...]'` / `NQ'[...]'` where `n` itself is not part of a longer identifier.
            Some('n' | 'N') => {
                let mut rev = self.buffer.chars().rev();
                let _n = rev.next();
                match rev.next() {
                    None => true,
                    Some(before_n) => !is_sql_ident_char(before_n),
                }
            }
            Some(_) => false,
        }
    }

    fn push_current_statement(&mut self, statements: &mut Vec<String>) {
        let statement = self.buffer.trim();
        if has_executable_sql(statement, self.options) {
            statements.push(statement.to_string());
        }
        self.buffer.clear();
        self.previous = None;
    }

    fn can_start_pg_escape_string(&self) -> bool {
        if !matches!(self.previous, Some('e' | 'E')) {
            return false;
        }
        let mut rev = self.buffer.chars().rev();
        let _e = rev.next();
        match rev.next() {
            None => true,
            Some(before_e) => !is_sql_ident_char(before_e),
        }
    }

    fn quote_is_escaped(&self) -> bool {
        let escapes_active = if self.in_single_quote {
            self.options.supports_backslash_escapes || self.in_pg_escape_string
        } else if self.in_double_quote {
            self.options.supports_backslash_escapes
        } else {
            false
        };
        if !escapes_active {
            return false;
        }
        let trailing_backslashes = self.buffer.chars().rev().take_while(|c| *c == '\\').count();
        trailing_backslashes % 2 == 1
    }

    fn on_delimiter_line(&self) -> bool {
        let start = self.buffer.rfind('\n').map_or(0, |p| p + 1);
        let line = self.buffer[start..].trim_start().as_bytes();
        line.len() >= 9 && line[..9].eq_ignore_ascii_case(b"delimiter")
    }
}

/// 按数据库协议族一次性切分整段 SQL（内部复用流式 splitter）。
pub fn split_sql_statements_for_database(sql: &str, db_type: DatabaseType) -> Vec<String> {
    let mut splitter =
        SqlStatementSplitter::with_options(SqlParsingOptions::for_database_type(db_type));
    let mut statements = splitter.push_chunk(sql);
    statements.extend(splitter.finish());
    statements
}

/// 按具体 SQL 方言一次性切分整段 SQL（例如 `SqlDialect::Oracle` / `SqlDialect::Sqlserver`）。
pub fn split_sql_statements_for_dialect(sql: &str, dialect: SqlDialect) -> Vec<String> {
    let mut splitter = SqlStatementSplitter::with_options(SqlParsingOptions::for_dialect(dialect));
    let mut statements = splitter.push_chunk(sql);
    statements.extend(splitter.finish());
    statements
}

/// 片段是否含可执行 SQL（去掉注释/空白后还剩非空内容）。纯注释/空白返回 false。
pub fn has_executable_sql(statement: &str, options: SqlParsingOptions) -> bool {
    let chars = statement.chars().collect::<Vec<_>>();
    let mut in_line_comment = false;
    let mut block_comment_depth = 0usize;
    let mut i = 0;

    while i < chars.len() {
        let ch = chars[i];
        let next = chars.get(i + 1).copied();

        if in_line_comment {
            if ch == '\n' {
                in_line_comment = false;
            }
            i += 1;
            continue;
        }
        if block_comment_depth > 0 {
            if options.supports_nested_block_comments && ch == '/' && next == Some('*') {
                block_comment_depth += 1;
                i += 2;
                continue;
            }
            if ch == '*' && next == Some('/') {
                block_comment_depth -= 1;
                i += 2;
                continue;
            }
            i += 1;
            continue;
        }
        if ch == '-' && next == Some('-') {
            in_line_comment = true;
            i += 2;
            continue;
        }
        if options.supports_hash_line_comments && ch == '#' {
            in_line_comment = true;
            i += 1;
            continue;
        }
        if ch == '/' && next == Some('*') {
            block_comment_depth = 1;
            i += 2;
            continue;
        }
        if !ch.is_whitespace() {
            return true;
        }
        i += 1;
    }
    false
}

fn is_sql_ident_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || ch == '_' || ch == '$'
}

fn oracle_closing_delim(open: char) -> char {
    match open {
        '[' => ']',
        '(' => ')',
        '{' => '}',
        '<' => '>',
        other => other,
    }
}

fn starts_with_chars(chars: &[char], start: usize, needle: &[char]) -> bool {
    start + needle.len() <= chars.len() && chars[start..start + needle.len()] == *needle
}

fn dollar_quote_tag_at(chars: &[char], start: usize) -> Option<String> {
    if chars.get(start) != Some(&'$') {
        return None;
    }
    match chars.get(start + 1) {
        Some('$') => return Some("$$".to_string()),
        Some(ch) if ch.is_ascii_alphabetic() || *ch == '_' => {}
        _ => return None,
    }
    let mut end = start + 2;
    while let Some(ch) = chars.get(end) {
        if *ch == '$' {
            return Some(chars[start..=end].iter().collect());
        }
        if !ch.is_ascii_alphanumeric() && *ch != '_' {
            return None;
        }
        end += 1;
    }
    None
}

fn parse_delimiter_command(line: &str) -> Option<&str> {
    let bytes = line.as_bytes();
    let rest = if bytes.len() > 10
        && (bytes[..10].eq_ignore_ascii_case(b"delimiter ")
            || bytes[..10].eq_ignore_ascii_case(b"delimiter\t"))
    {
        Some(&line[10..])
    } else {
        None
    };
    rest.map(|r| r.trim()).filter(|r| !r.is_empty())
}

/// 识别 T-SQL 独立批分隔行 `GO`（支持大小写、可选重复次数 `GO 2` 与尾部 `-- comment`）。
fn parse_mssql_go_command(line: &str) -> bool {
    let without_comment = line.split("--").next().unwrap_or("").trim();
    if without_comment.eq_ignore_ascii_case("go") {
        return true;
    }
    let bytes = without_comment.as_bytes();
    if bytes.len() > 2 && bytes[..2].eq_ignore_ascii_case(b"go") && bytes[2].is_ascii_whitespace() {
        let rest = without_comment[2..].trim();
        return !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit());
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn push_in_byte_chunks(sql: &str, chunk_bytes: usize, options: SqlParsingOptions) -> Vec<String> {
        let mut splitter = SqlStatementSplitter::with_options(options);
        let mut out = Vec::new();
        let mut pos = 0;
        while pos < sql.len() {
            let mut end = (pos + chunk_bytes).min(sql.len());
            while end < sql.len() && !sql.is_char_boundary(end) {
                end += 1;
            }
            out.extend(splitter.push_chunk(&sql[pos..end]));
            pos = end;
        }
        out.extend(splitter.finish());
        out
    }

    #[test]
    fn postgres_dollar_tag_preserves_inner_semicolons_across_16b_chunks() {
        let sql = "DO $body$ BEGIN PERFORM 'a;b'; RAISE NOTICE 'ok'; END $body$; SELECT 42;";
        let opts = SqlParsingOptions::for_database_type(DatabaseType::Postgres);
        let whole = split_sql_statements_for_database(sql, DatabaseType::Postgres);
        assert_eq!(whole.len(), 2);
        assert_eq!(push_in_byte_chunks(sql, 16, opts), whole);
        assert_eq!(push_in_byte_chunks(sql, 1, opts), whole);
    }

    #[test]
    fn mysql_delimiter_splits_procedures_across_16b_chunks() {
        let sql = "DELIMITER //\nCREATE PROCEDURE p() BEGIN SELECT 'a;b'; SELECT 2; END//\nDELIMITER ;\nSELECT 3;";
        let opts = SqlParsingOptions::for_database_type(DatabaseType::Mysql);
        let whole = split_sql_statements_for_database(sql, DatabaseType::Mysql);
        assert_eq!(whole.len(), 2);
        assert!(whole[0].contains("SELECT 'a;b'; SELECT 2; END"));
        assert_eq!(whole[1], "SELECT 3");
        assert_eq!(push_in_byte_chunks(sql, 16, opts), whole);
        assert_eq!(push_in_byte_chunks(sql, 1, opts), whole);
    }

    #[test]
    fn oracle_q_quote_survives_16b_and_1b_chunk_boundaries() {
        // Place `q'[...]'` opener and `]'` closer right across 16-byte boundaries.
        let sql = "SELECT 123456, q'[a;b; 'nested'; c]' FROM dual; SELECT NQ'{x;y}' FROM dual; SELECT Q'!p;q!' FROM dual;";
        let opts = SqlParsingOptions::for_dialect(SqlDialect::Oracle);
        let whole = split_sql_statements_for_dialect(sql, SqlDialect::Oracle);
        assert_eq!(
            whole,
            vec![
                "SELECT 123456, q'[a;b; 'nested'; c]' FROM dual",
                "SELECT NQ'{x;y}' FROM dual",
                "SELECT Q'!p;q!' FROM dual",
            ]
        );
        // Test every small chunk size from 1..=20 including 16B explicitly.
        for chunk_size in [1, 2, 3, 7, 15, 16, 17] {
            assert_eq!(
                push_in_byte_chunks(sql, chunk_size, opts),
                whole,
                "failed at chunk_size={chunk_size}"
            );
        }
        // Also verify DatabaseType::Jdbc enables Oracle q-quote splitting out of the box.
        assert_eq!(
            split_sql_statements_for_database(sql, DatabaseType::Jdbc),
            whole
        );
    }

    #[test]
    fn oracle_identifier_ending_with_q_before_quote_is_not_misread_as_q_quote() {
        // `eq'a;b'` has identifier char `e` before `q`, so it's NOT an Oracle q-quote.
        let sql = "SELECT eq FROM t WHERE x = 'a;b'; SELECT 2;";
        let out = split_sql_statements_for_dialect(sql, SqlDialect::Oracle);
        assert_eq!(out, vec!["SELECT eq FROM t WHERE x = 'a;b'", "SELECT 2"]);
    }

    #[test]
    fn mssql_go_splits_batches_without_breaking_strings_or_comments() {
        let sql = "CREATE VIEW v AS SELECT 'keep\nGO\nin string' AS txt\nGO\nSELECT [a;b] FROM v -- trailing\n  go -- batch end\n/* comment\nGO\n*/\nSELECT 2\nGO";
        let opts = SqlParsingOptions::for_database_type(DatabaseType::Sqlserver);
        let whole = split_sql_statements_for_database(sql, DatabaseType::Sqlserver);
        assert_eq!(
            whole,
            vec![
                "CREATE VIEW v AS SELECT 'keep\nGO\nin string' AS txt",
                "SELECT [a;b] FROM v -- trailing",
                "/* comment\nGO\n*/\nSELECT 2",
            ]
        );
        for chunk_size in [1, 4, 16] {
            assert_eq!(
                push_in_byte_chunks(sql, chunk_size, opts),
                whole,
                "failed at chunk_size={chunk_size}"
            );
        }
    }

    #[test]
    fn mssql_go_is_not_treated_as_separator_on_postgres() {
        let sql = "SELECT 1\nGO\nSELECT 2;";
        let out = split_sql_statements_for_database(sql, DatabaseType::Postgres);
        assert_eq!(out, vec!["SELECT 1\nGO\nSELECT 2"]);
    }

    #[test]
    fn slash_star_slash_does_not_prematurely_close_block_comment() {
        let sql = "SELECT /*/ ; still comment */ 1;";
        for db in [DatabaseType::Postgres, DatabaseType::Mysql, DatabaseType::Sqlite, DatabaseType::Sqlserver] {
            let opts = SqlParsingOptions::for_database_type(db);
            let whole = split_sql_statements_for_database(sql, db);
            assert_eq!(whole, vec!["SELECT /*/ ; still comment */ 1"], "db={db:?}");
            for chunk_size in [1, 2, 4, 16] {
                assert_eq!(
                    push_in_byte_chunks(sql, chunk_size, opts),
                    whole,
                    "db={db:?} chunk_size={chunk_size}"
                );
            }
        }
        assert!(!has_executable_sql("/*/ ; still comment */", SqlParsingOptions::for_database_type(DatabaseType::Sqlite)));
    }

    #[test]
    fn postgres_nested_block_comments_and_escape_strings_vs_mysql_flat_comments() {
        // Postgres supports nested block comments
        let pg_nested = "/* a /* b */ ; c */ SELECT 1;";
        let pg_opts = SqlParsingOptions::for_database_type(DatabaseType::Postgres);
        let pg_whole = split_sql_statements_for_database(pg_nested, DatabaseType::Postgres);
        assert_eq!(pg_whole, vec!["/* a /* b */ ; c */ SELECT 1"]);
        for chunk_size in [1, 2, 5, 16] {
            assert_eq!(push_in_byte_chunks(pg_nested, chunk_size, pg_opts), pg_whole);
        }

        // Postgres E'...' escape strings preserve escaped quotes and inner semicolons
        let pg_esc = "SELECT E'a\\';b';";
        let pg_esc_whole = split_sql_statements_for_database(pg_esc, DatabaseType::Postgres);
        assert_eq!(pg_esc_whole, vec!["SELECT E'a\\';b'"]);
        for chunk_size in [1, 2, 4, 16] {
            assert_eq!(push_in_byte_chunks(pg_esc, chunk_size, pg_opts), pg_esc_whole);
        }

        // Doubled quote inside E'...' keeps escape mode active
        let pg_esc_doubled = "SELECT E'it''s\\';still';";
        assert_eq!(
            split_sql_statements_for_database(pg_esc_doubled, DatabaseType::Postgres),
            vec!["SELECT E'it''s\\';still'"]
        );

        // MySQL block comments do NOT nest: `/* /* */` closes at the first `*/`
        let mysql_flat = "/* /* */ SELECT 1; SELECT 2;";
        let mysql_opts = SqlParsingOptions::for_database_type(DatabaseType::Mysql);
        let mut s = SqlStatementSplitter::with_options(mysql_opts);
        let mut stmts = s.push_chunk(mysql_flat);
        let (tail, unclosed) = s.finish_with_status();
        stmts.extend(tail);
        assert!(!unclosed, "MySQL flat block comment must be closed");
        assert_eq!(stmts, vec!["/* /* */ SELECT 1", "SELECT 2"]);
    }
}
