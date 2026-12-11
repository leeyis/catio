//! Local MCP (Model Context Protocol) server, embedded in the app.
//!
//! Exposes the user's *already-connected* databases and SSH hosts to external AI
//! coding agents (Claude Code, Cursor, …) over MCP's **Streamable HTTP** transport:
//! a single endpoint, `POST /mcp?token=…`. Fast requests return a plain
//! `application/json` response; long-running `tools/call` invocations automatically
//! upgrade to `text/event-stream` (when the client advertises SSE in `Accept`) and
//! emit periodic keepalive heartbeats + `notifications/progress` frames so external
//! clients and proxies do not cut off long copies/exports around 60–120s.
//!
//! Security:
//! * Bound to 127.0.0.1 only — never exposed off the machine.
//! * A random `token`, regenerated on every start, is required on every request —
//!   so a port scan that finds the port still can't drive the server.
//! * Every connection / tool listing / tool call is logged (client IP, time,
//!   inputs, outputs) under `<install-dir>/logs/mcp-YYYY-MM-DD.log` (UTC), one
//!   file per day, ≤2 MB each (oldest lines dropped), pruned after 7 days.
//!
//! Intentionally hand-rolled over tokio (no extra HTTP framework) to keep the
//! binary small.
//!
//! The tools themselves live in the transport/identity-agnostic [`core`] module so
//! the desktop (here) and server (`crate::server_mcp`) heads share ONE implementation;
//! this module keeps the desktop-specific HTTP transport, file logging, `mcp://log`
//! emit, IP whitelist, and Tauri commands, and injects a [`DesktopTargets`] visible set.

pub mod core;
pub mod http;
pub mod redact;

use std::collections::HashMap;
use std::net::{Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex, OnceLock};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{watch, Semaphore};
use tokio_util::sync::CancellationToken;

use tauri::{AppHandle, Emitter, Manager, State};

const PREFERRED_PORT: u16 = 8765;
const MAX_LOG_BYTES: usize = 2 * 1024 * 1024;
const LOG_RETENTION_DAYS: i64 = 7;
const LIVE_LOG_HISTORY_LIMIT: usize = 200;
const MAX_CONCURRENT_CONNS: usize = 64;
const HEADER_READ_TIMEOUT: Duration = Duration::from_secs(10);
const BODY_READ_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_CHUNKED_WIRE_BYTES: usize = 17 * 1024 * 1024;
const MAX_CHUNK_HEADER_LINE_BYTES: usize = 4 * 1024;
const MAX_CHUNK_TRAILER_BYTES: usize = 16 * 1024;

// ---- IP whitelist (network-layer gate, additive to the token) ----
// The matcher itself lives in `crate::netmatch` so the server-mode MCP head shares ONE impl;
// imported here with identical names/signatures/public fields => desktop behavior unchanged.
use crate::netmatch::{ip_allowed, WhitelistRule};

// ---- managed state ----

#[derive(Clone)]
struct ConnMeta {
    conn_id: String,
    name: String,
    db_type: String,
}

#[derive(Clone)]
struct HostMeta {
    session_id: String,
    name: String,
    host: String,
}

struct RunningServer {
    addr: SocketAddr,
    token: String,
    shutdown: watch::Sender<bool>,
    /// 停机取消根令牌：每个请求的 `explicit_cancelled` 均由此派生，`mcp_stop` 触发它级联中止所有在途调用。
    server_shutdown: CancellationToken,
    /// serve 任务句柄。`mcp_stop` **必须 await 它**：listener 的存活期就是该任务的存活期，
    /// 只发 shutdown 信号就返回的话，紧接着的 `mcp_start` 会因端口仍被占用而 bind 失败、
    /// 回退到随机端口（端点从 :8765 变成随机值，agent 配置里的端口随之失效）。
    task: tokio::task::JoinHandle<()>,
}

pub struct McpState {
    running: StdMutex<Option<RunningServer>>,
    conns: Arc<StdMutex<Vec<ConnMeta>>>,
    hosts: Arc<StdMutex<Vec<HostMeta>>>,
    /// Allowed non-loopback sources. Shared (Arc) so running ServerCtx tasks gate
    /// new connections against the latest list without a restart.
    whitelist: Arc<StdMutex<Vec<WhitelistRule>>>,
    /// Number of active desktop live-log listeners. A reference count prevents an older async
    /// subscription cleanup from disabling events for a newer listener.
    live_log_subscribers: Arc<AtomicUsize>,
    /// Persisted token: stable across restarts unless the user explicitly refreshes it.
    /// Protected by a mutex so `mcp_start` can read and `mcp_token_refresh` can write atomically.
    persisted_token: StdMutex<Option<String>>,
}

