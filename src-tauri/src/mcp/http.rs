//! MCP Streamable HTTP 传输的共享判定逻辑（transport-agnostic，两个 head 共用）。
//!
//! 背景：MCP 在 `2025-03-26` 用 **Streamable HTTP** 取代了 `2024-11-05` 的 HTTP+SSE
//! （catio 此前只实现后者）。Streamable HTTP 只需**一个** endpoint：`POST /mcp` 的短请求
//! 直接回 `application/json`；当 `tools/call` 超过 [`SSE_UPGRADE_DELAY`] 仍未结束且客户端
//! 声明接受 `text/event-stream` 时，自动升级为 SSE 流并周期性发送保活注释与
//! `notifications/progress`，避免外部客户端/反代在 60~120s 静默期超时切断长耗时命令或传输。
//!
//! 本模块只放**纯函数与轻量传输助手**：协商协议版本、判定 Accept、校验 Origin、构造错误体
//! 与 SSE/进度帧。HTTP 收发留在各 head（桌面手写 tokio，server 用 axum），故这些规则只写一遍、
//! 单测直接覆盖，不需要起监听器。
//!
//! 版本策略：`SUPPORTED` 覆盖 Streamable HTTP 的各修订版；服务端**响应**客户端在
//! `initialize` 里声明的版本（若受支持），否则回落到 [`DEFAULT_VERSION`]。旧客户端
//! （Claude Code / Cursor 目前多为 `2024-11-05`）继续走保留的 SSE 端点，不受影响。

use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use serde_json::{json, Value};

use crate::events::EventSink;

/// `tools/call` 超过此时长且客户端接受 SSE 时，把 `POST /mcp` 升级为 `text/event-stream`。
/// 低于此时长的快调用仍直接回 `application/json`，零额外开销并保持既有调用方兼容。
pub const SSE_UPGRADE_DELAY: Duration = Duration::from_secs(2);

/// SSE 流建立后的保活与进度推送间隔，远低于常见 60s/120s HTTP/反代/MCP 客户端超时。
pub const SSE_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(15);

/// 客户端读端收到 EOF 后，探测其是真断连（会回 RST）还是半关闭 `SHUT_WR` 的间隔。
pub const DISCONNECT_PROBE_DELAY: Duration = Duration::from_millis(200);

/// WHATWG SSE 注释心跳帧：不触发客户端 JSON-RPC 解析，仅刷新 TCP/HTTP 活跃度。
pub const SSE_KEEPALIVE: &str = ": keepalive\n\n";

/// Streamable HTTP 长调用 SSE 升级与心跳配置（生产取默认常量，测试可注入毫秒级时序）。
#[derive(Clone, Copy, Debug)]
pub struct StreamConfig {
    pub sse_upgrade_delay: Duration,
    pub heartbeat_interval: Duration,
    pub disconnect_probe_delay: Duration,
}

impl Default for StreamConfig {
    fn default() -> Self {
        Self {
            sse_upgrade_delay: SSE_UPGRADE_DELAY,
            heartbeat_interval: SSE_HEARTBEAT_INTERVAL,
            disconnect_probe_delay: DISCONNECT_PROBE_DELAY,
        }
    }
}

/// 服务端支持的协议版本，新→旧。`2024-11-05` 仍在内：保留的 SSE 端点用它。
pub const SUPPORTED: &[&str] = &[
    "2026-07-28",
    "2025-11-25",
    "2025-06-18",
    "2025-03-26",
    "2024-11-05",
];

/// 客户端未声明版本时的回落值。
///
/// 取 `2025-03-26` 而非最新：spec 规定「未带 `MCP-Protocol-Version` 头时服务端
/// SHOULD 假定 `2025-03-26`」，且该版本是 Streamable HTTP 的首个修订版——对不声明
/// 版本的客户端做最保守假设，避免我们按新版语义回话而对方读不懂。
pub const DEFAULT_VERSION: &str = "2025-03-26";

/// JSON-RPC「方法不存在」。
pub const CODE_METHOD_NOT_FOUND: i64 = -32601;
/// JSON-RPC 解析失败。
pub const CODE_PARSE_ERROR: i64 = -32700;

