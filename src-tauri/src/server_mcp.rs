//! Server-head MCP (P3a) — per-user, token-authenticated MCP over axum.
//!
//! Unlike the desktop head (hand-rolled tokio HTTP on 127.0.0.1, single user), the server head is
//! multi-user: every user owns a personal token (`auth.rs` `mcp_tokens`). The MCP endpoint
//! (`POST /mcp`, Streamable HTTP) self-authenticates on `?token=` (NO session cookie —
//! external agents send none) and bypasses the `/api/invoke` cookie gate entirely.
//!
//! OWNER ISOLATION: the token identifies exactly ONE user, so [`ServerTargets`] resolves STRICTLY
//! that user's OWNED connections/sessions — NOT admin-sees-all. Even an admin's MCP token only
//! reaches the admin's own resources (the `is_admin` bypass used by `/api/invoke` deliberately
//! does NOT apply here). A crafted/guessed id outside the owned set resolves to None/Err.
//!
//! The tools are the shared [`crate::mcp::core`] implementation; this module only adds the
//! transport: a small JSON-RPC envelope over one POST endpoint. P3b adds a
//! realtime log streamed over the WS hub (`mcp-log://<user_id>` + `mcp-log://all`, gated on
//! `has_subscriber`), a [`WsSink`] that remaps SFTP progress onto it, and an optional network-layer
//! IP allowlist (`CATIO_MCP_IP_ALLOWLIST`) on the route. Still no file logging (spec §7 YAGNI).

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::{
    body::{Body, Bytes},
    extract::{ConnectInfo, Query, State},
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

use crate::events::EventSink;
use crate::mcp::core::{self, ConnEntry, HostEntry, LocalFsPolicy, McpOwner, McpTargets};
use crate::mcp::http as mcp_http;
use crate::mcp::redact;
use crate::netmatch::{ip_allowed, is_trusted_proxy_peer};
use crate::server::AppState;
use crate::server_ws::WsHub;

const MCP_MAX_BODY_BYTES: usize = 16 * 1024 * 1024;
const MCP_BODY_READ_TIMEOUT: Duration = Duration::from_secs(30);

// ---- server visible set: STRICTLY the calling user's OWNED resources ----

/// Server identity / visible-set. Borrows the four `AppState` maps and filters them to
/// `owner == user_id`. Resolution (`resolve_db`/`resolve_host`) only ever returns an id inside
/// that owned set, so a crafted id can't reach another user's connection.
pub struct ServerTargets<'a> {
    pub user_id: i64,
    pub conn_owners: &'a Mutex<HashMap<String, i64>>,
    pub ssh_owners: &'a Mutex<HashMap<String, i64>>,
    /// connId → (name, dbType)
    pub conn_meta: &'a Mutex<HashMap<String, (String, String)>>,
    /// sessionId → (name, host)
    pub ssh_meta: &'a Mutex<HashMap<String, (String, String)>>,
}

impl McpTargets for ServerTargets<'_> {
    fn list_connections(&self) -> Vec<ConnEntry> {
        let owners = self.conn_owners.lock().unwrap();
        let meta = self.conn_meta.lock().unwrap();
        owners
            .iter()
            .filter(|(_, &owner)| owner == self.user_id)
            .map(|(id, _)| {
                let (name, db_type) = meta.get(id).cloned().unwrap_or_else(|| (id.clone(), String::new()));
                ConnEntry { conn_id: id.clone(), name, db_type }
            })
            .collect()
    }

    fn resolve_db(&self, key: &str) -> Option<String> {
        let owners = self.conn_owners.lock().unwrap();
        let meta = self.conn_meta.lock().unwrap();
        owners
            .iter()
            .filter(|(_, &owner)| owner == self.user_id)
            .find(|(id, _)| id.as_str() == key || meta.get(*id).map(|(n, _)| n.as_str()) == Some(key))
            .map(|(id, _)| id.clone())
    }

    fn list_hosts(&self) -> Vec<HostEntry> {
        let owners = self.ssh_owners.lock().unwrap();
        let meta = self.ssh_meta.lock().unwrap();
        owners
            .iter()
            .filter(|(_, &owner)| owner == self.user_id)
            .map(|(id, _)| {
                let (name, host) = meta.get(id).cloned().unwrap_or_else(|| (id.clone(), String::new()));
                HostEntry { session_id: id.clone(), name, host }
            })
            .collect()
    }

    fn resolve_host(&self, key: Option<&str>) -> Result<String, String> {
        let owners = self.ssh_owners.lock().unwrap();
        let meta = self.ssh_meta.lock().unwrap();
        let owned: Vec<String> = owners
            .iter()
            .filter(|(_, &owner)| owner == self.user_id)
            .map(|(id, _)| id.clone())
            .collect();
        match key {
            Some(n) if !n.is_empty() && n != "default" => owned
                .into_iter()
                .find(|id| id.as_str() == n || meta.get(id).map(|(name, _)| name.as_str()) == Some(n))
                .ok_or_else(|| format!("host not found: {n}")),
            _ => {
                if owned.len() == 1 {
                    Ok(owned[0].clone())
                } else if owned.is_empty() {
                    Err("no active SSH host connections".into())
                } else {
                    Err("multiple hosts active; specify connectionName".into())
                }
            }
        }
    }

    fn owner(&self) -> McpOwner {
        McpOwner::User(self.user_id)
    }

    fn local_fs_policy(&self) -> LocalFsPolicy {
        LocalFsPolicy::Disabled
    }

    fn host_visible(&self, session_id: &str) -> bool {
        self.ssh_owners.lock().unwrap().get(session_id) == Some(&self.user_id)
    }
}