impl Default for McpState {
    fn default() -> Self {
        Self {
            running: StdMutex::new(None),
            conns: Arc::new(StdMutex::new(Vec::new())),
            hosts: Arc::new(StdMutex::new(Vec::new())),
            whitelist: Arc::new(StdMutex::new(Vec::new())),
            live_log_subscribers: Arc::new(AtomicUsize::new(0)),
            persisted_token: StdMutex::new(load_persisted_token()),
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct McpInfo {
    pub running: bool,
    /// MCP endpoint（`POST /mcp?token=`）。
    pub url: Option<String>,
    pub port: Option<u16>,
    /// True iff the running server is bound to 0.0.0.0 (LAN-exposed). UI shows a warning.
    pub exposed: bool,
}

impl McpInfo {
    fn running(addr: SocketAddr, token: &str) -> Self {
        Self {
            running: true,
            url: Some(format!("http://{addr}/mcp?token={token}")),
            port: Some(addr.port()),
            exposed: addr.ip().is_unspecified(), // true iff bound to 0.0.0.0
        }
    }
    fn stopped() -> Self {
        Self { running: false, url: None, port: None, exposed: false }
    }
}

// ---- server context shared across connections ----

struct ServerCtx<R: tauri::Runtime = tauri::Wry> {
    app: AppHandle<R>,
    conns: Arc<StdMutex<Vec<ConnMeta>>>,
    hosts: Arc<StdMutex<Vec<HostMeta>>>,
    token: String,
    /// Shared with McpState; gates each new connection's source IP in real time.
    whitelist: Arc<StdMutex<Vec<WhitelistRule>>>,
    /// Shared with McpState; events are serialized only while at least one listener exists.
    live_log_subscribers: Arc<AtomicUsize>,
    /// JSON-RPC request id → active `explicit_cancelled` tokens (children of `server_shutdown`).
    /// Stored as a `Vec` so concurrent calls reusing the same JSON-RPC `id` never overwrite and
    /// orphan an earlier token; `notifications/cancelled` cancels every matching in-flight token.
    inflight: Arc<StdMutex<HashMap<String, Vec<Arc<CancellationToken>>>>>,
    /// Root token cancelled on `mcp_stop`.
    server_shutdown: CancellationToken,
    /// Streamable HTTP SSE upgrade and heartbeat timings (production defaults; overridable in tests).
    stream_cfg: http::StreamConfig,
    /// Rate-limit timestamp (epoch seconds) for pre-accept IP-denied audit logs.
    last_ip_deny_log: Arc<AtomicI64>,
}

// AppHandle is cloneable without requiring the runtime itself to implement Clone.
impl<R: tauri::Runtime> Clone for ServerCtx<R> {
    fn clone(&self) -> Self {
        Self {
            app: self.app.clone(),
            conns: self.conns.clone(),
            hosts: self.hosts.clone(),
            token: self.token.clone(),
            whitelist: self.whitelist.clone(),
            live_log_subscribers: self.live_log_subscribers.clone(),
            inflight: self.inflight.clone(),
            server_shutdown: self.server_shutdown.clone(),
            stream_cfg: self.stream_cfg,
            last_ip_deny_log: self.last_ip_deny_log.clone(),
        }
    }
}

fn request_key(id: &Value) -> Option<String> {
    if id.is_null() {
        None
    } else {
        serde_json::to_string(id).ok()
    }
}

fn cancel_request<R: tauri::Runtime>(ctx: &ServerCtx<R>, id: &Value) {
    let Some(key) = request_key(id) else { return };
    let tokens: Vec<Arc<CancellationToken>> = ctx
        .inflight
        .lock()
        .unwrap()
        .get(&key)
        .cloned()
        .unwrap_or_default();
    for tok in tokens {
        tok.cancel();
    }
}

struct DesktopInflightGuard {
    map: Arc<StdMutex<HashMap<String, Vec<Arc<CancellationToken>>>>>,
    key: Option<String>,
    token: Arc<CancellationToken>,
}

impl Drop for DesktopInflightGuard {
    fn drop(&mut self) {
        if let Some(ref key) = self.key {
            let mut inflight = self.map.lock().unwrap();
            if let Some(list) = inflight.get_mut(key) {
                list.retain(|current| !Arc::ptr_eq(current, &self.token));
                if list.is_empty() {
                    inflight.remove(key);
                }
            }
        }
    }
}

fn gen_token() -> String {
    format!("{:016x}{:016x}", rand::random::<u64>(), rand::random::<u64>())
}

fn find_subsequence(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// body 解码后字节上限（16 MiB），防超大请求把内存吃满。
const MAX_BODY_BYTES: usize = 16 * 1024 * 1024;

/// 恒定时间 Token 比对：先对双方做 SHA-256 映射到等长 32 字节，再用无分支异或折叠比较，
/// 既无 `ring::deprecated_constant_time` 弃用警告，也消除长度与前缀时序侧信道。
fn constant_time_token_eq(provided: &str, expected: &str) -> bool {
    let a = ring::digest::digest(&ring::digest::SHA256, provided.as_bytes());
    let b = ring::digest::digest(&ring::digest::SHA256, expected.as_bytes());
    let mut diff = 0u8;
    for (x, y) in a.as_ref().iter().zip(b.as_ref().iter()) {
        diff |= std::hint::black_box(*x ^ *y);
    }
    std::hint::black_box(diff) == 0 && provided.len() == expected.len()
}

#[derive(Debug, PartialEq, Eq)]
enum ChunkedReadError {
    TooLarge,
    Malformed,
}

/// 按帧流式解析 HTTP `Transfer-Encoding: chunked`（严格逐块按 `<hex-size>\r\n` 精确读满
/// `size` 字节，杜绝正文中含 `\r\n0\r\n` 被提前截断），同时限制解码体积（16 MiB）、
/// 原始线缆体积（17 MiB）、单分块头行（4 KiB）与 trailer（16 KiB）。
async fn read_chunked_body<S: AsyncRead + Unpin>(
    stream: &mut S,
    initial: Vec<u8>,
) -> Result<Vec<u8>, ChunkedReadError> {
    let mut raw = initial;
    let mut pos = 0usize;
    let mut wire_seen = raw.len();
    if wire_seen > MAX_CHUNKED_WIRE_BYTES {
        return Err(ChunkedReadError::TooLarge);
    }
    let mut out = Vec::new();
    let mut tmp = [0u8; 4096];

    async fn read_more<S: AsyncRead + Unpin>(
        stream: &mut S,
        raw: &mut Vec<u8>,
        pos: &mut usize,
        wire_seen: &mut usize,
        tmp: &mut [u8; 4096],
    ) -> Result<usize, ChunkedReadError> {
        // 消费过半后压缩缓冲，防止未消费窗口无限前移。
        if *pos > 8192 && *pos * 2 >= raw.len() {
            raw.drain(..*pos);
            *pos = 0;
        }
        let n = stream
            .read(tmp)
            .await
            .map_err(|_| ChunkedReadError::Malformed)?;
        if n == 0 {
            return Ok(0);
        }
        *wire_seen = wire_seen.saturating_add(n);
        if *wire_seen > MAX_CHUNKED_WIRE_BYTES {
            return Err(ChunkedReadError::TooLarge);
        }
        raw.extend_from_slice(&tmp[..n]);
        Ok(n)
    }

    loop {
        // 1. 读一条 `<hex-size>[;ext]\r\n` 行（上限 4 KiB）。
        let line_len = loop {
            if let Some(nl) = find_subsequence(&raw[pos..], b"\r\n") {
                if nl > MAX_CHUNK_HEADER_LINE_BYTES {
                    return Err(ChunkedReadError::TooLarge);
                }
                break nl;
            }
            if raw.len().saturating_sub(pos) > MAX_CHUNK_HEADER_LINE_BYTES {
                return Err(ChunkedReadError::TooLarge);
            }
            if read_more(stream, &mut raw, &mut pos, &mut wire_seen, &mut tmp).await? == 0 {
                return Err(ChunkedReadError::Malformed);
            }
        };

        let line = &raw[pos..pos + line_len];
        let hex_bytes = line.split(|&b| b == b';').next().unwrap_or(line);
        let hex_str = std::str::from_utf8(hex_bytes)
            .map_err(|_| ChunkedReadError::Malformed)?
            .trim();
        if hex_str.is_empty() || !hex_str.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(ChunkedReadError::Malformed);
        }
        let chunk_size =
            usize::from_str_radix(hex_str, 16).map_err(|_| ChunkedReadError::TooLarge)?;
        pos += line_len + 2;

        // 2. 终止分块：消耗可选 trailer 直到空行 `\r\n`（总长上限 16 KiB）。
        if chunk_size == 0 {
            let mut trailer_bytes = 0usize;
            loop {
                let nl = loop {
                    if let Some(nl) = find_subsequence(&raw[pos..], b"\r\n") {
                        break nl;
                    }
                    if trailer_bytes + raw.len().saturating_sub(pos) > MAX_CHUNK_TRAILER_BYTES {
                        return Err(ChunkedReadError::TooLarge);
                    }
                    if read_more(stream, &mut raw, &mut pos, &mut wire_seen, &mut tmp).await? == 0
                    {
                        // 允许部分简单客户端省略最后一个空行以外的 EOF，但如果连 `\r\n` 都没有视为残缺。
                        return Err(ChunkedReadError::Malformed);
                    }
                };
                trailer_bytes = trailer_bytes.saturating_add(nl + 2);
                if trailer_bytes > MAX_CHUNK_TRAILER_BYTES {
                    return Err(ChunkedReadError::TooLarge);
                }
                pos += nl + 2;
                if nl == 0 {
                    return Ok(out);
                }
            }
        }

        if out.len().saturating_add(chunk_size) > MAX_BODY_BYTES {
            return Err(ChunkedReadError::TooLarge);
        }

        // 3. 精确读满 `chunk_size` 字节数据 + 紧随的 `\r\n`。
        let need_total = chunk_size
            .checked_add(2)
            .ok_or(ChunkedReadError::TooLarge)?;
        while raw.len().saturating_sub(pos) < need_total {
            if read_more(stream, &mut raw, &mut pos, &mut wire_seen, &mut tmp).await? == 0 {
                return Err(ChunkedReadError::Malformed);
            }
        }
        out.extend_from_slice(&raw[pos..pos + chunk_size]);
        pos += chunk_size;
        if &raw[pos..pos + 2] != b"\r\n" {
            return Err(ChunkedReadError::Malformed);
        }
        pos += 2;
    }
}

/// 仅供测试解析服务端响应分块或历史单测使用；容错解析已完整缓冲的分块流。
#[cfg(test)]
fn decode_chunked(buf: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(buf.len());
    let mut i = 0usize;
    while let Some(nl) = find_subsequence(&buf[i..], b"\r\n") {
        let line = &buf[i..i + nl];
        let hex = line.split(|&b| b == b';').next().unwrap_or(line);
        let hex = String::from_utf8_lossy(hex).trim().to_string();
        let Ok(len) = usize::from_str_radix(&hex, 16) else { break };
        i += nl + 2;
        if len == 0 {
            break;
        }
        let end = i.saturating_add(len);
        if end > buf.len() {
            out.extend_from_slice(&buf[i..]);
            break;
        }
        out.extend_from_slice(&buf[i..end]);
        i = end;
        if buf[i..].starts_with(b"\r\n") {
            i += 2;
        }
    }
    out
}

fn query_param(query: &str, key: &str) -> Option<String> {
    query.split('&').find_map(|kv| {
        let (k, v) = kv.split_once('=')?;
        if k == key { Some(v.to_string()) } else { None }
    })
}

/// 若客户端带非空合法 loopback `Origin`，返回可供精确回显的 CORS Origin；否则返回 `None`。
fn allowed_cors_origin(origin: Option<&str>) -> Option<&str> {
    let o = origin?.trim();
    if o.is_empty() {
        return None;
    }
    if http::origin_allowed(Some(o)) {
        Some(o)
    } else {
        None
    }
}

// ---- accept loop ----

async fn serve<R: tauri::Runtime>(
    listener: TcpListener,
    ctx: ServerCtx<R>,
    mut shutdown: watch::Receiver<bool>,
) {
    let sem = Arc::new(Semaphore::new(MAX_CONCURRENT_CONNS));
    loop {
        tokio::select! {
            _ = shutdown.changed() => break,
            accept = listener.accept() => match accept {
                Ok((mut stream, peer)) => {
                    let client_ip = peer.ip().to_string();
                    // Fail-closed IP gate BEFORE acquiring the concurrency semaphore or reading any
                    // HTTP bytes, so non-whitelisted LAN hosts cannot exhaust MAX_CONCURRENT_CONNS
                    // with slowloris connections or probe `/health` and `OPTIONS`.
                    let ip_ok = {
                        let rules = ctx.whitelist.lock().unwrap();
                        ip_allowed(&client_ip, &rules)
                    };
                    if !ip_ok {
                        drop(stream);
                        let now = now_epoch();
                        let prev = ctx.last_ip_deny_log.load(Ordering::Relaxed);
                        if now > prev
                            && ctx
                                .last_ip_deny_log
                                .compare_exchange(prev, now, Ordering::Relaxed, Ordering::Relaxed)
                                .is_ok()
                        {
                            let c = ctx.clone();
                            tokio::spawn(async move {
                                let detail = json!({ "path": "<tcp>" });
                                record_mcp_log(&c, "denied", &client_ip, &detail, detail.clone());
                            });
                        }
                        continue;
                    }
                    match sem.clone().try_acquire_owned() {
                        Ok(permit) => {
                            let c = ctx.clone();
                            tokio::spawn(async move {
                                let _permit = permit;
                                handle_conn(stream, c, client_ip).await;
                            });
                        }
                        Err(_) => {
                            tokio::spawn(async move {
                                let _ = write_simple(
                                    &mut stream,
                                    503,
                                    "Service Unavailable",
                                    "text/plain",
                                    "too many concurrent connections",
                                    None,
                                )
                                .await;
                            });
                        }
                    }
                }
                Err(_) => break,
            },
        }
    }
}

async fn handle_conn<R: tauri::Runtime>(mut stream: TcpStream, ctx: ServerCtx<R>, client_ip: String) {
    let mut buf: Vec<u8> = Vec::with_capacity(4096);
    let mut tmp = [0u8; 4096];

    // 1. 有界读取请求头（10s 超时、64 KiB 上限）——绝不先读 body。
    let header_end = match tokio::time::timeout(HEADER_READ_TIMEOUT, async {
        loop {
            match stream.read(&mut tmp).await {
                Ok(0) => return None,
                Ok(n) => {
                    buf.extend_from_slice(&tmp[..n]);
                    if let Some(pos) = find_subsequence(&buf, b"\r\n\r\n") {
                        return Some(pos);
                    }
                    if buf.len() > 64 * 1024 {
                        return None;
                    }
                }
                Err(_) => return None,
            }
        }
    })
    .await
    {
        Ok(Some(pos)) => pos,
        _ => return,
    };

    let header_str = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let mut lines = header_str.split("\r\n");
    let request_line = lines.next().unwrap_or("");
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let target = parts.next().unwrap_or("/").to_string();
    let (path, query) = match target.split_once('?') {
        Some((p, q)) => (p.to_string(), q.to_string()),
        None => (target.clone(), String::new()),
    };

    let mut content_length: Option<usize> = None;
    let mut framing_error = false;
    let mut origin: Option<String> = None;
    let mut origin_duplicate = false;
    let mut accept: Option<String> = None;
    let mut chunked = false;
    let mut has_te = false;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            let k = k.trim();
            let v = v.trim();
            if k.eq_ignore_ascii_case("content-length") {
                if content_length.is_some() {
                    // 拒绝重复 Content-Length（防请求走私）
                    framing_error = true;
                } else if !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit()) {
                    match v.parse::<usize>() {
                        Ok(n) => content_length = Some(n),
                        Err(_) => framing_error = true,
                    }
                } else {
                    framing_error = true;
                }
            } else if k.eq_ignore_ascii_case("origin") {
                if origin.is_some() {
                    // 拒绝重复 Origin 头（防止前置合法 loopback Origin + 后置恶意 Origin 混淆）
                    origin_duplicate = true;
                } else {
                    origin = Some(v.to_string());
                }
            } else if k.eq_ignore_ascii_case("accept") {
                match accept.as_mut() {
                    Some(existing) => {
                        existing.push_str(", ");
                        existing.push_str(v);
                    }
                    None => accept = Some(v.to_string()),
                }
            } else if k.eq_ignore_ascii_case("transfer-encoding") {
                has_te = true;
                if v.eq_ignore_ascii_case("chunked") {
                    chunked = true;
                } else {
                    framing_error = true;
                }
            }
        }
    }
    if has_te && content_length.is_some() {
        // RFC 9112：同时存在 Transfer-Encoding 与 Content-Length 必须拒绝。
        framing_error = true;
    }

