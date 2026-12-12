//! 表数据导入纯函数（文件 → 解析 → 列映射 → 批量 INSERT 语句）。
//!
//! 对齐 dbx crates/dbx-core/src/table_import.rs 的解析 + 列映射 + 语句生成语义,但
//! 复用 Catio 既有方言助手 `dialect::{quote_ident, qualified_table}` 与 `dml::value_to_sql`,
//! 与 export.rs 的 `build_insert_statements` 保持一致的标识符引用 + 字面量转义。
//!
//! 真实文件读取 / 执行由 commands.rs 接线（参考 export_file / db_export_database）。
//! 解析覆盖 CSV/TSV/JSON 与 Excel（.xlsx/.xlsm/.xls，经 calamine 走 bytes 路径）。

use std::collections::HashSet;
use std::io::Cursor;

use calamine::{open_workbook_auto_from_rs, Data, Reader};

use crate::db::DatabaseType;
use crate::db::dialect::{quote_ident, qualified_table};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// 预览默认行数上限（与 dbx DEFAULT_PREVIEW_LIMIT 一致）。
pub const DEFAULT_PREVIEW_LIMIT: usize = 50;
/// 流式解码单块大小（64 KiB），通过 encoding_rs::Decoder 状态机正确跨越块边界。
pub const STREAM_DECODE_CHUNK_BYTES: usize = 64 * 1024;
/// 自动推断新建表列类型时扫描的前 N 行样本。
pub const TYPE_INFERENCE_SAMPLE_ROWS: usize = 100;
/// `continue_on_error` 模式下最多收集的错误行明细条数（超出截断并置 error_rows_truncated=true）。
pub const MAX_IMPORT_ERROR_ROWS: usize = 1000;
/// 导入时单条多值 INSERT 的默认行数（与 dbx DEFAULT_BATCH_SIZE 一致）。
pub const DEFAULT_BATCH_SIZE: usize = 500;
/// 导入文件大小上限（200 MiB）。CSV/TSV 走流式逐行解析，JSON 需整体反序列化为
/// serde_json::Value（无法逐 item 流式），二者都会把整文件读入内存,因此在读盘前
/// 用此上限拦截过大的文件,避免「原始字节 + 展开后的行」同时驻留堆造成 OOM。
pub const MAX_IMPORT_BYTES: usize = 200 * 1024 * 1024;

/// 在读盘前校验文件大小,超过 MAX_IMPORT_BYTES 直接报错（防 OOM）。
pub fn check_import_size(len: usize) -> Result<(), String> {
    if len > MAX_IMPORT_BYTES {
        let cap_mb = MAX_IMPORT_BYTES / (1024 * 1024);
        let got_mb = len / (1024 * 1024);
        Err(format!(
            "导入文件过大（{got_mb} MB），超过上限 {cap_mb} MB；请拆分文件或先分批导入"
        ))
    } else {
        Ok(())
    }
}

/// 该引擎在 truncate 模式下能否用事务保证「清表 + 全部 INSERT」原子化。
/// 复用 capabilities 的 transactions 判定,避免与能力表脱节。
pub fn import_supports_transaction(db: DatabaseType) -> bool {
    crate::db::capabilities::capabilities_for(db).transactions
}

/// 该引擎的事务控制关键字 (BEGIN, COMMIT, ROLLBACK)。SQLServer 用 `BEGIN TRANSACTION`。
/// 仅对 import_supports_transaction == true 的引擎有意义。
pub fn transaction_keywords(db: DatabaseType) -> (&'static str, &'static str, &'static str) {
    match db {
        DatabaseType::Sqlserver => ("BEGIN TRANSACTION", "COMMIT", "ROLLBACK"),
        _ => ("BEGIN", "COMMIT", "ROLLBACK"),
    }
}

/// truncate 模式下,若引擎不支持事务则返回一条「清表后逐批 INSERT 无法回滚」的告警,
/// 供 commands 层在执行前提示用户;支持事务的引擎返回 None（会被事务包裹,无此风险）。
pub fn truncate_no_rollback_warning(db: DatabaseType) -> Option<String> {
    if import_supports_transaction(db) {
        None
    } else {
        Some(format!(
            "{db:?} 不支持事务：truncate 模式会先清空目标表再逐批 INSERT,若中途失败将无法回滚"
        ))
    }
}

/// 解析后的导入文件：列名 + 行（受 preview_limit 截断）+ 文件总行数。
#[derive(Debug, Clone, PartialEq)]
pub struct ParsedImportFile {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Value>>,
    pub total_rows: usize,
    pub binary_cells: Option<Vec<[usize; 2]>>,
}

/// 解析结果附加工作簿元数据（用于多 Sheet Excel 预览，保持 `ParsedImportFile` 向后兼容）。
#[derive(Debug, Clone, PartialEq)]
pub struct ParsedImportDetailed {
    pub file: ParsedImportFile,
    pub sheet_names: Option<Vec<String>>,
    pub active_sheet: Option<String>,
}

/// 一批 INSERT 语句及其覆盖的行数。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportSqlBatch {
    pub sql: String,
    pub row_count: usize,
}

/// 源列 → 目标列的映射（目标为空字符串表示跳过该列，不写入）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportColumnMapping {
    pub source_column: String,
    pub target_column: String,
}

/// 导入文件类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImportFileKind {
    Csv,
    Tsv,
    Json,
    Xlsx,
}

impl ImportFileKind {
    pub fn label(self) -> &'static str {
        match self {
            ImportFileKind::Csv => "csv",
            ImportFileKind::Tsv => "tsv",
            ImportFileKind::Json => "json",
            ImportFileKind::Xlsx => "xlsx",
        }
    }
}

/// 按扩展名识别文件类型。.xlsx/.xlsm/.xls 走 calamine 解析（open_workbook_auto_from_rs
/// 自动探测格式,xls/xlsx 共用一条路径）。
pub fn import_file_kind(path: &str) -> Result<ImportFileKind, String> {
    let lower = path.to_lowercase();
    if lower.ends_with(".csv") {
        Ok(ImportFileKind::Csv)
    } else if lower.ends_with(".tsv") {
        Ok(ImportFileKind::Tsv)
    } else if lower.ends_with(".json") {
        Ok(ImportFileKind::Json)
    } else if lower.ends_with(".xlsx") || lower.ends_with(".xlsm") || lower.ends_with(".xls") {
        Ok(ImportFileKind::Xlsx)
    } else {
        Err("不支持的导入文件类型".to_string())
    }
}

/// 空表头回落为 column_N（1 起），保留其余表头原样（去首尾空白）。
pub fn normalize_header(value: &str, index: usize) -> String {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        format!("column_{}", index + 1)
    } else {
        trimmed.to_string()
    }
}

/// 单个 CSV 单元格 → JSON 值：空串视为 NULL，其余按字符串原样保留（类型转换在
/// 生成 INSERT 时由 value_to_sql 处理，导入只忠实搬运文本）。
pub fn csv_value(value: &str) -> Value {
    if value.is_empty() {
        Value::Null
    } else {
        Value::String(value.to_string())
    }
}

/// 解析带分隔符的文本（CSV/TSV 共用）。flexible 容忍行列数不齐。
pub fn parse_delimited_bytes(bytes: &[u8], delimiter: u8, preview_limit: usize) -> Result<ParsedImportFile, String> {
    let mut reader = csv::ReaderBuilder::new().delimiter(delimiter).flexible(true).from_reader(bytes);
    let columns = reader
        .headers()
        .map_err(|e| e.to_string())?
        .iter()
        .enumerate()
        .map(|(index, header)| normalize_header(header, index))
        .collect::<Vec<_>>();
    if columns.is_empty() {
        return Err("导入文件没有列".to_string());
    }

    let mut rows = Vec::new();
    let mut total_rows = 0;
    for record in reader.records() {
        let record = record.map_err(|e| e.to_string())?;
        total_rows += 1;
        if rows.len() >= preview_limit {
            continue;
        }
        let mut row = Vec::with_capacity(columns.len());
        for index in 0..columns.len() {
            row.push(record.get(index).map(csv_value).unwrap_or(Value::Null));
        }
        rows.push(row);
    }

    Ok(ParsedImportFile {
        binary_cells: None,
        columns,
        rows,
        total_rows,
    })
}

pub fn parse_csv_bytes(bytes: &[u8], preview_limit: usize) -> Result<ParsedImportFile, String> {
    parse_delimited_bytes(bytes, b',', preview_limit)
}

/// 解析 JSON：对象数组（按并集取列）或二维数组（列名 column_N）。单个对象视为单行。
pub fn parse_json_bytes(bytes: &[u8], preview_limit: usize) -> Result<ParsedImportFile, String> {
    let value: Value = serde_json::from_slice(bytes).map_err(|e| e.to_string())?;
    if value.get("format").and_then(Value::as_str) == Some("catio-table-v1") {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct TypedFile { columns: Vec<String>, rows: Vec<Vec<Value>>, binary_cells: Vec<[usize;2]> }
        let mut data: TypedFile = serde_json::from_value(value).map_err(|e|format!("Invalid Catio typed JSON: {e}"))?;
        let names: std::collections::HashSet<_> = data.columns.iter().collect();
        if data.columns.is_empty() || names.len()!=data.columns.len() || data.columns.iter().any(|n|n.is_empty()) || data.rows.iter().any(|r|r.len()!=data.columns.len()) {
            return Err("Invalid typed JSON column names or row width".into());
        }
        let mut seen=std::collections::HashSet::new();
        for [r,c] in &data.binary_cells {
            if *r>=data.rows.len() || *c>=data.columns.len() || !seen.insert([*r,*c]) { return Err("Invalid typed JSON binary coordinates".into()); }
            if !data.rows[*r][*c].is_null() { crate::db::typed_value::binary_hex(&data.rows[*r][*c]).map_err(|e|e.to_string())?; }
        }
        let total_rows=data.rows.len();
        data.rows.truncate(preview_limit);
        data.binary_cells.retain(|[r,_]|*r<data.rows.len());
        return Ok(ParsedImportFile { columns:data.columns,rows:data.rows,total_rows,binary_cells:Some(data.binary_cells) });
    }
    let items = match value {
        Value::Array(items) => items,
        Value::Object(_) => vec![value],
        _ => return Err("JSON 导入必须是对象或数组".to_string()),
    };
    if items.is_empty() {
        return Err("导入文件没有数据行".to_string());
    }

    if items.iter().all(|item| item.is_object()) {
        let mut columns = Vec::new();
        for item in &items {
            if let Some(obj) = item.as_object() {
                for key in obj.keys() {
                    if !columns.contains(key) {
                        columns.push(key.clone());
                    }
                }
            }
        }
        if columns.is_empty() {
            return Err("导入文件没有列".to_string());
        }
        let rows = items
            .iter()
            .take(preview_limit)
            .map(|item| {
                let obj = item.as_object().expect("checked object JSON row");
                columns.iter().map(|column| obj.get(column).cloned().unwrap_or(Value::Null)).collect::<Vec<_>>()
            })
            .collect::<Vec<_>>();
        return Ok(ParsedImportFile { binary_cells: None, columns, rows, total_rows: items.len() });
    }

    if items.iter().all(|item| item.is_array()) {
        let max_cols = items.iter().filter_map(|item| item.as_array().map(|row| row.len())).max().unwrap_or(0);
        if max_cols == 0 {
            return Err("导入文件没有列".to_string());
        }
        let columns = (0..max_cols).map(|index| format!("column_{}", index + 1)).collect::<Vec<_>>();
        let rows = items
            .iter()
            .take(preview_limit)
            .map(|item| {
                let arr = item.as_array().expect("checked array JSON row");
                (0..max_cols).map(|index| arr.get(index).cloned().unwrap_or(Value::Null)).collect::<Vec<_>>()
            })
            .collect::<Vec<_>>();
        return Ok(ParsedImportFile { binary_cells: None, columns, rows, total_rows: items.len() });
    }

    Err("JSON 行必须全为对象或全为数组".to_string())
}