/// Server-mode progress sink (P3b): remaps the core's `transfer-progress-{id}` events onto the
/// owning user's realtime-log stream. The shared SFTP core calls `emit("transfer-progress-{id}",
/// TransferProgress)`; instead of forwarding that raw topic, this builds a `kind:"transfer"`
/// [`McpLogEntry`] and DUAL-EMITs it to `mcp-log://<user_id>` + `mcp-log://all` (scoped to THIS
/// user only — never another user's topic). Gated on `has_subscriber` so an unwatched stream
/// builds nothing; the engine already throttles by `PROGRESS_STEP`, so the rate is bounded.
pub struct WsSink {
    pub ws: Arc<WsHub>,
    pub user_id: i64,
    pub username: String,
}

impl EventSink for WsSink {
    fn emit(&self, _topic: &str, payload: Value) {
        let own = format!("mcp-log://{}", self.user_id);
        if !self.ws.has_subscriber(&own) && !self.ws.has_subscriber("mcp-log://all") {
            return;
        }
        let entry = McpLogEntry {
            ts: fmt_datetime(now_epoch()),
            kind: "transfer".to_string(),
            ip: String::new(),
            tool: payload.get("filename").and_then(Value::as_str).map(String::from),
            args: None,
            output: None,
            is_error: None,
            path: None,
            transfer: Some(payload),
            user_id: self.user_id,
            username: self.username.clone(),
        };
        let p = serde_json::to_value(&entry).unwrap_or(Value::Null);
        self.ws.emit(&own, p.clone());
        self.ws.emit("mcp-log://all", p);
    }
}

// ---- realtime log (server-mode: WS hub, no file logging — see spec §7 YAGNI) ----

/// One realtime-log entry pushed over the WS hub as the `payload` of `{type:"event",topic,payload}`.
/// Mirrors the desktop `mcp::McpLogEntry` (same camelCase wire shape the frontend's `onMcpLog`
/// delivers) plus `userId`/`username` (ALWAYS, so the admin "all users" view can attribute each
/// row) and `transfer` (the SFTP `TransferProgress` object, only for `kind=="transfer"`). Optional
/// fields are skipped when absent so each kind carries only what applies.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct McpLogEntry {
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
    #[serde(skip_serializing_if = "Option::is_none")]
    transfer: Option<Value>,
    user_id: i64,
    username: String,
}

/// (year, month, day) from days since the Unix epoch (Howard Hinnant's algorithm). Duplicated from
/// `crate::mcp` (private there); the server head has no file logging, only this WS emit.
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

/// UTC ISO timestamp `YYYY-MM-DDTHH:MM:SSZ`.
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

/// Build ONE realtime-log entry and DUAL-EMIT it to `mcp-log://<user_id>` (owner sees own) and
/// `mcp-log://all` (admin sees everyone). HAS_SUBSCRIBER GATE: if NEITHER topic has a subscriber
/// the entry is never constructed (replaces the desktop's `live_log` AtomicBool). `detail` is a
/// loose JSON bag — only the keys relevant to `kind` are read.
fn emit_mcp_log(st: &AppState, user_id: i64, username: &str, kind: &str, ip: &str, detail: Value) {
    let own = format!("mcp-log://{user_id}");
    if !st.ws.has_subscriber(&own) && !st.ws.has_subscriber("mcp-log://all") {
        return;
    }
    let entry = McpLogEntry {
        ts: fmt_datetime(now_epoch()),
        kind: kind.to_string(),
        ip: ip.to_string(),
        tool: detail.get("tool").and_then(Value::as_str).map(String::from),
        args: detail.get("args").cloned(),
        output: detail.get("output").and_then(Value::as_str).map(String::from),
        is_error: detail.get("isError").and_then(Value::as_bool),
        path: detail.get("path").and_then(Value::as_str).map(String::from),
        transfer: None,
        user_id,
        username: username.to_string(),
    };
    let payload = serde_json::to_value(&entry).unwrap_or(Value::Null);
    st.ws.emit(&own, payload.clone());
    st.ws.emit("mcp-log://all", payload);
}

// ---- IP allowlist gate (network-layer, additive to the token) ----

