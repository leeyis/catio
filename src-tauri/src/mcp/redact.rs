//! MCP 审计日志与进度摘要统一脱敏模块（Desktop 文件日志 + Live Log + Server WS 共用）。
//!
//! 设计约束：
//! - 所有正则采用 `OnceLock<Regex>` 静态编译（Rust `regex` 线性 NFA，无 ReDoS 风险）；
//! - 严格遵循「先脱敏、后截断（8 KiB）」顺序，PEM 私钥正则同时匹配 `END` 与串尾 `$`，
//!   避免截断边界切掉闭合标签导致私钥半段泄露；
//! - 对命令类工具的结构化 JSON `output`，优先缩减内部 `stdout`/`stderr` 字段保持合法 JSON，
//!   使前端 `McpLogPanel` 能继续解码 ANSI 着色与状态摘要。

use std::sync::OnceLock;

use regex::Regex;
use serde_json::{json, Value};

use crate::ssh::exec::utf8_safe_prefix_len;

/// 审计日志单条 `output` 的字节上限（先脱敏后截断）。
pub const MAX_LOG_OUTPUT_BYTES: usize = 8 * 1024;
/// 审计日志 `args` 单个字符串字段上限。
const MAX_LOG_ARG_FIELD_BYTES: usize = 4 * 1024;

struct RedactPatterns {
    pem: Regex,
    auth_header: Regex,
    api_key_header: Regex,
    env_assign: Regex,
    curl_user: Regex,
    sshpass: Regex,
    url_creds: Regex,
    query_secret: Regex,
    json_secret: Regex,
}

fn patterns() -> &'static RedactPatterns {
    static PATS: OnceLock<RedactPatterns> = OnceLock::new();
    PATS.get_or_init(|| RedactPatterns {
        // 同时匹配闭合标签或文本结尾 `$`，防止半段 PEM 私钥绕过脱敏。
        pem: Regex::new(
            r"(?s)-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----.*?(?:-----END [A-Z0-9 ]*PRIVATE KEY-----|$)",
        )
        .expect("pem regex"),
        auth_header: Regex::new(r"(?i)(Authorization\s*:\s*(?:Bearer|Basic|Token)\s+)[^\s\x22'\r\n]+")
            .expect("auth header regex"),
        api_key_header: Regex::new(r"(?i)(X-Api-Key\s*:\s*)[^\s\x22'\r\n]+")
            .expect("api key header regex"),
        // 环境变量赋值（覆盖 PASSWORD/PGPASSWORD/MYSQL_PWD/TOKEN/SECRET/API_KEY/ACCESS_KEY/PRIVATE_KEY/PASSPHRASE），
        // 引号同时允许匹配结尾 `$`，防止长输出在引号闭合前被截断导致密文漏网。
        env_assign: Regex::new(
            r#"(?i)\b((?:[A-Z0-9_]*(?:PASSWORD|PASSWD|MYSQL_PWD|SECRET|TOKEN|API_KEY|APIKEY|ACCESS_KEY|PRIVATE_KEY|PASSPHRASE))\s*=\s*)(?:"[^"]*(?:"|$)|'[^']*(?:'|$)|[^\s;&|"'`]+)"#,
        )
        .expect("env assign regex"),
        curl_user: Regex::new(
            r#"(?i)((?:\s|^)(?:-u|--user)(?:\s+|=))(?:"[^"]*(?:"|$)|'[^']*(?:'|$)|[^\s]+)"#,
        )
        .expect("curl user regex"),
        sshpass: Regex::new(
            r#"(?i)(sshpass\s+-p\s*)(?:"[^"]*(?:"|$)|'[^']*(?:'|$)|[^\s]+)"#,
        )
        .expect("sshpass regex"),
        url_creds: Regex::new(r"([a-zA-Z][a-zA-Z0-9+.-]*://[^/\s:@]*:)[^/\s]+(@)")
            .expect("url creds regex"),
        query_secret: Regex::new(
            r"(?i)([?&](?:token|api_key|apikey|access_token|secret|password|passphrase)=)[^&#\s\x22']+",
        )
        .expect("query secret regex"),
        json_secret: Regex::new(
            r#"(?i)("(?:password|passwd|secret|token|apiKey|api_key|accessToken|access_token|privateKey|private_key|passphrase)"\s*:\s*")([^"\\]*(?:\\.[^"\\]*)*)("|$)"#,
        )
        .expect("json secret regex"),
    })
}

