use serde::{Deserialize, Serialize};
use serde_json::Value;

/// 查询结果列（区别于前端 schema 浏览的 TableCol）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ColumnInfo {
    pub name: String,
    #[serde(rename = "type")]
    pub type_name: String,
    #[serde(default)]
    pub pk: bool,
}

/// Out-of-band handle describing an externalized large cell (> 64 KiB) at a UI RPC exit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LargeValueRef {
    pub handle_id: String,
    pub byte_length: u64,
    pub mime_hint: String,
    pub is_binary: bool,
}

/// Page-local coordinate + `LargeValueRef` metadata for a truncated cell in `QueryResult`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LargeValueCell {
    pub row: usize,
    pub column: usize,
    #[serde(flatten)]
    pub value_ref: LargeValueRef,
}

/// A single result set returned by a multi-result-set query or stored procedure call (`WU-07`).
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
pub struct ResultSetPage {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    pub columns: Vec<ColumnInfo>,
    pub rows: Vec<Vec<Value>>,
    #[serde(default)]
    pub binary_cells: Vec<[usize; 2]>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub large_values: Vec<LargeValueCell>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rows_affected: Option<u64>,
    #[serde(default)]
    pub truncated: bool,
}

/// Server-emitted informational or warning message (PG NOTICE, MSSQL PRINT, MySQL WARNINGS, etc.).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
pub struct ServerMessage {
    /// "info" | "notice" | "warning" | "error"
    pub severity: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timestamp_ms: Option<u64>,
}

/// Execution phase timing breakdown in milliseconds (`WU-07`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
pub struct QueryTiming {
    pub total_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connect_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parse_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execute_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fetch_ms: Option<u64>,
}

/// 1-based line & column plus 0-based character offset for locating server-reported SQL errors.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
pub struct ErrorPosition {
    pub line: u32,
    pub column: u32,
    pub offset: usize,
}

/// 通用查询结果：行=与 columns 对齐的有序值数组。
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
pub struct QueryResult {
    pub columns: Vec<ColumnInfo>,
    pub rows: Vec<Vec<Value>>,
    /// Actual binary storage, not inferred from display text; coordinates are page-local.
    /// Out-of-band metadata cannot collide with genuine JSON objects or hex-looking text.
    pub binary_cells: Vec<[usize; 2]>,
    /// Externalized large values (> 64 KiB) populated ONLY at UI display RPC exits.
    /// Raw Driver queries / exports / transfers / MCP leave this empty with full values intact.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub large_values: Vec<LargeValueCell>,
    pub rows_affected: Option<u64>,
    pub truncated: bool,
    /// Additional/all result sets when a single statement or stored procedure yields multiple sets.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result_sets: Option<Vec<ResultSetPage>>,
    /// Server-side messages (PostgreSQL NOTICE, SQL Server PRINT/INFO, MySQL SHOW WARNINGS, etc.).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub messages: Vec<ServerMessage>,
    /// Execution phase timing breakdown (connect / parse / execute / fetch).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timing: Option<QueryTiming>,
    /// Optional 1-based line/column + 0-based char offset for error location in SQL.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_position: Option<ErrorPosition>,
}

const JS_MAX_SAFE_INTEGER: i64 = 9_007_199_254_740_991;

/// 超出 JS 安全整数范围的 i64 转成字符串，避免前端精度丢失（照搬 dbx db/mod.rs）。
pub fn safe_i64_to_json(v: i64) -> Value {
    if (-JS_MAX_SAFE_INTEGER..=JS_MAX_SAFE_INTEGER).contains(&v) {
        Value::Number(v.into())
    } else {
        Value::String(v.to_string())
    }
}

/// 二进制 → "0x..." 十六进制字符串。
pub fn binary_to_json(bytes: &[u8]) -> Value {
    let mut s = String::with_capacity(2 + bytes.len() * 2);
    s.push_str("0x");
    for b in bytes {
        s.push_str(&format!("{:02x}", b));
    }
    Value::String(s)
}

/// Format a raw 128-bit decimal without going through f64 or rust_decimal's
/// 96-bit mantissa. Shared by database decoders with DECIMAL(38, scale).
pub fn decimal_i128_to_string(value: i128, scale: i8) -> String {
    if scale == 0 { return value.to_string(); }
    if scale < 0 { return format!("{}{}", value, "0".repeat((-i16::from(scale)) as usize)); }
    let digits = value.unsigned_abs().to_string();
    let scale = scale as usize;
    let sign = if value < 0 { "-" } else { "" };
    if digits.len() > scale {
        let (whole, fraction) = digits.split_at(digits.len() - scale);
        format!("{sign}{whole}.{fraction}")
    } else { format!("{sign}0.{digits:0>scale$}") }
}