/// Resolve the client IP for the `/mcp` routes (gate + log `ip` field).
/// When `CATIO_TRUST_PROXY=1`, trusts the RIGHTMOST non-empty `X-Forwarded-For` entry across ALL
/// `X-Forwarded-For` header lines (the hop appended by our trusted reverse proxy, stopping leftmost
/// and multi-header client spoofing), and when `ConnectInfo` is available only honours XFF if the
/// direct peer is loopback/private.
///
/// Fail-closed rule: if XFF is trusted and the request carries ANY `X-Forwarded-For` header that
/// contains non-ASCII bytes or no non-empty hop value, returns `None` rather than falling back to
/// the trusted proxy's own loopback/private `peer` address.
fn client_ip(st: &AppState, peer: Option<&ConnectInfo<SocketAddr>>, headers: &HeaderMap) -> Option<String> {
    let can_trust_xff = st.mcp_trust_proxy
        && match peer {
            Some(ci) => is_trusted_proxy_peer(ci.0.ip()),
            None => true,
        };
    if can_trust_xff {
        let mut saw_xff = false;
        let mut rightmost: Option<String> = None;
        for val in headers.get_all("x-forwarded-for") {
            saw_xff = true;
            let Ok(xff) = val.to_str() else {
                // Non-ASCII obs-text in XFF: fail closed instead of falling back to peer!
                return None;
            };
            for part in xff.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                rightmost = Some(part.to_string());
            }
        }
        if saw_xff {
            return rightmost;
        }
    }
    peer.map(|ci| ci.0.ip().to_string())
}

/// Extract a header that must appear at most once and contain valid ASCII/UTF-8 text.
/// Returns `Err` on duplicate headers or non-ASCII bytes so security gates fail closed.
fn single_ascii_header<'a>(headers: &'a HeaderMap, name: &str) -> Result<Option<&'a str>, &'static str> {
    let mut found: Option<&'a str> = None;
    for val in headers.get_all(name) {
        if found.is_some() {
            return Err("duplicate header");
        }
        let s = val.to_str().map_err(|_| "non-ascii header")?;
        found = Some(s);
    }
    Ok(found)
}

/// Extract all occurrences of a combinable header (e.g. `Accept`), failing on non-ASCII bytes.
fn joined_ascii_header(headers: &HeaderMap, name: &str) -> Result<Option<String>, &'static str> {
    let mut parts: Vec<&str> = Vec::new();
    for val in headers.get_all(name) {
        parts.push(val.to_str().map_err(|_| "non-ascii header")?);
    }
    if parts.is_empty() {
        Ok(None)
    } else {
        Ok(Some(parts.join(", ")))
    }
}

/// Obtain (or lazily create) the current root cancellation token for `user_id`.
fn user_mcp_root_token(st: &AppState, user_id: i64) -> CancellationToken {
    let mut map = st.mcp_user_tokens.lock().unwrap();
    map.entry(user_id)
        .or_insert_with(CancellationToken::new)
        .clone()
}

/// IP allowlist gate. EMPTY allowlist ⇒ disabled (token stays the sole gate, always true). Else the
/// client IP must be determinable AND allowed (loopback `127.0.0.1`/`::1` always pass via
/// `ip_allowed`); an undeterminable IP ⇒ fail closed (`false`).
fn ip_gate_ok(st: &AppState, client_ip: Option<&str>) -> bool {
    if st.mcp_ip_allowlist.is_empty() {
        return true;
    }
    match client_ip {
        Some(ip) => ip_allowed(ip, &st.mcp_ip_allowlist),
        None => false,
    }
}

/// `POST /mcp` 的查询串：只有 token（外部 agent 不带 cookie，token 即身份）。
#[derive(Deserialize)]
pub struct McpQuery {
    #[serde(default)]
    token: String,
}