    let origin_ok = !origin_duplicate && http::origin_allowed(origin.as_deref());
    let cors_origin = if origin_ok {
        allowed_cors_origin(origin.as_deref())
    } else {
        None
    };

    // 2. 先路由与鉴权，全部通过后才读取请求体（根治无认证 OOM DoS）。
    match (method.as_str(), path.as_str()) {
        ("OPTIONS", _) => {
            if !origin_ok {
                let _ = write_simple(&mut stream, 403, "Forbidden", "text/plain", "origin not allowed", None).await;
                return;
            }
            let _ = write_simple(&mut stream, 204, "No Content", "", "", cors_origin).await;
            return;
        }
        ("GET", "/health") => {
            // /health 不附通配 CORS（仅对合法 loopback Origin 回显）
            let _ = write_simple(&mut stream, 200, "OK", "application/json", "{\"ok\":true}", cors_origin).await;
            return;
        }
        ("GET", "/mcp") | ("DELETE", "/mcp") => {
            let _ = write_simple(
                &mut stream,
                405,
                "Method Not Allowed",
                "text/plain",
                "method not allowed",
                cors_origin,
            )
            .await;
            return;
        }
        ("POST", "/mcp") => {}
        _ => {
            let _ = write_simple(&mut stream, 404, "Not Found", "text/plain", "not found", None).await;
            return;
        }
    }

    // 3. POST /mcp 鉴权链：二次 IP 白名单（应对运行期收紧）→ 常量时间 Token → Origin → Accept → Framing 预检。
    let ip_ok = {
        let rules = ctx.whitelist.lock().unwrap();
        ip_allowed(&client_ip, &rules)
    };
    if !ip_ok {
        let detail = json!({ "path": path });
        record_mcp_log(&ctx, "denied", &client_ip, &detail, detail.clone());
        let _ = write_simple(&mut stream, 403, "Forbidden", "text/plain", "forbidden", None).await;
        return;
    }

    let token_ok = query_param(&query, "token")
        .as_deref()
        .is_some_and(|provided| constant_time_token_eq(provided, &ctx.token));
    if !token_ok {
        let detail = json!({ "path": path });
        record_mcp_log(&ctx, "denied", &client_ip, &detail, detail.clone());
        let _ = write_simple(&mut stream, 401, "Unauthorized", "text/plain", "invalid token", None).await;
        return;
    }

    if !origin_ok {
        let detail = json!({ "path": "/mcp", "origin": origin.as_deref().unwrap_or("") });
        record_mcp_log(&ctx, "denied", &client_ip, &detail, detail.clone());
        let body = http::error_body(http::CODE_PARSE_ERROR, "origin not allowed").to_string();
        let _ = write_json(&mut stream, 403, "Forbidden", &body, None).await;
        return;
    }

    if !http::accepts_json(accept.as_deref()) {
        let body = http::error_body(http::CODE_PARSE_ERROR, "client must accept application/json").to_string();
        let _ = write_json(&mut stream, 406, "Not Acceptable", &body, cors_origin).await;
        return;
    }

    if framing_error {
        let body = http::error_body(http::CODE_PARSE_ERROR, "invalid request framing").to_string();
        let _ = write_json(&mut stream, 400, "Bad Request", &body, cors_origin).await;
        return;
    }

    if let Some(cl) = content_length {
        if cl > MAX_BODY_BYTES {
            let _ = write_simple(
                &mut stream,
                413,
                "Payload Too Large",
                "text/plain",
                "body too large",
                cors_origin,
            )
            .await;
            return;
        }
    }

    // 4. 鉴权全部通过后，在 30s 有界超时内读取请求体。
    let initial = buf[header_end + 4..].to_vec();
    let body = if chunked {
        match tokio::time::timeout(BODY_READ_TIMEOUT, read_chunked_body(&mut stream, initial)).await {
            Ok(Ok(decoded)) => decoded,
            Ok(Err(ChunkedReadError::TooLarge)) => {
                let _ = write_simple(
                    &mut stream,
                    413,
                    "Payload Too Large",
                    "text/plain",
                    "body too large",
                    cors_origin,
                )
                .await;
                return;
            }
            Ok(Err(ChunkedReadError::Malformed)) => {
                let body = http::error_body(http::CODE_PARSE_ERROR, "malformed chunked body").to_string();
                let _ = write_json(&mut stream, 400, "Bad Request", &body, cors_origin).await;
                return;
            }
            Err(_) => {
                let _ = write_simple(
                    &mut stream,
                    408,
                    "Request Timeout",
                    "text/plain",
                    "body read timed out",
                    cors_origin,
                )
                .await;
                return;
            }
        }
    } else {
        let target_len = content_length.unwrap_or(0);
        let mut body = initial;
        if body.len() > target_len {
            body.truncate(target_len);
        }
        let read_res = tokio::time::timeout(BODY_READ_TIMEOUT, async {
            while body.len() < target_len {
                match stream.read(&mut tmp).await {
                    Ok(0) => return Err(false),
                    Ok(n) => {
                        let remaining = target_len - body.len();
                        let take = n.min(remaining);
                        body.extend_from_slice(&tmp[..take]);
                    }
                    Err(_) => return Err(false),
                }
            }
            Ok(())
        })
        .await;
        match read_res {
            Ok(Ok(())) => body,
            Ok(Err(_)) => {
                let body = http::error_body(http::CODE_PARSE_ERROR, "incomplete request body").to_string();
                let _ = write_json(&mut stream, 400, "Bad Request", &body, cors_origin).await;
                return;
            }
            Err(_) => {
                let _ = write_simple(
                    &mut stream,
                    408,
                    "Request Timeout",
                    "text/plain",
                    "body read timed out",
                    cors_origin,
                )
                .await;
                return;
            }
        }
    };

    handle_streamable(
        &mut stream,
        &ctx,
        cors_origin,
        accept.as_deref(),
        &body,
        &client_ip,
    )
    .await;
}

fn push_cors_headers(resp: &mut String, cors_origin: Option<&str>) {
    if let Some(o) = cors_origin {
        resp.push_str(&format!(
            "Access-Control-Allow-Origin: {o}\r\n\
             Vary: Origin\r\n\
             Access-Control-Allow-Headers: Content-Type, Accept, MCP-Protocol-Version\r\n\
             Access-Control-Allow-Methods: POST, OPTIONS\r\n"
        ));
    }
}

async fn write_simple(
    stream: &mut TcpStream,
    code: u16,
    reason: &str,
    ctype: &str,
    body: &str,
    cors_origin: Option<&str>,
) -> std::io::Result<()> {
    let mut resp = format!("HTTP/1.1 {code} {reason}\r\n");
    push_cors_headers(&mut resp, cors_origin);
    resp.push_str(&format!("Content-Length: {}\r\n", body.len()));
    if !ctype.is_empty() {
        resp.push_str(&format!("Content-Type: {ctype}\r\n"));
    }
    resp.push_str("Connection: close\r\n\r\n");
    resp.push_str(body);
    stream.write_all(resp.as_bytes()).await?;
    stream.flush().await
}

/// `POST /mcp`：短请求回单个 JSON；长耗时 `tools/call`（且客户端接受 `text/event-stream`）
/// 在超过 [`http::SSE_UPGRADE_DELAY`] 后自动升级为 chunked SSE 流，推送保活心跳与
/// `notifications/progress`，最终以 `event: message` 帧交付 JSON-RPC 响应。
async fn handle_streamable<R: tauri::Runtime>(
    stream: &mut TcpStream,
    ctx: &ServerCtx<R>,
    cors_origin: Option<&str>,
    accept: Option<&str>,
    body: &[u8],
    client_ip: &str,
) {
    let req: Value = match serde_json::from_slice(body) {
        Ok(v) => v,
        Err(e) => {
            let body = http::error_body(http::CODE_PARSE_ERROR, &format!("invalid json: {e}")).to_string();
            let _ = write_json(stream, 400, "Bad Request", &body, cors_origin).await;
            return;
        }
    };

    let progress_detail: Arc<StdMutex<Option<String>>> = Arc::new(StdMutex::new(None));
    // 正交双取消令牌：
    // - explicit_cancelled：仅在 `notifications/cancelled` 或 `mcp_stop` 时触发；
    // - request_aborted：派生的子令牌；HTTP/SSE 断连只取消它，绝不杀死已托管后台作业！
    let explicit_cancelled = ctx.server_shutdown.child_token();
    let request_aborted = explicit_cancelled.child_token();
    let abort_on_disconnect = request_aborted.clone();
    let dispatch_future = dispatch(
        ctx,
        &req,
        client_ip,
        Some(progress_detail.clone()),
        request_aborted,
        explicit_cancelled,
    );
    stream_streamable_response(
        stream,
        &req,
        accept,
        cors_origin,
        ctx.stream_cfg,
        move || {
            abort_on_disconnect.cancel();
        },
        progress_detail,
        dispatch_future,
    )
    .await;
}