/// Excel 单元格 → JSON 值：空单元格视为 NULL；字符串复用 csv_value（空串亦为 NULL）;
/// 数字/布尔保留为对应 JSON 类型；日期/时长按字符串忠实搬运（类型转换交给下游
/// value_to_sql，与 CSV/JSON 路径一致）。
pub fn xlsx_cell_value(cell: &Data) -> Value {
    match cell {
        Data::Empty => Value::Null,
        Data::String(s) => csv_value(s),
        Data::Float(n) => serde_json::Number::from_f64(*n).map(Value::Number).unwrap_or(Value::Null),
        Data::Int(n) => Value::Number((*n).into()),
        Data::Bool(v) => Value::Bool(*v),
        Data::DateTime(v) => Value::String(v.to_string()),
        Data::DateTimeIso(v) => Value::String(v.clone()),
        Data::DurationIso(v) => Value::String(v.clone()),
        Data::Error(v) => Value::String(v.to_string()),
    }
}

/// Excel 表头单元格 → 文本标签（供 normalize_header 处理空表头回落）。
pub fn xlsx_cell_label(cell: &Data) -> String {
    match cell {
        Data::Empty => String::new(),
        Data::String(s) => s.clone(),
        Data::Float(n) => n.to_string(),
        Data::Int(n) => n.to_string(),
        Data::Bool(v) => v.to_string(),
        Data::DateTime(v) => v.to_string(),
        Data::DateTimeIso(v) => v.clone(),
        Data::DurationIso(v) => v.clone(),
        Data::Error(v) => v.to_string(),
    }
}

/// 解析 Excel 字节（.xlsx/.xlsm/.xls）：默认取首个工作表,首行为表头,其余为数据行。
/// 用 Cursor 包裹字节走 open_workbook_auto_from_rs（自动探测格式,无需落盘）,与
/// CSV/JSON 的 bytes 解析风格一致。列映射 + 批量 INSERT 由下游共用路径处理。
pub fn parse_xlsx_bytes(bytes: &[u8], preview_limit: usize) -> Result<ParsedImportFile, String> {
    parse_xlsx_bytes_with_options(bytes, preview_limit, None)
}

/// 解析 Excel 字节并支持多工作表选择与起止行范围控制，返回包含工作表清单的完整结果。
pub fn parse_xlsx_bytes_detailed(
    bytes: &[u8],
    preview_limit: usize,
    options: Option<&ImportParseOptions>,
) -> Result<ParsedImportDetailed, String> {
    let cursor = Cursor::new(bytes);
    let mut workbook = open_workbook_auto_from_rs(cursor).map_err(|e| e.to_string())?;
    let sheet_names = workbook.sheet_names().to_vec();
    if sheet_names.is_empty() {
        return Err("工作簿没有工作表".to_string());
    }
    let sheet_name = match options
        .and_then(|o| o.sheet_name.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(requested) => {
            if !sheet_names.iter().any(|s| s == requested) {
                return Err(format!("工作表不存在: {requested}"));
            }
            requested.to_string()
        }
        None => sheet_names[0].clone(),
    };
    let range = workbook.worksheet_range(&sheet_name).map_err(|e| e.to_string())?;
    let header_row = options.map(|o| o.header_row).unwrap_or(1);
    let data_start_row = options.and_then(|o| o.data_start_row).unwrap_or(header_row + 1);
    let end_row = options.and_then(|o| o.end_row);
    let trim_values = options.map(|o| o.trim_values).unwrap_or(false);
    let empty_as_null = options.map(|o| o.empty_string_as_null).unwrap_or(true);

    let mut columns = Vec::new();
    let mut rows = Vec::new();
    let mut total_rows = 0;

    for (index, source_row) in range.rows().enumerate() {
        let number = index + 1;
        if number == header_row {
            columns = source_row
                .iter()
                .enumerate()
                .map(|(i, cell)| normalize_header(&xlsx_cell_label(cell), i))
                .collect();
            if options.is_some()
                && columns.iter().collect::<HashSet<_>>().len() != columns.len()
            {
                return Err("Duplicate source headers; correct the header record or use no-header mode".into());
            }
        }
        if number < data_start_row {
            continue;
        }
        if let Some(limit_row) = end_row {
            if number > limit_row {
                break;
            }
        }
        if header_row == 0 && columns.is_empty() {
            columns = (0..source_row.len())
                .map(|i| format!("column_{}", i + 1))
                .collect();
        }
        if columns.is_empty() {
            return Err("导入文件没有列".to_string());
        }
        total_rows += 1;
        if rows.len() >= preview_limit {
            continue;
        }
        let mut row = Vec::with_capacity(columns.len());
        for col_idx in 0..columns.len() {
            let val = match source_row.get(col_idx) {
                Some(cell) => match xlsx_cell_value(cell) {
                    Value::String(s) => {
                        let s = if trim_values { s.trim().to_string() } else { s };
                        if s.is_empty() && empty_as_null {
                            Value::Null
                        } else {
                            Value::String(s)
                        }
                    }
                    Value::Null => {
                        if matches!(cell, Data::String(_)) && !empty_as_null {
                            Value::String(String::new())
                        } else {
                            Value::Null
                        }
                    }
                    other => other,
                },
                None => Value::Null,
            };
            row.push(val);
        }
        rows.push(row);
    }

    if columns.is_empty() {
        return Err("导入文件没有数据行".to_string());
    }

    Ok(ParsedImportDetailed {
        file: ParsedImportFile {
            binary_cells: None,
            columns,
            rows,
            total_rows,
        },
        sheet_names: Some(sheet_names),
        active_sheet: Some(sheet_name),
    })
}

/// 解析 Excel 字节并支持多工作表选择与起止行范围控制。
pub fn parse_xlsx_bytes_with_options(
    bytes: &[u8],
    preview_limit: usize,
    options: Option<&ImportParseOptions>,
) -> Result<ParsedImportFile, String> {
    parse_xlsx_bytes_detailed(bytes, preview_limit, options).map(|d| d.file)
}

/// 按文件类型解析字节（CSV/TSV/JSON/Xlsx）。文件读取在 commands.rs 接线。
pub fn parse_import_bytes(kind: ImportFileKind, bytes: &[u8], preview_limit: usize) -> Result<ParsedImportFile, String> {
    match kind {
        ImportFileKind::Csv => parse_csv_bytes(bytes, preview_limit),
        ImportFileKind::Tsv => parse_delimited_bytes(bytes, b'\t', preview_limit),
        ImportFileKind::Json => parse_json_bytes(bytes, preview_limit),
        ImportFileKind::Xlsx => parse_xlsx_bytes(bytes, preview_limit),
    }
}

/// CSV/Excel record numbers, not physical lines: quoted newlines stay inside one record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
pub struct ImportParseOptions {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub delimiter: Option<String>,
    pub header_row: usize,
    #[serde(alias = "startRow")]
    pub data_start_row: Option<usize>,
    pub trim_values: bool,
    pub empty_string_as_null: bool,
    /// Source character encoding for CSV/TSV: `utf-8` (default) | `gbk` | `gb18030` | `utf-16le` | `shift_jis`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub encoding: Option<String>,
    /// Excel worksheet name (only valid for `.xlsx` / `.xlsm` / `.xls`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sheet_name: Option<String>,
    /// Optional 1-based inclusive ending record number.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub end_row: Option<usize>,
}
impl Default for ImportParseOptions {
    fn default() -> Self {
        Self {
            delimiter: None,
            header_row: 1,
            data_start_row: None,
            trim_values: false,
            empty_string_as_null: true,
            encoding: None,
            sheet_name: None,
            end_row: None,
        }
    }
}

/// Normalize optional source encoding label (`None` means canonical default UTF-8).
pub fn canonical_encoding_name(raw: Option<&str>) -> Result<Option<String>, String> {
    let Some(enc) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    match enc.to_ascii_lowercase().as_str() {
        "utf-8" | "utf8" => Ok(None),
        "gbk" => Ok(Some("gbk".into())),
        "gb18030" => Ok(Some("gb18030".into())),
        "utf-16le" | "utf16le" => Ok(Some("utf-16le".into())),
        "shift_jis" | "shift-jis" | "sjis" => Ok(Some("shift_jis".into())),
        other => Err(format!(
            "Unsupported encoding '{other}'; supported encodings: utf-8, gbk, gb18030, utf-16le, shift_jis"
        )),
    }
}

/// Incrementally decode raw CSV/TSV bytes in 64 KiB chunks using `encoding_rs::Decoder`
/// without lossy U+FFFD replacement. Correctly handles multi-byte sequences (including
/// 4-byte GB18030 CJK Ext-B characters and UTF-16LE surrogate pairs) split across 64 KiB
/// chunk boundaries, as well as UTF-8 and UTF-16LE BOMs.
pub fn decode_bytes_streaming(bytes: &[u8], encoding_name: Option<&str>) -> Result<String, String> {
    decode_bytes_streaming_with_chunk_size(bytes, encoding_name, STREAM_DECODE_CHUNK_BYTES)
}