/// 对任意文本执行线性时间凭据脱敏。
pub fn redact_text(input: &str) -> String {
    if input.is_empty() {
        return String::new();
    }
    let p = patterns();
    let s = p.pem.replace_all(input, "[REDACTED PRIVATE KEY]");
    let s = p.auth_header.replace_all(&s, "${1}[REDACTED]");
    let s = p.api_key_header.replace_all(&s, "${1}[REDACTED]");
    let s = p.env_assign.replace_all(&s, "${1}[REDACTED]");
    let s = p.curl_user.replace_all(&s, "${1}[REDACTED]");
    let s = p.sshpass.replace_all(&s, "${1}[REDACTED]");
    let s = p.url_creds.replace_all(&s, "${1}[REDACTED]${2}");
    let s = p.query_secret.replace_all(&s, "${1}[REDACTED]");
    let s = p.json_secret.replace_all(&s, "${1}[REDACTED]${3}");
    s.into_owned()
}

/// 按 UTF-8 安全边界将字符串截断到不超过 `max_bytes`，超出时追加省略后缀。
pub fn truncate_utf8(input: &str, max_bytes: usize) -> String {
    if input.len() <= max_bytes {
        return input.to_string();
    }
    let omitted = input.len().saturating_sub(max_bytes);
    let suffix = format!("…[truncated {omitted} bytes]");
    if max_bytes <= suffix.len() {
        let cut = utf8_safe_prefix_len(&input.as_bytes()[..max_bytes]);
        return String::from_utf8_lossy(&input.as_bytes()[..cut]).into_owned();
    }
    let keep = max_bytes - suffix.len();
    let cut = utf8_safe_prefix_len(&input.as_bytes()[..keep]);
    let mut out = String::from_utf8_lossy(&input.as_bytes()[..cut]).into_owned();
    out.push_str(&suffix);
    out
}

/// 对工具调用参数进行脱敏与大小收敛（供审计文件日志和实时日志共用）。
pub fn sanitize_tool_args(tool: &str, args: &Value) -> Value {
    let Some(obj) = args.as_object() else {
        return sanitize_generic_value(args);
    };
    let mut out = serde_json::Map::with_capacity(obj.len());
    for (k, v) in obj {
        match (tool, k.as_str()) {
            // 环境变量 value 无论名字一律打码（防漏掉自定义密钥名）
            (_, "env") => {
                if let Some(env_map) = v.as_object() {
                    let mut masked = serde_json::Map::with_capacity(env_map.len());
                    for ek in env_map.keys() {
                        masked.insert(ek.clone(), Value::String("[REDACTED]".into()));
                    }
                    out.insert(k.clone(), Value::Object(masked));
                } else {
                    out.insert(k.clone(), Value::String("[REDACTED]".into()));
                }
            }
            // stdin / 大段写入与编辑文本：仅记录字节数，绝不落盘明文
            (_, "stdin") => {
                let bytes = v.as_str().map(str::len).unwrap_or(0);
                out.insert(k.clone(), Value::String(format!("[redacted stdin: {bytes} bytes]")));
            }
            ("write_remote_file", "content")
            | ("edit_remote_file", "oldText")
            | ("edit_remote_file", "newText") => {
                let bytes = v.as_str().map(str::len).unwrap_or(0);
                out.insert(
                    k.clone(),
                    Value::String(format!("[redacted {k}: {bytes} bytes]")),
                );
            }
            _ => {
                out.insert(k.clone(), sanitize_generic_value(v));
            }
        }
    }
    let result = Value::Object(out);
    cap_sanitized_args_value(result)
}