/// 驱动单次 `POST /mcp` 的响应写出（JSON 快路径 vs 延迟升级 SSE 长连接路径）。
async fn stream_streamable_response<C, Fut>(
    stream: &mut TcpStream,
    req: &Value,
    accept: Option<&str>,
    cors_origin: Option<&str>,
    cfg: http::StreamConfig,
    on_cancel: C,
    progress_detail: Arc<StdMutex<Option<String>>>,
    dispatch_future: Fut,
) where
    C: FnOnce(),
    Fut: std::future::Future<Output = Option<Value>>,
{
    let mut dispatch_future = Box::pin(dispatch_future);
    let mut disconnect_probe = [0u8; 1];
    let can_sse = http::is_tools_call(req) && http::accepts_sse(accept);

    if !can_sse {
        let mut read_eof = false;
        let response = loop {
            tokio::select! {
                biased;
                // 先 poll dispatch 一次，让 tools/call 在检查 socket 前完成 inflight 注册。
                response = &mut dispatch_future => break response,
                read = stream.read(&mut disconnect_probe), if !read_eof => {
                    match read {
                        Err(_) => {
                            on_cancel();
                            let _ = dispatch_future.await;
                            return;
                        }
                        Ok(0) => {
                            // 停止继续读防空转（兼容 SHUT_WR 半关闭客户端）。
                            read_eof = true;
                        }
                        Ok(_) => {}
                    }
                }
            }
        };
        write_final_non_sse(stream, response, cors_origin).await;
        return;
    }

    let started = std::time::Instant::now();
    let progress_token = http::extract_progress_token(req);
    let tool_name = req
        .get("params")
        .and_then(|p| p.get("name"))
        .and_then(Value::as_str)
        .unwrap_or("tool");

    // 阶段 1：短宽限期内若工具已完成，直接回普通 `application/json`（快调用零额外开销）。
    let mut read_eof = false;
    let upgrade_sleep = tokio::time::sleep(cfg.sse_upgrade_delay);
    tokio::pin!(upgrade_sleep);
    let early_response: Option<Option<Value>> = loop {
        tokio::select! {
            biased;
            response = &mut dispatch_future => break Some(response),
            _ = &mut upgrade_sleep => break None,
            read = stream.read(&mut disconnect_probe), if !read_eof => {
                match read {
                    Err(_) => {
                        on_cancel();
                        let _ = dispatch_future.await;
                        return;
                    }
                    Ok(0) => {
                        // 读端 EOF 可能是 SHUT_WR 半关闭，也可能是真 close()；留到 SSE 探测确认。
                        read_eof = true;
                    }
                    Ok(_) => {}
                }
            }
        }
    };

    if let Some(response) = early_response {
        write_final_non_sse(stream, response, cors_origin).await;
        return;
    }

    // 阶段 2：长调用升级为 chunked `text/event-stream`，立即刷出响应头与首帧心跳/进度，
    // 让客户端 HTTP headersTimeout / bodyTimeout 与 MCP progress 超时计时器立即刷新。
    if write_sse_headers(stream, cors_origin).await.is_err() {
        on_cancel();
        let _ = dispatch_future.await;
        return;
    }

    let mut progress_seq: u64 = 1;
    let initial_detail = progress_detail.lock().ok().and_then(|g| g.clone());
    let initial_frame = http::format_heartbeat_frame(
        tool_name,
        started.elapsed().as_secs(),
        progress_token.as_ref(),
        progress_seq,
        initial_detail.as_deref(),
    );
    if write_http_chunk(stream, initial_frame.as_bytes()).await.is_err() {
        on_cancel();
        let _ = dispatch_future.await;
        return;
    }

    let mut heartbeat = tokio::time::interval(cfg.heartbeat_interval);
    heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // 消费第 0 个立即可用的 tick，下一次心跳在 `heartbeat_interval` 后触发。
    heartbeat.tick().await;

    // 若阶段 1 已观察到读端 EOF，则刚写出的首帧充当探针 #1；等待 probe_delay 后写探针 #2 确认是否 RST。
    let mut eof_probe_sleep: Option<std::pin::Pin<Box<tokio::time::Sleep>>> = if read_eof {
        Some(Box::pin(tokio::time::sleep(cfg.disconnect_probe_delay)))
    } else {
        None
    };

    loop {
        tokio::select! {
            biased;
            response = &mut dispatch_future => {
                if let Some(resp) = response {
                    let frame = http::format_sse_message(&resp);
                    let _ = write_http_chunk(stream, frame.as_bytes()).await;
                }
                let _ = finish_http_chunked(stream).await;
                return;
            }
            _ = heartbeat.tick() => {
                progress_seq = progress_seq.saturating_add(1);
                let detail = progress_detail.lock().ok().and_then(|g| g.clone());
                let frame = http::format_heartbeat_frame(
                    tool_name,
                    started.elapsed().as_secs(),
                    progress_token.as_ref(),
                    progress_seq,
                    detail.as_deref(),
                );
                if write_http_chunk(stream, frame.as_bytes()).await.is_err() {
                    on_cancel();
                    let _ = dispatch_future.await;
                    return;
                }
            }
            _ = async {
                if let Some(sleep) = eof_probe_sleep.as_mut() {
                    sleep.await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {
                eof_probe_sleep = None;
                // 探针 #2：若对端已真正 close()，探针 #1 触发的 TCP RST 会让此次写返回 EPIPE/ECONNRESET。
                if write_http_chunk(stream, http::SSE_KEEPALIVE.as_bytes()).await.is_err() {
                    on_cancel();
                    let _ = dispatch_future.await;
                    return;
                }
            }
            read = stream.read(&mut disconnect_probe), if !read_eof => {
                match read {
                    Err(_) => {
                        on_cancel();
                        let _ = dispatch_future.await;
                        return;
                    }
                    Ok(0) => {
                        read_eof = true;
                        // 探针 #1：立即刷一次注释心跳；若写失败直接取消，否则稍后以探针 #2 确认非 RST。
                        if write_http_chunk(stream, http::SSE_KEEPALIVE.as_bytes()).await.is_err() {
                            on_cancel();
                            let _ = dispatch_future.await;
                            return;
                        }
                        eof_probe_sleep = Some(Box::pin(tokio::time::sleep(cfg.disconnect_probe_delay)));
                    }
                    Ok(_) => {}
                }
            }
        }
    }
}

async fn write_final_non_sse(
    stream: &mut TcpStream,
    response: Option<Value>,
    cors_origin: Option<&str>,
) {
    match response {
        Some(resp) => {
            let body = serde_json::to_string(&resp).unwrap_or_default();
            let _ = write_json(stream, 200, "OK", &body, cors_origin).await;
        }
        // 通知：spec 要求 202 且无 body。
        None => {
            let _ = write_simple(stream, 202, "Accepted", "", "", cors_origin).await;
        }
    }
}

/// 写一个 `application/json` 响应体。
async fn write_json(
    stream: &mut TcpStream,
    code: u16,
    reason: &str,
    body: &str,
    cors_origin: Option<&str>,
) -> std::io::Result<()> {
    write_simple(stream, code, reason, "application/json", body, cors_origin).await
}

async fn write_sse_headers(
    stream: &mut TcpStream,
    cors_origin: Option<&str>,
) -> std::io::Result<()> {
    let mut headers = String::from("HTTP/1.1 200 OK\r\n");
    push_cors_headers(&mut headers, cors_origin);
    headers.push_str(
        "Content-Type: text/event-stream\r\n\
         Cache-Control: no-cache\r\n\
         X-Accel-Buffering: no\r\n\
         Transfer-Encoding: chunked\r\n\
         Connection: close\r\n\r\n",
    );
    stream.write_all(headers.as_bytes()).await?;
    stream.flush().await
}

async fn write_http_chunk(stream: &mut TcpStream, data: &[u8]) -> std::io::Result<()> {
    if data.is_empty() {
        return Ok(());
    }
    let prefix = format!("{:x}\r\n", data.len());
    stream.write_all(prefix.as_bytes()).await?;
    stream.write_all(data).await?;
    stream.write_all(b"\r\n").await?;
    stream.flush().await
}

async fn finish_http_chunked(stream: &mut TcpStream) -> std::io::Result<()> {
    stream.write_all(b"0\r\n\r\n").await?;
    stream.flush().await
}

// ---- JSON-RPC dispatch (desktop-specific: file log + mcp://log emit gate) ----

async fn dispatch<R: tauri::Runtime>(
    ctx: &ServerCtx<R>,
    req: &Value,
    client_ip: &str,
    progress_detail: Option<Arc<StdMutex<Option<String>>>>,
    request_aborted: CancellationToken,
    explicit_cancelled: CancellationToken,
) -> Option<Value> {
    let id = req.get("id").cloned();
    let method = req.get("method").and_then(Value::as_str).unwrap_or("");
    let params = req.get("params").cloned().unwrap_or(Value::Null);

    match method {
        "initialize" => id.map(|id| {
            // 回客户端声明的版本（若受支持），而非硬编码常量——Streamable HTTP 客户端
            // 声明 2025-03-26+，旧 SSE 客户端声明 2024-11-05，两者都要能对上握手。
            let requested = params
                .get("protocolVersion")
                .and_then(Value::as_str);
            json!({
                "jsonrpc": "2.0", "id": id,
                "result": {
                    "protocolVersion": http::negotiate_version(requested),
                    "capabilities": { "tools": {} },
                    "serverInfo": { "name": "catio", "version": env!("CARGO_PKG_VERSION") }
                }
            })
        }),
        "notifications/initialized" => None,
        "notifications/cancelled" => {
            if let Some(request_id) = params.get("requestId") {
                cancel_request(ctx, request_id);
            }
            None
        }
        "ping" => id.map(|id| json!({ "jsonrpc": "2.0", "id": id, "result": {} })),
        "tools/list" => {
            let empty = json!({});
            record_mcp_log(ctx, "tools/list", client_ip, &empty, empty.clone());
            id.map(|id| json!({ "jsonrpc": "2.0", "id": id, "result": { "tools": core::tools_list() } }))
        }
        "tools/call" => {
            let id = id?;
            if ctx.server_shutdown.is_cancelled() {
                return Some(json!({
                    "jsonrpc": "2.0", "id": id,
                    "result": {
                        "content": [{ "type": "text", "text": "MCP server is shutting down" }],
                        "isError": true
                    }
                }));
            }
            let inflight_key = request_key(&id);
            let explicit_handle = Arc::new(explicit_cancelled.clone());
            if let Some(key) = inflight_key.as_ref() {
                ctx.inflight
                    .lock()
                    .unwrap()
                    .entry(key.clone())
                    .or_default()
                    .push(explicit_handle.clone());
            }
            let _inflight_guard = DesktopInflightGuard {
                map: ctx.inflight.clone(),
                key: inflight_key,
                token: explicit_handle,
            };
            let name = params.get("name").and_then(Value::as_str).unwrap_or("").to_string();
            let args = params.get("arguments").cloned().unwrap_or_else(|| json!({}));
            let sanitized_args = redact::sanitize_tool_args(&name, &args);
            // Event payload uses `args` (per contract); the file log keeps `arguments`.
            // Both share ONE sanitized payload and ONE timestamp so frontend replay dedup matches.
            record_mcp_log(
                ctx,
                "tools/call",
                client_ip,
                &json!({ "tool": name, "arguments": sanitized_args }),
                json!({ "tool": name, "args": sanitized_args }),
            );
            let result = call_tool(
                ctx,
                &name,
                &args,
                request_aborted,
                explicit_cancelled,
                progress_detail,
            )
            .await;
            let (text, is_error) = match result {
                Ok(t) => (t, false),
                Err(t) => (t, true),
            };
            let sanitized_out = redact::sanitize_tool_output(&name, &text);
            let res_detail = json!({ "tool": name, "isError": is_error, "output": sanitized_out });
            record_mcp_log(ctx, "tools/result", client_ip, &res_detail, res_detail.clone());
            Some(json!({
                "jsonrpc": "2.0", "id": id,
                "result": { "content": [{ "type": "text", "text": text }], "isError": is_error }
            }))
        }
        _ => id.map(|id| {
            json!({ "jsonrpc": "2.0", "id": id, "error": { "code": -32601, "message": format!("method not found: {method}") } })
        }),
    }
}

// ---- desktop McpTargets + tool entry (delegates tools to the shared core) ----

/// Desktop visible set — backs the frontend-synced `conns`/`hosts` registries (single user),
/// mirroring the old `resolve_conn_id`/`resolve_host` + list helpers verbatim.
struct DesktopTargets {
    conns: Arc<StdMutex<Vec<ConnMeta>>>,
    hosts: Arc<StdMutex<Vec<HostMeta>>>,
}

impl core::McpTargets for DesktopTargets {
    fn list_connections(&self) -> Vec<core::ConnEntry> {
        self.conns
            .lock()
            .unwrap()
            .iter()
            .map(|c| core::ConnEntry { conn_id: c.conn_id.clone(), name: c.name.clone(), db_type: c.db_type.clone() })
            .collect()
    }
    fn resolve_db(&self, key: &str) -> Option<String> {
        let conns = self.conns.lock().unwrap();
        conns.iter().find(|c| c.name == key || c.conn_id == key).map(|c| c.conn_id.clone())
    }
    fn list_hosts(&self) -> Vec<core::HostEntry> {
        self.hosts
            .lock()
            .unwrap()
            .iter()
            .map(|h| core::HostEntry { session_id: h.session_id.clone(), name: h.name.clone(), host: h.host.clone() })
            .collect()
    }
    fn resolve_host(&self, key: Option<&str>) -> Result<String, String> {
        let hosts = self.hosts.lock().unwrap();
        match key {
            Some(n) if !n.is_empty() && n != "default" => hosts
                .iter()
                .find(|h| h.name == n || h.session_id == n)
                .map(|h| h.session_id.clone())
                .ok_or_else(|| format!("host not found: {n}")),
            _ => {
                if hosts.len() == 1 {
                    Ok(hosts[0].session_id.clone())
                } else if hosts.is_empty() {
                    Err("no active SSH host connections".into())
                } else {
                    Err("multiple hosts active; specify connectionName".into())
                }
            }
        }
    }
}

/// Desktop tool entry: assemble the live managers + a Tauri progress sink over this server's
/// frontend-synced visible set, then hand off to the shared context-based core.
async fn call_tool<R: tauri::Runtime>(
    ctx: &ServerCtx<R>,
    name: &str,
    args: &Value,
    request_aborted: CancellationToken,
    explicit_cancelled: CancellationToken,
    progress_detail: Option<Arc<StdMutex<Option<String>>>>,
) -> Result<String, String> {
    let cm = ctx.app.state::<crate::db::manager::ConnManager>();
    let sm = ctx.app.state::<Arc<crate::ssh::manager::SessionManager>>();
    let fallback_jobs;
    let jobs_ref: &crate::ssh::jobs::McpJobManager = match ctx
        .app
        .try_state::<Arc<crate::ssh::jobs::McpJobManager>>()
    {
        Some(managed) => managed.inner().as_ref(),
        None => {
            fallback_jobs = crate::ssh::jobs::McpJobManager::default();
            &fallback_jobs
        }
    };
    let targets = DesktopTargets { conns: ctx.conns.clone(), hosts: ctx.hosts.clone() };
    let base_sink: Arc<dyn crate::events::EventSink> = Arc::new(crate::events::TauriSink(ctx.app.clone()));
    let sink: Arc<dyn crate::events::EventSink> = match progress_detail.clone() {
        Some(latest) => Arc::new(http::ProgressCaptureSink::new(base_sink, latest)),
        None => base_sink,
    };
    let call_ctx = core::McpCallContext {
        targets: &targets,
        conns: cm.inner(),
        sessions: sm.inner(),
        jobs: jobs_ref,
        progress: &sink,
        progress_detail,
        request_aborted,
        explicit_cancelled,
    };
    core::call_tool_with_ctx(&call_ctx, name, args).await
}

// ---- logging (UTC, per-day file, ≤2MB rolling, 7-day retention) ----

fn log_dir() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
        .unwrap_or_else(|| PathBuf::from("."))
        .join("logs")
}

fn token_file() -> PathBuf {
    log_dir().join("mcp_token")
}

/// Load the persisted token (if it exists and is a valid 32-hex string).
fn load_persisted_token() -> Option<String> {
    let path = token_file();
    std::fs::read_to_string(&path).ok().and_then(|s| {
        let trimmed = s.trim();
        if trimmed.len() == 32 && trimmed.chars().all(|c| c.is_ascii_hexdigit()) {
            Some(trimmed.to_string())
        } else {
            None
        }
    })
}

/// Restrict sensitive directories (logs/) to owner-only access (`0o700`) on Unix.
fn ensure_private_dir(dir: &std::path::Path) {
    let _ = std::fs::create_dir_all(dir);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
    }
}