fn decode_bytes_streaming_with_chunk_size(
    bytes: &[u8],
    encoding_name: Option<&str>,
    chunk_size: usize,
) -> Result<String, String> {
    let canonical = canonical_encoding_name(encoding_name)?;
    let step = chunk_size.max(1);

    let (enc, input): (&'static encoding_rs::Encoding, &[u8]) = match canonical.as_deref() {
        None => {
            let stripped = bytes.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(bytes);
            let s = std::str::from_utf8(stripped)
                .map_err(|_| "CSV/TSV must be valid UTF-8 (BOM is allowed)".to_string())?;
            return Ok(s.to_string());
        }
        Some("utf-16le") => {
            let stripped = bytes.strip_prefix(&[0xff, 0xfe]).unwrap_or(bytes);
            if stripped.len() % 2 != 0 {
                return Err("Invalid UTF-16LE input: odd trailing byte".into());
            }
            (encoding_rs::UTF_16LE, stripped)
        }
        Some("gbk") => (encoding_rs::GBK, bytes),
        Some("gb18030") => (encoding_rs::GB18030, bytes),
        Some("shift_jis") => (encoding_rs::SHIFT_JIS, bytes),
        Some(other) => return Err(format!("Unsupported encoding '{other}'")),
    };

    let mut decoder = enc.new_decoder_without_bom_handling();
    let mut out = String::with_capacity(input.len().saturating_add(64));
    let total = input.len();
    let mut pos = 0usize;

    loop {
        let end = (pos + step).min(total);
        let is_last = end == total;
        let mut slice = &input[pos..end];
        loop {
            let needed = decoder
                .max_utf8_buffer_length_without_replacement(slice.len())
                .unwrap_or(slice.len().saturating_mul(4).saturating_add(16));
            if out.capacity() - out.len() < needed {
                out.reserve(needed);
            }
            let (result, read) = decoder.decode_to_string_without_replacement(slice, &mut out, is_last);
            match result {
                encoding_rs::DecoderResult::InputEmpty => break,
                encoding_rs::DecoderResult::OutputFull => {
                    slice = &slice[read..];
                    out.reserve(slice.len().saturating_mul(4).saturating_add(256));
                }
                encoding_rs::DecoderResult::Malformed(_, _) => {
                    let label = canonical.as_deref().unwrap_or("utf-8");
                    return Err(format!(
                        "Invalid byte sequence for encoding '{label}'; verify the selected file encoding"
                    ));
                }
            }
        }
        pos = end;
        if is_last {
            break;
        }
    }
    Ok(out)
}

pub fn resolve_import_options(kind: ImportFileKind, options: Option<&ImportParseOptions>) -> Result<Option<ImportParseOptions>, String> {
    if kind == ImportFileKind::Json {
        if options.is_some() {
            return Err("Parsing options are currently available for CSV/TSV and Excel only".into());
        }
        return Ok(None);
    }
    if kind == ImportFileKind::Xlsx {
        let Some(raw) = options else {
            return Ok(None);
        };
        let mut o = raw.clone();
        if o.delimiter.is_some() {
            return Err("Delimiter is only supported for CSV/TSV files".into());
        }
        if o.encoding.as_deref().map(str::trim).is_some_and(|s| !s.is_empty()) {
            return Err("Encoding selection is only supported for CSV/TSV files".into());
        }
        o.encoding = None;
        if let Some(ref s) = o.sheet_name {
            let trimmed = s.trim();
            o.sheet_name = if trimmed.is_empty() { None } else { Some(trimmed.to_string()) };
        }
        if o.header_row > 1_000_000 {
            return Err("Header record must be between 0 and 1000000".into());
        }
        let start = o.data_start_row.unwrap_or(o.header_row + 1);
        if start == 0 || start > 1_000_001 || start <= o.header_row {
            return Err("Data start record must follow the header record (or start at 1 without a header)".into());
        }
        if let Some(end) = o.end_row {
            if end < start || end > 10_000_000 {
                return Err("End record must be greater than or equal to the data start record".into());
            }
        }
        o.data_start_row = Some(start);
        return Ok(Some(o));
    }

    let mut o = options.cloned().unwrap_or_default();
    if o.sheet_name.is_some() {
        return Err("Sheet selection is only supported for Excel (.xlsx/.xlsm/.xls) files".into());
    }
    o.encoding = canonical_encoding_name(o.encoding.as_deref())?;
    let delimiter = o.delimiter.get_or_insert_with(|| if kind == ImportFileKind::Tsv { "\t".into() } else { ",".into() });
    if delimiter.len() != 1 || !delimiter.is_ascii() || matches!(delimiter.as_bytes()[0], 0 | b'\r' | b'\n' | b'"') {
        return Err("Delimiter must be one ASCII character other than a quote, newline or NUL".into());
    }
    if o.header_row > 1_000_000 { return Err("Header record must be between 0 and 1000000".into()); }
    let start = o.data_start_row.unwrap_or(o.header_row + 1);
    if start == 0 || start > 1_000_001 || start <= o.header_row {
        return Err("Data start record must follow the header record (or start at 1 without a header)".into());
    }
    if let Some(end) = o.end_row {
        if end < start || end > 10_000_000 {
            return Err("End record must be greater than or equal to the data start record".into());
        }
    }
    o.data_start_row = Some(start);
    Ok(Some(o))
}

pub fn parse_import_bytes_detailed(
    kind: ImportFileKind,
    bytes: &[u8],
    preview_limit: usize,
    options: Option<&ImportParseOptions>,
) -> Result<ParsedImportDetailed, String> {
    let resolved = resolve_import_options(kind, options)?;
    if kind == ImportFileKind::Xlsx {
        return parse_xlsx_bytes_detailed(bytes, preview_limit, resolved.as_ref());
    }
    let file = parse_import_bytes_with_options(kind, bytes, preview_limit, options)?;
    Ok(ParsedImportDetailed {
        file,
        sheet_names: None,
        active_sheet: None,
    })
}

pub fn parse_import_bytes_with_options(kind: ImportFileKind, bytes: &[u8], preview_limit: usize, options: Option<&ImportParseOptions>) -> Result<ParsedImportFile, String> {
    let Some(o) = resolve_import_options(kind, options)? else {
        return parse_import_bytes(kind, bytes, preview_limit);
    };
    if kind == ImportFileKind::Xlsx {
        return parse_xlsx_bytes_with_options(bytes, preview_limit, Some(&o));
    }
    let decoded = decode_bytes_streaming(bytes, o.encoding.as_deref())?;
    let mut reader = csv::ReaderBuilder::new().delimiter(o.delimiter.as_ref().unwrap().as_bytes()[0])
        .has_headers(false).flexible(true).from_reader(decoded.as_bytes());
    let mut columns = Vec::new();
    let mut rows = Vec::new();
    let mut total_rows = 0;
    for (index, record) in reader.records().enumerate() {
        let number = index + 1;
        // Avoid leaking cell contents through parser error text.
        let record = record.map_err(|_| format!("Cannot parse CSV/TSV record {number}"))?;
        if number == o.header_row {
            columns = record.iter().enumerate().map(|(i,h)| normalize_header(h,i)).collect();
            if columns.iter().collect::<HashSet<_>>().len() != columns.len() {
                return Err("Duplicate source headers; correct the header record or use no-header mode".into());
            }
        }
        if number < o.data_start_row.unwrap() { continue; }
        if let Some(end_row) = o.end_row {
            if number > end_row { break; }
        }
        if o.header_row == 0 && columns.is_empty() {
            columns = (0..record.len()).map(|i| format!("column_{}", i+1)).collect();
        }
        if record.len() > columns.len() {
            return Err(format!("Record {number} has more fields than the reviewed columns; refusing to discard data"));
        }
        total_rows += 1;
        if rows.len() < preview_limit {
            rows.push((0..columns.len()).map(|i| record.get(i).map(|value| {
                let value = if o.trim_values { value.trim() } else { value };
                if value.is_empty() && o.empty_string_as_null { Value::Null } else { Value::String(value.to_string()) }
            }).unwrap_or(Value::Null)).collect());
        }
    }
    if columns.is_empty() { return Err("No columns at the selected header/data record".into()); }
    Ok(ParsedImportFile { columns, rows, total_rows, binary_cells: None })
}

/// Binds a review to bytes, format and canonical options, not to a mutable file path.
/// This is an integrity check, not a persisted job, authentication token or target lock.
pub fn import_fingerprint(kind: ImportFileKind, bytes: &[u8], options: Option<&ImportParseOptions>) -> Result<String, String> {
    let effective = resolve_import_options(kind, options)?;
    let mut digest = ring::digest::Context::new(&ring::digest::SHA256);
    digest.update(b"catio-import-review-v1\0");
    digest.update(kind.label().as_bytes());
    digest.update(&[0]);
    digest.update(&serde_json::to_vec(&effective).map_err(|e| e.to_string())?);
    digest.update(&[0]);
    digest.update(bytes);
    Ok(digest.finish().as_ref().iter().map(|b| format!("{b:02x}")).collect())
}

#[cfg(test)]
mod options_tests {
    use super::*;
    use serde_json::json;
    fn parse(bytes: &[u8], o: ImportParseOptions, limit: usize) -> ParsedImportFile {
        parse_import_bytes_with_options(ImportFileKind::Csv, bytes, limit, Some(&o)).unwrap()
    }
    #[test]
    fn headerless_does_not_lose_first_record_or_quoted_newlines() {
        let data = parse(b"1;\"hello;\nworld\"\n2;\"\"", ImportParseOptions { delimiter: Some(";".into()), header_row: 0, empty_string_as_null: false, ..Default::default() }, 1);
        assert_eq!(data.columns, vec!["column_1", "column_2"]);
        assert_eq!(data.rows, vec![vec![json!("1"), json!("hello;\nworld")]]);
        assert_eq!(data.total_rows, 2);
    }
    #[test]
    fn selects_header_and_data_records_and_retains_empty_text() {
        let data = parse(b"report\nid,name\nunits,ignored\n1,  Ada  \n2,", ImportParseOptions { header_row: 2, data_start_row: Some(4), trim_values: true, empty_string_as_null: false, ..Default::default() }, 10);
        assert_eq!(data.columns, vec!["id", "name"]);
        assert_eq!(data.rows, vec![vec![json!("1"), json!("Ada")], vec![json!("2"), json!("")]]);
    }
    #[test]
    fn rejects_data_loss_and_bad_options_even_beyond_preview() {
        for bytes in [b"id\n1\n2,extra".as_slice(), b"id,id\n1,2"] {
            assert!(parse_import_bytes_with_options(ImportFileKind::Csv, bytes, 1, None).is_err());
        }
        let duplicate = b",column_1\na,b";
        assert!(parse_import_bytes_with_options(ImportFileKind::Csv, duplicate, 1, None).is_err());
        for delimiter in ["", "||", "\"", "\n", "\r", "\0", "，"] {
            assert!(resolve_import_options(ImportFileKind::Csv, Some(&ImportParseOptions { delimiter:Some(delimiter.into()), ..Default::default() })).is_err());
        }
        assert!(resolve_import_options(ImportFileKind::Csv, Some(&ImportParseOptions { header_row:2, data_start_row:Some(2), ..Default::default() })).is_err());
        assert!(parse_import_bytes_with_options(ImportFileKind::Json, b"[]", 1, Some(&Default::default())).is_err());
        assert!(parse_import_bytes_with_options(ImportFileKind::Csv, b"id\n1", 1, Some(&ImportParseOptions { header_row:3, ..Default::default() })).is_err());
    }
    #[test]
    fn fingerprints_bind_format_bytes_and_effective_options() {
        let bytes=b"id\n1";
        let fingerprint=import_fingerprint(ImportFileKind::Csv,bytes,None).unwrap();
        let canonical=resolve_import_options(ImportFileKind::Csv,None).unwrap();
        assert_eq!(fingerprint,import_fingerprint(ImportFileKind::Csv,bytes,canonical.as_ref()).unwrap());
        assert_ne!(fingerprint,import_fingerprint(ImportFileKind::Csv,b"id\n2",None).unwrap());
        assert_ne!(fingerprint,import_fingerprint(ImportFileKind::Tsv,bytes,None).unwrap());
        assert_ne!(fingerprint,import_fingerprint(ImportFileKind::Csv,bytes,Some(&ImportParseOptions{trim_values:true,..Default::default()})).unwrap());
        assert_eq!(fingerprint.len(),64);
    }
    #[test]
    fn bom_and_whitespace_are_explicit_and_invalid_utf8_is_rejected() {
        let data=parse(b"\xef\xbb\xbfid,name\n1,  \n2,  Ada  ", ImportParseOptions{trim_values:true,..Default::default()}, 5);
        assert_eq!(data.columns,vec!["id","name"]);
        assert_eq!(data.rows,vec![vec![json!("1"),Value::Null],vec![json!("2"),json!("Ada")]]);
        assert!(parse_import_bytes_with_options(ImportFileKind::Csv,b"id\n1\n\xff",1,None).is_err());
    }
    #[test]
    fn defaults_are_compatible_and_missing_fields_are_null() {
        let bytes = b"id,name\n1,  Ada  \n2,\n3";
        assert_eq!(parse_import_bytes_with_options(ImportFileKind::Csv, bytes, 50, None).unwrap(), parse_csv_bytes(bytes, 50).unwrap());
        let data = parse(bytes, ImportParseOptions { empty_string_as_null:false, ..Default::default() }, 50);
        assert_eq!(data.rows[1][1], json!(""));
        assert_eq!(data.rows[2][1], Value::Null);
        let tsv = parse_import_bytes_with_options(ImportFileKind::Tsv, b"id\tname\n1\tAda", 50, None).unwrap();
        assert_eq!(tsv.columns, vec!["id", "name"]);
    }
}