/// `POST /mcp?token=` — Streamable HTTP。一次 POST → 一个 JSON 响应，无长连接。
///
/// 闸门顺序（先鉴权、后缓冲 body，防止无认证 OOM DoS）：
/// token → IP allowlist → Origin（DNS rebinding，spec MUST）→ Accept → Content-Length 预检 → 有界读体（16 MiB / 30s）。
pub async fn mcp_streamable_handler(
    State(st): State<AppState>,
    connect_info: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
    Query(q): Query<McpQuery>,
    body: Body,
) -> Response {
    let (user_id, username) = match st.auth.mcp_token_resolve(&q.token) {
        Ok(Some((uid, true, name))) => (uid, name),
        _ => return (StatusCode::UNAUTHORIZED, "invalid token").into_response(),
    };
    let user_root = user_mcp_root_token(&st, user_id);
    // 封堵「首轮 resolve 与获取根令牌之间」的微秒吊销/删用户竞态，同时避免已删用户在 map 残留空根令牌。
    match st.auth.mcp_token_resolve(&q.token) {
        Ok(Some((uid, true, _))) if uid == user_id && !user_root.is_cancelled() => {}
        Ok(None) => {
            st.mcp_user_tokens.lock().unwrap().remove(&user_id);
            return (StatusCode::UNAUTHORIZED, "invalid token").into_response();
        }
        _ => return (StatusCode::UNAUTHORIZED, "invalid token").into_response(),
    }

    let cip = client_ip(&st, connect_info.as_ref(), &headers);
    if !ip_gate_ok(&st, cip.as_deref()) {
        emit_mcp_log(&st, user_id, &username, "denied", cip.as_deref().unwrap_or(""), json!({ "path": "/mcp" }));
        return (StatusCode::FORBIDDEN, "forbidden").into_response();
    }
    let ip = cip.unwrap_or_default();

    // Origin 校验（spec MUST，fail-closed）：非 ASCII 或重复 Origin 一律拒绝。
    let origin = match single_ascii_header(&headers, "origin") {
        Ok(o) => o,
        Err(_) => {
            emit_mcp_log(&st, user_id, &username, "denied", &ip, json!({ "path": "/mcp", "origin": "<invalid>" }));
            return (
                StatusCode::FORBIDDEN,
                axum::Json(crate::mcp::http::error_body(crate::mcp::http::CODE_PARSE_ERROR, "origin not allowed")),
            )
                .into_response();
        }
    };
    if !crate::mcp::http::origin_allowed(origin) {
        emit_mcp_log(&st, user_id, &username, "denied", &ip, json!({ "path": "/mcp", "origin": origin.unwrap_or("") }));
        return (
            StatusCode::FORBIDDEN,
            axum::Json(crate::mcp::http::error_body(crate::mcp::http::CODE_PARSE_ERROR, "origin not allowed")),
        )
            .into_response();
    }

    let accept = match joined_ascii_header(&headers, "accept") {
        Ok(a) => a,
        Err(_) => {
            return (
                StatusCode::NOT_ACCEPTABLE,
                axum::Json(crate::mcp::http::error_body(
                    crate::mcp::http::CODE_PARSE_ERROR,
                    "client must accept application/json",
                )),
            )
                .into_response();
        }
    };
    if !crate::mcp::http::accepts_json(accept.as_deref()) {
        return (
            StatusCode::NOT_ACCEPTABLE,
            axum::Json(crate::mcp::http::error_body(
                crate::mcp::http::CODE_PARSE_ERROR,
                "client must accept application/json",
            )),
        )
            .into_response();
    }

    match single_ascii_header(&headers, "content-length") {
        Ok(Some(cl_raw)) => {
            let trimmed = cl_raw.trim();
            if trimmed.is_empty() || !trimmed.bytes().all(|b| b.is_ascii_digit()) {
                return (
                    StatusCode::BAD_REQUEST,
                    axum::Json(crate::mcp::http::error_body(
                        crate::mcp::http::CODE_PARSE_ERROR,
                        "invalid content-length",
                    )),
                )
                    .into_response();
            }
            match trimmed.parse::<usize>() {
                Ok(cl) if cl > MCP_MAX_BODY_BYTES => {
                    return (StatusCode::PAYLOAD_TOO_LARGE, "body too large").into_response();
                }
                Err(_) => {
                    return (
                        StatusCode::BAD_REQUEST,
                        axum::Json(crate::mcp::http::error_body(
                            crate::mcp::http::CODE_PARSE_ERROR,
                            "invalid content-length",
                        )),
                    )
                        .into_response();
                }
                Ok(_) => {}
            }
        }
        Ok(None) => {}
        Err(_) => {
            return (
                StatusCode::BAD_REQUEST,
                axum::Json(crate::mcp::http::error_body(
                    crate::mcp::http::CODE_PARSE_ERROR,
                    "invalid content-length",
                )),
            )
                .into_response();
        }
    }

    // 有界读体期间同步监听用户根取消令牌，关闭 30s 读体窗口内 Token 吊销的 TOCTOU 漏洞。
    let body_bytes = tokio::select! {
        biased;
        _ = user_root.cancelled() => {
            return (StatusCode::UNAUTHORIZED, "token revoked").into_response();
        }
        res = tokio::time::timeout(
            MCP_BODY_READ_TIMEOUT,
            axum::body::to_bytes(body, MCP_MAX_BODY_BYTES),
        ) => match res {
            Ok(Ok(bytes)) => bytes,
            Ok(Err(e)) => {
                let msg = e.to_string();
                if msg.to_ascii_lowercase().contains("length limit") {
                    return (StatusCode::PAYLOAD_TOO_LARGE, "body too large").into_response();
                }
                return (
                    StatusCode::BAD_REQUEST,
                    axum::Json(crate::mcp::http::error_body(
                        crate::mcp::http::CODE_PARSE_ERROR,
                        &format!("failed to read request body: {msg}"),
                    )),
                )
                    .into_response();
            }
            Err(_) => {
                return (StatusCode::REQUEST_TIMEOUT, "body read timed out").into_response();
            }
        }
    };

    // 读体完成后二次复验 Token 状态与用户根令牌，彻底杜绝「首轮通过后、分发前被吊销」竞态。
    if user_root.is_cancelled()
        || !matches!(st.auth.mcp_token_resolve(&q.token), Ok(Some((uid, true, _))) if uid == user_id)
    {
        return (StatusCode::UNAUTHORIZED, "invalid token").into_response();
    }

    let req: Value = match serde_json::from_slice(&body_bytes) {
        Ok(v) => v,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                axum::Json(crate::mcp::http::error_body(
                    crate::mcp::http::CODE_PARSE_ERROR,
                    &format!("invalid json: {e}"),
                )),
            )
                .into_response()
        }
    };

    if mcp_http::is_tools_call(&req) {
        return handle_tools_call(st, user_id, username, ip, accept.as_deref(), user_root, req).await;
    }

    match dispatch_non_tool(&st, user_id, &username, &ip, &req).await {
        Some(resp) => (StatusCode::OK, axum::Json(resp)).into_response(),
        // 通知（无 id）：spec 要求 202 且无 body。
        None => (StatusCode::ACCEPTED, "").into_response(),
    }
}