/// 协商协议版本：客户端声明的版本受支持则原样采用，否则回落 [`DEFAULT_VERSION`]。
///
/// 不因未知版本报错——这是**响应** `initialize` 的路径，回落比 400 更利于互操作
/// （spec 的 `UnsupportedProtocolVersionError` 属 `2026-07-28` 的协商流程，
/// 我们尚未实现 `server/discover`，故不宣称支持那条路径）。
pub fn negotiate_version(requested: Option<&str>) -> &'static str {
    match requested {
        Some(v) => SUPPORTED
            .iter()
            .find(|s| **s == v)
            .copied()
            .unwrap_or(DEFAULT_VERSION),
        None => DEFAULT_VERSION,
    }
}

/// Streamable HTTP 的 `POST` 是否可用单个 JSON 对象回应。
///
/// spec 要求客户端 `Accept` 同列 `application/json` 与 `text/event-stream`，服务端
/// 二选一。我们恒选 JSON（无 server→client 主动请求，不需要流），故只要对方能收
/// JSON 就行。缺 `Accept` 头按「不挑」处理（宽松：现实中的客户端并不都严格合规）。
pub fn accepts_json(accept: Option<&str>) -> bool {
    match accept {
        None => true,
        Some(a) => {
            let a = a.to_ascii_lowercase();
            a.contains("application/json") || a.contains("*/*") || a.trim().is_empty()
        }
    }
}

/// 客户端是否显式接受 `text/event-stream`（Streamable HTTP 长调用升级为 SSE 的前提）。
///
/// 刻意不把 `*/*` 或缺省 `Accept` 当成接受 SSE：普通 `curl`/脚本期望拿到纯 JSON，
/// 只有显式声明 `text/event-stream`（且 `q` 非 0）的 MCP 客户端才走 SSE 升级。
pub fn accepts_sse(accept: Option<&str>) -> bool {
    let Some(accept) = accept else { return false };
    accept.split(',').any(|entry| {
        let mut parts = entry.split(';');
        let Some(media) = parts.next().map(str::trim) else { return false };
        if !media.eq_ignore_ascii_case("text/event-stream") {
            return false;
        }
        for param in parts {
            let Some((k, v)) = param.split_once('=') else { continue };
            if k.trim().eq_ignore_ascii_case("q") {
                if let Ok(q) = v.trim().parse::<f32>() {
                    if q <= 0.0 {
                        return false;
                    }
                }
            }
        }
        true
    })
}

/// 请求是否是带 `id` 的 `tools/call`（需要长耗时保活与进度通知的路径）。
pub fn is_tools_call(req: &Value) -> bool {
    !is_notification(req) && req.get("method").and_then(Value::as_str) == Some("tools/call")
}

/// 读取 MCP 客户端在 `params._meta.progressToken` 中传入的进度令牌（spec 规定为 string 或 number）。
pub fn extract_progress_token(req: &Value) -> Option<Value> {
    let token = req.get("params")?.get("_meta")?.get("progressToken")?;
    if token.is_string() || token.is_number() {
        Some(token.clone())
    } else {
        None
    }
}

/// 构造标准 MCP `notifications/progress` JSON-RPC 通知体。
///
/// `total` 未知时省略该字段（不写 `null`），兼容严格 schema 校验的客户端。
pub fn progress_notification(
    token: &Value,
    progress: u64,
    total: Option<u64>,
    message: &str,
) -> Value {
    let mut params = serde_json::Map::new();
    params.insert("progressToken".into(), token.clone());
    params.insert("progress".into(), json!(progress));
    if let Some(total) = total {
        params.insert("total".into(), json!(total));
    }
    params.insert("message".into(), json!(message));
    json!({
        "jsonrpc": "2.0",
        "method": "notifications/progress",
        "params": Value::Object(params),
    })
}

/// 把一条 JSON-RPC 消息编码为标准 MCP Streamable HTTP SSE 事件帧。
pub fn format_sse_message(payload: &Value) -> String {
    format!(
        "event: message\ndata: {}\n\n",
        serde_json::to_string(payload).unwrap_or_default()
    )
}

fn format_bytes_human(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= GIB {
        format!("{:.2} GiB", b / GIB)
    } else if b >= MIB {
        format!("{:.1} MiB", b / MIB)
    } else if b >= KIB {
        format!("{:.1} KiB", b / KIB)
    } else {
        format!("{bytes} B")
    }
}

/// 把 SFTP `TransferProgress` 载荷格式化成简短人类可读进度，用于 SSE `notifications/progress`。
pub fn format_transfer_progress_detail(payload: &Value) -> Option<String> {
    let done = payload.get("bytesTransferred")?.as_u64()?;
    let total = payload.get("totalBytes")?.as_u64()?;
    let filename = payload.get("filename").and_then(Value::as_str).unwrap_or("file");
    let pct = payload
        .get("percent")
        .and_then(Value::as_f64)
        .unwrap_or_else(|| if total > 0 { (done as f64 / total as f64 * 100.0).min(100.0) } else { 100.0 });
    Some(format!(
        "{filename}: {:.0}% ({} / {})",
        pct.clamp(0.0, 100.0),
        format_bytes_human(done),
        format_bytes_human(total),
    ))
}