/// Convert a 1-based character offset (such as PostgreSQL `DbError::position()`)
/// into a 1-based `(line, column)` and 0-based UTF-16/char offset.
pub fn offset_to_error_position(sql: &str, one_based_char_pos: usize) -> ErrorPosition {
    let target = one_based_char_pos.saturating_sub(1);
    let mut line: u32 = 1;
    let mut col: u32 = 1;
    let mut offset: usize = 0;
    for ch in sql.chars() {
        if offset >= target {
            break;
        }
        if ch == '\n' {
            line += 1;
            col = 1;
        } else {
            col += 1;
        }
        offset += 1;
    }
    ErrorPosition { line, column: col, offset }
}

/// Convert 1-based `(line, column)` into an `ErrorPosition` with 0-based char offset.
pub fn line_col_to_error_position(sql: &str, line: u32, column: u32) -> ErrorPosition {
    let target_line = line.max(1);
    let target_col = column.max(1);
    let mut cur_line: u32 = 1;
    let mut cur_col: u32 = 1;
    let mut offset: usize = 0;
    for ch in sql.chars() {
        if cur_line == target_line && cur_col >= target_col {
            break;
        }
        if cur_line > target_line {
            break;
        }
        if ch == '\n' {
            if cur_line == target_line {
                break;
            }
            cur_line += 1;
            cur_col = 1;
        } else {
            cur_col += 1;
        }
        offset += 1;
    }
    ErrorPosition {
        line: target_line,
        column: target_col,
        offset,
    }
}

/// Best-effort extraction of an `ErrorPosition` from an engine error message string.
pub fn parse_error_position(sql: &str, error_msg: &str) -> Option<ErrorPosition> {
    // 1. Explicit "line L, col(umn) C" (e.g. our PG formatter or JDBC/DuckDB)
    let lower = error_msg.to_ascii_lowercase();
    if let Some(pos) = extract_line_col(&lower) {
        return Some(line_col_to_error_position(sql, pos.0, pos.1));
    }
    // 2. Explicit "position N" (PG/Oracle style)
    if let Some(idx) = lower.find("position ") {
        let rest = &lower[idx + "position ".len()..];
        let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
        if let Ok(p) = digits.parse::<usize>() {
            if p > 0 {
                return Some(offset_to_error_position(sql, p));
            }
        }
    }
    // 3. "at line N" / "line N" (MySQL / MSSQL / DuckDB)
    for marker in ["at line ", "line "] {
        if let Some(idx) = lower.find(marker) {
            let rest = &lower[idx + marker.len()..];
            let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
            if let Ok(line_no) = digits.parse::<u32>() {
                if line_no > 0 {
                    return Some(line_col_to_error_position(sql, line_no, 1));
                }
            }
        }
    }
    // 4. SQLite: `near "token": syntax error`
    if let Some(idx) = error_msg.find("near \"") {
        let rest = &error_msg[idx + 6..];
        if let Some(end) = rest.find('"') {
            let token = &rest[..end];
            if !token.is_empty() {
                if let Some(byte_pos) = sql.find(token) {
                    let char_pos = sql[..byte_pos].chars().count() + 1;
                    return Some(offset_to_error_position(sql, char_pos));
                }
            }
        }
    }
    None
}