/// `GET`/`DELETE /mcp` → 405。本实现只支持 POST（无 server→client 主动请求，也无
/// 协议级 session），spec 对这两者明确要求 405，客户端据此不再尝试开流/销毁会话。
pub async fn mcp_streamable_not_allowed() -> Response {
    (StatusCode::METHOD_NOT_ALLOWED, "method not allowed").into_response()
}

// ---- JSON-RPC dispatch & long-running SSE keepalive ----

fn request_key(id: &Value) -> Option<String> {
    if id.is_null() {
        None
    } else {
        serde_json::to_string(id).ok()
    }
}

fn cancel_request(st: &AppState, user_id: i64, id: &Value) {
    let Some(key) = request_key(id) else { return };
    let tokens: Vec<Arc<CancellationToken>> = st
        .mcp_inflight
        .lock()
        .unwrap()
        .get(&(user_id, key))
        .cloned()
        .unwrap_or_default();
    for tok in tokens {
        tok.cancel();
    }
}

struct InflightGuard {
    map: Arc<Mutex<HashMap<(i64, String), Vec<Arc<CancellationToken>>>>>,
    key: Option<(i64, String)>,
    explicit_cancelled: Arc<CancellationToken>,
}

impl Drop for InflightGuard {
    fn drop(&mut self) {
        if let Some(ref key) = self.key {
            let mut inflight = self.map.lock().unwrap();
            if let Some(list) = inflight.get_mut(key) {
                list.retain(|current| !Arc::ptr_eq(current, &self.explicit_cancelled));
                if list.is_empty() {
                    inflight.remove(key);
                }
            }
        }
    }
}

/// 当 HTTP 请求被客户端提前断开、axum 取消 handler future 时，仅触发 `request_aborted`
///（中断非作业工具或同步等待窗口，但绝不触发 `explicit_cancelled`，从而保护已托管的后台作业）。
struct CancelOnDrop {
    request_aborted: CancellationToken,
    armed: bool,
}

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        if self.armed {
            self.request_aborted.cancel();
        }
    }
}