/// 生成一次保活心跳帧：始终包含 SSE 注释心跳；若客户端传了 `progressToken`，同时附带单调递增的
/// `notifications/progress` 帧，触发 MCP 客户端的 `resetTimeoutOnProgress`。
pub fn format_heartbeat_frame(
    tool_name: &str,
    elapsed_secs: u64,
    progress_token: Option<&Value>,
    progress_seq: u64,
    detail: Option<&str>,
) -> String {
    let mut frame = String::from(SSE_KEEPALIVE);
    if let Some(token) = progress_token {
        let message = match detail {
            Some(d) => format!("{tool_name}: {d} ({elapsed_secs}s elapsed)"),
            None => format!("running {tool_name} ({elapsed_secs}s elapsed)"),
        };
        let notif = progress_notification(token, progress_seq, None, &message);
        frame.push_str(&format_sse_message(&notif));
    }
    frame
}

/// 包装底层 `EventSink`：原样透传所有事件（桌面 `TauriSink` / server `WsSink`），同时捕获最新的
/// SFTP 传输进度摘要供 SSE 心跳展示。
pub struct ProgressCaptureSink {
    inner: Arc<dyn EventSink>,
    latest: Arc<StdMutex<Option<String>>>,
}

impl ProgressCaptureSink {
    pub fn new(inner: Arc<dyn EventSink>, latest: Arc<StdMutex<Option<String>>>) -> Self {
        Self { inner, latest }
    }
}

impl EventSink for ProgressCaptureSink {
    fn emit(&self, topic: &str, payload: Value) {
        if topic.starts_with("transfer-progress-") {
            if let Some(detail) = format_transfer_progress_detail(&payload) {
                if let Ok(mut slot) = self.latest.lock() {
                    *slot = Some(detail);
                }
            }
        }
        self.inner.emit(topic, payload);
    }
}

/// `Origin` 是否可信。**DNS rebinding 防护**（spec 列为 MUST）：桌面端绑在
/// 127.0.0.1，若不校验 Origin，用户浏览器里的任意站点都能用 DNS rebinding 把
/// 请求打到本机 MCP 上、驱动用户的真实数据库与 SSH 会话。
///
/// 规则：无 `Origin`（原生客户端、curl）放行——它不是浏览器发起的跨源请求；
/// 有则必须是 loopback 源。`null`（file:// 等不透明源）拒绝。
pub fn origin_allowed(origin: Option<&str>) -> bool {
    let Some(origin) = origin else { return true };
    let o = origin.trim();
    if o.is_empty() {
        return true;
    }
    let rest = match o.split_once("://") {
        Some((scheme, r))
            if scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https") =>
        {
            r
        }
        // 含 file://、null、以及任何非 http(s) 源。
        _ => return false,
    };
    // 严格校验 Origin 仅含 authority（无 path/userinfo/query/fragment/空白），阻断
    // `http://127.0.0.1@evil.com` 或 `http://localhost/foo` 形式。
    if rest.is_empty()
        || rest.bytes().any(|b| matches!(b, b'/' | b'@' | b'?' | b'#' | b'\\') || b.is_ascii_whitespace())
    {
        return false;
    }

    if rest == "::1" {
        return true;
    }
    if let Some(after_open) = rest.strip_prefix('[') {
        let Some((bracketed_host, tail)) = after_open.split_once(']') else {
            return false;
        };
        if !tail.is_empty() {
            let Some(port) = tail.strip_prefix(':') else {
                return false;
            };
            if port.is_empty()
                || !port.bytes().all(|b| b.is_ascii_digit())
                || port.parse::<u16>().is_err()
            {
                return false;
            }
        }
        return bracketed_host == "::1";
    }

    let host = if let Some((h, port)) = rest.rsplit_once(':') {
        if port.is_empty()
            || !port.bytes().all(|b| b.is_ascii_digit())
            || port.parse::<u16>().is_err()
        {
            return false;
        }
        h
    } else {
        rest
    };

    host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<std::net::Ipv4Addr>()
            .is_ok_and(|ip| ip.is_loopback())
}