/// 校验并解析列映射 → (源列下标, 目标列名) 列表。
///
/// - 目标列为空串的映射视为「跳过」，直接忽略（对齐 dbx 前端 IMPORT_SKIP_TARGET）。
/// - 源列必须存在于解析结果中,否则报错。
/// - 同一目标列被映射多次报错。
/// - 全部跳过（无有效映射）报错。
pub fn mapping_indexes(
    data: &ParsedImportFile,
    mappings: &[ImportColumnMapping],
) -> Result<Vec<(usize, String)>, String> {
    let mut mapped = Vec::new();
    let mut target_seen = HashSet::new();
    for mapping in mappings {
        if mapping.target_column.trim().is_empty() {
            continue; // 跳过未映射的源列
        }
        let source_index = data
            .columns
            .iter()
            .position(|column| column == &mapping.source_column)
            .ok_or_else(|| format!("源列不存在: {}", mapping.source_column))?;
        if !target_seen.insert(mapping.target_column.clone()) {
            return Err(format!("目标列被重复映射: {}", mapping.target_column));
        }
        mapped.push((source_index, mapping.target_column.clone()));
    }
    if mapped.is_empty() {
        return Err("没有可导入的列映射".to_string());
    }
    Ok(mapped)
}

/// 由解析结果 + 列映射生成批量 INSERT 语句。
///
/// 复用 export::build_insert_statements 的拼装风格（quote_ident + value_to_sql +
/// qualified_table），按 batch_size 分批，每批一条多值 VALUES,语句以分号结尾。
#[allow(clippy::too_many_arguments)]
pub fn build_import_insert_batches(
    db: DatabaseType,
    has_schemas: bool,
    schema: Option<&str>,
    table: &str,
    data: &ParsedImportFile,
    mappings: &[ImportColumnMapping],
    batch_size: usize,
) -> Result<Vec<ImportSqlBatch>, String> {
    let mapped = mapping_indexes(data, mappings)?;
    let columns = mapped.iter().map(|(_, target)| target.clone()).collect::<Vec<_>>();
    let tbl = qualified_table(db, has_schemas, schema, table);
    let cols = columns.iter().map(|c| quote_ident(db, c)).collect::<Vec<_>>().join(", ");
    let batch = batch_size.max(1);

    let binary: std::collections::HashSet<_> = data.binary_cells.as_deref().unwrap_or(&[]).iter().copied().collect();
    let batches = data.rows.chunks(batch).enumerate().map(|(batch_index,chunk)| {
        let values=chunk.iter().enumerate().map(|(r,row)| {
            let cells=mapped.iter().map(|(source_index,_)| {
                crate::db::typed_value::sql_value(db,row.get(*source_index).unwrap_or(&Value::Null),
                    binary.contains(&[batch_index*batch+r,*source_index])).map_err(|e|e.to_string())
            }).collect::<Result<Vec<_>,String>>()?;
            Ok(format!("({})",cells.join(", ")))
        }).collect::<Result<Vec<_>,String>>()?.join(", ");
        Ok(ImportSqlBatch { sql:format!("INSERT INTO {tbl} ({cols}) VALUES {values};"),row_count:chunk.len() })
    }).collect::<Result<Vec<_>,String>>()?;

    Ok(batches)
}

/// 清空目标表的语句（Truncate 模式预先执行）。SQLite 无 TRUNCATE，用 DELETE。
pub fn truncate_sql(db: DatabaseType, has_schemas: bool, schema: Option<&str>, table: &str) -> String {
    let tbl = qualified_table(db, has_schemas, schema, table);
    match db {
        DatabaseType::Sqlite | DatabaseType::Mysql | DatabaseType::Duckdb => format!("DELETE FROM {tbl}"),
        _ => format!("TRUNCATE TABLE {tbl}"),
    }
}

// ── WU-14: Target mode, conflict strategy, 100-row type inference & error CSV ──

/// Import target mode: write into an existing table or auto-infer & create a new table.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub enum ImportTargetMode {
    #[default]
    Existing,
    CreateNewTable,
}

/// Row conflict handling strategy during table import.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub enum ImportConflictStrategy {
    #[default]
    Abort,
    Skip,
    Upsert,
}

/// Engine-neutral inferred column type derived from scanning up to `TYPE_INFERENCE_SAMPLE_ROWS` rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum InferredType {
    Boolean,
    Integer,
    BigInt,
    Double,
    Date,
    Timestamp,
    Json,
    Text,
}

/// Inferred column definition (used for reviewable `CREATE TABLE` DDL generation).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InferredColumn {
    pub name: String,
    pub inferred_type: InferredType,
    pub sql_type: String,
    pub nullable: bool,
}

/// Map an inferred type to the target engine's idiomatic SQL type.
pub fn sql_type_for_inferred(db: DatabaseType, ty: InferredType) -> &'static str {
    match db {
        DatabaseType::Postgres => match ty {
            InferredType::Boolean => "BOOLEAN",
            InferredType::Integer => "INTEGER",
            InferredType::BigInt => "BIGINT",
            InferredType::Double => "DOUBLE PRECISION",
            InferredType::Date => "DATE",
            InferredType::Timestamp => "TIMESTAMPTZ",
            InferredType::Json => "JSONB",
            InferredType::Text => "TEXT",
        },
        DatabaseType::Mysql => match ty {
            InferredType::Boolean => "TINYINT(1)",
            InferredType::Integer => "INT",
            InferredType::BigInt => "BIGINT",
            InferredType::Double => "DOUBLE",
            InferredType::Date => "DATE",
            InferredType::Timestamp => "DATETIME",
            InferredType::Json => "JSON",
            InferredType::Text => "TEXT",
        },
        DatabaseType::Sqlite | DatabaseType::Rqlite => match ty {
            InferredType::Boolean | InferredType::Integer | InferredType::BigInt => "INTEGER",
            InferredType::Double => "REAL",
            InferredType::Date | InferredType::Timestamp | InferredType::Json | InferredType::Text => "TEXT",
        },
        DatabaseType::Duckdb => match ty {
            InferredType::Boolean => "BOOLEAN",
            InferredType::Integer => "INTEGER",
            InferredType::BigInt => "BIGINT",
            InferredType::Double => "DOUBLE",
            InferredType::Date => "DATE",
            InferredType::Timestamp => "TIMESTAMP",
            InferredType::Json => "JSON",
            InferredType::Text => "VARCHAR",
        },
        DatabaseType::Sqlserver => match ty {
            InferredType::Boolean => "BIT",
            InferredType::Integer => "INT",
            InferredType::BigInt => "BIGINT",
            InferredType::Double => "FLOAT",
            InferredType::Date => "DATE",
            InferredType::Timestamp => "DATETIME2",
            InferredType::Json | InferredType::Text => "NVARCHAR(MAX)",
        },
        DatabaseType::Clickhouse => match ty {
            InferredType::Boolean => "Bool",
            InferredType::Integer => "Int32",
            InferredType::BigInt => "Int64",
            InferredType::Double => "Float64",
            InferredType::Date => "Date",
            InferredType::Timestamp => "DateTime",
            InferredType::Json | InferredType::Text => "String",
        },
        _ => match ty {
            InferredType::Boolean => "BOOLEAN",
            InferredType::Integer => "INTEGER",
            InferredType::BigInt => "BIGINT",
            InferredType::Double => "DOUBLE",
            InferredType::Date => "DATE",
            InferredType::Timestamp => "TIMESTAMP",
            InferredType::Json | InferredType::Text => "TEXT",
        },
    }
}

fn is_iso_date(s: &str) -> bool {
    let b = s.as_bytes();
    if b.len() != 10 || b[4] != b'-' || b[7] != b'-' {
        return false;
    }
    if !b[0..4].iter().all(u8::is_ascii_digit)
        || !b[5..7].iter().all(u8::is_ascii_digit)
        || !b[8..10].iter().all(u8::is_ascii_digit)
    {
        return false;
    }
    let m: u32 = s[5..7].parse().unwrap_or(0);
    let d: u32 = s[8..10].parse().unwrap_or(0);
    (1..=12).contains(&m) && (1..=31).contains(&d)
}

fn is_iso_timestamp(s: &str) -> bool {
    if s.len() < 19 || !is_iso_date(&s[..10]) {
        return false;
    }
    let sep = s.as_bytes()[10];
    if sep != b'T' && sep != b't' && sep != b' ' {
        return false;
    }
    let t = &s[11..];
    let b = t.as_bytes();
    if b.len() < 8 || b[2] != b':' || b[5] != b':' {
        return false;
    }
    if !b[0..2].iter().all(u8::is_ascii_digit)
        || !b[3..5].iter().all(u8::is_ascii_digit)
        || !b[6..8].iter().all(u8::is_ascii_digit)
    {
        return false;
    }
    let h: u32 = t[0..2].parse().unwrap_or(99);
    let min: u32 = t[3..5].parse().unwrap_or(99);
    let sec: u32 = t[6..8].parse().unwrap_or(99);
    if h > 23 || min > 59 || sec > 60 {
        return false;
    }
    let rest = &t[8..];
    if rest.is_empty() {
        return true;
    }
    // Optional fractional seconds `.digits` and optional timezone `Z` / `+HH:MM` / `-HH:MM` / `+HHMM`
    let rest = if let Some(after_dot) = rest.strip_prefix('.') {
        let digits = after_dot.bytes().take_while(u8::is_ascii_digit).count();
        if digits == 0 {
            return false;
        }
        &after_dot[digits..]
    } else {
        rest
    };
    if rest.is_empty() || rest.eq_ignore_ascii_case("z") {
        return true;
    }
    let rb = rest.as_bytes();
    if matches!(rb.first(), Some(b'+' | b'-')) {
        let tz = &rest[1..];
        let tb = tz.as_bytes();
        return (tb.len() == 5 && tb[2] == b':' && tb[0..2].iter().all(u8::is_ascii_digit) && tb[3..5].iter().all(u8::is_ascii_digit))
            || (tb.len() == 4 && tb.iter().all(u8::is_ascii_digit))
            || (tb.len() == 2 && tb.iter().all(u8::is_ascii_digit));
    }
    false
}