fn extract_line_col(lower: &str) -> Option<(u32, u32)> {
    let idx = lower.find("line ")?;
    let after_line = &lower[idx + 5..];
    let line_digits: String = after_line.chars().take_while(|c| c.is_ascii_digit()).collect();
    let line_no = line_digits.parse::<u32>().ok()?;
    if line_no == 0 {
        return None;
    }
    let rem = &after_line[line_digits.len()..];
    for sep in [", col ", ", column ", " col ", " column ", ":"] {
        if let Some(rest) = rem.strip_prefix(sep) {
            let col_digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
            if let Ok(col_no) = col_digits.parse::<u32>() {
                if col_no > 0 {
                    return Some((line_no, col_no));
                }
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn large_i64_becomes_string() {
        assert_eq!(safe_i64_to_json(42), Value::Number(42.into()));
        assert_eq!(safe_i64_to_json(i64::MAX), Value::String(i64::MAX.to_string()));
    }

    #[test]
    fn binary_is_hex() {
        assert_eq!(binary_to_json(&[0xde, 0xad]), Value::String("0xdead".into()));
    }

    #[test]
    fn query_result_backward_compatible_deserialization() {
        // Legacy JSON emitted before WU-07 omits resultSets, messages, timing, errorPosition.
        let legacy = json!({
            "columns": [{ "name": "id", "type": "bigint", "pk": true }],
            "rows": [[1]],
            "binaryCells": [],
            "rowsAffected": null,
            "truncated": false
        });
        let parsed: QueryResult = serde_json::from_value(legacy).expect("legacy QueryResult must deserialize");
        assert_eq!(parsed.columns.len(), 1);
        assert_eq!(parsed.rows, vec![vec![json!(1)]]);
        assert!(parsed.result_sets.is_none());
        assert!(parsed.messages.is_empty());
        assert!(parsed.timing.is_none());
        assert!(parsed.error_position.is_none());

        // Serializing empty defaults omits optional WU-07 fields cleanly
        let out = serde_json::to_value(&parsed).unwrap();
        assert!(out.get("resultSets").is_none());
        assert!(out.get("messages").is_none());
        assert!(out.get("timing").is_none());
        assert!(out.get("errorPosition").is_none());
    }

    #[test]
    fn query_result_extended_fields_roundtrip_camel_case() {
        let qr = QueryResult {
            columns: vec![ColumnInfo { name: "id".into(), type_name: "int".into(), pk: true }],
            rows: vec![vec![json!(1)]],
            result_sets: Some(vec![
                ResultSetPage {
                    label: Some("Result 1".into()),
                    columns: vec![ColumnInfo { name: "id".into(), type_name: "int".into(), pk: true }],
                    rows: vec![vec![json!(1)]],
                    ..Default::default()
                },
                ResultSetPage {
                    label: Some("Result 2".into()),
                    columns: vec![ColumnInfo { name: "cnt".into(), type_name: "bigint".into(), pk: false }],
                    rows: vec![vec![json!(42)]],
                    ..Default::default()
                },
            ]),
            messages: vec![ServerMessage {
                severity: "notice".into(),
                message: "SET search_path TO public".into(),
                code: Some("00000".into()),
                timestamp_ms: Some(1700000000000),
            }],
            timing: Some(QueryTiming {
                total_ms: 36,
                connect_ms: Some(4),
                parse_ms: Some(2),
                execute_ms: Some(24),
                fetch_ms: Some(6),
            }),
            error_position: Some(ErrorPosition {
                line: 2,
                column: 14,
                offset: 31,
            }),
            ..Default::default()
        };

        let val = serde_json::to_value(&qr).unwrap();
        assert_eq!(val["resultSets"][1]["rows"][0][0], json!(42));
        assert_eq!(val["messages"][0]["severity"], json!("notice"));
        assert_eq!(val["timing"]["totalMs"], json!(36));
        assert_eq!(val["timing"]["executeMs"], json!(24));
        assert_eq!(val["errorPosition"]["line"], json!(2));
        assert_eq!(val["errorPosition"]["column"], json!(14));
        assert_eq!(val["errorPosition"]["offset"], json!(31));

        let roundtrip: QueryResult = serde_json::from_value(val).unwrap();
        assert_eq!(roundtrip.result_sets.unwrap().len(), 2);
        assert_eq!(roundtrip.messages.len(), 1);
        assert_eq!(roundtrip.timing.unwrap().fetch_ms, Some(6));
        assert_eq!(roundtrip.error_position.unwrap().offset, 31);
    }

    #[test]
    fn computes_and_parses_error_positions() {
        let sql = "SELECT id\nFROM orders\nWHERE ammount > 0;";
        // Line 3, col 7 -> 'a' in ammount (10 + 12 + 6 = 28 -> 1-based pos 29)
        let pos = offset_to_error_position(sql, 29);
        assert_eq!(pos, ErrorPosition { line: 3, column: 7, offset: 28 });

        assert_eq!(
            parse_error_position(sql, "column \"ammount\" does not exist (line 3, col 7)"),
            Some(ErrorPosition { line: 3, column: 7, offset: 28 })
        );
        assert_eq!(
            parse_error_position(sql, "You have an error in your SQL syntax near 'ammount' at line 3"),
            Some(ErrorPosition { line: 3, column: 1, offset: 22 })
        );
        assert_eq!(
            parse_error_position(sql, "near \"ammount\": syntax error"),
            Some(ErrorPosition { line: 3, column: 7, offset: 28 })
        );
    }
}