/// 执行 `tools/call`：短调用在宽限期内完成时直接回 `application/json`；若客户端声明支持
/// `text/event-stream` 且超过宽限期仍未完成，则升级为 SSE 流并周期性发送 `: keepalive` 与
/// `notifications/progress`，客户端断连时通过 `tx.closed()` 仅触发 `request_aborted`。
async fn handle_tools_call(
    st: AppState,
    user_id: i64,
    username: String,
    ip: String,
    accept: Option<&str>,
    user_root: CancellationToken,
    req: Value,
) -> Response {
    let Some(id) = req.get("id").cloned() else {
        return (StatusCode::ACCEPTED, "").into_response();
    };
    let params = req.get("params").cloned().unwrap_or(Value::Null);
    let name = params.get("name").and_then(Value::as_str).unwrap_or("").to_string();
    let args = params.get("arguments").cloned().unwrap_or_else(|| json!({}));
    let progress_token = mcp_http::extract_progress_token(&req);
    let can_sse = mcp_http::accepts_sse(accept);
    let cfg = st.mcp_stream_cfg;

    // 正交双取消令牌：explicit_cancelled 派生自 user_root（token 吊销/用户删除时无条件级联，
    // 即使 `"id": null` 也逃不掉），并登记进 inflight 列表（供 notifications/cancelled 定点取消）；
    // request_aborted 派生自 explicit_cancelled（HTTP/SSE 断连仅触发 request_aborted，绝不杀已注册后台作业）。
    let explicit_cancelled = Arc::new(user_root.child_token());
    let request_aborted = explicit_cancelled.child_token();
    let inflight_key = request_key(&id).map(|k| (user_id, k));
    if let Some(ref key) = inflight_key {
        st.mcp_inflight
            .lock()
            .unwrap()
            .entry(key.clone())
            .or_default()
            .push(explicit_cancelled.clone());
    }
    let progress_detail: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));

    let (result_tx, mut result_rx) = tokio::sync::oneshot::channel::<Value>();
    {
        let st = st.clone();
        let username = username.clone();
        let ip = ip.clone();
        let name = name.clone();
        let explicit_for_guard = explicit_cancelled.clone();
        let explicit_for_ctx = (*explicit_cancelled).clone();
        let abort_for_ctx = request_aborted.clone();
        let progress_detail = progress_detail.clone();
        let inflight_map = st.mcp_inflight.clone();
        tokio::spawn(async move {
            let _inflight_guard = InflightGuard {
                map: inflight_map,
                key: inflight_key,
                explicit_cancelled: explicit_for_guard,
            };
            let sanitized_args = redact::sanitize_tool_args(&name, &args);
            emit_mcp_log(
                &st,
                user_id,
                &username,
                "tools/call",
                &ip,
                json!({ "tool": name, "args": sanitized_args }),
            );
            let targets = ServerTargets {
                user_id,
                conn_owners: &st.conn_owners,
                ssh_owners: &st.ssh_owners,
                conn_meta: &st.conn_meta,
                ssh_meta: &st.ssh_meta,
            };
            // WsSink remaps SFTP `transfer-progress-{id}` events onto THIS user's realtime-log
            // stream (gated on has_subscriber); ProgressCaptureSink additionally mirrors the latest
            // transfer summary for SSE `notifications/progress` frames.
            let base_sink: Arc<dyn EventSink> = Arc::new(WsSink {
                ws: st.ws.clone(),
                user_id,
                username: username.clone(),
            });
            let sink: Arc<dyn EventSink> =
                Arc::new(mcp_http::ProgressCaptureSink::new(base_sink, progress_detail.clone()));
            let call_ctx = core::McpCallContext {
                targets: &targets,
                conns: st.conns.as_ref(),
                sessions: st.ssh.as_ref(),
                jobs: st.jobs.as_ref(),
                progress: &sink,
                progress_detail: Some(progress_detail),
                request_aborted: abort_for_ctx,
                explicit_cancelled: explicit_for_ctx,
            };
            let (text, is_error) = match core::call_tool_with_ctx(&call_ctx, &name, &args).await {
                Ok(t) => (t, false),
                Err(t) => (t, true),
            };
            let sanitized_out = redact::sanitize_tool_output(&name, &text);
            emit_mcp_log(
                &st,
                user_id,
                &username,
                "tools/result",
                &ip,
                json!({ "tool": name, "isError": is_error, "output": sanitized_out }),
            );
            let reply = json!({
                "jsonrpc": "2.0", "id": id,
                "result": { "content": [{ "type": "text", "text": text }], "isError": is_error }
            });
            let _ = result_tx.send(reply);
        });
    }

    let mut drop_guard = CancelOnDrop {
        request_aborted: request_aborted.clone(),
        armed: true,
    };

    if !can_sse {
        return match result_rx.await {
            Ok(resp) => {
                drop_guard.armed = false;
                (StatusCode::OK, axum::Json(resp)).into_response()
            }
            Err(_) => {
                drop_guard.armed = false;
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    axum::Json(mcp_http::error_body(-32603, "tool execution aborted")),
                )
                    .into_response()
            }
        };
    }

    let started = std::time::Instant::now();
    tokio::select! {
        biased;
        res = &mut result_rx => {
            drop_guard.armed = false;
            return match res {
                Ok(resp) => (StatusCode::OK, axum::Json(resp)).into_response(),
                Err(_) => (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    axum::Json(mcp_http::error_body(-32603, "tool execution aborted")),
                )
                    .into_response(),
            };
        }
        _ = tokio::time::sleep(cfg.sse_upgrade_delay) => {}
    }

    // 超过短调用宽限期：升级为 SSE 流；将断连感知所有权从 handler 的 drop_guard 移交给
    // 监听 `tx.closed()` 的流式写出任务。
    drop_guard.armed = false;
    build_sse_stream_response(
        result_rx,
        request_aborted,
        name,
        progress_token,
        progress_detail,
        started,
        cfg,
    )
}

/// 构造 `Content-Type: text/event-stream` 流式响应，定期刷出保活与进度通知，
/// 并在工具完成后以 `event: message` 交付最终 JSON-RPC 响应。
pub(crate) fn build_sse_stream_response(
    mut result_rx: tokio::sync::oneshot::Receiver<Value>,
    request_aborted: CancellationToken,
    tool_name: String,
    progress_token: Option<Value>,
    progress_detail: Arc<Mutex<Option<String>>>,
    started: std::time::Instant,
    cfg: mcp_http::StreamConfig,
) -> Response {
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, std::io::Error>>(16);
    tokio::spawn(async move {
        let mut progress_seq: u64 = 1;
        let initial_detail = progress_detail.lock().ok().and_then(|g| g.clone());
        let initial_frame = mcp_http::format_heartbeat_frame(
            &tool_name,
            started.elapsed().as_secs(),
            progress_token.as_ref(),
            progress_seq,
            initial_detail.as_deref(),
        );
        if tx.send(Ok(Bytes::from(initial_frame))).await.is_err() {
            request_aborted.cancel();
            return;
        }

        let mut heartbeat = tokio::time::interval(cfg.heartbeat_interval);
        heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        heartbeat.tick().await;

        loop {
            tokio::select! {
                biased;
                res = &mut result_rx => {
                    if let Ok(resp) = res {
                        let frame = mcp_http::format_sse_message(&resp);
                        let _ = tx.send(Ok(Bytes::from(frame))).await;
                    }
                    return;
                }
                _ = tx.closed() => {
                    request_aborted.cancel();
                    return;
                }
                _ = heartbeat.tick() => {
                    progress_seq = progress_seq.saturating_add(1);
                    let detail = progress_detail.lock().ok().and_then(|g| g.clone());
                    let frame = mcp_http::format_heartbeat_frame(
                        &tool_name,
                        started.elapsed().as_secs(),
                        progress_token.as_ref(),
                        progress_seq,
                        detail.as_deref(),
                    );
                    if tx.send(Ok(Bytes::from(frame))).await.is_err() {
                        request_aborted.cancel();
                        return;
                    }
                }
            }
        }
    });

    let stream = futures_util::stream::unfold(rx, |mut rx| async move {
        rx.recv().await.map(|item| (item, rx))
    });
    let mut resp = Response::new(Body::from_stream(stream));
    let headers = resp.headers_mut();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("text/event-stream"));
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    headers.insert("x-accel-buffering", HeaderValue::from_static("no"));
    resp
}