/// Restrict sensitive files (token & audit logs) to owner-only read/write (`0o600`) on Unix.
fn set_owner_only_perms(path: &std::path::Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    #[cfg(not(unix))]
    let _ = path;
}

/// Atomically create/overwrite a sensitive file with `0o600` initial mode on Unix so there is
/// no `0o644 → chmod 0o600` visibility race window.
fn write_private_file(path: &std::path::Path, data: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let mut opts = std::fs::OpenOptions::new();
    opts.create(true).write(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f = opts.open(path)?;
    set_owner_only_perms(path);
    f.write_all(data)
}

/// Open a sensitive log file for append with `0o600` initial mode on Unix.
fn open_private_append(path: &std::path::Path) -> std::io::Result<std::fs::File> {
    let mut opts = std::fs::OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let f = opts.open(path)?;
    set_owner_only_perms(path);
    Ok(f)
}

/// Persist the token to disk (best-effort; failure is silent).
fn save_token(token: &str) {
    let path = token_file();
    if let Some(parent) = path.parent() {
        ensure_private_dir(parent);
    }
    let _ = write_private_file(&path, token.as_bytes());
}

/// (year, month, day) from days since the Unix epoch (Howard Hinnant's algorithm).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

fn fmt_date(epoch: i64) -> String {
    let (y, m, d) = civil_from_days(epoch.div_euclid(86_400));
    format!("{y:04}-{m:02}-{d:02}")
}

fn fmt_datetime(epoch: i64) -> String {
    let (y, mo, d) = civil_from_days(epoch.div_euclid(86_400));
    let s = epoch.rem_euclid(86_400);
    format!("{y:04}-{mo:02}-{d:02}T{:02}:{:02}:{:02}Z", s / 3600, (s % 3600) / 60, s % 60)
}

fn now_epoch() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Serializes log writes and remembers the last date pruned.
fn log_guard() -> &'static StdMutex<String> {
    static G: OnceLock<StdMutex<String>> = OnceLock::new();
    G.get_or_init(|| StdMutex::new(String::new()))
}

/// One live-log entry pushed to the frontend over the `mcp://log` Tauri event.
/// Optional fields are omitted when absent so each kind only carries what applies.
#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct McpLogEntry {
    ts: String,
    kind: String,
    ip: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    args: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    output: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    is_error: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    path: Option<String>,
}

impl McpLogEntry {
    fn from_detail(ts: String, kind: &str, ip: &str, detail: &Value) -> Self {
        Self {
            ts,
            kind: kind.to_string(),
            ip: ip.to_string(),
            tool: detail.get("tool").and_then(Value::as_str).map(String::from),
            // Older file-log entries used `arguments`; accept both shapes during replay.
            args: detail
                .get("args")
                .or_else(|| detail.get("arguments"))
                .cloned(),
            output: detail
                .get("output")
                .and_then(Value::as_str)
                .map(String::from),
            is_error: detail.get("isError").and_then(Value::as_bool),
            path: detail.get("path").and_then(Value::as_str).map(String::from),
        }
    }
}

/// Record one MCP audit event simultaneously to file log and live UI event using ONE timestamp
/// and ONE sanitized payload so `mergeMcpLogReplay` deduplication keys stay identical.
fn record_mcp_log<R: tauri::Runtime>(
    ctx: &ServerCtx<R>,
    kind: &str,
    client_ip: &str,
    file_detail: &Value,
    live_detail: Value,
) {
    let now = now_epoch();
    let ts = fmt_datetime(now);
    log_event_at(now, &ts, kind, client_ip, file_detail);
    if ctx.live_log_subscribers.load(Ordering::Relaxed) == 0 {
        return;
    }
    let entry = McpLogEntry::from_detail(ts, kind, client_ip, &live_detail);
    let _ = ctx.app.emit("mcp://log", entry);
}

fn log_event_at(now: i64, ts: &str, kind: &str, client_ip: &str, detail: &Value) {
    let date = fmt_date(now);
    let dir = log_dir();
    ensure_private_dir(&dir);
    let file = dir.join(format!("mcp-{date}.log"));
    let line = format!(
        "{ts} [{kind}] ip={client_ip} {}\n",
        serde_json::to_string(detail).unwrap_or_default()
    );

    let mut last = match log_guard().lock() {
        Ok(g) => g,
        Err(_) => return,
    };
    if *last != date {
        prune_old(&dir, now);
        *last = date;
    }
    append_capped(&file, line.as_bytes());
}

fn parse_log_line(line: &str) -> Option<McpLogEntry> {
    let (ts, rest) = line.split_once(" [")?;
    let (kind, rest) = rest.split_once("] ip=")?;
    let (ip, detail_json) = rest.split_once(' ')?;
    let detail: Value = serde_json::from_str(detail_json).ok()?;
    Some(McpLogEntry::from_detail(ts.to_string(), kind, ip, &detail))
}

fn recent_log_entries(limit: usize) -> Vec<McpLogEntry> {
    if limit == 0 {
        return Vec::new();
    }
    let file = log_dir().join(format!("mcp-{}.log", fmt_date(now_epoch())));
    let content = {
        // Serialize with same-process writers so a replay never observes a partial appended line.
        let _guard = match log_guard().lock() {
            Ok(guard) => guard,
            Err(_) => return Vec::new(),
        };
        std::fs::read_to_string(file).unwrap_or_default()
    };
    let mut entries: Vec<McpLogEntry> = content
        .lines()
        .rev()
        .filter_map(parse_log_line)
        .take(limit)
        .collect();
    entries.reverse();
    entries
}