fn has_leading_zero_code(digits: &str) -> bool {
    let unsigned = digits.strip_prefix(['+', '-']).unwrap_or(digits);
    unsigned.len() > 1 && unsigned.starts_with('0') && !unsigned.starts_with("0.")
}

fn classify_scalar_value(v: &Value) -> Option<InferredType> {
    match v {
        Value::Null => None,
        Value::Bool(_) => Some(InferredType::Boolean),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                if i32::try_from(i).is_ok() {
                    Some(InferredType::Integer)
                } else {
                    Some(InferredType::BigInt)
                }
            } else if n.as_u64().is_some() {
                Some(InferredType::BigInt)
            } else {
                Some(InferredType::Double)
            }
        }
        Value::Array(_) | Value::Object(_) => Some(InferredType::Json),
        Value::String(raw) => {
            let s = raw.trim();
            if s.is_empty() {
                return None;
            }
            if s.eq_ignore_ascii_case("true") || s.eq_ignore_ascii_case("false") {
                return Some(InferredType::Boolean);
            }
            if is_iso_date(s) {
                return Some(InferredType::Date);
            }
            if is_iso_timestamp(s) {
                return Some(InferredType::Timestamp);
            }
            if !has_leading_zero_code(s) {
                if let Ok(i) = s.parse::<i64>() {
                    return Some(if i32::try_from(i).is_ok() {
                        InferredType::Integer
                    } else {
                        InferredType::BigInt
                    });
                }
                if let Ok(f) = s.parse::<f64>() {
                    if f.is_finite() {
                        return Some(InferredType::Double);
                    }
                }
            }
            if (s.starts_with('{') && s.ends_with('}')) || (s.starts_with('[') && s.ends_with(']')) {
                if serde_json::from_str::<Value>(s).is_ok() {
                    return Some(InferredType::Json);
                }
            }
            Some(InferredType::Text)
        }
    }
}

fn widen_inferred_type(a: InferredType, b: InferredType) -> InferredType {
    use InferredType as T;
    if a == b {
        return a;
    }
    match (a, b) {
        (T::Integer, T::BigInt) | (T::BigInt, T::Integer) => T::BigInt,
        (T::Integer | T::BigInt, T::Double) | (T::Double, T::Integer | T::BigInt) => T::Double,
        (T::Date, T::Timestamp) | (T::Timestamp, T::Date) => T::Timestamp,
        _ => T::Text,
    }
}

/// Scan up to the first `TYPE_INFERENCE_SAMPLE_ROWS` (100) rows to infer column types and nullability.
pub fn infer_columns_from_sample(
    db: DatabaseType,
    columns: &[String],
    rows: &[Vec<Value>],
) -> Vec<InferredColumn> {
    let sample = &rows[..rows.len().min(TYPE_INFERENCE_SAMPLE_ROWS)];
    columns
        .iter()
        .enumerate()
        .map(|(col_idx, name)| {
            let mut acc: Option<InferredType> = None;
            let mut nullable = sample.is_empty();
            for row in sample {
                let cell = row.get(col_idx).unwrap_or(&Value::Null);
                match classify_scalar_value(cell) {
                    None => {
                        nullable = true;
                    }
                    Some(ty) => {
                        acc = Some(match acc {
                            None => ty,
                            Some(prev) => widen_inferred_type(prev, ty),
                        });
                    }
                }
            }
            let inferred_type = acc.unwrap_or(InferredType::Text);
            let sql_type = sql_type_for_inferred(db, inferred_type).to_string();
            InferredColumn {
                name: name.clone(),
                inferred_type,
                sql_type,
                nullable,
            }
        })
        .collect()
}

/// Generate a reviewable dialect-compatible `CREATE TABLE` DDL statement from inferred columns.
pub fn build_inferred_create_table_ddl(
    db: DatabaseType,
    has_schemas: bool,
    schema: Option<&str>,
    table: &str,
    columns: &[InferredColumn],
) -> Result<String, String> {
    let tbl_trimmed = table.trim();
    if tbl_trimmed.is_empty() {
        return Err("New table name must not be empty".into());
    }
    if columns.is_empty() {
        return Err("At least one column is required to create a table".into());
    }
    let mut seen = HashSet::new();
    let mut lines = Vec::with_capacity(columns.len());
    for col in columns {
        let cname = col.name.trim();
        if cname.is_empty() {
            return Err("Column name must not be empty".into());
        }
        if !seen.insert(cname.to_ascii_lowercase()) {
            return Err(format!("Duplicate column name in new table definition: {cname}"));
        }
        let raw_type = col.sql_type.trim();
        if raw_type.is_empty() || raw_type.contains(';') || raw_type.contains("--") || raw_type.contains("/*") {
            return Err(format!("Invalid SQL column type for '{cname}'"));
        }
        let col_type = if db == DatabaseType::Clickhouse && col.nullable && !raw_type.starts_with("Nullable(") {
            format!("Nullable({raw_type})")
        } else {
            raw_type.to_string()
        };
        let not_null = if !col.nullable && db != DatabaseType::Clickhouse {
            " NOT NULL"
        } else {
            ""
        };
        lines.push(format!("  {} {}{}", quote_ident(db, cname), col_type, not_null));
    }
    let qualified = qualified_table(db, has_schemas, schema, tbl_trimmed);
    let suffix = if db == DatabaseType::Clickhouse {
        " ENGINE = MergeTree() ORDER BY tuple()"
    } else {
        ""
    };
    Ok(format!("CREATE TABLE {qualified} (\n{}\n){suffix};", lines.join(",\n")))
}

/// Build one INSERT / Skip / Upsert statement for a slice of rows.
#[allow(clippy::too_many_arguments)]
pub fn build_import_statement_for_rows(
    db: DatabaseType,
    has_schemas: bool,
    schema: Option<&str>,
    table: &str,
    mapped: &[(usize, String)],
    rows: &[(usize, &Vec<Value>)],
    binary: &HashSet<[usize; 2]>,
    strategy: ImportConflictStrategy,
    conflict_keys: &[String],
) -> Result<String, String> {
    if mapped.is_empty() {
        return Err("没有可导入的列映射".into());
    }
    if rows.is_empty() {
        return Ok(String::new());
    }
    let target_columns: Vec<String> = mapped.iter().map(|(_, t)| t.clone()).collect();
    if strategy == ImportConflictStrategy::Upsert {
        if conflict_keys.is_empty() {
            return Err("Upsert 策略必须指定至少一个冲突键列".into());
        }
        for key in conflict_keys {
            if !target_columns.iter().any(|c| c == key) {
                return Err(format!("冲突键列未在映射目标列中: {key}"));
            }
        }
    }

    let tbl = qualified_table(db, has_schemas, schema, table);
    let col_list = target_columns
        .iter()
        .map(|c| quote_ident(db, c))
        .collect::<Vec<_>>()
        .join(", ");

    let values = rows
        .iter()
        .map(|(orig_row_idx, row)| {
            let cells = mapped
                .iter()
                .map(|(source_index, _)| {
                    crate::db::typed_value::sql_value(
                        db,
                        row.get(*source_index).unwrap_or(&Value::Null),
                        binary.contains(&[*orig_row_idx, *source_index]),
                    )
                    .map_err(|e| e.to_string())
                })
                .collect::<Result<Vec<_>, String>>()?;
            Ok(format!("({})", cells.join(", ")))
        })
        .collect::<Result<Vec<_>, String>>()?
        .join(", ");

    match strategy {
        ImportConflictStrategy::Abort => Ok(format!("INSERT INTO {tbl} ({col_list}) VALUES {values};")),
        ImportConflictStrategy::Skip => match db {
            DatabaseType::Postgres | DatabaseType::Sqlite | DatabaseType::Duckdb | DatabaseType::Rqlite => {
                if conflict_keys.is_empty() {
                    Ok(format!(
                        "INSERT INTO {tbl} ({col_list}) VALUES {values} ON CONFLICT DO NOTHING;"
                    ))
                } else {
                    let keys = conflict_keys
                        .iter()
                        .map(|k| quote_ident(db, k))
                        .collect::<Vec<_>>()
                        .join(", ");
                    Ok(format!(
                        "INSERT INTO {tbl} ({col_list}) VALUES {values} ON CONFLICT ({keys}) DO NOTHING;"
                    ))
                }
            }
            DatabaseType::Mysql => Ok(format!("INSERT IGNORE INTO {tbl} ({col_list}) VALUES {values};")),
            DatabaseType::Sqlserver => {
                if conflict_keys.is_empty() {
                    return Err("SQL Server Skip strategy requires at least one conflict key column".into());
                }
                let on = conflict_keys
                    .iter()
                    .map(|c| {
                        let q = quote_ident(db, c);
                        format!("target.{q} = src.{q}")
                    })
                    .collect::<Vec<_>>()
                    .join(" AND ");
                let insert_vals = target_columns
                    .iter()
                    .map(|c| format!("src.{}", quote_ident(db, c)))
                    .collect::<Vec<_>>()
                    .join(", ");
                Ok(format!(
                    "MERGE INTO {tbl} AS target USING (VALUES {values}) AS src ({col_list}) ON {on} WHEN NOT MATCHED THEN INSERT ({col_list}) VALUES ({insert_vals});"
                ))
            }
            _ => Err(format!("Conflict strategy Skip is not supported for {db:?}")),
        },
        ImportConflictStrategy::Upsert => {
            let non_key: Vec<&String> = target_columns
                .iter()
                .filter(|c| !conflict_keys.contains(c))
                .collect();
            match db {
                DatabaseType::Postgres | DatabaseType::Sqlite | DatabaseType::Duckdb | DatabaseType::Rqlite => {
                    let keys = conflict_keys
                        .iter()
                        .map(|c| quote_ident(db, c))
                        .collect::<Vec<_>>()
                        .join(", ");
                    if non_key.is_empty() {
                        Ok(format!(
                            "INSERT INTO {tbl} ({col_list}) VALUES {values} ON CONFLICT ({keys}) DO NOTHING;"
                        ))
                    } else {
                        let set = non_key
                            .iter()
                            .map(|c| {
                                let q = quote_ident(db, c);
                                format!("{q} = EXCLUDED.{q}")
                            })
                            .collect::<Vec<_>>()
                            .join(", ");
                        Ok(format!(
                            "INSERT INTO {tbl} ({col_list}) VALUES {values} ON CONFLICT ({keys}) DO UPDATE SET {set};"
                        ))
                    }
                }
                DatabaseType::Mysql => {
                    if non_key.is_empty() {
                        let first = quote_ident(db, &conflict_keys[0]);
                        Ok(format!(
                            "INSERT INTO {tbl} ({col_list}) VALUES {values} ON DUPLICATE KEY UPDATE {first} = {first};"
                        ))
                    } else {
                        let set = non_key
                            .iter()
                            .map(|c| {
                                let q = quote_ident(db, c);
                                format!("{q} = VALUES({q})")
                            })
                            .collect::<Vec<_>>()
                            .join(", ");
                        Ok(format!(
                            "INSERT INTO {tbl} ({col_list}) VALUES {values} ON DUPLICATE KEY UPDATE {set};"
                        ))
                    }
                }
                DatabaseType::Sqlserver => {
                    let on = conflict_keys
                        .iter()
                        .map(|c| {
                            let q = quote_ident(db, c);
                            format!("target.{q} = src.{q}")
                        })
                        .collect::<Vec<_>>()
                        .join(" AND ");
                    let insert_vals = target_columns
                        .iter()
                        .map(|c| format!("src.{}", quote_ident(db, c)))
                        .collect::<Vec<_>>()
                        .join(", ");
                    let matched = if non_key.is_empty() {
                        String::new()
                    } else {
                        let set = non_key
                            .iter()
                            .map(|c| {
                                let q = quote_ident(db, c);
                                format!("target.{q} = src.{q}")
                            })
                            .collect::<Vec<_>>()
                            .join(", ");
                        format!(" WHEN MATCHED THEN UPDATE SET {set}")
                    };
                    Ok(format!(
                        "MERGE INTO {tbl} AS target USING (VALUES {values}) AS src ({col_list}) ON {on}{matched} WHEN NOT MATCHED THEN INSERT ({col_list}) VALUES ({insert_vals});"
                    ))
                }
                _ => Err(format!("Conflict strategy Upsert is not supported for {db:?}")),
            }
        }
    }
}