/// Non-`tools/call` JSON-RPC envelope (`initialize`, `ping`, `tools/list`, notifications).
async fn dispatch_non_tool(st: &AppState, user_id: i64, username: &str, ip: &str, req: &Value) -> Option<Value> {
    let id = req.get("id").cloned();
    let method = req.get("method").and_then(Value::as_str).unwrap_or("");
    let params = req.get("params").cloned().unwrap_or(Value::Null);

    match method {
        "initialize" => id.map(|id| {
            // 回客户端声明的版本（若受支持）——见 mcp::http::negotiate_version。
            let requested = params.get("protocolVersion").and_then(Value::as_str);
            json!({
                "jsonrpc": "2.0", "id": id,
                "result": {
                    "protocolVersion": crate::mcp::http::negotiate_version(requested),
                    "capabilities": { "tools": {} },
                    "serverInfo": { "name": "catio", "version": env!("CARGO_PKG_VERSION") }
                }
            })
        }),
        "notifications/initialized" => None,
        "notifications/cancelled" => {
            if let Some(request_id) = params.get("requestId") {
                cancel_request(st, user_id, request_id);
            }
            None
        }
        "ping" => id.map(|id| json!({ "jsonrpc": "2.0", "id": id, "result": {} })),
        "tools/list" => {
            emit_mcp_log(st, user_id, username, "tools/list", ip, json!({}));
            id.map(|id| {
                json!({
                    "jsonrpc": "2.0", "id": id,
                    "result": { "tools": core::tools_list_for(LocalFsPolicy::Disabled) }
                })
            })
        }
        _ => id.map(|id| {
            json!({ "jsonrpc": "2.0", "id": id, "error": { "code": -32601, "message": format!("method not found: {method}") } })
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::StreamExt;

    #[tokio::test]
    async fn sse_stream_response_emits_keepalive_progress_and_final_message() {
        let (tx, rx) = tokio::sync::oneshot::channel::<Value>();
        let request_aborted = CancellationToken::new();
        let detail = Arc::new(Mutex::new(None));
        let detail_writer = detail.clone();
        let cfg = mcp_http::StreamConfig {
            sse_upgrade_delay: std::time::Duration::from_millis(10),
            heartbeat_interval: std::time::Duration::from_millis(20),
            disconnect_probe_delay: std::time::Duration::from_millis(20),
        };

        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(30)).await;
            *detail_writer.lock().unwrap() = Some("export.sql: 75% (75.0 MiB / 100.0 MiB)".into());
            tokio::time::sleep(std::time::Duration::from_millis(40)).await;
            let _ = tx.send(json!({
                "jsonrpc": "2.0", "id": 5,
                "result": { "content": [{ "type": "text", "text": "done" }], "isError": false }
            }));
        });

        let resp = build_sse_stream_response(
            rx,
            request_aborted.clone(),
            "execute_command".into(),
            Some(json!("srv-tok")),
            detail,
            std::time::Instant::now(),
            cfg,
        );
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(resp.headers().get(header::CONTENT_TYPE).unwrap(), "text/event-stream");
        assert_eq!(resp.headers().get(header::CACHE_CONTROL).unwrap(), "no-cache");
        assert_eq!(resp.headers().get("x-accel-buffering").unwrap(), "no");

        let body_bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024).await.unwrap();
        let text = String::from_utf8(body_bytes.to_vec()).unwrap();
        assert!(text.contains(mcp_http::SSE_KEEPALIVE), "missing keepalive:\n{text}");
        let events: Vec<Value> = text
            .lines()
            .filter_map(|l| l.strip_prefix("data: "))
            .map(|d| serde_json::from_str::<Value>(d).unwrap())
            .collect();
        let progress: Vec<&Value> = events
            .iter()
            .filter(|e| e.get("method").and_then(Value::as_str) == Some("notifications/progress"))
            .collect();
        assert!(progress.len() >= 2, "expected multiple progress ticks: {events:?}");
        assert!(progress.iter().all(|e| e["params"]["progressToken"] == "srv-tok"));
        assert_eq!(events.last().unwrap()["id"], 5);
        assert_eq!(events.last().unwrap()["result"]["content"][0]["text"], "done");
        assert!(!request_aborted.is_cancelled());
    }

    #[tokio::test]
    async fn sse_stream_drop_triggers_request_aborted_only() {
        let (_tx, rx) = tokio::sync::oneshot::channel::<Value>();
        let explicit_cancelled = CancellationToken::new();
        let request_aborted = explicit_cancelled.child_token();
        let detail = Arc::new(Mutex::new(None));
        let cfg = mcp_http::StreamConfig {
            sse_upgrade_delay: std::time::Duration::from_millis(10),
            heartbeat_interval: std::time::Duration::from_secs(60),
            disconnect_probe_delay: std::time::Duration::from_millis(20),
        };

        let resp = build_sse_stream_response(
            rx,
            request_aborted.clone(),
            "execute_command".into(),
            None,
            detail,
            std::time::Instant::now(),
            cfg,
        );
        let mut data_stream = resp.into_body().into_data_stream();
        // 读取首帧保活后模拟客户端断连（drop body stream）。
        let first = data_stream.next().await.unwrap().unwrap();
        assert_eq!(&first[..], mcp_http::SSE_KEEPALIVE.as_bytes());
        drop(data_stream);

        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(1);
        while !request_aborted.is_cancelled() && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert!(
            request_aborted.is_cancelled(),
            "dropping SSE stream must trigger request_aborted"
        );
        assert!(
            !explicit_cancelled.is_cancelled(),
            "dropping SSE stream must NOT trigger explicit_cancelled"
        );
    }

    #[test]
    fn cancel_request_is_scoped_by_user_id_and_handles_duplicate_ids() {
        let tmp = tempfile::tempdir().unwrap();
        let st = AppState::new(tmp.path().join("static"), tmp.path().join("data")).unwrap();
        let f1 = Arc::new(CancellationToken::new());
        let f2a = Arc::new(CancellationToken::new());
        let f2b = Arc::new(CancellationToken::new());
        {
            let mut map = st.mcp_inflight.lock().unwrap();
            map.insert((1, "7".into()), vec![f1.clone()]);
            map.insert((2, "7".into()), vec![f2a.clone(), f2b.clone()]);
        }
        cancel_request(&st, 2, &json!(7));
        assert!(!f1.is_cancelled(), "用户 2 的取消通知不得影响用户 1 的同 id 请求");
        assert!(f2a.is_cancelled(), "同 id 并发请求的第一个令牌必须被取消");
        assert!(f2b.is_cancelled(), "同 id 并发请求的第二个令牌必须被取消");
    }

    #[test]
    fn client_ip_xff_fails_closed_on_multi_header_spoof_and_non_ascii() {
        let tmp = tempfile::tempdir().unwrap();
        let mut st = AppState::new(tmp.path().join("static"), tmp.path().join("data")).unwrap();
        st.mcp_trust_proxy = true;
        st.mcp_ip_allowlist = Arc::new(crate::netmatch::parse_allowlist_strict("10.0.0.0/8").unwrap());
        let proxy_peer = ConnectInfo("127.0.0.1:40000".parse::<SocketAddr>().unwrap());

        // 1) 多条 XFF 头：客户端伪造第一条为白名单 IP，反代追加第二条真实公网 IP → 必须取最右侧公网 IP 并拒绝！
        let mut multi = HeaderMap::new();
        multi.append("x-forwarded-for", HeaderValue::from_static("10.0.0.5"));
        multi.append("x-forwarded-for", HeaderValue::from_static("203.0.113.99"));
        let cip = client_ip(&st, Some(&proxy_peer), &multi);
        assert_eq!(cip.as_deref(), Some("203.0.113.99"));
        assert!(!ip_gate_ok(&st, cip.as_deref()));

        // 2) 非 ASCII obs-text XFF 头：必须 fail-closed 返回 None（绝不回落到 127.0.0.1）！
        let mut non_ascii = HeaderMap::new();
        non_ascii.insert("x-forwarded-for", HeaderValue::from_bytes(b"10.0.0.1, \xff").unwrap());
        let cip = client_ip(&st, Some(&proxy_peer), &non_ascii);
        assert_eq!(cip, None, "non-ASCII XFF must fail closed instead of falling back to peer");
        assert!(!ip_gate_ok(&st, cip.as_deref()));

        // 3) 纯逗号/空白 XFF 头：必须 fail-closed 返回 None（绝不回落到 127.0.0.1）！
        let mut commas = HeaderMap::new();
        commas.insert("x-forwarded-for", HeaderValue::from_static(" , , "));
        let cip = client_ip(&st, Some(&proxy_peer), &commas);
        assert_eq!(cip, None);
        assert!(!ip_gate_ok(&st, cip.as_deref()));

        // 4) single_ascii_header 拒绝重复 Origin 与非 ASCII Origin！
        let mut dup_origin = HeaderMap::new();
        dup_origin.append("origin", HeaderValue::from_static("http://localhost:5173"));
        dup_origin.append("origin", HeaderValue::from_static("http://evil.example.com"));
        assert!(single_ascii_header(&dup_origin, "origin").is_err());

        let mut bad_origin = HeaderMap::new();
        bad_origin.insert("origin", HeaderValue::from_bytes(b"http://evil.\xff.com").unwrap());
        assert!(single_ascii_header(&bad_origin, "origin").is_err());
    }
}