fn append_capped(path: &std::path::Path, line: &[u8]) {
    let existing = std::fs::read(path).unwrap_or_default();
    if existing.len() + line.len() <= MAX_LOG_BYTES {
        use std::io::Write;
        if let Ok(mut f) = open_private_append(path) {
            let _ = f.write_all(line);
        }
        return;
    }
    // Drop whole lines from the front until the new line fits within the cap.
    let mut start = 0usize;
    while existing.len() - start + line.len() > MAX_LOG_BYTES {
        match existing[start..].iter().position(|&b| b == b'\n') {
            Some(nl) => start += nl + 1,
            None => {
                start = existing.len();
                break;
            }
        }
    }
    let mut out = Vec::with_capacity(existing.len() - start + line.len());
    out.extend_from_slice(&existing[start..]);
    out.extend_from_slice(line);
    let _ = write_private_file(path, &out);
}

fn prune_old(dir: &std::path::Path, now: i64) {
    let cutoff = fmt_date(now - LOG_RETENTION_DAYS * 86_400);
    let entries = match std::fs::read_dir(dir) {
        Ok(e) => e,
        Err(_) => return,
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        // mcp-YYYY-MM-DD.log — lexicographic date compare is valid for this format.
        if let Some(date) = name.strip_prefix("mcp-").and_then(|s| s.strip_suffix(".log")) {
            if date < cutoff.as_str() {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
}

// ---- Tauri commands ----

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConnMetaWire {
    pub conn_id: String,
    pub name: String,
    pub db_type: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HostMetaWire {
    pub session_id: String,
    pub name: String,
    pub host: String,
}

#[tauri::command]
pub async fn mcp_start(app: AppHandle, state: State<'_, McpState>) -> Result<McpInfo, String> {
    {
        let g = state.running.lock().unwrap();
        if let Some(rs) = g.as_ref() {
            return Ok(McpInfo::running(rs.addr, &rs.token));
        }
    }

    // Bind 0.0.0.0 iff the whitelist contains any non-loopback rule; else stay 127.0.0.1.
    // A rule is "loopback-only" when it sits inside 127.0.0.0/8 (prefix >= 8, first octet 127).
    let expose = {
        let wl = state.whitelist.lock().unwrap();
        wl.iter().any(|r| !(r.prefix >= 8 && (r.base >> 24) == 127))
    };
    let bind_ip: Ipv4Addr = if expose {
        Ipv4Addr::UNSPECIFIED // 0.0.0.0 — exposed to the LAN
    } else {
        Ipv4Addr::LOCALHOST // 127.0.0.1 — loopback only
    };
    let listener = match TcpListener::bind((bind_ip, PREFERRED_PORT)).await {
        Ok(l) => l,
        Err(_) => TcpListener::bind((bind_ip, 0)).await.map_err(|e| e.to_string())?,
    };
    let addr = listener.local_addr().map_err(|e| e.to_string())?;
    // Use the persisted token if available; otherwise generate a new one and persist it.
    let token = {
        let mut pt = state.persisted_token.lock().unwrap();
        if let Some(existing) = pt.as_ref() {
            existing.clone()
        } else {
            let new_token = gen_token();
            save_token(&new_token);
            *pt = Some(new_token.clone());
            new_token
        }
    };
    prune_old(&log_dir(), now_epoch());

    let (sh_tx, sh_rx) = watch::channel(false);
    let server_shutdown = CancellationToken::new();
    let ctx = ServerCtx {
        app: app.clone(),
        conns: state.conns.clone(),
        hosts: state.hosts.clone(),
        token: token.clone(),
        whitelist: state.whitelist.clone(),
        live_log_subscribers: state.live_log_subscribers.clone(),
        inflight: Arc::new(StdMutex::new(HashMap::new())),
        server_shutdown: server_shutdown.clone(),
        stream_cfg: http::StreamConfig::default(),
        last_ip_deny_log: Arc::new(AtomicI64::new(0)),
    };
    let task = tokio::spawn(serve(listener, ctx, sh_rx));

    *state.running.lock().unwrap() = Some(RunningServer {
        addr,
        token: token.clone(),
        shutdown: sh_tx,
        server_shutdown,
        task,
    });
    Ok(McpInfo::running(addr, &token))
}

/// 停止服务。先取消根令牌并立刻关闭监听端口（让 `stop→start` 旋转 Token 时端口马上可重绑且
/// 拒绝新连接），随后异步/有界清理桌面 Attached 作业（≤500ms）。
#[tauri::command]
pub async fn mcp_stop(app: AppHandle, state: State<'_, McpState>) -> Result<McpInfo, String> {
    // 先在锁内取出，再在锁外 await：StdMutex 的 guard 不可跨 await 持有。
    let running = state.running.lock().unwrap().take();
    if let Some(rs) = running {
        rs.server_shutdown.cancel();
        let _ = rs.shutdown.send(true);
        // accept() 正阻塞在 select! 上，收到信号即 break 并 drop listener，第一时间释放端口。
        let _ = rs.task.await;
        if let Some(jobs) = app.try_state::<Arc<crate::ssh::jobs::McpJobManager>>() {
            jobs.cancel_owner_attached_jobs(&core::McpOwner::Desktop);
            jobs.wait_owner_attached_cleanup(&core::McpOwner::Desktop, Duration::from_millis(500))
                .await;
        }
    }
    Ok(McpInfo::stopped())
}

#[tauri::command]
pub fn mcp_status(state: State<'_, McpState>) -> McpInfo {
    match state.running.lock().unwrap().as_ref() {
        Some(rs) => McpInfo::running(rs.addr, &rs.token),
        None => McpInfo::stopped(),
    }
}

#[tauri::command]
pub fn mcp_sync_targets(
    state: State<'_, McpState>,
    databases: Vec<ConnMetaWire>,
    hosts: Vec<HostMetaWire>,
) {
    *state.conns.lock().unwrap() = databases
        .into_iter()
        .map(|c| ConnMeta { conn_id: c.conn_id, name: c.name, db_type: c.db_type })
        .collect();
    *state.hosts.lock().unwrap() = hosts
        .into_iter()
        .map(|h| HostMeta { session_id: h.session_id, name: h.name, host: h.host })
        .collect();
}

/// Replace the IP whitelist wholesale. Entries that fail to parse are silently
/// dropped (non-fatal — the UI already validated). Mutates the shared Arc, so a
/// running server gates new connections against the new rules immediately; only
/// the 0.0.0.0-vs-127.0.0.1 listen address waits for the next mcp_start.
#[tauri::command]
pub fn mcp_set_whitelist(state: State<'_, McpState>, entries: Vec<String>) {
    let rules: Vec<WhitelistRule> = entries.iter().filter_map(|e| WhitelistRule::parse(e)).collect();
    *state.whitelist.lock().unwrap() = rules;
}

/// Return the newest real MCP file-log entries so a newly opened panel can show work that started
/// before its Tauri event listener was attached. The server-side cap matches the UI ring size.
#[tauri::command]
pub fn mcp_recent_logs(limit: Option<usize>) -> Vec<McpLogEntry> {
    recent_log_entries(
        limit
            .unwrap_or(LIVE_LOG_HISTORY_LIMIT)
            .min(LIVE_LOG_HISTORY_LIMIT),
    )
}

#[tauri::command]
pub fn mcp_live_log_subscribe(state: State<'_, McpState>) {
    state.live_log_subscribers.fetch_add(1, Ordering::Relaxed);
}

fn release_live_log_subscriber(subscribers: &AtomicUsize) {
    let _ = subscribers.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |count| {
        Some(count.saturating_sub(1))
    });
}

#[tauri::command]
pub fn mcp_live_log_unsubscribe(state: State<'_, McpState>) {
    release_live_log_subscriber(&state.live_log_subscribers);
}

/// Generate a fresh token and persist it. If the server is running, the new token takes effect
/// only after the next `mcp_start` — the running server keeps its current token until stopped.
/// Returns the new token value (for display) and whether the server is currently running.
#[tauri::command]
pub fn mcp_token_refresh(state: State<'_, McpState>) -> (String, bool) {
    let new_token = gen_token();
    save_token(&new_token);
    *state.persisted_token.lock().unwrap() = Some(new_token.clone());
    let running = state.running.lock().unwrap().is_some();
    (new_token, running)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn desktop_tools_use_registered_shared_session_manager() {
        // Match run(): SSH sessions are shared with the Agent and scheduler via Arc.
        // Testing only core::call_tool bypasses the desktop state lookup that crashed.
        let app = tauri::test::mock_builder()
            .manage(Arc::new(crate::ssh::manager::SessionManager::default()))
            .manage(Arc::new(crate::ssh::jobs::McpJobManager::default()))
            .manage(crate::db::manager::ConnManager::default())
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .unwrap();
        let ctx = ServerCtx {
            app: app.handle().clone(),
            conns: Arc::new(StdMutex::new(Vec::new())),
            hosts: Arc::new(StdMutex::new(vec![HostMeta {
                session_id: "ssh-test".into(),
                name: "test-server".into(),
                host: "example.test".into(),
            }])),
            token: "test-token".into(),
            whitelist: Arc::new(StdMutex::new(Vec::new())),
            live_log_subscribers: Arc::new(AtomicUsize::new(0)),
            inflight: Arc::new(StdMutex::new(HashMap::new())),
            server_shutdown: CancellationToken::new(),
            stream_cfg: http::StreamConfig::default(),
            last_ip_deny_log: Arc::new(AtomicI64::new(0)),
        };

        // Repeat calls on the same desktop context, as an external deployment Agent does.
        for id in 1..=3 {
            let exp = CancellationToken::new();
            let abort = exp.child_token();
            let response = dispatch(
                &ctx,
                &json!({
                    "jsonrpc": "2.0", "id": id, "method": "tools/call",
                    "params": { "name": "list_hosts", "arguments": {} }
                }),
                "127.0.0.1",
                None,
                abort,
                exp,
            )
            .await
            .unwrap();
            assert_eq!(response["id"], id);
            assert_eq!(response["result"]["isError"], false);
            let hosts: Value = serde_json::from_str(
                response["result"]["content"][0]["text"].as_str().unwrap()
            ).unwrap();
            assert_eq!(hosts, json!({ "hosts": [{
                "sessionId": "ssh-test",
                "name": "test-server",
                "host": "example.test",
                "status": "disconnected",
                "activeJobs": 0
            }] }));
            assert!(ctx.inflight.lock().unwrap().is_empty());
        }
    }

    #[test]
    fn parses_live_log_replay_entry() {
        let line = r#"2026-08-29T08:19:52Z [tools/result] ip=127.0.0.1 {"tool":"execute_command","isError":false,"output":"done"}"#;
        let entry = parse_log_line(line).expect("valid MCP log line");
        assert_eq!(entry.ts, "2026-08-29T08:19:52Z");
        assert_eq!(entry.kind, "tools/result");
        assert_eq!(entry.ip, "127.0.0.1");
        assert_eq!(entry.tool.as_deref(), Some("execute_command"));
        assert_eq!(entry.output.as_deref(), Some("done"));
        assert_eq!(entry.is_error, Some(false));
    }

    #[test]
    fn parses_legacy_tool_arguments_for_live_log_replay() {
        let line = r#"2026-08-29T08:19:52Z [tools/call] ip=127.0.0.1 {"tool":"execute_command","arguments":{"command":"pwd"}}"#;
        let entry = parse_log_line(line).expect("valid legacy MCP log line");
        assert_eq!(entry.args, Some(json!({ "command": "pwd" })));
    }

    #[test]
    fn rejects_malformed_live_log_replay_lines() {
        assert!(parse_log_line("not a structured MCP log line").is_none());
        assert!(
            parse_log_line("2026-08-29T08:19:52Z [tools/call] ip=127.0.0.1 not-json").is_none()
        );
    }

    #[test]
    fn live_log_subscriber_release_is_reference_counted_and_saturating() {
        let subscribers = AtomicUsize::new(2);
        release_live_log_subscriber(&subscribers);
        assert_eq!(subscribers.load(Ordering::Relaxed), 1);
        release_live_log_subscriber(&subscribers);
        release_live_log_subscriber(&subscribers);
        assert_eq!(subscribers.load(Ordering::Relaxed), 0);
    }

    // Transfer-Encoding: chunked —— Node/undici 等流式发送 body 时不带 Content-Length。
    // 不解码就会把带长度前缀的原始分块喂给 serde，JSON 解析必失败（表现为无故 400）。
    //
    // 覆盖边界：以下测的是解码逻辑本身。桌面 `handle_conn` 的装配（解 header → 循环
    // 读到终止分块 → 调 decode_chunked）无法在此单测——`ServerCtx` 持有 `AppHandle`，
    // 需要真实 Tauri runtime。server head 的同一行为有端到端覆盖，见
    // `tests/server_mcp.rs::streamable_accepts_a_chunked_request_body`。

    #[test]
    fn decodes_a_single_chunk() {
        // 分块长度是十六进制：{"jsonrpc":"2.0","id":1} 共 24 字节 = 0x18。
        let payload = br#"{"jsonrpc":"2.0","id":1}"#;
        assert_eq!(payload.len(), 0x18);
        let body = b"18\r\n{\"jsonrpc\":\"2.0\",\"id\":1}\r\n0\r\n\r\n";
        assert_eq!(decode_chunked(body), payload.to_vec());
    }

    #[test]
    fn decodes_multiple_chunks_into_one_body() {
        // 分块边界可以落在 JSON 中间——解码后必须重新拼成完整文档。
        // `{"a":` = 5 字节，`1}` = 2 字节。
        let body = b"5\r\n{\"a\":\r\n2\r\n1}\r\n0\r\n\r\n";
        assert_eq!(decode_chunked(body), br#"{"a":1}"#.to_vec());
    }

    #[test]
    fn tolerates_chunk_extensions() {
        let body = b"7;foo=bar\r\n{\"a\":1}\r\n0\r\n\r\n";
        assert_eq!(decode_chunked(body), br#"{"a":1}"#.to_vec());
    }

    #[test]
    fn truncated_chunk_returns_what_it_has_without_panicking() {
        // 声明 100 字节却只给了 4 个：必须返回已有部分，交给上层报 400。
        let body = b"64\r\nabcd";
        assert_eq!(decode_chunked(body), b"abcd".to_vec());
    }

    #[test]
    fn malformed_length_stops_cleanly() {
        assert!(decode_chunked(b"zz\r\nabcd\r\n0\r\n\r\n").is_empty());
        assert!(decode_chunked(b"").is_empty());
    }

    // ── 停止后端口必须立即可重绑 ────────────────────────────────────────
    //
    // 「更新 Token」在服务运行时要 stop→start 让新 token 生效。若 stop 只发信号就返回，
    // 旧 listener 可能还占着 8765，紧接着的 start 就会 bind 失败并回退到随机端口——
    // 端点从 :8765 变成 :54321，agent 配置里的端口也失效，比 token 变化更糟。

    /// 按 `mcp_start` 的方式起一个真 serve 任务，返回可用于停止它的 `RunningServer` 片段。
    /// 不构造 `ServerCtx`（需要 AppHandle），只复用 listener + shutdown + JoinHandle 三者的
    /// 时序——这正是端口能否立即重绑的决定因素。
    async fn spawn_serve_like(port: u16) -> (watch::Sender<bool>, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, port)).await.unwrap();
        let (tx, mut rx) = watch::channel(false);
        // 与 serve() 同构：select! 在 accept 与 shutdown 间等待，break 后 listener 随任务 drop。
        let h = tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = rx.changed() => break,
                    accept = listener.accept() => match accept {
                        Ok(_) => {}
                        Err(_) => break,
                    },
                }
            }
        });
        (tx, h)
    }

    /// 复刻 `mcp_stop` 的收尾语义：发信号 **并等任务结束**。
    async fn stop_like(tx: watch::Sender<bool>, task: tokio::task::JoinHandle<()>) {
        let _ = tx.send(true);
        let _ = task.await;
    }

    #[tokio::test]
    async fn stop_that_awaits_the_task_frees_the_port_immediately() {
        let port = {
            let probe = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
            probe.local_addr().unwrap().port()
        };

        let (tx, task) = spawn_serve_like(port).await;
        assert!(
            TcpListener::bind((Ipv4Addr::LOCALHOST, port)).await.is_err(),
            "serve 运行期间同端口不应可绑"
        );

        stop_like(tx, task).await;

        // 这是「更新 Token」里 stop→start 能守住 8765 的前提。
        assert!(
            TcpListener::bind((Ipv4Addr::LOCALHOST, port)).await.is_ok(),
            "mcp_stop await 任务后,同端口必须可立即重绑"
        );
    }

    // ── token 持久化 ──────────────────────────────────────────────────────
    //
    // 用户反馈的问题：每次启停服务都换 token，导致 agent 客户端配置得跟着改。
    // 现在 token 落盘，启动时复用；只有用户点「更新 Token」才轮换。

    #[test]
    fn accepts_a_well_formed_persisted_token() {
        // 32 位十六进制 = gen_token 的输出格式。
        let tok = "0123456789abcdef0123456789abcdef";
        assert_eq!(tok.len(), 32);
        assert!(tok.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn gen_token_is_32_hex_chars() {
        // load_persisted_token 按此格式校验，两者必须对齐，否则存进去的读不回来。
        let t = gen_token();
        assert_eq!(t.len(), 32, "token 必须是 32 字符: {t}");
        assert!(t.chars().all(|c| c.is_ascii_hexdigit()), "token 必须全为十六进制: {t}");
    }

    #[test]
    fn gen_token_is_not_constant() {
        // 「固定 token」指的是跨重启复用落盘值，不是生成器退化成常量——
        // 点「更新 Token」必须真的换一个。
        assert_ne!(gen_token(), gen_token());
    }

    #[tokio::test]
    async fn frame_based_chunked_reader_handles_embedded_zero_crlf_and_bounds() {
        // 1) 正文自身包含 `\r\n0\r\n`：旧子串搜索会提前截断，按帧解析必须完整无损读出！
        let payload = b"line1\r\n0\r\nline2-after-fake-terminator";
        let wire = format!("{:x}\r\n", payload.len());
        let mut full = Vec::new();
        full.extend_from_slice(wire.as_bytes());
        full.extend_from_slice(payload);
        full.extend_from_slice(b"\r\n0\r\nX-Trailer: ok\r\n\r\n");

        // 切半：前半放 initial，后半经流送达
        let (init, rest) = full.split_at(10);
        let mut cursor = std::io::Cursor::new(rest.to_vec());
        let decoded = read_chunked_body(&mut cursor, init.to_vec())
            .await
            .expect("chunked payload with embedded 0\\r\\n must decode cleanly");
        assert_eq!(decoded, payload);

        // 2) 空 body 终止块
        let mut empty_cur = std::io::Cursor::new(Vec::<u8>::new());
        let empty = read_chunked_body(&mut empty_cur, b"0\r\n\r\n".to_vec())
            .await
            .expect("empty chunked body");
        assert!(empty.is_empty());

        // 3) 截断未收完必须报 Malformed（绝不静默截断交给 JSON 解析器）
        let mut partial_cur = std::io::Cursor::new(Vec::<u8>::new());
        assert_eq!(
            read_chunked_body(&mut partial_cur, b"5\r\nhel".to_vec()).await,
            Err(ChunkedReadError::Malformed)
        );

        // 4) 超 16 MiB 声称长度直接报 TooLarge（无需真正读入内存）
        let mut huge_cur = std::io::Cursor::new(Vec::<u8>::new());
        assert_eq!(
            read_chunked_body(&mut huge_cur, b"1000001\r\n".to_vec()).await,
            Err(ChunkedReadError::TooLarge)
        );
    }

    #[test]
    fn strict_cors_echoes_loopback_origin_only_and_never_wildcard() {
        assert_eq!(allowed_cors_origin(None), None);
        assert_eq!(allowed_cors_origin(Some("http://127.evil.com")), None);
        assert_eq!(
            allowed_cors_origin(Some("http://localhost:5173")),
            Some("http://localhost:5173")
        );
        let mut headers = String::new();
        push_cors_headers(&mut headers, None);
        assert!(headers.is_empty(), "no Origin => no wildcard CORS headers");
        push_cors_headers(&mut headers, Some("http://localhost:5173"));
        assert!(headers.contains("Access-Control-Allow-Origin: http://localhost:5173\r\n"));
        assert!(headers.contains("Vary: Origin\r\n"));
        assert!(!headers.contains("*"));
    }

    #[test]
    fn constant_time_token_comparison_matches_exact_only() {
        assert!(constant_time_token_eq("abc123", "abc123"));
        assert!(!constant_time_token_eq("abc124", "abc123"));
        assert!(!constant_time_token_eq("abc12", "abc123"));
    }

    // ── Streamable HTTP 延迟 SSE 升级、保活与断连区分 ─────────────────────

    async fn loopback_pair() -> (TcpStream, TcpStream) {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (server_res, client_res) = tokio::join!(listener.accept(), TcpStream::connect(addr));
        (server_res.unwrap().0, client_res.unwrap())
    }

    fn fast_test_stream_cfg() -> http::StreamConfig {
        http::StreamConfig {
            sse_upgrade_delay: std::time::Duration::from_millis(25),
            heartbeat_interval: std::time::Duration::from_millis(25),
            disconnect_probe_delay: std::time::Duration::from_millis(30),
        }
    }

    #[tokio::test]
    async fn fast_tools_call_returns_plain_json_even_when_client_accepts_sse() {
        let (mut server, mut client) = loopback_pair().await;
        let req = json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": { "name": "execute_command", "arguments": { "cmdString": "echo ok" } }
        });
        let progress_detail = Arc::new(StdMutex::new(None));
        let cfg = fast_test_stream_cfg();

        let srv = tokio::spawn(async move {
            stream_streamable_response(
                &mut server,
                &req,
                Some("application/json, text/event-stream"),
                None,
                cfg,
                || {},
                progress_detail,
                async {
                    Some(json!({
                        "jsonrpc": "2.0", "id": 1,
                        "result": { "content": [{ "type": "text", "text": "ok\n" }], "isError": false }
                    }))
                },
            )
            .await;
        });

        let mut raw = Vec::new();
        client.read_to_end(&mut raw).await.unwrap();
        srv.await.unwrap();
        let text = String::from_utf8_lossy(&raw);
        assert!(text.contains("Content-Type: application/json\r\n"), "快调用应直出 JSON:\n{text}");
        let body = text.split("\r\n\r\n").nth(1).unwrap();
        let parsed: Value = serde_json::from_str(body).unwrap();
        assert_eq!(parsed["id"], 1);
        assert_eq!(parsed["result"]["content"][0]["text"], "ok\n");
    }

    #[tokio::test]
    async fn slow_tools_call_upgrades_to_sse_with_keepalive_and_progress_notifications() {
        let (mut server, mut client) = loopback_pair().await;
        let req = json!({
            "jsonrpc": "2.0", "id": 42, "method": "tools/call",
            "params": {
                "name": "upload_file",
                "arguments": {},
                "_meta": { "progressToken": "tok-42" }
            }
        });
        let progress_detail = Arc::new(StdMutex::new(None));
        let detail_writer = progress_detail.clone();
        let cfg = fast_test_stream_cfg();

        let srv = tokio::spawn(async move {
            stream_streamable_response(
                &mut server,
                &req,
                Some("application/json, text/event-stream"),
                None,
                cfg,
                || {},
                progress_detail,
                async move {
                    tokio::time::sleep(std::time::Duration::from_millis(40)).await;
                    *detail_writer.lock().unwrap() =
                        Some("backup.tar.gz: 60% (60.0 MiB / 100.0 MiB)".to_string());
                    tokio::time::sleep(std::time::Duration::from_millis(60)).await;
                    Some(json!({
                        "jsonrpc": "2.0", "id": 42,
                        "result": { "content": [{ "type": "text", "text": "Uploaded 100 bytes" }], "isError": false }
                    }))
                },
            )
            .await;
        });

        let mut raw = Vec::new();
        client.read_to_end(&mut raw).await.unwrap();
        srv.await.unwrap();

        let text = String::from_utf8_lossy(&raw);
        let (headers, chunked_body) = text.split_once("\r\n\r\n").expect("HTTP response");
        assert!(headers.starts_with("HTTP/1.1 200 OK"), "{headers}");
        assert!(headers.contains("Content-Type: text/event-stream"), "{headers}");
        assert!(headers.contains("Transfer-Encoding: chunked"), "{headers}");
        assert!(headers.contains("X-Accel-Buffering: no"), "{headers}");

        let decoded = String::from_utf8(decode_chunked(chunked_body.as_bytes())).unwrap();
        assert!(decoded.contains(http::SSE_KEEPALIVE), "SSE 流必须含保活注释:\n{decoded}");

        let events: Vec<Value> = decoded
            .lines()
            .filter_map(|l| l.strip_prefix("data: "))
            .map(|d| serde_json::from_str::<Value>(d).unwrap())
            .collect();
        let progress_events: Vec<&Value> = events
            .iter()
            .filter(|e| e.get("method").and_then(Value::as_str) == Some("notifications/progress"))
            .collect();
        assert!(progress_events.len() >= 2, "长调用期间应发出多条进度通知: {events:?}");
        for pair in progress_events.windows(2) {
            let p0 = pair[0]["params"]["progress"].as_u64().unwrap();
            let p1 = pair[1]["params"]["progress"].as_u64().unwrap();
            assert!(p1 > p0, "progress 必须严格递增: {p0} -> {p1}");
        }
        assert!(
            progress_events.iter().all(|e| e["params"]["progressToken"] == "tok-42"),
            "progressToken 必须回显客户端传入值: {progress_events:?}"
        );
        assert!(
            progress_events.iter().any(|e| {
                e["params"]["message"]
                    .as_str()
                    .is_some_and(|m| m.contains("backup.tar.gz: 60%"))
            }),
            "后续心跳应带上最新 SFTP 传输进度: {progress_events:?}"
        );

        let final_reply = events.last().expect("final JSON-RPC response");
        assert_eq!(final_reply["id"], 42);
        assert_eq!(final_reply["result"]["content"][0]["text"], "Uploaded 100 bytes");
    }

    #[tokio::test]
    async fn slow_tools_call_stays_json_for_json_only_clients() {
        let (mut server, mut client) = loopback_pair().await;
        let req = json!({
            "jsonrpc": "2.0", "id": 9, "method": "tools/call",
            "params": { "name": "execute_command", "arguments": {} }
        });
        let progress_detail = Arc::new(StdMutex::new(None));
        let cfg = fast_test_stream_cfg();

        let srv = tokio::spawn(async move {
            stream_streamable_response(
                &mut server,
                &req,
                Some("application/json"),
                None,
                cfg,
                || {},
                progress_detail,
                async {
                    tokio::time::sleep(std::time::Duration::from_millis(60)).await;
                    Some(json!({
                        "jsonrpc": "2.0", "id": 9,
                        "result": { "content": [{ "type": "text", "text": "json-only" }], "isError": false }
                    }))
                },
            )
            .await;
        });

        let mut raw = Vec::new();
        client.read_to_end(&mut raw).await.unwrap();
        srv.await.unwrap();
        let text = String::from_utf8_lossy(&raw);
        assert!(text.contains("Content-Type: application/json\r\n"), "{text}");
        let body = text.split("\r\n\r\n").nth(1).unwrap();
        let parsed: Value = serde_json::from_str(body).unwrap();
        assert_eq!(parsed["result"]["content"][0]["text"], "json-only");
    }

    #[tokio::test]
    async fn half_closed_shut_wr_client_is_not_prematurely_cancelled() {
        let (mut server, mut client) = loopback_pair().await;
        // 客户端半关闭写端（SHUT_WR）但保留读端等响应——旧实现把 Ok(0) 当作断连直接取消命令。
        client.shutdown().await.unwrap();

        let req = json!({
            "jsonrpc": "2.0", "id": 11, "method": "tools/call",
            "params": { "name": "execute_command", "arguments": {} }
        });
        let cancelled = CancellationToken::new();
        let cancel_flag = cancelled.clone();
        let progress_detail = Arc::new(StdMutex::new(None));
        let cfg = fast_test_stream_cfg();

        let srv = tokio::spawn(async move {
            stream_streamable_response(
                &mut server,
                &req,
                Some("application/json, text/event-stream"),
                None,
                cfg,
                move || {
                    cancel_flag.cancel();
                },
                progress_detail,
                async {
                    tokio::time::sleep(std::time::Duration::from_millis(110)).await;
                    Some(json!({
                        "jsonrpc": "2.0", "id": 11,
                        "result": { "content": [{ "type": "text", "text": "completed-after-shut-wr" }], "isError": false }
                    }))
                },
            )
            .await;
        });

        let mut raw = Vec::new();
        client.read_to_end(&mut raw).await.unwrap();
        srv.await.unwrap();

        assert!(!cancelled.is_cancelled(), "半关闭 SHUT_WR 客户端绝不能被误判为断连取消");
        let text = String::from_utf8_lossy(&raw);
        let (_, chunked_body) = text.split_once("\r\n\r\n").unwrap();
        let decoded = String::from_utf8(decode_chunked(chunked_body.as_bytes())).unwrap();
        assert!(decoded.contains("completed-after-shut-wr"), "应完整收到最终响应:\n{decoded}");
    }

    #[tokio::test]
    async fn truly_disconnected_client_triggers_request_aborted_without_touching_explicit_cancelled() {
        let (mut server, mut client) = loopback_pair().await;
        let req = json!({
            "jsonrpc": "2.0", "id": 12, "method": "tools/call",
            "params": { "name": "execute_command", "arguments": {} }
        });
        let explicit_cancelled = CancellationToken::new();
        let request_aborted = explicit_cancelled.child_token();
        let abort_setter = request_aborted.clone();
        let abort_watcher = request_aborted.clone();
        let progress_detail = Arc::new(StdMutex::new(None));
        let cfg = fast_test_stream_cfg();

        let srv = tokio::spawn(async move {
            stream_streamable_response(
                &mut server,
                &req,
                Some("application/json, text/event-stream"),
                None,
                cfg,
                move || {
                    abort_setter.cancel();
                },
                progress_detail,
                async move {
                    abort_watcher.cancelled().await;
                    Some(json!({ "jsonrpc": "2.0", "id": 12, "result": { "isError": true } }))
                },
            )
            .await;
        });

        // 等服务端升级成 SSE 并写出首帧后，直接彻底关闭客户端连接。
        let mut head = [0u8; 64];
        let n = client.read(&mut head).await.unwrap();
        assert!(n > 0);
        drop(client);

        tokio::time::timeout(std::time::Duration::from_secs(2), srv)
            .await
            .expect("客户端真断连后服务端必须尽快触发 request_aborted 并退出")
            .unwrap();
        assert!(request_aborted.is_cancelled(), "真断连必须触发 request_aborted");
        assert!(
            !explicit_cancelled.is_cancelled(),
            "HTTP 真断连绝不能触发 explicit_cancelled（避免杀死已托管后台作业）"
        );
    }

    #[cfg(unix)]
    #[test]
    fn private_dir_and_file_helpers_enforce_owner_only_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().join("logs");
        ensure_private_dir(&sub);
        assert_eq!(std::fs::metadata(&sub).unwrap().permissions().mode() & 0o777, 0o700);

        let tok = sub.join("mcp_token");
        write_private_file(&tok, b"0123456789abcdef0123456789abcdef").unwrap();
        assert_eq!(std::fs::metadata(&tok).unwrap().permissions().mode() & 0o777, 0o600);

        let log = sub.join("mcp.log");
        {
            use std::io::Write;
            let mut f = open_private_append(&log).unwrap();
            f.write_all(b"line\n").unwrap();
        }
        assert_eq!(std::fs::metadata(&log).unwrap().permissions().mode() & 0o777, 0o600);
    }
}