/// Build batched SQL statements honoring `ImportConflictStrategy` (`Abort` | `Skip` | `Upsert`).
#[allow(clippy::too_many_arguments)]
pub fn build_import_write_batches(
    db: DatabaseType,
    has_schemas: bool,
    schema: Option<&str>,
    table: &str,
    data: &ParsedImportFile,
    mappings: &[ImportColumnMapping],
    batch_size: usize,
    strategy: ImportConflictStrategy,
    conflict_keys: &[String],
) -> Result<Vec<ImportSqlBatch>, String> {
    let mapped = mapping_indexes(data, mappings)?;
    let batch = batch_size.max(1);
    let binary: HashSet<[usize; 2]> = data
        .binary_cells
        .as_deref()
        .unwrap_or(&[])
        .iter()
        .copied()
        .collect();
    data.rows
        .chunks(batch)
        .enumerate()
        .map(|(batch_index, chunk)| {
            let indexed: Vec<(usize, &Vec<Value>)> = chunk
                .iter()
                .enumerate()
                .map(|(offset, row)| (batch_index * batch + offset, row))
                .collect();
            let sql = build_import_statement_for_rows(
                db,
                has_schemas,
                schema,
                table,
                &mapped,
                &indexed,
                &binary,
                strategy,
                conflict_keys,
            )?;
            Ok(ImportSqlBatch {
                sql,
                row_count: chunk.len(),
            })
        })
        .collect()
}

/// One failed import row recorded under `continue_on_error`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportErrorRow {
    /// 1-based data row index in the parsed source.
    pub row_number: usize,
    pub error: String,
    pub values: Vec<Value>,
}

/// Bounded error-row collector capped at `max_rows` (default `MAX_IMPORT_ERROR_ROWS` = 1,000).
#[derive(Debug, Clone)]
pub struct ImportErrorCollector {
    pub max_rows: usize,
    pub total_failed: usize,
    pub truncated: bool,
    pub rows: Vec<ImportErrorRow>,
}

impl ImportErrorCollector {
    pub fn new(max_rows: usize) -> Self {
        Self {
            max_rows,
            total_failed: 0,
            truncated: false,
            rows: Vec::new(),
        }
    }

    pub fn push(&mut self, row_number: usize, error: String, values: Vec<Value>) {
        self.total_failed += 1;
        if self.rows.len() < self.max_rows {
            self.rows.push(ImportErrorRow {
                row_number,
                error,
                values,
            });
        } else {
            self.truncated = true;
        }
    }
}