/// 请求体是 JSON-RPC *通知*（无 `id`）吗？通知按 spec 回 `202 Accepted` 且无 body。
pub fn is_notification(req: &Value) -> bool {
    req.get("id").is_none()
}

/// 构造无 `id` 的 JSON-RPC 错误体（用于解析失败 / Origin 被拒这类无法取到 id 的场合）。
pub fn error_body(code: i64, message: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": Value::Null, "error": { "code": code, "message": message } })
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── 版本协商 ──────────────────────────────────────────────────────────

    #[test]
    fn negotiates_to_the_client_requested_version_when_supported() {
        assert_eq!(negotiate_version(Some("2025-06-18")), "2025-06-18");
        assert_eq!(negotiate_version(Some("2026-07-28")), "2026-07-28");
        // 旧 SSE 客户端仍要拿回它自己声明的版本，否则握手对不上。
        assert_eq!(negotiate_version(Some("2024-11-05")), "2024-11-05");
    }

    #[test]
    fn falls_back_when_version_absent_or_unknown() {
        // spec：缺 MCP-Protocol-Version 头时假定 2025-03-26。
        assert_eq!(negotiate_version(None), "2025-03-26");
        assert_eq!(negotiate_version(Some("1999-01-01")), "2025-03-26");
        assert_eq!(negotiate_version(Some("")), "2025-03-26");
    }

    // ── Accept ────────────────────────────────────────────────────────────

    #[test]
    fn accepts_json_for_spec_compliant_and_lenient_clients() {
        // spec 要求的组合。
        assert!(accepts_json(Some("application/json, text/event-stream")));
        // 宽松：只收 JSON、通配、缺头、空头。
        assert!(accepts_json(Some("application/json")));
        assert!(accepts_json(Some("*/*")));
        assert!(accepts_json(None));
        assert!(accepts_json(Some("")));
        // 大小写不敏感。
        assert!(accepts_json(Some("Application/JSON")));
    }

    #[test]
    fn rejects_json_when_client_only_takes_sse() {
        assert!(!accepts_json(Some("text/event-stream")));
    }

    // ── Origin（DNS rebinding 防护）────────────────────────────────────────

    #[test]
    fn origin_absent_is_allowed_for_native_clients() {
        // 原生 MCP 客户端 / curl 不发 Origin——不是浏览器跨源请求。
        assert!(origin_allowed(None));
        assert!(origin_allowed(Some("")));
    }

    #[test]
    fn loopback_origins_are_allowed() {
        assert!(origin_allowed(Some("http://localhost:5173")));
        assert!(origin_allowed(Some("http://127.0.0.1:8765")));
        assert!(origin_allowed(Some("https://localhost")));
        assert!(origin_allowed(Some("http://[::1]:8765")));
        assert!(origin_allowed(Some("http://127.0.0.2:1234")), "整个 127/8 都是 loopback");
    }

    #[test]
    fn remote_origins_are_rejected() {
        // 这是本函数存在的理由：用户浏览器里的恶意页面不得驱动本机 MCP。
        assert!(!origin_allowed(Some("http://evil.example.com")));
        assert!(!origin_allowed(Some("https://evil.example.com:443")));
        // 前缀欺骗：主机名以 localhost 或 127. 开头但并非 loopback。
        assert!(!origin_allowed(Some("http://localhost.evil.com")));
        assert!(!origin_allowed(Some("http://127.evil.com")));
        assert!(!origin_allowed(Some("http://127.0.0.1.evil.com")));
        // userinfo / path / 非法端口绕过。
        assert!(!origin_allowed(Some("http://127.0.0.1@evil.com")));
        assert!(!origin_allowed(Some("http://127.0.0.1/path")));
        assert!(!origin_allowed(Some("http://127.0.0.1:99999")));
        assert!(!origin_allowed(Some("http://127.0.0.1:+8765")));
        assert!(!origin_allowed(Some("http://[::1]:99999")));
        assert!(!origin_allowed(Some("http://[::1]:+8765")));
        assert!(!origin_allowed(Some("http://[::1]:")));
        assert!(!origin_allowed(Some("http://::1:8765")));
        assert!(!origin_allowed(Some("http://127.0.0.1:8765 extra")));
        // 不透明源。
        assert!(!origin_allowed(Some("null")));
        assert!(!origin_allowed(Some("file://")));
    }

    #[test]
    fn loopback_origin_case_insensitive_host_and_scheme() {
        assert!(origin_allowed(Some("HTTP://LOCALHOST:8765")));
        assert!(origin_allowed(Some("https://[::1]")));
    }

    // ── JSON-RPC 形态 ─────────────────────────────────────────────────────

    #[test]
    fn distinguishes_notifications_from_requests() {
        assert!(is_notification(&json!({ "jsonrpc": "2.0", "method": "notifications/initialized" })));
        assert!(!is_notification(&json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" })));
        // id = 0 是合法请求 id，不能当成通知。
        assert!(!is_notification(&json!({ "jsonrpc": "2.0", "id": 0, "method": "ping" })));
    }

    #[test]
    fn error_body_has_null_id_and_given_code() {
        let e = error_body(CODE_PARSE_ERROR, "bad json");
        assert_eq!(e["error"]["code"], CODE_PARSE_ERROR);
        assert_eq!(e["error"]["message"], "bad json");
        assert!(e["id"].is_null(), "取不到 id 的场合必须回 null id");
    }

    // ── SSE 升级与进度通知 ────────────────────────────────────────────────

    #[test]
    fn accepts_sse_requires_explicit_event_stream_media_type() {
        assert!(accepts_sse(Some("application/json, text/event-stream")));
        assert!(accepts_sse(Some("text/event-stream")));
        assert!(accepts_sse(Some("TEXT/EVENT-STREAM; charset=utf-8")));
        assert!(accepts_sse(Some("application/json, text/event-stream;q=0.9")));
        // 不把通配或缺失 Accept 升级成 SSE，避免破坏普通 JSON/curl 客户端。
        assert!(!accepts_sse(None));
        assert!(!accepts_sse(Some("")));
        assert!(!accepts_sse(Some("*/*")));
        assert!(!accepts_sse(Some("application/json")));
        assert!(!accepts_sse(Some("application/json, text/event-stream;q=0")));
    }

    #[test]
    fn extracts_only_string_or_number_progress_tokens() {
        assert_eq!(
            extract_progress_token(&json!({
                "jsonrpc": "2.0", "id": 1, "method": "tools/call",
                "params": { "name": "execute_command", "_meta": { "progressToken": "tok-1" } }
            })),
            Some(json!("tok-1"))
        );
        assert_eq!(
            extract_progress_token(&json!({
                "jsonrpc": "2.0", "id": 1, "method": "tools/call",
                "params": { "name": "execute_command", "_meta": { "progressToken": 42 } }
            })),
            Some(json!(42))
        );
        assert_eq!(
            extract_progress_token(&json!({
                "jsonrpc": "2.0", "id": 1, "method": "tools/call",
                "params": { "name": "execute_command", "_meta": { "progressToken": null } }
            })),
            None
        );
        assert_eq!(
            extract_progress_token(&json!({
                "jsonrpc": "2.0", "id": 1, "method": "tools/call",
                "params": { "name": "execute_command" }
            })),
            None
        );
    }

    #[test]
    fn heartbeat_frame_includes_keepalive_and_optional_progress_notification() {
        let plain = format_heartbeat_frame("execute_command", 15, None, 1, None);
        assert_eq!(plain, SSE_KEEPALIVE);

        let token = json!("prog-9");
        let with_prog = format_heartbeat_frame(
            "upload_file",
            30,
            Some(&token),
            2,
            Some("dump.sql: 50% (50.0 MiB / 100.0 MiB)"),
        );
        assert!(with_prog.starts_with(SSE_KEEPALIVE));
        assert!(with_prog.contains("event: message\ndata: "));
        let data_line = with_prog
            .lines()
            .find_map(|l| l.strip_prefix("data: "))
            .expect("SSE data line");
        let parsed: Value = serde_json::from_str(data_line).unwrap();
        assert_eq!(parsed["method"], "notifications/progress");
        assert_eq!(parsed["params"]["progressToken"], "prog-9");
        assert_eq!(parsed["params"]["progress"], 2);
        assert!(parsed["params"].get("total").is_none());
        assert_eq!(
            parsed["params"]["message"],
            "upload_file: dump.sql: 50% (50.0 MiB / 100.0 MiB) (30s elapsed)"
        );
    }

    #[test]
    fn formats_sftp_transfer_progress_detail() {
        let detail = format_transfer_progress_detail(&json!({
            "id": "xfer-1",
            "filename": "archive.tar.gz",
            "bytesTransferred": 5 * 1024 * 1024,
            "totalBytes": 10 * 1024 * 1024,
            "percent": 50.0
        }))
        .unwrap();
        assert_eq!(detail, "archive.tar.gz: 50% (5.0 MiB / 10.0 MiB)");
    }
}