/// 整对象序列化大小封顶（≤ `MAX_LOG_OUTPUT_BYTES` = 8 KiB），防止如 50k 行 `insert_rows`
/// 这类合法大数组参数一次冲毁 2 MiB 滚动审计日志。
fn cap_sanitized_args_value(val: Value) -> Value {
    let Ok(serialized) = serde_json::to_string(&val) else {
        return val;
    };
    if serialized.len() <= MAX_LOG_OUTPUT_BYTES {
        return val;
    }
    let original_bytes = serialized.len();
    // 预留包装字段与 JSON 转义开销，保证最终 JSON 序列化总长 <= MAX_LOG_OUTPUT_BYTES。
    let preview_cap = (MAX_LOG_OUTPUT_BYTES.saturating_sub(128)) / 2;
    json!({
        "_truncated": true,
        "_originalBytes": original_bytes,
        "preview": truncate_utf8(&serialized, preview_cap),
    })
}

fn sanitize_generic_value(v: &Value) -> Value {
    match v {
        Value::String(s) => Value::String(truncate_utf8(&redact_text(s), MAX_LOG_ARG_FIELD_BYTES)),
        Value::Array(arr) => Value::Array(arr.iter().map(sanitize_generic_value).collect()),
        Value::Object(map) => {
            let mut m = serde_json::Map::with_capacity(map.len());
            for (k, val) in map {
                let low = k.to_ascii_lowercase();
                if low.contains("password")
                    || low.contains("secret")
                    || low.contains("token")
                    || low.contains("passphrase")
                    || low.contains("privatekey")
                    || low.contains("private_key")
                {
                    m.insert(k.clone(), Value::String("[REDACTED]".into()));
                } else {
                    m.insert(k.clone(), sanitize_generic_value(val));
                }
            }
            Value::Object(m)
        }
        other => other.clone(),
    }
}

/// 对工具输出执行「先脱敏、后截断（8 KiB）」：
/// - `read_remote_file` 仅保留元数据摘要，不把文件内容写入审计日志；
/// - 命令类工具结构化 JSON 保持为合法 JSON（优先缩减内部 `stdout`/`stderr`）；
/// - 普通文本先脱敏再截断到 `MAX_LOG_OUTPUT_BYTES`。
pub fn sanitize_tool_output(tool: &str, raw: &str) -> String {
    if tool == "read_remote_file" {
        if let Ok(mut v) = serde_json::from_str::<Value>(raw) {
            if let Some(obj) = v.as_object_mut() {
                if let Some(content) = obj.get("content").and_then(Value::as_str) {
                    let bytes = content.len();
                    obj.insert(
                        "content".into(),
                        Value::String(format!("[redacted file content: {bytes} bytes]")),
                    );
                }
                if let Ok(s) = serde_json::to_string(&v) {
                    return truncate_utf8(&redact_text(&s), MAX_LOG_OUTPUT_BYTES);
                }
            }
        }
    }

    if matches!(tool, "execute_command" | "poll_command" | "cancel_command") {
        if let Some(sanitized_json) = sanitize_command_json_output(raw, MAX_LOG_OUTPUT_BYTES) {
            return sanitized_json;
        }
    }

    truncate_utf8(&redact_text(raw), MAX_LOG_OUTPUT_BYTES)
}