/// Export collected error rows as an RFC 4180 CSV document (`row_number,error,<source columns...>`).
pub fn build_error_rows_csv(
    columns: &[String],
    error_rows: &[ImportErrorRow],
) -> Result<String, String> {
    let mut wtr = csv::Writer::from_writer(Vec::new());
    let mut header = Vec::with_capacity(columns.len() + 2);
    header.push("row_number".to_string());
    header.push("error".to_string());
    header.extend(columns.iter().cloned());
    wtr.write_record(&header).map_err(|e| e.to_string())?;

    for item in error_rows {
        let mut record = Vec::with_capacity(columns.len() + 2);
        record.push(item.row_number.to_string());
        record.push(item.error.clone());
        for idx in 0..columns.len() {
            let cell = match item.values.get(idx) {
                None | Some(Value::Null) => String::new(),
                Some(Value::String(s)) => s.clone(),
                Some(Value::Bool(b)) => b.to_string(),
                Some(Value::Number(n)) => n.to_string(),
                Some(other) => other.to_string(),
            };
            record.push(cell);
        }
        wtr.write_record(&record).map_err(|e| e.to_string())?;
    }
    let bytes = wtr.into_inner().map_err(|e| e.to_string())?;
    String::from_utf8(bytes).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn detects_file_kind_by_extension() {
        assert_eq!(import_file_kind("a/b/data.csv").unwrap(), ImportFileKind::Csv);
        assert_eq!(import_file_kind("DATA.TSV").unwrap(), ImportFileKind::Tsv);
        assert_eq!(import_file_kind("x.json").unwrap(), ImportFileKind::Json);
        assert_eq!(import_file_kind("x.xlsx").unwrap(), ImportFileKind::Xlsx);
        assert!(import_file_kind("x.txt").is_err());
    }

    /// base64 编码的最小 xlsx（openpyxl 生成）：Sheet1，首行表头 id/name/score/active，
    /// 两条数据行覆盖 int/string/float/bool 与空单元格,用于驱动真实 calamine 解析路径。
    const SAMPLE_XLSX_B64: &str = concat!(
        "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",
    );

    fn sample_xlsx_bytes() -> Vec<u8> {
        use base64::Engine;
        base64::engine::general_purpose::STANDARD.decode(SAMPLE_XLSX_B64).expect("valid base64 fixture")
    }

    #[test]
    fn parses_xlsx_headers_and_rows() {
        let bytes = sample_xlsx_bytes();
        let parsed = parse_xlsx_bytes(&bytes, 10).unwrap();
        assert_eq!(parsed.columns, vec!["id", "name", "score", "active"]);
        assert_eq!(parsed.total_rows, 2);
        // 第 1 行：int 1 → Number, string "Ada", float 9.5 → Number, bool true。
        assert_eq!(parsed.rows[0], vec![json!(1.0), json!("Ada"), json!(9.5), json!(true)]);
        // 第 2 行：空 name 单元格 → NULL。
        assert_eq!(parsed.rows[1][0], json!(2.0));
        assert_eq!(parsed.rows[1][1], Value::Null);
        assert_eq!(parsed.rows[1][3], json!(false));
    }

    #[test]
    fn xlsx_preview_limit_truncates_rows_but_counts_total() {
        let bytes = sample_xlsx_bytes();
        let parsed = parse_xlsx_bytes(&bytes, 1).unwrap();
        assert_eq!(parsed.rows.len(), 1);
        assert_eq!(parsed.total_rows, 2);
    }

    #[test]
    fn detects_xlsx_kind_by_extension() {
        assert_eq!(import_file_kind("book.xlsx").unwrap(), ImportFileKind::Xlsx);
        assert_eq!(import_file_kind("BOOK.XLS").unwrap(), ImportFileKind::Xlsx);
        assert_eq!(import_file_kind("data.xlsm").unwrap(), ImportFileKind::Xlsx);
        assert_eq!(ImportFileKind::Xlsx.label(), "xlsx");
    }

    #[test]
    fn parse_import_bytes_routes_xlsx() {
        let bytes = sample_xlsx_bytes();
        let parsed = parse_import_bytes(ImportFileKind::Xlsx, &bytes, 10).unwrap();
        assert_eq!(parsed.columns, vec!["id", "name", "score", "active"]);
    }

    #[test]
    fn parses_csv_headers_and_preview_rows() {
        let parsed = parse_csv_bytes(b"id,name,active\n1,Ada,true\n2,,false\n", 10).unwrap();
        assert_eq!(parsed.columns, vec!["id", "name", "active"]);
        assert_eq!(parsed.total_rows, 2);
        assert_eq!(parsed.rows[0], vec![json!("1"), json!("Ada"), json!("true")]);
        // 空字段 → NULL
        assert_eq!(parsed.rows[1], vec![json!("2"), Value::Null, json!("false")]);
    }

    #[test]
    fn preview_limit_truncates_rows_but_counts_total() {
        let parsed = parse_csv_bytes(b"id\n1\n2\n3\n4\n", 2).unwrap();
        assert_eq!(parsed.rows.len(), 2);
        assert_eq!(parsed.total_rows, 4);
    }

    #[test]
    fn normalizes_empty_header_to_column_n() {
        let parsed = parse_csv_bytes(b"id,,c\n1,2,3\n", 10).unwrap();
        assert_eq!(parsed.columns, vec!["id", "column_2", "c"]);
    }

    #[test]
    fn parses_tsv_with_tab_delimiter() {
        let parsed = parse_delimited_bytes(b"id\tname\n1\tAda\n", b'\t', 10).unwrap();
        assert_eq!(parsed.columns, vec!["id", "name"]);
        assert_eq!(parsed.rows[0], vec![json!("1"), json!("Ada")]);
    }

    #[test]
    fn parses_json_array_of_objects_with_union_columns() {
        let parsed = parse_json_bytes(br#"[{"id":1,"name":"Ada"},{"id":2,"active":true}]"#, 10).unwrap();
        assert_eq!(parsed.columns, vec!["id", "name", "active"]);
        assert_eq!(parsed.total_rows, 2);
        assert_eq!(parsed.rows[0], vec![json!(1), json!("Ada"), Value::Null]);
        assert_eq!(parsed.rows[1], vec![json!(2), Value::Null, json!(true)]);
    }

    #[test]
    fn parses_json_array_of_arrays_with_indexed_columns() {
        let parsed = parse_json_bytes(br#"[[1,"Ada"],[2,"Linus"]]"#, 10).unwrap();
        assert_eq!(parsed.columns, vec!["column_1", "column_2"]);
        assert_eq!(parsed.rows[1], vec![json!(2), json!("Linus")]);
    }

    #[test]
    fn json_single_object_is_one_row() {
        let parsed = parse_json_bytes(br#"{"id":7}"#, 10).unwrap();
        assert_eq!(parsed.columns, vec!["id"]);
        assert_eq!(parsed.total_rows, 1);
    }

    #[test]
    fn empty_json_array_errors() {
        assert!(parse_json_bytes(b"[]", 10).is_err());
    }

    #[test]
    fn mapping_skips_empty_targets_and_reorders() {
        let data = ParsedImportFile {
            binary_cells: None,
            columns: vec!["id".into(), "name".into(), "junk".into()],
            rows: vec![],
            total_rows: 0,
        };
        let mappings = vec![
            ImportColumnMapping { source_column: "id".into(), target_column: "user_id".into() },
            ImportColumnMapping { source_column: "junk".into(), target_column: "".into() },
            ImportColumnMapping { source_column: "name".into(), target_column: "display_name".into() },
        ];
        let mapped = mapping_indexes(&data, &mappings).unwrap();
        assert_eq!(mapped, vec![(0, "user_id".to_string()), (1, "display_name".to_string())]);
    }

    #[test]
    fn mapping_rejects_unknown_source_and_duplicate_target() {
        let data = ParsedImportFile { binary_cells: None, columns: vec!["a".into(), "b".into()], rows: vec![], total_rows: 0 };
        assert!(mapping_indexes(
            &data,
            &[ImportColumnMapping { source_column: "nope".into(), target_column: "x".into() }]
        )
        .is_err());
        assert!(mapping_indexes(
            &data,
            &[
                ImportColumnMapping { source_column: "a".into(), target_column: "dup".into() },
                ImportColumnMapping { source_column: "b".into(), target_column: "dup".into() },
            ]
        )
        .is_err());
    }

    #[test]
    fn mapping_all_skipped_errors() {
        let data = ParsedImportFile { binary_cells: None, columns: vec!["a".into()], rows: vec![], total_rows: 0 };
        assert!(mapping_indexes(
            &data,
            &[ImportColumnMapping { source_column: "a".into(), target_column: "".into() }]
        )
        .is_err());
    }

    #[test]
    fn builds_batched_inserts_from_mapped_columns() {
        let data = ParsedImportFile {
            binary_cells: None,
            columns: vec!["id".into(), "name".into(), "ignored".into()],
            rows: vec![
                vec![json!("1"), json!("Ada"), json!("x")],
                vec![json!("2"), json!("O'Hara"), json!("y")],
                vec![json!("3"), Value::Null, json!("z")],
            ],
            total_rows: 3,
        };
        let mappings = vec![
            ImportColumnMapping { source_column: "id".into(), target_column: "user_id".into() },
            ImportColumnMapping { source_column: "name".into(), target_column: "display_name".into() },
        ];
        let batches = build_import_insert_batches(
            DatabaseType::Postgres,
            true,
            Some("public"),
            "users",
            &data,
            &mappings,
            2,
        )
        .unwrap();
        assert_eq!(
            batches,
            vec![
                ImportSqlBatch {
                    sql: r#"INSERT INTO "public"."users" ("user_id", "display_name") VALUES ('1', 'Ada'), ('2', 'O''Hara');"#.to_string(),
                    row_count: 2,
                },
                ImportSqlBatch {
                    sql: r#"INSERT INTO "public"."users" ("user_id", "display_name") VALUES ('3', NULL);"#.to_string(),
                    row_count: 1,
                },
            ]
        );
    }

    #[test]
    fn mysql_inserts_use_backtick_quoting() {
        let data = ParsedImportFile {
            binary_cells: None,
            columns: vec!["id".into()],
            rows: vec![vec![json!("1")]],
            total_rows: 1,
        };
        let mappings = vec![ImportColumnMapping { source_column: "id".into(), target_column: "id".into() }];
        let batches =
            build_import_insert_batches(DatabaseType::Mysql, false, None, "t", &data, &mappings, 500).unwrap();
        assert_eq!(batches[0].sql, "INSERT INTO `t` (`id`) VALUES ('1');");
    }

    #[test]
    fn zero_batch_size_falls_back_to_one_per_statement() {
        let data = ParsedImportFile {
            binary_cells: None,
            columns: vec!["id".into()],
            rows: vec![vec![json!("1")], vec![json!("2")]],
            total_rows: 2,
        };
        let mappings = vec![ImportColumnMapping { source_column: "id".into(), target_column: "id".into() }];
        let batches =
            build_import_insert_batches(DatabaseType::Sqlite, false, None, "t", &data, &mappings, 0).unwrap();
        assert_eq!(batches.len(), 2);
    }

    #[test]
    fn truncate_sql_uses_delete_on_sqlite() {
        assert_eq!(truncate_sql(DatabaseType::Sqlite, false, None, "t"), "DELETE FROM \"t\"");
        assert_eq!(truncate_sql(DatabaseType::Mysql, false, None, "t"), "DELETE FROM `t`");
    }

    #[test]
    fn target_column_with_injection_chars_is_escaped() {
        // 防注入回归：目标列名含反引号/双引号/分号时，quote_ident 必须转义，
        // 生成的 SQL 不能因此被截断或注入额外语句。
        let data = ParsedImportFile {
            binary_cells: None,
            columns: vec!["id".into()],
            rows: vec![vec![json!("1")]],
            total_rows: 1,
        };
        // 双引号方言（Postgres）：目标列含双引号 + 分号注入尝试。
        let pg_mappings = vec![ImportColumnMapping {
            source_column: "id".into(),
            target_column: r#"evil"; DROP TABLE users;--"#.into(),
        }];
        let pg = build_import_insert_batches(
            DatabaseType::Postgres, false, None, "t", &data, &pg_mappings, 500,
        )
        .unwrap();
        // 双引号被加倍转义为 ""，整个列名仍被包在一对引号内 → 不会逃逸出标识符。
        assert_eq!(
            pg[0].sql,
            r#"INSERT INTO "t" ("evil""; DROP TABLE users;--") VALUES ('1');"#
        );

        // 反引号方言（MySQL）：目标列含反引号。
        let my_mappings = vec![ImportColumnMapping {
            source_column: "id".into(),
            target_column: "ev`il".into(),
        }];
        let my = build_import_insert_batches(
            DatabaseType::Mysql, false, None, "t", &data, &my_mappings, 500,
        )
        .unwrap();
        assert_eq!(my[0].sql, "INSERT INTO `t` (`ev``il`) VALUES ('1');");
    }

    #[test]
    fn import_size_guard_rejects_oversize_files() {
        // 超过上限的文件应被拒绝（避免一次性把整文件 + 展开行同时驻留堆）。
        assert!(check_import_size(MAX_IMPORT_BYTES).is_ok());
        assert!(check_import_size(MAX_IMPORT_BYTES + 1).is_err());
        assert!(check_import_size(0).is_ok());
    }

    #[test]
    fn transaction_keywords_match_dialect() {
        // 支持事务的引擎用 BEGIN/COMMIT/ROLLBACK 包裹 truncate + INSERT。
        let (begin, commit, rollback) = transaction_keywords(DatabaseType::Sqlserver);
        assert_eq!((begin, commit, rollback), ("BEGIN TRANSACTION", "COMMIT", "ROLLBACK"));
        let (begin, _, _) = transaction_keywords(DatabaseType::Postgres);
        assert_eq!(begin, "BEGIN");
    }

    #[test]
    fn truncate_no_rollback_warning_only_for_non_transactional() {
        // 不支持事务的引擎（ClickHouse 等）在 truncate 模式下必须给出「无回滚」告警。
        assert!(truncate_no_rollback_warning(DatabaseType::Clickhouse).is_some());
        assert!(truncate_no_rollback_warning(DatabaseType::Redis).is_some());
        // 支持事务的引擎不需要告警（会被事务包裹）。
        assert!(truncate_no_rollback_warning(DatabaseType::Postgres).is_none());
        assert!(truncate_no_rollback_warning(DatabaseType::Sqlite).is_none());
    }

    // ── WU-14 L1 Tests ───────────────────────────────────────────────────────

    #[test]
    fn gb18030_four_byte_hanzi_across_64kib_chunk_boundary() {
        // Place a 4-byte GB18030 character (𠮷 U+20BB7 = 0x95 0x34 0xb2 0x35) straddling
        // the 65,536-byte (64 KiB) boundary at offsets 65533, 65534, and 65535.
        for cut in [1usize, 2, 3] {
            let mut text = String::from("id,name\n");
            let prefix_target = 65_536 - cut - "1,".len();
            text.push_str("1,");
            text.push_str(&"a".repeat(prefix_target - text.len() + 2));
            // Align exact byte offset of 𠮷 in GB18030 to 65_536 - cut
            let (prefix_bytes, _, _) = encoding_rs::GB18030.encode(&text);
            let mut raw = prefix_bytes.into_owned();
            raw.truncate(65_536 - cut);
            // Ensure valid ASCII prefix before the 4-byte char
            let header = b"id,name\n1,";
            raw[..header.len()].copy_from_slice(header);
            for b in &mut raw[header.len()..] {
                *b = b'a';
            }
            let (single_char, _, _) = encoding_rs::GB18030.encode("𠮷");
            assert_eq!(single_char.len(), 4);
            let (char_bytes, _, _) = encoding_rs::GB18030.encode("𠮷中文测试\n2,末行𠮷\n");
            assert_eq!(&char_bytes[..4], &[0x95, 0x34, 0xb2, 0x35]);
            raw.extend_from_slice(&char_bytes);

            let opts = ImportParseOptions {
                encoding: Some("gb18030".into()),
                ..Default::default()
            };
            let parsed = parse_import_bytes_with_options(ImportFileKind::Csv, &raw, 10, Some(&opts))
                .expect("GB18030 4-byte char crossing 64 KiB boundary must decode cleanly");
            assert_eq!(parsed.columns, vec!["id", "name"]);
            assert_eq!(parsed.total_rows, 2);
            let row0_name = parsed.rows[0][1].as_str().unwrap();
            assert!(row0_name.ends_with("𠮷中文测试"), "cut={cut} corrupted boundary char");
            assert_eq!(parsed.rows[1], vec![json!("2"), json!("末行𠮷")]);
        }

        // Also verify GBK and Shift_JIS
        let (gbk_bytes, _, _) = encoding_rs::GBK.encode("编号,名称\n1,杭州\n");
        let gbk = parse_import_bytes_with_options(
            ImportFileKind::Csv,
            &gbk_bytes,
            10,
            Some(&ImportParseOptions { encoding: Some("gbk".into()), ..Default::default() }),
        )
        .unwrap();
        assert_eq!(gbk.columns, vec!["编号", "名称"]);
        assert_eq!(gbk.rows[0], vec![json!("1"), json!("杭州")]);

        let (sjis_bytes, _, _) = encoding_rs::SHIFT_JIS.encode("id,city\n1,東京\n");
        let sjis = parse_import_bytes_with_options(
            ImportFileKind::Csv,
            &sjis_bytes,
            10,
            Some(&ImportParseOptions { encoding: Some("shift_jis".into()), ..Default::default() }),
        )
        .unwrap();
        assert_eq!(sjis.rows[0], vec![json!("1"), json!("東京")]);
    }

    #[test]
    fn utf16le_bom_and_end_row_range_work_accurately() {
        let text = "id,name\n1,第一\n2,第二\n3,第三\n4,第四\n";
        let mut raw = vec![0xffu8, 0xfe];
        for unit in text.encode_utf16() {
            raw.extend_from_slice(&unit.to_le_bytes());
        }
        let opts = ImportParseOptions {
            encoding: Some("utf-16le".into()),
            header_row: 1,
            data_start_row: Some(3),
            end_row: Some(4),
            ..Default::default()
        };
        let parsed = parse_import_bytes_with_options(ImportFileKind::Csv, &raw, 10, Some(&opts)).unwrap();
        assert_eq!(parsed.columns, vec!["id", "name"]);
        assert_eq!(parsed.total_rows, 2);
        assert_eq!(parsed.rows, vec![vec![json!("2"), json!("第二")], vec![json!("3"), json!("第三")]]);
    }

    #[test]
    fn infers_column_types_from_first_100_rows_and_builds_ddl() {
        let mut rows = Vec::new();
        for i in 1..=120 {
            rows.push(vec![
                json!(i.to_string()),
                json!(if i == 1 { "9223372036854775000" } else { "42" }),
                json!(if i % 2 == 0 { "12.5" } else { "10" }),
                json!(if i % 2 == 0 { "true" } else { "false" }),
                json!("2026-12-12"),
                json!("2026-12-12T10:30:00Z"),
                if i == 5 { Value::Null } else { json!("00123") },
                // Row 105 has non-integer text, which is BEYOND the 100-row inference sample!
                json!(if i > 100 { "beyond-100-text" } else { "7" }),
            ]);
        }
        let cols = vec![
            "id".into(), "big_id".into(), "amount".into(), "active".into(),
            "birth_date".into(), "created_at".into(), "zip_code".into(), "sampled_int".into(),
        ];
        let inferred = infer_columns_from_sample(DatabaseType::Postgres, &cols, &rows);
        assert_eq!(inferred[0].inferred_type, InferredType::Integer);
        assert_eq!(inferred[0].sql_type, "INTEGER");
        assert!(!inferred[0].nullable);
        assert_eq!(inferred[1].inferred_type, InferredType::BigInt);
        assert_eq!(inferred[1].sql_type, "BIGINT");
        assert_eq!(inferred[2].inferred_type, InferredType::Double);
        assert_eq!(inferred[2].sql_type, "DOUBLE PRECISION");
        assert_eq!(inferred[3].inferred_type, InferredType::Boolean);
        assert_eq!(inferred[4].inferred_type, InferredType::Date);
        assert_eq!(inferred[5].inferred_type, InferredType::Timestamp);
        assert_eq!(inferred[6].inferred_type, InferredType::Text);
        assert!(inferred[6].nullable);
        assert_eq!(inferred[7].inferred_type, InferredType::Integer);

        let ddl = build_inferred_create_table_ddl(
            DatabaseType::Postgres,
            true,
            Some("public"),
            "imported_orders",
            &inferred,
        )
        .unwrap();
        assert!(ddl.contains(r#"CREATE TABLE "public"."imported_orders""#));
        assert!(ddl.contains(r#""id" INTEGER NOT NULL"#));
        assert!(ddl.contains(r#""zip_code" TEXT"#));
    }

    #[test]
    fn error_rows_cap_at_1000_and_export_rfc4180_csv() {
        let mut collector = ImportErrorCollector::new(MAX_IMPORT_ERROR_ROWS);
        for i in 1..=1250 {
            collector.push(i, format!("duplicate key \"{i}\""), vec![json!(i), json!("a,b")]);
        }
        assert_eq!(collector.total_failed, 1250);
        assert_eq!(collector.rows.len(), 1000);
        assert!(collector.truncated);

        let csv_out = build_error_rows_csv(&["id".into(), "note".into()], &collector.rows).unwrap();
        let mut lines = csv_out.lines();
        assert_eq!(lines.next().unwrap(), "row_number,error,id,note");
        assert_eq!(lines.next().unwrap(), r#"1,"duplicate key ""1""",1,"a,b""#);
        assert_eq!(csv_out.lines().count(), 1001);
    }

    #[test]
    fn fingerprint_binds_encoding_sheet_and_end_row() {
        let csv_bytes = b"id,name\n1,a\n2,b\n";
        let fp_default = import_fingerprint(ImportFileKind::Csv, csv_bytes, None).unwrap();
        let fp_gbk = import_fingerprint(
            ImportFileKind::Csv,
            csv_bytes,
            Some(&ImportParseOptions { encoding: Some("gbk".into()), ..Default::default() }),
        )
        .unwrap();
        let fp_end = import_fingerprint(
            ImportFileKind::Csv,
            csv_bytes,
            Some(&ImportParseOptions { end_row: Some(2), ..Default::default() }),
        )
        .unwrap();
        assert_ne!(fp_default, fp_gbk);
        assert_ne!(fp_default, fp_end);
        // sheetName on CSV must be rejected
        assert!(resolve_import_options(
            ImportFileKind::Csv,
            Some(&ImportParseOptions { sheet_name: Some("Sheet1".into()), ..Default::default() }),
        )
        .is_err());
    }

    #[test]
    fn excel_multi_sheet_and_row_range_selection() {
        use std::io::Write;
        // Construct a minimal valid two-sheet .xlsx archive in memory.
        let mut cursor = Cursor::new(Vec::new());
        {
            let mut z = zip::ZipWriter::new(&mut cursor);
            let opts = zip::write::SimpleFileOptions::default();
            z.start_file("[Content_Types].xml", opts).unwrap();
            z.write_all(br#"<?xml version="1.0" encoding="UTF-8"?>
<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types">
  <Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/>
  <Default Extension="xml" ContentType="application/xml"/>
  <Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/>
  <Override PartName="/xl/worksheets/sheet1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/>
  <Override PartName="/xl/worksheets/sheet2.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/>
</Types>"#).unwrap();
            z.start_file("_rels/.rels", opts).unwrap();
            z.write_all(br#"<?xml version="1.0" encoding="UTF-8"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.xml"/>
</Relationships>"#).unwrap();
            z.start_file("xl/workbook.xml", opts).unwrap();
            z.write_all(br#"<?xml version="1.0" encoding="UTF-8"?>
<workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">
  <sheets>
    <sheet name="Summary" sheetId="1" r:id="rId1"/>
    <sheet name="Orders" sheetId="2" r:id="rId2"/>
  </sheets>
</workbook>"#).unwrap();
            z.start_file("xl/_rels/workbook.xml.rels", opts).unwrap();
            z.write_all(br#"<?xml version="1.0" encoding="UTF-8"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/>
  <Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet2.xml"/>
</Relationships>"#).unwrap();
            z.start_file("xl/worksheets/sheet1.xml", opts).unwrap();
            z.write_all(br#"<?xml version="1.0" encoding="UTF-8"?>
<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><sheetData>
  <row r="1"><c r="A1" t="inlineStr"><is><t>k</t></is></c></row>
  <row r="2"><c r="A2" t="inlineStr"><is><t>v</t></is></c></row>
</sheetData></worksheet>"#).unwrap();
            z.start_file("xl/worksheets/sheet2.xml", opts).unwrap();
            z.write_all(br#"<?xml version="1.0" encoding="UTF-8"?>
<worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main"><sheetData>
  <row r="1"><c r="A1" t="inlineStr"><is><t>Banner</t></is></c></row>
  <row r="2"><c r="A2" t="inlineStr"><is><t>id</t></is></c><c r="B2" t="inlineStr"><is><t>item</t></is></c></row>
  <row r="3"><c r="A3"><v>1</v></c><c r="B3" t="inlineStr"><is><t>first</t></is></c></row>
  <row r="4"><c r="A4"><v>2</v></c><c r="B4" t="inlineStr"><is><t>second</t></is></c></row>
  <row r="5"><c r="A5"><v>3</v></c><c r="B5" t="inlineStr"><is><t>third</t></is></c></row>
</sheetData></worksheet>"#).unwrap();
            z.finish().unwrap();
        }
        let xlsx_bytes = cursor.into_inner();
        let default_parsed = parse_import_bytes_detailed(ImportFileKind::Xlsx, &xlsx_bytes, 10, None).unwrap();
        assert_eq!(default_parsed.sheet_names, Some(vec!["Summary".into(), "Orders".into()]));
        assert_eq!(default_parsed.active_sheet.as_deref(), Some("Summary"));

        let opts = ImportParseOptions {
            sheet_name: Some("Orders".into()),
            header_row: 2,
            data_start_row: Some(3),
            end_row: Some(4),
            ..Default::default()
        };
        let orders = parse_import_bytes_detailed(ImportFileKind::Xlsx, &xlsx_bytes, 10, Some(&opts)).unwrap();
        assert_eq!(orders.active_sheet.as_deref(), Some("Orders"));
        assert_eq!(orders.file.columns, vec!["id", "item"]);
        assert_eq!(orders.file.total_rows, 2);
        assert_eq!(orders.file.rows, vec![vec![json!(1.0), json!("first")], vec![json!(2.0), json!("second")]]);

        // Unknown sheet errors cleanly
        let bad_opts = ImportParseOptions { sheet_name: Some("Missing".into()), ..Default::default() };
        assert!(parse_import_bytes_with_options(ImportFileKind::Xlsx, &xlsx_bytes, 10, Some(&bad_opts)).is_err());
    }

    #[test]
    fn conflict_strategy_generates_skip_and_upsert_sql() {
        let data = ParsedImportFile {
            binary_cells: None,
            columns: vec!["id".into(), "name".into()],
            rows: vec![vec![json!("1"), json!("Ada")]],
            total_rows: 1,
        };
        let mappings = vec![
            ImportColumnMapping { source_column: "id".into(), target_column: "id".into() },
            ImportColumnMapping { source_column: "name".into(), target_column: "name".into() },
        ];
        let pg_skip = build_import_write_batches(
            DatabaseType::Postgres, true, Some("public"), "users", &data, &mappings, 10,
            ImportConflictStrategy::Skip, &[],
        ).unwrap();
        assert!(pg_skip[0].sql.contains("ON CONFLICT DO NOTHING"));

        let pg_upsert = build_import_write_batches(
            DatabaseType::Postgres, true, Some("public"), "users", &data, &mappings, 10,
            ImportConflictStrategy::Upsert, &["id".into()],
        ).unwrap();
        assert!(pg_upsert[0].sql.contains(r#"ON CONFLICT ("id") DO UPDATE SET "name" = EXCLUDED."name""#));

        let my_skip = build_import_write_batches(
            DatabaseType::Mysql, false, None, "users", &data, &mappings, 10,
            ImportConflictStrategy::Skip, &[],
        ).unwrap();
        assert!(my_skip[0].sql.starts_with("INSERT IGNORE INTO"));

        let my_upsert = build_import_write_batches(
            DatabaseType::Mysql, false, None, "users", &data, &mappings, 10,
            ImportConflictStrategy::Upsert, &["id".into()],
        ).unwrap();
        assert!(my_upsert[0].sql.contains("ON DUPLICATE KEY UPDATE `name` = VALUES(`name`)"));
    }
}