fn sanitize_command_json_output(raw: &str, max_bytes: usize) -> Option<String> {
    let mut v: Value = serde_json::from_str(raw).ok()?;
    let obj = v.as_object_mut()?;
    if !obj.get("status").is_some_and(Value::is_string) {
        return None;
    }

    // 1. 先对全部字符串字段做脱敏（确保截断前已完成脱敏，避免半段泄露）。
    for key in ["stdout", "stderr", "hint", "error"] {
        if let Some(s) = obj.get(key).and_then(Value::as_str) {
            let red = redact_text(s);
            obj.insert(key.into(), Value::String(red));
        }
    }

    let serialized = serde_json::to_string(&*obj).ok()?;
    if serialized.len() <= max_bytes {
        return Some(serialized);
    }

    // 2. 超限：计算不含 stdout/stderr 的骨架大小，把剩余预算公平分给 stdout/stderr。
    let stdout = obj
        .get("stdout")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let stderr = obj
        .get("stderr")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();

    if obj.contains_key("stdout") {
        obj.insert("stdout".into(), Value::String(String::new()));
    }
    if obj.contains_key("stderr") {
        obj.insert("stderr".into(), Value::String(String::new()));
    }
    let skeleton_len = serde_json::to_string(&*obj).ok()?.len();
    // 预留 JSON 转义膨胀系数与少量余量（ANSI `\u001b` / `\n` 序列化后可能膨胀）。
    let budget = max_bytes.saturating_sub(skeleton_len).saturating_sub(64);
    let raw_budget = budget / 2; // 保守估算转义膨胀，随后按需微调

    let (out_cap, err_cap) = match (!stdout.is_empty(), !stderr.is_empty()) {
        (true, true) => (raw_budget * 2 / 3, raw_budget / 3),
        (true, false) => (raw_budget, 0),
        (false, true) => (0, raw_budget),
        (false, false) => (0, 0),
    };

    if obj.contains_key("stdout") {
        obj.insert("stdout".into(), Value::String(truncate_utf8(&stdout, out_cap)));
    }
    if obj.contains_key("stderr") {
        obj.insert("stderr".into(), Value::String(truncate_utf8(&stderr, err_cap)));
    }
    let mut final_str = serde_json::to_string(&*obj).ok()?;
    if final_str.len() <= max_bytes {
        return Some(final_str);
    }

    // 极端情况（如 hint/error 本身超长或转义高度膨胀）：进一步收敛为紧凑合法 JSON 摘要。
    let summary = json!({
        "status": obj.get("status").cloned().unwrap_or(Value::Null),
        "jobId": obj.get("jobId").cloned().unwrap_or(Value::Null),
        "exitCode": obj.get("exitCode").cloned().unwrap_or(Value::Null),
        "durationMs": obj.get("durationMs").cloned().unwrap_or(Value::Null),
        "stdout": truncate_utf8(&stdout, 256),
        "stderr": truncate_utf8(&stderr, 128),
        "logTruncated": true,
    });
    final_str = serde_json::to_string(&summary).ok()?;
    if final_str.len() <= max_bytes {
        Some(final_str)
    } else {
        Some(truncate_utf8(&final_str, max_bytes))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_common_secret_patterns_and_unclosed_pem() {
        let raw = "PGPASSWORD=supersecret psql postgres://admin:p@ssw0rd@db.internal/app?token=xyz123\n\
                   redis-cli -u redis://:redisPass99@127.0.0.1:6379/0\n\
                   Authorization: Bearer eyJhbGciOiJIUzI1NiJ9.payload.sig\n\
                   X-Api-Key: sk-live-123456\n\
                   curl -u root:myPass https://example.com\n\
                   sshpass -p 's3cr3t!' ssh root@host\n\
                   {\"password\":\"jsonSecret\",\"ok\":true}\n\
                   -----BEGIN OPENSSH PRIVATE KEY-----\nAAAAb3BlbnNzaC1rZXktdjEAAAAACm5vbmU";
        let red = redact_text(raw);
        for leak in [
            "supersecret",
            "p@ssw0rd",
            "redisPass99",
            "xyz123",
            "eyJhbGciOiJIUzI1NiJ9",
            "sk-live-123456",
            "myPass",
            "s3cr3t!",
            "jsonSecret",
            "AAAAb3BlbnNzaC1rZXktdjE",
        ] {
            assert!(!red.contains(leak), "leaked secret '{leak}' in:\n{red}");
        }
        assert!(red.contains("[REDACTED PRIVATE KEY]"));
        assert!(red.contains("[REDACTED]"));
    }

    #[test]
    fn redacts_truncated_unclosed_quoted_secrets_and_caps_huge_args() {
        // 截断导致闭合引号缺失的环境变量/JSON 密钥也必须被脱敏。
        assert!(!redact_text("API_KEY=\"truncatedSecretValue").contains("truncatedSecretValue"));
        assert!(!redact_text("{\"token\":\"unclosedJsonSecret").contains("unclosedJsonSecret"));
        assert!(!redact_text("sshpass -p 'unclosedSshPass").contains("unclosedSshPass"));

        // 超大数组参数（如 5000 行 insert_rows）整对象封顶 ≤ 8 KiB，且先脱敏再截断。
        let rows: Vec<Value> = (0..2000)
            .map(|i| json!({ "id": i, "password": format!("row-secret-{i}"), "note": "x".repeat(20) }))
            .collect();
        let huge = json!({ "table": "users", "rows": rows });
        let sanitized = sanitize_tool_args("insert_rows", &huge);
        let serialized = serde_json::to_string(&sanitized).unwrap();
        assert!(
            serialized.len() <= MAX_LOG_OUTPUT_BYTES,
            "sanitized huge args len={} must be <= {}",
            serialized.len(),
            MAX_LOG_OUTPUT_BYTES
        );
        assert!(!serialized.contains("row-secret-"));
        assert_eq!(sanitized["_truncated"], true);
    }

    #[test]
    fn sanitize_tool_args_masks_env_stdin_and_file_bodies() {
        let args = json!({
            "cmdString": "MYSQL_PWD=abc123 mysql -e 'select 1'",
            "env": { "CUSTOM_FOO": "topsecret", "PATH": "/usr/bin" },
            "stdin": "secret input bytes"
        });
        let s = sanitize_tool_args("execute_command", &args);
        assert!(!s["cmdString"].as_str().unwrap().contains("abc123"));
        assert_eq!(s["env"]["CUSTOM_FOO"], "[REDACTED]");
        assert_eq!(s["env"]["PATH"], "[REDACTED]");
        assert_eq!(s["stdin"], "[redacted stdin: 18 bytes]");

        let w = sanitize_tool_args(
            "write_remote_file",
            &json!({ "path": "/etc/app.conf", "content": "SECRET=1" }),
        );
        assert_eq!(w["path"], "/etc/app.conf");
        assert_eq!(w["content"], "[redacted content: 8 bytes]");
    }

    #[test]
    fn sanitize_tool_output_keeps_command_json_valid_and_within_cap() {
        let big_out = format!("TOKEN=verysecret999\n{}", "a".repeat(20_000));
        let raw = serde_json::to_string(&json!({
            "status": "completed",
            "exitCode": 0,
            "stdout": big_out,
            "stderr": "warn",
            "durationMs": 123
        }))
        .unwrap();
        let sanitized = sanitize_tool_output("execute_command", &raw);
        assert!(sanitized.len() <= MAX_LOG_OUTPUT_BYTES, "len={}", sanitized.len());
        assert!(!sanitized.contains("verysecret999"));
        let parsed: Value = serde_json::from_str(&sanitized).expect("must stay valid JSON");
        assert_eq!(parsed["status"], "completed");
        assert_eq!(parsed["exitCode"], 0);
    }

    #[test]
    fn sanitize_tool_output_redacts_read_remote_file_content_only() {
        let raw = serde_json::to_string(&json!({
            "content": "PRIVATE_API_KEY=123456\nline2",
            "startLine": 1,
            "endLine": 2,
            "bytesReturned": 28,
            "truncated": false
        }))
        .unwrap();
        let sanitized = sanitize_tool_output("read_remote_file", &raw);
        assert!(!sanitized.contains("PRIVATE_API_KEY"));
        let parsed: Value = serde_json::from_str(&sanitized).unwrap();
        assert_eq!(parsed["startLine"], 1);
        assert_eq!(parsed["bytesReturned"], 28);
        assert!(parsed["content"].as_str().unwrap().contains("28 bytes"));
    }
}
