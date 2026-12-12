//! Server-mode MCP。传输是 Streamable HTTP（单 endpoint `POST /mcp`，响应即 JSON）。
//! 覆盖 per-user token 闸门与 owner 隔离：
//!   * 无效 token → 401；
//!   * 被禁用的 token → 401，且不轮换 token 值；
//!   * 用户 A 的 token 跑 `list_connections` 只看得到 A 自己的活动连接，绝不含 B 的
//!     （owner-scope 数据闸门，与 cookie 闸门相互独立）。
//!
//! cookie 闸门下的 `/api/invoke` 调用照其它 server 测试的惯例走 `reqwest`。

mod common;
use common::test_server;

use std::net::SocketAddr;
use std::sync::Mutex;

use catio_lib::server::{build_router, AppState};
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

/// `AppState::new` reads process-global env (`CATIO_MCP_IP_ALLOWLIST`, `CATIO_TRUST_PROXY`). The
/// allowlist test sets+clears those vars around one construction; this lock serializes every
/// `AppState::new` in this (single) test binary so a concurrent `start()` can't observe them.
static ENV_LOCK: Mutex<()> = Mutex::new(());

/// Bind + serve an already-built state on an ephemeral loopback port. No `into_make_service_with_
/// connect_info`, so handlers see `Option<ConnectInfo<_>> == None` (matches the production test seam).
async fn serve_state(state: AppState) -> (String, SocketAddr) {
    let addr: SocketAddr = ([127, 0, 0, 1], 0).into();
    let listener = tokio::net::TcpListener::bind(addr).await.unwrap();
    let bound = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, build_router(state)).await.unwrap(); });
    (format!("http://{bound}"), bound)
}

async fn start() -> (String, SocketAddr) {
    let tmp = tempfile::tempdir().unwrap();
    let state = {
        let _g = ENV_LOCK.lock().unwrap();
        AppState::new(tmp.path().to_path_buf(), tmp.path().join("data")).unwrap()
    };
    std::mem::forget(tmp);
    serve_state(state).await
}

/// Build a server whose `/mcp` routes are IP-gated by `allowlist` with `CATIO_TRUST_PROXY=1` (so the
/// client IP is taken from `X-Forwarded-For`, since the loopback peer would otherwise always pass).
/// The env is set+read+cleared under `ENV_LOCK` so it never leaks into another test's state.
async fn start_with_allowlist(allowlist: &str) -> (String, SocketAddr) {
    let tmp = tempfile::tempdir().unwrap();
    let state = {
        let _g = ENV_LOCK.lock().unwrap();
        std::env::set_var("CATIO_MCP_IP_ALLOWLIST", allowlist);
        std::env::set_var("CATIO_TRUST_PROXY", "1");
        let s = AppState::new(tmp.path().to_path_buf(), tmp.path().join("data")).unwrap();
        std::env::remove_var("CATIO_MCP_IP_ALLOWLIST");
        std::env::remove_var("CATIO_TRUST_PROXY");
        s
    };
    std::mem::forget(tmp);
    serve_state(state).await
}

fn jar() -> reqwest::Client {
    reqwest::Client::builder().cookie_store(true).build().unwrap()
}

async fn invoke(cl: &reqwest::Client, base: &str, cmd: &str, args: Value) -> (u16, Value) {
    let res = cl.post(format!("{base}/api/invoke"))
        .json(&json!({ "cmd": cmd, "args": args })).send().await.unwrap();
    let st = res.status().as_u16();
    (st, res.json::<Value>().await.unwrap_or(Value::Null))
}

#[tokio::test]
async fn invalid_token_is_rejected() {
    let (base, _addr) = start().await;
    // 还没有任何 token → 任何值都无效 → 401，且发生在 dispatch 之前。
    let res = reqwest::Client::new()
        .post(format!("{base}/mcp?token=deadbeef"))
        .json(&json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }))
        .send().await.unwrap();
    assert_eq!(res.status().as_u16(), 401);
}

#[tokio::test]
async fn disabled_token_is_rejected() {
    let (base, _addr) = start().await;
    let admin = jar();
    invoke(&admin, &base, "auth_bootstrap", json!({ "username": "admin", "password": "secret123" })).await;

    // Mint a token, then disable it WITHOUT rotating.
    let (_, tok) = invoke(&admin, &base, "mcp_token_get", json!({})).await;
    let token = tok["token"].as_str().unwrap().to_string();
    let (_, dis) = invoke(&admin, &base, "mcp_token_set_enabled", json!({ "enabled": false })).await;
    assert_eq!(dis["enabled"], false);

    // token 值没变，但 disabled 标志让端点 401。
    let res = reqwest::Client::new()
        .post(format!("{base}/mcp?token={token}"))
        .json(&json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }))
        .send().await.unwrap();
    assert_eq!(res.status().as_u16(), 401);

    // Re-enabling restores access (token still resolves to the same secret).
    invoke(&admin, &base, "mcp_token_set_enabled", json!({ "enabled": true })).await;
    let (_, tok2) = invoke(&admin, &base, "mcp_token_get", json!({})).await;
    assert_eq!(tok2["token"].as_str().unwrap(), token, "set_enabled must not rotate the token");
}

#[tokio::test]
async fn token_list_connections_sees_only_its_own_owner() {
    let (base, _addr) = start().await;
    let admin = jar();
    invoke(&admin, &base, "auth_bootstrap", json!({ "username": "admin", "password": "secret123" })).await;
    invoke(&admin, &base, "user_create", json!({ "username": "bob", "password": "secret123", "isAdmin": false })).await;
    let bob = jar();
    invoke(&bob, &base, "auth_login", json!({ "username": "bob", "password": "secret123" })).await;

    // admin opens a SQLite :memory connection (owned by admin), passing the display name sibling.
    let sqlite = json!({ "dbType": "sqlite", "host": ":memory:", "port": 0, "user": "", "ssl": false });
    let (st, body) = invoke(&admin, &base, "db_connect", json!({ "args": sqlite, "name": "admin-db" })).await;
    assert_eq!(st, 200, "{body}");

    // bob opens his OWN connection.
    let (st, body) = invoke(&bob, &base, "db_connect", json!({ "args": sqlite, "name": "bob-db" })).await;
    assert_eq!(st, 200, "{body}");
    let bob_conn = body["connId"].as_str().unwrap().to_string();

    // bob 的 token 跑 list_connections → 只看得到 bob 自己的连接。
    let (_, tok) = invoke(&bob, &base, "mcp_token_get", json!({})).await;
    let bob_token = tok["token"].as_str().unwrap().to_string();
    let out = mcp_tool_call(&base, &bob_token, "list_connections", json!({})).await;
    let conns = out["connections"].as_array().unwrap();
    assert_eq!(conns.len(), 1, "bob must see only his own connection: {out}");
    assert_eq!(conns[0]["connId"], bob_conn);
    assert_eq!(conns[0]["name"], "bob-db", "the captured display name is rendered");
    assert!(conns.iter().all(|c| c["name"] != "admin-db"), "bob must NOT see admin's connection: {out}");

    // bob 也不能按名字或 id 触到 admin 的连接：resolve_db 是 owner-scoped，工具直接报错
    // （isError=true 时 text 不是合法 JSON，故不走 mcp_tool_call 而直接断言原始响应）。
    let (st, reply) = post_mcp(&base, &bob_token, json!({
        "jsonrpc": "2.0", "id": 2, "method": "tools/call",
        "params": { "name": "list_schemas", "arguments": { "connection": "admin-db" } }
    })).await;
    assert_eq!(st, 200);
    assert_eq!(reply["result"]["isError"], true, "bob 触碰 admin-db 必须报错: {reply}");
    let text = reply["result"]["content"][0]["text"].as_str().unwrap_or("");
    assert!(text.contains("not found"), "owner-scope denial: {text}");
}

/// `POST /mcp` 的状态码，带指定 token 与 `X-Forwarded-For`（`CATIO_TRUST_PROXY` 下
/// 闸门据此取客户端 IP）。
async fn mcp_status(base: &str, token: &str, xff: &str) -> u16 {
    reqwest::Client::new()
        .post(format!("{base}/mcp?token={token}"))
        .header("X-Forwarded-For", xff)
        .json(&json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }))
        .send().await.unwrap().status().as_u16()
}

#[tokio::test]
async fn ip_allowlist_blocks_off_list_even_with_valid_token() {
    let (base, _addr) = start_with_allowlist("10.0.0.0/8").await;
    let admin = jar();
    invoke(&admin, &base, "auth_bootstrap", json!({ "username": "admin", "password": "secret123" })).await;
    let (_, tok) = invoke(&admin, &base, "mcp_token_get", json!({})).await;
    let token = tok["token"].as_str().unwrap().to_string();

    // 白名单内的 XFF + 有效 token → 放行（能走到 dispatch，回 200）。
    assert_eq!(mcp_status(&base, &token, "10.1.2.3").await, 200, "名单内 IP 应通过闸门");

    // 同一个有效 token，但 IP 在名单外 → 403：IP 闸门叠加在 token 之上。
    assert_eq!(mcp_status(&base, &token, "203.0.113.7").await, 403, "名单外 IP 即便 token 有效也必须 403");

    // token 仍是首要闸门：无效 token 在 IP 闸门之前就 401，哪怕 IP 在名单内。
    assert_eq!(mcp_status(&base, "deadbeef", "10.1.2.3").await, 401, "坏 token 与 IP 无关，一律 401");
}

// TODO(P3b): a WS-level test (tokio-tungstenite) that a non-admin's `sub` to `mcp-log://all` or
// another user's id is rejected while their OWN `mcp-log://<id>` receives entries, exercising the
// handle_ws sub-authorization end-to-end. Owner isolation is covered above at the route/token layer;
// the sub gate is unit-reasoned from `resolve_session` + `is_admin`.

// ─── Streamable HTTP 传输语义 ─────────────────────────────────────────────────
//
// 一次 POST 直接拿到 JSON-RPC 响应体：无需先建流、无需 sessionId，服务端也不必
// 为此维持 per-session 任务与心跳。

/// 在 `POST /mcp` 上跑一条 JSON-RPC 请求，返回 (status, body)。
async fn post_mcp(base: &str, token: &str, req: Value) -> (u16, Value) {
    let res = reqwest::Client::new()
        .post(format!("{base}/mcp?token={token}"))
        .header("Accept", "application/json, text/event-stream")
        .json(&req)
        .send().await.unwrap();
    let st = res.status().as_u16();
    (st, res.json::<Value>().await.unwrap_or(Value::Null))
}

/// 跑一条 `tools/call` 并把工具的文本输出按 JSON 解析（仅用于成功路径）。
async fn mcp_tool_call(base: &str, token: &str, tool: &str, arguments: Value) -> Value {
    let (st, reply) = post_mcp(base, token, json!({
        "jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": { "name": tool, "arguments": arguments }
    })).await;
    assert_eq!(st, 200, "tools/call 必须回 200: {reply}");
    let text = reply["result"]["content"][0]["text"].as_str().expect("tool text output");
    serde_json::from_str(text).expect("tool output must be JSON")
}

async fn admin_token(base: &str) -> String {
    let admin = jar();
    invoke(&admin, base, "auth_bootstrap", json!({ "username": "admin", "password": "secret123" })).await;
    let (_, tok) = invoke(&admin, base, "mcp_token_get", json!({})).await;
    tok["token"].as_str().unwrap().to_string()
}

#[tokio::test]
async fn streamable_post_returns_a_json_response_body() {
    let (base, _addr) = start().await;
    let token = admin_token(&base).await;

    // 关键：没有 sessionId、不建流，响应直接在这个 POST 的 body 里。
    let (st, body) = post_mcp(&base, &token, json!({
        "jsonrpc": "2.0", "id": 1, "method": "tools/list"
    })).await;
    assert_eq!(st, 200, "Streamable HTTP 必须用 200+JSON 回应: {body}");
    assert_eq!(body["jsonrpc"], "2.0");
    assert_eq!(body["id"], 1);
    let tools = body["result"]["tools"].as_array().expect("tools 数组");
    assert!(tools.iter().any(|t| t["name"] == "execute_command"), "工具目录须完整");
}

#[tokio::test]
async fn streamable_initialize_echoes_the_clients_protocol_version() {
    let (base, _addr) = start().await;
    let token = admin_token(&base).await;

    // 客户端声明受支持的版本 → 原样回它，否则握手对不上。
    for v in ["2025-03-26", "2025-06-18", "2026-07-28"] {
        let (st, body) = post_mcp(&base, &token, json!({
            "jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": { "protocolVersion": v, "capabilities": {} }
        })).await;
        assert_eq!(st, 200);
        assert_eq!(body["result"]["protocolVersion"], v, "须回客户端声明的版本");
    }

    // 未声明 → 回落 2025-03-26（spec：缺头时假定该版本）。
    let (_, body) = post_mcp(&base, &token, json!({
        "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": { "capabilities": {} }
    })).await;
    assert_eq!(body["result"]["protocolVersion"], "2025-03-26");
}

#[tokio::test]
async fn streamable_notification_gets_202_with_no_body() {
    let (base, _addr) = start().await;
    let token = admin_token(&base).await;

    // 无 id = 通知，spec 要求 202 且无 body。
    let res = reqwest::Client::new()
        .post(format!("{base}/mcp?token={token}"))
        .json(&json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }))
        .send().await.unwrap();
    assert_eq!(res.status().as_u16(), 202);
    assert!(res.text().await.unwrap().is_empty(), "通知不得带 body");
}

#[tokio::test]
async fn streamable_rejects_cross_origin_to_stop_dns_rebinding() {
    let (base, _addr) = start().await;
    let token = admin_token(&base).await;

    // 这是本条最重要的断言：带着有效 token 的浏览器跨源请求也必须 403，
    // 否则用户浏览器里的任意页面都能驱动其真实数据库/SSH 会话。
    let res = reqwest::Client::new()
        .post(format!("{base}/mcp?token={token}"))
        .header("Origin", "http://evil.example.com")
        .json(&json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }))
        .send().await.unwrap();
    assert_eq!(res.status().as_u16(), 403, "远端 Origin 必须被拒（DNS rebinding 防护）");

    // loopback Origin（本机 UI）仍放行。
    let res = reqwest::Client::new()
        .post(format!("{base}/mcp?token={token}"))
        .header("Origin", "http://localhost:5173")
        .json(&json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }))
        .send().await.unwrap();
    assert_eq!(res.status().as_u16(), 200, "loopback Origin 应放行");
}

#[tokio::test]
async fn streamable_keeps_the_token_gate() {
    let (base, _addr) = start().await;
    // 无效 token → 401，且发生在任何 dispatch 之前（与 /mcp/messages 同语义）。
    let res = reqwest::Client::new()
        .post(format!("{base}/mcp?token=deadbeef"))
        .json(&json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }))
        .send().await.unwrap();
    assert_eq!(res.status().as_u16(), 401);
}

#[tokio::test]
async fn streamable_get_and_delete_are_405() {
    let (base, _addr) = start().await;
    let token = admin_token(&base).await;
    // 本实现无 server→client 主动请求、无协议级 session；spec 要求这两者 405，
    // 客户端据此不再尝试开流/销毁会话（而非误判成 404「端点不存在」去回退旧传输）。
    let cl = reqwest::Client::new();
    let g = cl.get(format!("{base}/mcp?token={token}")).send().await.unwrap();
    assert_eq!(g.status().as_u16(), 405);
    let d = cl.delete(format!("{base}/mcp?token={token}")).send().await.unwrap();
    assert_eq!(d.status().as_u16(), 405);
}

#[tokio::test]
async fn streamable_accepts_a_chunked_request_body() {
    // Node/undici 等客户端流式发送 body 时用 Transfer-Encoding: chunked（无 Content-Length）。
    // 若服务端不解分块，喂给 serde 的就是带长度前缀的原始字节 → 无故 400。
    // dev 的 reqwest 无 `stream` feature，故手写原始请求——测的正是线上的真实字节。
    let (base, addr) = start().await;
    let token = admin_token(&base).await;

    let payload = r#"{"jsonrpc":"2.0","id":7,"method":"tools/list"}"#;
    // 故意切成两块，让分块边界落在 JSON 中间。
    let (a, b) = payload.split_at(20);
    let req = format!(
        "POST /mcp?token={token} HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\n\
         Accept: application/json\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n\
         {:x}\r\n{a}\r\n{:x}\r\n{b}\r\n0\r\n\r\n",
        a.len(),
        b.len(),
    );

    let mut stream = TcpStream::connect(addr).await.unwrap();
    stream.write_all(req.as_bytes()).await.unwrap();
    stream.flush().await.unwrap();
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).await.unwrap();
    let text = String::from_utf8_lossy(&raw);

    assert!(text.starts_with("HTTP/1.1 200"), "chunked body 必须被正确解码，实际响应:\n{text}");
    let body = text.split("\r\n\r\n").nth(1).unwrap_or("");
    // 响应体本身也可能是 chunked，取其中的 JSON 对象。
    let json_start = body.find('{').expect("响应必须含 JSON");
    let json_end = body.rfind('}').expect("响应必须含 JSON");
    let v: Value = serde_json::from_str(&body[json_start..=json_end]).expect("响应必须是合法 JSON");
    assert_eq!(v["id"], 7);
    assert!(v["result"]["tools"].is_array(), "工具目录须与非 chunked 路径一致: {v}");
}

#[tokio::test]
async fn streamable_accepts_cancelled_notification_with_202() {
    let (base, _addr) = start().await;
    let token = admin_token(&base).await;

    let res = reqwest::Client::new()
        .post(format!("{base}/mcp?token={token}"))
        .header("Accept", "application/json, text/event-stream")
        .json(&json!({
            "jsonrpc": "2.0",
            "method": "notifications/cancelled",
            "params": { "requestId": 999, "reason": "client aborted" }
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status().as_u16(), 202);
    assert!(res.text().await.unwrap().is_empty());
}

// ─── M1-B 安全加固专项集成测试 ────────────────────────────────────────────────

#[tokio::test]
async fn server_mode_hides_and_rejects_local_fs_upload_and_download() {
    let (base, _addr) = start().await;
    let token = admin_token(&base).await;

    let (st, list_body) = post_mcp(&base, &token, json!({
        "jsonrpc": "2.0", "id": 1, "method": "tools/list"
    }))
    .await;
    assert_eq!(st, 200);
    let tools = list_body["result"]["tools"].as_array().unwrap();
    assert!(
        tools.iter().all(|t| t["name"] != "upload_file" && t["name"] != "download_file"),
        "Server 模式不得暴露本地文件系统工具 upload_file/download_file: {tools:?}"
    );

    for tool in ["upload_file", "download_file"] {
        let (st, reply) = post_mcp(&base, &token, json!({
            "jsonrpc": "2.0", "id": 2, "method": "tools/call",
            "params": {
                "name": tool,
                "arguments": { "localPath": "/etc/passwd", "remotePath": "/tmp/x" }
            }
        }))
        .await;
        assert_eq!(st, 200);
        assert_eq!(reply["result"]["isError"], true, "{tool} 必须被强制拒绝: {reply}");
        let msg = reply["result"]["content"][0]["text"].as_str().unwrap_or("");
        assert!(msg.contains("disabled"), "{tool} 拒绝文案应明确: {msg}");
    }
}

#[test]
fn invalid_allowlist_fails_closed_at_startup() {
    let tmp = tempfile::tempdir().unwrap();
    let _g = ENV_LOCK.lock().unwrap();
    std::env::set_var("CATIO_MCP_IP_ALLOWLIST", "10.0.0.0/8, not-a-cidr");
    let res = AppState::new(tmp.path().to_path_buf(), tmp.path().join("data"));
    std::env::remove_var("CATIO_MCP_IP_ALLOWLIST");
    let err = res.err().expect("非法 CATIO_MCP_IP_ALLOWLIST 必须 fail-closed 拒绝启动");
    assert!(err.contains("not-a-cidr"), "{err}");
}

#[tokio::test]
async fn xff_uses_rightmost_hop_and_blocks_spoofed_leftmost() {
    let (base, _addr) = start_with_allowlist("10.0.0.0/8").await;
    let token = admin_token(&base).await;

    // 攻击者在最左端伪造白名单 IP `10.1.2.3`，反代在末尾追加真实公网源 `203.0.113.9` → 必须 403！
    assert_eq!(
        mcp_status(&base, &token, "10.1.2.3, 203.0.113.9").await,
        403,
        "伪造 XFF 最左端不得绕过白名单"
    );
    // 反代在末尾追加白名单内真实源 `10.1.2.3` → 放行 200。
    assert_eq!(
        mcp_status(&base, &token, "203.0.113.9, 10.1.2.3").await,
        200,
        "最右端命空白名单应放行"
    );
}

#[tokio::test]
async fn origin_127_evil_and_oversized_body_are_rejected() {
    let (base, _addr) = start().await;
    let token = admin_token(&base).await;

    // `127.evil.com` 曾因 `starts_with("127.")` 被误放行，现必须 403。
    let res = reqwest::Client::new()
        .post(format!("{base}/mcp?token={token}"))
        .header("Origin", "http://127.evil.com")
        .json(&json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status().as_u16(), 403);

    // 声称超大 Content-Length（>16 MiB）且无有效 token：先鉴权 401，无需传输 body。
    let (base_raw, addr) = start().await;
    let token2 = admin_token(&base_raw).await;
    let mut stream = TcpStream::connect(addr).await.unwrap();
    let bad_req = format!(
        "POST /mcp?token=badtoken HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\n\
         Content-Length: 104857600\r\nConnection: close\r\n\r\n"
    );
    stream.write_all(bad_req.as_bytes()).await.unwrap();
    let mut resp_buf = [0u8; 512];
    let n = stream.read(&mut resp_buf).await.unwrap();
    let resp_str = String::from_utf8_lossy(&resp_buf[..n]);
    assert!(resp_str.starts_with("HTTP/1.1 401"), "坏 token 大体应直接 401:\n{resp_str}");

    // 合法 token + 声称 >16 MiB：预检直接 413。
    let mut stream2 = TcpStream::connect(addr).await.unwrap();
    let big_req = format!(
        "POST /mcp?token={token2} HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\n\
         Content-Length: 16777217\r\nConnection: close\r\n\r\n"
    );
    stream2.write_all(big_req.as_bytes()).await.unwrap();
    let mut resp_buf2 = [0u8; 512];
    let n2 = stream2.read(&mut resp_buf2).await.unwrap();
    let resp_str2 = String::from_utf8_lossy(&resp_buf2[..n2]);
    assert!(resp_str2.starts_with("HTTP/1.1 413"), "超 16 MiB 必须 413:\n{resp_str2}");
}

// ─── M2 端到端集成测试：长程 Attached 异步作业、轮询、取消、多租户隔离与吊销 ────

#[tokio::test]
async fn m2_async_job_lifecycle_poll_cancel_isolation_and_revocation() {
    let (base, _addr) = start().await;
    let ssh_addr = test_server::start().await;

    let admin = jar();
    invoke(&admin, &base, "auth_bootstrap", json!({ "username": "admin", "password": "secret123" })).await;
    invoke(&admin, &base, "user_create", json!({ "username": "bob", "password": "secret123", "isAdmin": false })).await;
    let bob = jar();
    invoke(&bob, &base, "auth_login", json!({ "username": "bob", "password": "secret123" })).await;

    // admin 建一条真实 SSH 会话（连接到内存 test_server）
    let (st, conn_res) = invoke(
        &admin,
        &base,
        "ssh_connect",
        json!({
            "name": "prod-box",
            "args": {
                "host": ssh_addr.ip().to_string(),
                "port": ssh_addr.port(),
                "user": test_server::TEST_USER,
                "auth": { "method": "password" },
                "secret": test_server::TEST_PW
            }
        }),
    )
    .await;
    assert_eq!(st, 200, "ssh_connect failed: {conn_res}");

    let (_, admin_tok) = invoke(&admin, &base, "mcp_token_get", json!({})).await;
    let admin_token = admin_tok["token"].as_str().unwrap().to_string();
    let (_, bob_tok) = invoke(&bob, &base, "mcp_token_get", json!({})).await;
    let bob_token = bob_tok["token"].as_str().unwrap().to_string();

    // 1) list_hosts 返回无锁健康态 + user + activeJobs=0
    let hosts_v = mcp_tool_call(&base, &admin_token, "list_hosts", json!({})).await;
    assert_eq!(hosts_v["hosts"][0]["name"], "prod-box");
    assert_eq!(hosts_v["hosts"][0]["user"], test_server::TEST_USER);
    assert_eq!(hosts_v["hosts"][0]["status"], "connected");
    assert_eq!(hosts_v["hosts"][0]["activeJobs"], 0);

    // 2) 非零退出码命令同步完成：isError=false, status="completed", exitCode=42, stdout+stderr 完整
    let (st, nz_reply) = post_mcp(&base, &admin_token, json!({
        "jsonrpc": "2.0", "id": 10, "method": "tools/call",
        "params": { "name": "execute_command", "arguments": { "cmdString": "catio-test-exit 42" } }
    }))
    .await;
    assert_eq!(st, 200);
    assert_eq!(nz_reply["result"]["isError"], false, "非零退出码也属业务完成，isError 必须为 false: {nz_reply}");
    let nz_env: Value = serde_json::from_str(nz_reply["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(nz_env["status"], "completed");
    assert_eq!(nz_env["exitCode"], 42);
    assert_eq!(nz_env["stdout"], "stdout-line\n");
    assert_eq!(nz_env["stderr"], "stderr-line\n");

    // 3) 长程流式命令超过 waitMs=80ms 转后台，返回 status="running" + jobId
    let running = mcp_tool_call(
        &base,
        &admin_token,
        "execute_command",
        json!({ "cmdString": "catio-test-stream", "waitMs": 80 }),
    )
    .await;
    assert_eq!(running["status"], "running");
    assert_eq!(running["actionRequired"], "poll_or_cancel");
    let job_id = running["jobId"].as_str().unwrap().to_string();
    assert!(job_id.starts_with("job-"));
    assert!(running["stdout"].as_str().unwrap_or("").contains("tick 0"));

    // list_hosts 现在反映 activeJobs=1，list_commands 包含该作业
    let hosts_busy = mcp_tool_call(&base, &admin_token, "list_hosts", json!({})).await;
    assert_eq!(hosts_busy["hosts"][0]["activeJobs"], 1);
    let cmds_all = mcp_tool_call(&base, &admin_token, "list_commands", json!({})).await;
    assert_eq!(cmds_all["jobs"].as_array().unwrap().len(), 2);
    let cmds = mcp_tool_call(&base, &admin_token, "list_commands", json!({ "includeCompleted": false })).await;
    assert_eq!(cmds["jobs"].as_array().unwrap().len(), 1);
    assert_eq!(cmds["jobs"][0]["jobId"], job_id);

    // 4) 多租户隔离：bob 不能 poll 或 cancel admin 的 jobId
    let (_, bob_poll) = post_mcp(&base, &bob_token, json!({
        "jsonrpc": "2.0", "id": 11, "method": "tools/call",
        "params": { "name": "poll_command", "arguments": { "jobId": job_id, "waitMs": 0 } }
    }))
    .await;
    assert_eq!(bob_poll["result"]["isError"], true);
    assert!(bob_poll["result"]["content"][0]["text"].as_str().unwrap().contains("job not found"));

    // 5) 增量 poll_command（省略 cursor 自动续读，绝不重复已吐内容）
    tokio::time::sleep(std::time::Duration::from_millis(60)).await;
    let polled = mcp_tool_call(
        &base,
        &admin_token,
        "poll_command",
        json!({ "jobId": job_id, "waitMs": 200 }),
    )
    .await;
    assert_eq!(polled["status"], "running");
    let inc = polled["stdout"].as_str().unwrap_or("");
    assert!(!inc.is_empty(), "应读到新的增量输出: {polled}");
    assert!(!inc.contains("tick 0\n"), "自动推进游标不得重复返回最初内容: {inc}");

    // 6) cancel_command 发 SIGTERM，服务端回退出码 → killedConfirmed=true
    let canceled = mcp_tool_call(
        &base,
        &admin_token,
        "cancel_command",
        json!({ "jobId": job_id }),
    )
    .await;
    assert_eq!(canceled["status"], "cancelled");
    assert_eq!(canceled["killedConfirmed"], true);
    tokio::time::sleep(std::time::Duration::from_millis(30)).await;
    let hosts_idle = mcp_tool_call(&base, &admin_token, "list_hosts", json!({})).await;
    assert_eq!(hosts_idle["hosts"][0]["activeJobs"], 0);

    // 7) 禁用 MCP Token 时自动取消该用户所有运行中的 Attached 作业
    let running2 = mcp_tool_call(
        &base,
        &admin_token,
        "execute_command",
        json!({ "cmdString": "catio-test-stream", "waitMs": 0 }),
    )
    .await;
    let job_id2 = running2["jobId"].as_str().unwrap().to_string();
    assert_eq!(mcp_tool_call(&base, &admin_token, "list_hosts", json!({})).await["hosts"][0]["activeJobs"], 1);

    // 禁用再重新启用 token，原作业必须已被吊销并终止！
    invoke(&admin, &base, "mcp_token_set_enabled", json!({ "enabled": false })).await;
    tokio::time::sleep(std::time::Duration::from_millis(120)).await;
    invoke(&admin, &base, "mcp_token_set_enabled", json!({ "enabled": true })).await;

    let after_revoke = mcp_tool_call(
        &base,
        &admin_token,
        "poll_command",
        json!({ "jobId": job_id2, "waitMs": 0 }),
    )
    .await;
    assert_eq!(
        after_revoke["status"], "cancelled",
        "禁用 MCP Token 必须联动终止运行中的 Attached 作业: {after_revoke}"
    );
}

// ─── M3 端到端集成测试：read_remote_file / edit_remote_file / write_remote_file / list_directory ─

#[tokio::test]
async fn m3_remote_file_tools_write_read_edit_and_list_end_to_end() {
    let root = tempfile::tempdir().unwrap();
    let ssh_addr = test_server::start_with_root(root.path().to_path_buf()).await;
    let (base, _addr) = start().await;

    let admin = jar();
    invoke(&admin, &base, "auth_bootstrap", json!({ "username": "admin", "password": "secret123" })).await;
    let (st, conn_res) = invoke(
        &admin,
        &base,
        "ssh_connect",
        json!({
            "name": "app-host",
            "args": {
                "host": ssh_addr.ip().to_string(),
                "port": ssh_addr.port(),
                "user": test_server::TEST_USER,
                "auth": { "method": "password" },
                "secret": test_server::TEST_PW
            }
        }),
    )
    .await;
    assert_eq!(st, 200, "ssh_connect failed: {conn_res}");
    let (_, tok) = invoke(&admin, &base, "mcp_token_get", json!({})).await;
    let token = tok["token"].as_str().unwrap().to_string();

    // 1) write_remote_file(createParents: true, mode: "0644")
    let cfg_path = root.path().join("nested/sub/app.conf");
    let cfg_str = cfg_path.to_str().unwrap().to_string();
    let w1 = mcp_tool_call(
        &base,
        &token,
        "write_remote_file",
        json!({
            "path": cfg_str,
            "content": "line1=alpha\nline2=beta\nline3=beta\nline4=delta\n",
            "createParents": true,
            "mode": "0644"
        }),
    )
    .await;
    assert_eq!(w1["atomic"], true);
    let mtime1 = w1["modified"].as_i64().unwrap();
    assert!(mtime1 > 0);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let m = std::fs::metadata(&cfg_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(m, 0o644);
    }

    // 错误 expectedMtime 必须报 conflict 且不改写文件
    let (_, w_conflict) = post_mcp(&base, &token, json!({
        "jsonrpc": "2.0", "id": 30, "method": "tools/call",
        "params": {
            "name": "write_remote_file",
            "arguments": { "path": cfg_str, "content": "BROKEN", "expectedMtime": 12345 }
        }
    }))
    .await;
    assert_eq!(w_conflict["result"]["isError"], true);

    // 2) read_remote_file：整读 + 行范围 [2..=3] + 二进制拒读 + 目录拒读
    let r_full = mcp_tool_call(&base, &token, "read_remote_file", json!({ "path": cfg_str })).await;
    assert_eq!(r_full["startLine"], 1);
    assert_eq!(r_full["endLine"], 4);
    assert_eq!(r_full["truncated"], false);
    assert!(r_full["content"].as_str().unwrap().contains("line4=delta"));

    let r_range = mcp_tool_call(
        &base,
        &token,
        "read_remote_file",
        json!({ "path": cfg_str, "startLine": 2, "endLine": 3 }),
    )
    .await;
    assert_eq!(r_range["startLine"], 2);
    assert_eq!(r_range["endLine"], 3);
    assert_eq!(r_range["content"], "line2=beta\nline3=beta\n");

    let bin_path = root.path().join("binary.dat");
    std::fs::write(&bin_path, b"PNG\x00\x01\x02binary").unwrap();
    let (_, r_bin) = post_mcp(&base, &token, json!({
        "jsonrpc": "2.0", "id": 31, "method": "tools/call",
        "params": { "name": "read_remote_file", "arguments": { "path": bin_path.to_str().unwrap() } }
    }))
    .await;
    assert_eq!(r_bin["result"]["isError"], true);
    assert!(r_bin["result"]["content"][0]["text"].as_str().unwrap().contains("binary"));

    // 3) edit_remote_file：多处匹配报错带行号、replaceAll 生效、相同文本跳过写、CRLF 提示、非 UTF-8 拒编
    let (_, e_multi) = post_mcp(&base, &token, json!({
        "jsonrpc": "2.0", "id": 32, "method": "tools/call",
        "params": {
            "name": "edit_remote_file",
            "arguments": { "path": cfg_str, "oldText": "beta", "newText": "BETA" }
        }
    }))
    .await;
    assert_eq!(e_multi["result"]["isError"], true);
    let multi_msg = e_multi["result"]["content"][0]["text"].as_str().unwrap();
    assert!(multi_msg.contains("matched 2 times") && multi_msg.contains("2, 3"), "{multi_msg}");

    let e_all = mcp_tool_call(
        &base,
        &token,
        "edit_remote_file",
        json!({ "path": cfg_str, "oldText": "beta", "newText": "BETA", "replaceAll": true }),
    )
    .await;
    assert_eq!(e_all["changed"], true);
    assert_eq!(e_all["replacements"], 2);
    assert_eq!(
        std::fs::read_to_string(&cfg_path).unwrap(),
        "line1=alpha\nline2=BETA\nline3=BETA\nline4=delta\n"
    );

    let e_noop = mcp_tool_call(
        &base,
        &token,
        "edit_remote_file",
        json!({ "path": cfg_str, "oldText": "BETA", "newText": "BETA" }),
    )
    .await;
    assert_eq!(e_noop["changed"], false);

    // CRLF 提示
    let crlf_path = root.path().join("win.ini");
    std::fs::write(&crlf_path, "a=1\r\nb=2\r\n").unwrap();
    let (_, e_crlf) = post_mcp(&base, &token, json!({
        "jsonrpc": "2.0", "id": 33, "method": "tools/call",
        "params": {
            "name": "edit_remote_file",
            "arguments": { "path": crlf_path.to_str().unwrap(), "oldText": "a=1\nb=2", "newText": "x" }
        }
    }))
    .await;
    assert_eq!(e_crlf["result"]["isError"], true);
    assert!(e_crlf["result"]["content"][0]["text"].as_str().unwrap().contains("CRLF"));

    // 非 UTF-8 文件严禁 lossy 破坏
    let latin_path = root.path().join("latin1.txt");
    std::fs::write(&latin_path, &[0x61, 0xFF, 0xFE, 0x0A]).unwrap();
    let (_, e_utf8) = post_mcp(&base, &token, json!({
        "jsonrpc": "2.0", "id": 34, "method": "tools/call",
        "params": {
            "name": "edit_remote_file",
            "arguments": { "path": latin_path.to_str().unwrap(), "oldText": "a", "newText": "b" }
        }
    }))
    .await;
    assert_eq!(e_utf8["result"]["isError"], true);
    assert!(e_utf8["result"]["content"][0]["text"].as_str().unwrap().contains("UTF-8"));
    assert_eq!(std::fs::read(&latin_path).unwrap(), &[0x61, 0xFF, 0xFE, 0x0A]);

    // Unix 软链接保活
    #[cfg(unix)]
    {
        let link_path = root.path().join("app-link.conf");
        std::os::unix::fs::symlink(&cfg_path, &link_path).unwrap();
        let e_sym = mcp_tool_call(
            &base,
            &token,
            "edit_remote_file",
            json!({
                "path": link_path.to_str().unwrap(),
                "oldText": "line4=delta",
                "newText": "line4=EPSILON"
            }),
        )
        .await;
        assert_eq!(e_sym["changed"], true);
        assert!(std::fs::symlink_metadata(&link_path).unwrap().file_type().is_symlink());
        assert!(std::fs::read_to_string(&cfg_path).unwrap().contains("line4=EPSILON"));
    }

    // 4) list_directory：返回条目、支持 limit 截断、不存在目录必须报错
    let list_all = mcp_tool_call(
        &base,
        &token,
        "list_directory",
        json!({ "path": root.path().to_str().unwrap() }),
    )
    .await;
    let total_entries = list_all["totalEntries"].as_u64().unwrap();
    assert!(total_entries >= 4, "list_all={list_all}");
    assert_eq!(list_all["truncated"], false);

    let list_lim = mcp_tool_call(
        &base,
        &token,
        "list_directory",
        json!({ "path": root.path().to_str().unwrap(), "limit": 2 }),
    )
    .await;
    assert_eq!(list_lim["entries"].as_array().unwrap().len(), 2);
    assert_eq!(list_lim["truncated"], true);

    let (_, list_missing) = post_mcp(&base, &token, json!({
        "jsonrpc": "2.0", "id": 35, "method": "tools/call",
        "params": {
            "name": "list_directory",
            "arguments": { "path": root.path().join("does-not-exist").to_str().unwrap() }
        }
    }))
    .await;
    assert_eq!(list_missing["result"]["isError"], true, "不存在目录必须报错而非返回 []");
}

// ─── M4 端到端真机集成测试：Detached 脱离 SSH 生存、断连重连跨会话续查与 dd 回退 ─

#[cfg(unix)]
#[tokio::test]
async fn m4_detached_job_survives_ssh_disconnect_and_resumes_on_new_session() {
    let root = tempfile::tempdir().unwrap();
    let ssh_addr = test_server::start_with_real_sh(root.path().to_path_buf(), false).await;
    // 另一台无 SFTP 的 SSH 测试服，验证 dd bs=4096 | base64 回退路径
    let root_nosftp = tempfile::tempdir().unwrap();
    let ssh_addr_nosftp =
        test_server::start_with_real_sh(root_nosftp.path().to_path_buf(), true).await;

    let (base, _addr) = start().await;
    let admin = jar();
    invoke(&admin, &base, "auth_bootstrap", json!({ "username": "admin", "password": "secret123" })).await;
    let (_, tok) = invoke(&admin, &base, "mcp_token_get", json!({})).await;
    let token = tok["token"].as_str().unwrap().to_string();

    let (st, s1) = invoke(
        &admin,
        &base,
        "ssh_connect",
        json!({
            "name": "box-1",
            "args": {
                "host": ssh_addr.ip().to_string(),
                "port": ssh_addr.port(),
                "user": test_server::TEST_USER,
                "auth": { "method": "password" },
                "secret": test_server::TEST_PW
            }
        }),
    )
    .await;
    assert_eq!(st, 200, "{s1}");
    let sid1 = s1["sessionId"].as_str().unwrap().to_string();

    // 1) 参数护栏：detach=true 与非空 stdin 同传必须明确拒绝！
    let (_, bad_stdin) = post_mcp(&base, &token, json!({
        "jsonrpc": "2.0", "id": 40, "method": "tools/call",
        "params": {
            "name": "execute_command",
            "arguments": {
                "connectionName": "box-1",
                "cmdString": "cat",
                "detach": true,
                "stdin": "secret"
            }
        }
    }))
    .await;
    assert_eq!(bad_stdin["result"]["isError"], true);
    assert!(bad_stdin["result"]["content"][0]["text"].as_str().unwrap().contains("stdin"));

    // 2) 启动 Detached 作业（跑 0.4s，先打印 phase-1，睡一下再打印 phase-2 并退出 0）
    let started = mcp_tool_call(
        &base,
        &token,
        "execute_command",
        json!({
            "connectionName": "box-1",
            "cmdString": "echo phase-1; sleep 0.4; echo phase-2; echo err-2 >&2",
            "detach": true,
            "waitMs": 0
        }),
    )
    .await;
    assert_eq!(started["status"], "running");
    assert_eq!(started["mode"], "detached");
    let job_id = started["jobId"].as_str().unwrap().to_string();

    // 3) 彻底断开原 SSH 会话 sid1！Detached 进程仍在远端运行！
    let (st_dc, _) = invoke(&admin, &base, "ssh_disconnect", json!({ "sessionId": sid1 })).await;
    assert_eq!(st_dc, 200);

    // 断开后不传 connectionName 轮询会提示用新会话 connectionName 续查
    let (_, poll_closed) = post_mcp(&base, &token, json!({
        "jsonrpc": "2.0", "id": 41, "method": "tools/call",
        "params": { "name": "poll_command", "arguments": { "jobId": job_id, "waitMs": 0 } }
    }))
    .await;
    assert_eq!(poll_closed["result"]["isError"], true);
    assert!(poll_closed["result"]["content"][0]["text"].as_str().unwrap().contains("connectionName"));

    // 4) 重连同一台主机，获得全新的 sessionId（命名为 box-reconnected），带 connectionName 跨会话续查！
    let (st2, s2) = invoke(
        &admin,
        &base,
        "ssh_connect",
        json!({
            "name": "box-reconnected",
            "args": {
                "host": ssh_addr.ip().to_string(),
                "port": ssh_addr.port(),
                "user": test_server::TEST_USER,
                "auth": { "method": "password" },
                "secret": test_server::TEST_PW
            }
        }),
    )
    .await;
    assert_eq!(st2, 200, "{s2}");

    let mut combined_out = String::new();
    let mut combined_err = String::new();
    let mut final_res = Value::Null;
    for _ in 0..10 {
        let p = mcp_tool_call(
            &base,
            &token,
            "poll_command",
            json!({
                "jobId": job_id,
                "connectionName": "box-reconnected",
                "waitMs": 1500
            }),
        )
        .await;
        if let Some(s) = p["stdout"].as_str() {
            combined_out.push_str(s);
        }
        if let Some(s) = p["stderr"].as_str() {
            combined_err.push_str(s);
        }
        if p["status"] == "completed" {
            final_res = p;
            break;
        }
    }
    assert_eq!(final_res["status"], "completed", "Detached 作业跨断连重连后必须完整收敛: {final_res}");
    assert_eq!(final_res["exitCode"], 0);
    assert!(combined_out.contains("phase-1") && combined_out.contains("phase-2"), "out={combined_out}");
    assert!(combined_err.contains("err-2"), "err={combined_err}");

    // 5) 在 no_sftp 主机上测试 Detached 启动 + dd bs=4096 | base64 回退读日志 + cancel_command 安全终止
    let (st3, _) = invoke(
        &admin,
        &base,
        "ssh_connect",
        json!({
            "name": "nosftp-box",
            "args": {
                "host": ssh_addr_nosftp.ip().to_string(),
                "port": ssh_addr_nosftp.port(),
                "user": test_server::TEST_USER,
                "auth": { "method": "password" },
                "secret": test_server::TEST_PW
            }
        }),
    )
    .await;
    assert_eq!(st3, 200);

    let nosftp_job = mcp_tool_call(
        &base,
        &token,
        "execute_command",
        json!({
            "connectionName": "nosftp-box",
            "cmdString": "echo dd-fallback-ok; sleep 30",
            "detach": true,
            "waitMs": 1500
        }),
    )
    .await;
    assert_eq!(nosftp_job["status"], "running");
    assert!(
        nosftp_job["stdout"].as_str().unwrap_or("").contains("dd-fallback-ok"),
        "无 SFTP 主机必须自动通过 dd|base64 读出增量输出: {nosftp_job}"
    );
    let nosftp_jid = nosftp_job["jobId"].as_str().unwrap().to_string();

    let canceled = mcp_tool_call(
        &base,
        &token,
        "cancel_command",
        json!({ "jobId": nosftp_jid }),
    )
    .await;
    assert_eq!(canceled["status"], "cancelled");
    assert_eq!(canceled["killedConfirmed"], true);
}

#[tokio::test]
async fn token_revocation_aborts_slow_body_read_null_id_and_rejects_malformed_headers() {
    let (base, _addr) = start().await;
    let admin = jar();
    invoke(&admin, &base, "auth_bootstrap", json!({ "username": "admin", "password": "secret123" })).await;
    let (_, tok_body) = invoke(&admin, &base, "mcp_token_get", json!({})).await;
    let token = tok_body["token"].as_str().unwrap().to_string();

    // 1) 重复 Origin 头（首条合法 + 次条恶意）必须 403；前导 '+' 的 Content-Length 必须 400。
    let host_port = base.strip_prefix("http://").unwrap();
    {
        let mut s = TcpStream::connect(host_port).await.unwrap();
        let req = format!(
            "POST /mcp?token={token} HTTP/1.1\r\n\
             Host: {host_port}\r\n\
             Origin: http://localhost:5173\r\n\
             Origin: http://evil.example.com\r\n\
             Accept: application/json\r\n\
             Content-Length: 2\r\n\
             Connection: close\r\n\r\n{{}}"
        );
        s.write_all(req.as_bytes()).await.unwrap();
        let mut resp = Vec::new();
        s.read_to_end(&mut resp).await.unwrap();
        let text = String::from_utf8_lossy(&resp);
        assert!(text.starts_with("HTTP/1.1 403"), "duplicate Origin must 403:\n{text}");
    }
    {
        let mut s = TcpStream::connect(host_port).await.unwrap();
        let req = format!(
            "POST /mcp?token={token} HTTP/1.1\r\n\
             Host: {host_port}\r\n\
             Accept: application/json\r\n\
             Content-Length: +2\r\n\
             Connection: close\r\n\r\n{{}}"
        );
        s.write_all(req.as_bytes()).await.unwrap();
        let mut resp = Vec::new();
        s.read_to_end(&mut resp).await.unwrap();
        let text = String::from_utf8_lossy(&resp);
        assert!(
            text.starts_with("HTTP/1.1 400"),
            "signed Content-Length '+2' must 400:\n{text}"
        );
    }

    // 2) 30s 读体窗口 TOCTOU 防护：发送完整请求头 + 半截请求体，等待服务端进入 to_bytes 后吊销 Token，
    //    服务端必须立即中止读体返回 401（绝不等到读完体后再执行命令）。
    let mut slow_sock = TcpStream::connect(host_port).await.unwrap();
    let payload = r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#;
    let half = &payload[..10];
    let slow_head = format!(
        "POST /mcp?token={token} HTTP/1.1\r\n\
         Host: {host_port}\r\n\
         Content-Type: application/json\r\n\
         Accept: application/json\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\r\n{half}",
        payload.len()
    );
    slow_sock.write_all(slow_head.as_bytes()).await.unwrap();
    slow_sock.flush().await.unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(80)).await;

    let (st_off, _) = invoke(&admin, &base, "mcp_token_set_enabled", json!({ "enabled": false })).await;
    assert_eq!(st_off, 200);

    let mut slow_resp = Vec::new();
    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        slow_sock.read_to_end(&mut slow_resp),
    )
    .await
    .expect("revoking token must immediately abort slow body read instead of waiting 30s")
    .unwrap();
    let slow_text = String::from_utf8_lossy(&slow_resp);
    assert!(
        slow_text.starts_with("HTTP/1.1 401"),
        "revoked slow body read must return 401:\n{slow_text}"
    );

    // 3) `"id": null` 的长耗时 tools/call 同样被用户根令牌覆盖，轮换 Token 时立即取消。
    let (st_on, _) = invoke(&admin, &base, "mcp_token_set_enabled", json!({ "enabled": true })).await;
    assert_eq!(st_on, 200);
    let ssh_addr = test_server::start().await;
    let (st_ssh, _) = invoke(
        &admin,
        &base,
        "ssh_connect",
        json!({
            "name": "null-id-box",
            "args": {
                "host": ssh_addr.ip().to_string(),
                "port": ssh_addr.port(),
                "user": test_server::TEST_USER,
                "auth": { "method": "password" },
                "secret": test_server::TEST_PW
            }
        }),
    )
    .await;
    assert_eq!(st_ssh, 200);

    let base_clone = base.clone();
    let token_clone = token.clone();
    let null_id_call = tokio::spawn(async move {
        post_mcp(
            &base_clone,
            &token_clone,
            json!({
                "jsonrpc": "2.0",
                "id": Value::Null,
                "method": "tools/call",
                "params": {
                    "name": "execute_command",
                    "arguments": {
                        "connectionName": "null-id-box",
                        "cmdString": "catio-test-stream",
                        "waitMs": 20000
                    }
                }
            }),
        )
        .await
    });
    tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    let (st_rot, _) = invoke(&admin, &base, "mcp_token_regenerate", json!({})).await;
    assert_eq!(st_rot, 200);

    let (status, resp) = tokio::time::timeout(std::time::Duration::from_secs(5), null_id_call)
        .await
        .expect("token regeneration must cancel even id:null in-flight tools/call")
        .unwrap();
    assert_eq!(status, 200);
    let inner: Value = serde_json::from_str(resp["result"]["content"][0]["text"].as_str().unwrap())
        .unwrap_or(Value::Null);
    assert!(
        inner["status"] == "cancelled" || resp["result"]["isError"] == true,
        "id:null call must be cancelled upon token revocation, got: {resp}"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn redteam_large_dd_awk_port_mismatch_symlink_dir_and_disconnected_detached_cancel() {
    let (base, _addr) = start().await;
    let admin = jar();
    invoke(&admin, &base, "auth_bootstrap", json!({ "username": "admin", "password": "secret123" })).await;
    let (_, tok) = invoke(&admin, &base, "mcp_token_get", json!({})).await;
    let token = tok["token"].as_str().unwrap().to_string();

    let root_a = tempfile::tempdir().unwrap();
    let root_b = tempfile::tempdir().unwrap();
    let addr_a = test_server::start_with_real_sh(root_a.path().to_path_buf(), false).await;
    let addr_b_nosftp = test_server::start_with_real_sh(root_b.path().to_path_buf(), true).await;
    assert_ne!(addr_a.port(), addr_b_nosftp.port());

    let (st_a, res_a) = invoke(
        &admin,
        &base,
        "ssh_connect",
        json!({
            "name": "box-a",
            "args": {
                "host": addr_a.ip().to_string(),
                "port": addr_a.port(),
                "user": test_server::TEST_USER,
                "auth": { "method": "password" },
                "secret": test_server::TEST_PW
            }
        }),
    )
    .await;
    assert_eq!(st_a, 200, "{res_a}");
    let sid_a = res_a["sessionId"].as_str().unwrap().to_string();

    let (st_b, res_b) = invoke(
        &admin,
        &base,
        "ssh_connect",
        json!({
            "name": "box-b-nosftp",
            "args": {
                "host": addr_b_nosftp.ip().to_string(),
                "port": addr_b_nosftp.port(),
                "user": test_server::TEST_USER,
                "auth": { "method": "password" },
                "secret": test_server::TEST_PW
            }
        }),
    )
    .await;
    assert_eq!(st_b, 200, "{res_b}");

    // 1) CONC-B2 回归：no_sftp 主机 Detached 输出 >220 KiB，poll_command(maxBytes=262144)
    //    走 dd|base64 + run_raw_bytes_on_manager 必须无损读满且零活锁！
    let big_job = mcp_tool_call(
        &base,
        &token,
        "execute_command",
        json!({
            "connectionName": "box-b-nosftp",
            "cmdString": "awk 'BEGIN{for(i=0;i<23000;i++) printf \"L%08d\\n\", i}'",
            "detach": true,
            "waitMs": 0
        }),
    )
    .await;
    assert_eq!(big_job["status"], "running");
    let big_jid = big_job["jobId"].as_str().unwrap().to_string();
    let mut big_out = String::new();
    let mut big_done = false;
    for _ in 0..15 {
        let p = mcp_tool_call(
            &base,
            &token,
            "poll_command",
            json!({
                "jobId": big_jid,
                "waitMs": 1000,
                "maxBytes": 262_144
            }),
        )
        .await;
        if let Some(s) = p["stdout"].as_str() {
            big_out.push_str(s);
        }
        if p["status"] == "completed" && p.get("hasMore").and_then(Value::as_bool) != Some(true) {
            big_done = true;
            break;
        }
    }
    assert!(big_done, "220 KiB detached dd|base64 must converge without livelock");
    assert_eq!(big_out.len(), 23_000 * 10, "must receive all 230,000 bytes intact without truncation marker");
    assert!(!big_out.contains("... [truncated:"));

    // 2) SEC-M1 回归：同 127.0.0.1 但不同端口（box-a vs box-b-nosftp）跨重连覆盖必须被拒！
    let a_job = mcp_tool_call(
        &base,
        &token,
        "execute_command",
        json!({
            "connectionName": "box-a",
            "cmdString": "sleep 30",
            "detach": true,
            "waitMs": 0
        }),
    )
    .await;
    let a_jid = a_job["jobId"].as_str().unwrap().to_string();
    let (_, wrong_port_poll) = post_mcp(
        &base,
        &token,
        json!({
            "jsonrpc": "2.0", "id": 91, "method": "tools/call",
            "params": {
                "name": "poll_command",
                "arguments": { "jobId": a_jid, "connectionName": "box-b-nosftp", "waitMs": 0 }
            }
        }),
    )
    .await;
    assert_eq!(wrong_port_poll["result"]["isError"], true);
    let err_txt = wrong_port_poll["result"]["content"][0]["text"].as_str().unwrap();
    assert!(
        err_txt.contains("does not match detached job target"),
        "different port on same 127.0.0.1 must be rejected: {err_txt}"
    );

    // 3) CONC-B2 + CONC-M4 回归：>2 MiB 且文件名含 `=`（env=prod.log），read_remote_file(startLine=1, maxBytes=320000)
    //    必须走 `awk < <path>` + `run_raw_bytes_on_manager` 返回完整 320,000 字节且零篡改！
    let eq_file = root_a.path().join("env=prod.log");
    let mut big_buf = String::with_capacity(2_300_000);
    for i in 1..=230_000u32 {
        use std::fmt::Write;
        let _ = writeln!(&mut big_buf, "R{:08}", i);
    }
    assert!(big_buf.len() > 2 * 1024 * 1024);
    std::fs::write(&eq_file, big_buf.as_bytes()).unwrap();

    let read_big = mcp_tool_call(
        &base,
        &token,
        "read_remote_file",
        json!({
            "connectionName": "box-a",
            "path": eq_file.to_string_lossy(),
            "startLine": 1,
            "maxBytes": 320_000
        }),
    )
    .await;
    assert_eq!(read_big["bytesReturned"], 320_000);
    assert_eq!(read_big["truncated"], true);
    let got_content = read_big["content"].as_str().unwrap();
    assert!(got_content.starts_with("R00000001\n"));
    assert!(
        !got_content.contains("... [truncated:"),
        "read_remote_file >256 KiB must NOT be corrupted by HeadTailBuffer"
    );

    // 4) CONC-M5 回归：list_directory 对目录软链必须解引用列出内部文件！
    let real_sub = root_a.path().join("real_subdir");
    std::fs::create_dir_all(&real_sub).unwrap();
    std::fs::write(real_sub.join("inside.txt"), b"ok").unwrap();
    let link_sub = root_a.path().join("link_subdir");
    std::os::unix::fs::symlink(&real_sub, &link_sub).unwrap();
    let listed = mcp_tool_call(
        &base,
        &token,
        "list_directory",
        json!({
            "connectionName": "box-a",
            "path": link_sub.to_string_lossy()
        }),
    )
    .await;
    let names: Vec<&str> = listed["entries"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|e| e["name"].as_str())
        .collect();
    assert!(
        names.contains(&"inside.txt"),
        "list_directory on symlinked dir must list target entries, got: {listed}"
    );

    // 5) 先正常取消 a_job 清理掉远端进程，再测试原会话关闭后取消失联 Detached 作业不锁死槽位！
    let a_cancelled = mcp_tool_call(
        &base,
        &token,
        "cancel_command",
        json!({ "jobId": a_jid }),
    )
    .await;
    assert_eq!(a_cancelled["status"], "cancelled");
    assert_eq!(a_cancelled["killedConfirmed"], true);

    // 启动短作业后立即关闭原会话，再不带 connectionName 调用 cancel_command 必须释放本地槽位并报 killedConfirmed=false
    let orphan_job = mcp_tool_call(
        &base,
        &token,
        "execute_command",
        json!({
            "connectionName": "box-a",
            "cmdString": "sleep 1",
            "detach": true,
            "waitMs": 0
        }),
    )
    .await;
    let orphan_jid = orphan_job["jobId"].as_str().unwrap().to_string();
    let (st_dc, _) = invoke(&admin, &base, "ssh_disconnect", json!({ "sessionId": sid_a })).await;
    assert_eq!(st_dc, 200);

    let local_rel = mcp_tool_call(
        &base,
        &token,
        "cancel_command",
        json!({ "jobId": orphan_jid }),
    )
    .await;
    assert_eq!(local_rel["status"], "cancelled");
    assert_eq!(local_rel["killedConfirmed"], false);
}

#[tokio::test]
async fn mcp_query_sql_is_unconditionally_read_only_and_write_tools_respect_read_only_gate() {
    let (base, _addr) = start().await;
    let admin = jar();
    invoke(&admin, &base, "auth_bootstrap", json!({ "username": "admin", "password": "secret123" })).await;
    invoke(&admin, &base, "user_create", json!({ "username": "alice", "password": "secret123", "isAdmin": false })).await;
    let alice = jar();
    invoke(&alice, &base, "auth_login", json!({ "username": "alice", "password": "secret123" })).await;
    let (_, tok) = invoke(&alice, &base, "mcp_token_get", json!({})).await;
    let token = tok["token"].as_str().unwrap().to_string();

    // 1. Writable SQLite connection (`readOnly: false`)
    let (st, rw_body) = invoke(&alice, &base, "db_connect", json!({
        "args": { "dbType": "sqlite", "host": ":memory:", "port": 0, "user": "", "ssl": false, "readOnly": false },
        "name": "rw-db"
    })).await;
    assert_eq!(st, 200, "{rw_body}");
    let rw_conn = rw_body["connId"].as_str().unwrap().to_string();
    let (st, _) = invoke(&alice, &base, "db_query", json!({
        "connId": rw_conn,
        "sql": "CREATE TABLE items (id INTEGER PRIMARY KEY, name TEXT)"
    })).await;
    assert_eq!(st, 200);

    // MCP `query_sql` MUST reject writes, multi-statement piggybacks, and writable CTEs EVEN on a writable DB!
    for bad_sql in [
        "INSERT INTO items VALUES (1, 'bad')",
        "SELECT 1; DELETE FROM items",
        "WITH d AS (DELETE FROM items RETURNING *) SELECT * FROM d",
        "/* stealth */ UPDATE items SET name = 'x'",
    ] {
        let (st, reply) = post_mcp(&base, &token, json!({
            "jsonrpc": "2.0", "id": 10, "method": "tools/call",
            "params": { "name": "query_sql", "arguments": { "connection": "rw-db", "sql": bad_sql } }
        })).await;
        assert_eq!(st, 200);
        assert_eq!(
            reply["result"]["isError"], true,
            "query_sql MUST reject non-read-only SQL `{bad_sql}` even on rw-db: {reply}"
        );
    }

    // Pure SELECT succeeds on `query_sql`
    let ok = mcp_tool_call(&base, &token, "query_sql", json!({ "connection": "rw-db", "sql": "SELECT 42 AS answer" })).await;
    assert_eq!(ok["rows"][0][0], 42);

    // 2. Read-only SQLite connection (`readOnly: true`)
    let (st, ro_body) = invoke(&alice, &base, "db_connect", json!({
        "args": { "dbType": "sqlite", "host": ":memory:", "port": 0, "user": "", "ssl": false, "readOnly": true, "isProduction": true },
        "name": "ro-db"
    })).await;
    assert_eq!(st, 200, "{ro_body}");
    let ro_conn = ro_body["connId"].as_str().unwrap().to_string();

    // Temporarily unlock to create the table, then immediately re-lock
    let (st, _) = invoke(&alice, &base, "db_unlock_writes", json!({ "connId": ro_conn, "durationSecs": 10, "reason": "seed" })).await;
    assert_eq!(st, 200);
    let (st, _) = invoke(&alice, &base, "db_query", json!({
        "connId": ro_conn,
        "sql": "CREATE TABLE orders (id INTEGER PRIMARY KEY, note TEXT)"
    })).await;
    assert_eq!(st, 200);
    let (st, _) = invoke(&alice, &base, "db_lock_writes", json!({ "connId": ro_conn })).await;
    assert_eq!(st, 200);

    // While locked: `insert_sql`, `update_sql`, `delete_sql`, and `insert_rows` MUST all be blocked!
    for (tool, args) in [
        ("insert_sql", json!({ "connection": "ro-db", "sql": "INSERT INTO orders VALUES (1, 'a')" })),
        ("update_sql", json!({ "connection": "ro-db", "sql": "UPDATE orders SET note = 'b' WHERE id = 1" })),
        ("delete_sql", json!({ "connection": "ro-db", "sql": "DELETE FROM orders WHERE id = 1" })),
        ("insert_rows", json!({ "connection": "ro-db", "schema": "main", "table": "orders", "columns": ["id", "note"], "rows": [[1, "a"]] })),
    ] {
        let (st, reply) = post_mcp(&base, &token, json!({
            "jsonrpc": "2.0", "id": 11, "method": "tools/call",
            "params": { "name": tool, "arguments": args }
        })).await;
        assert_eq!(st, 200);
        assert_eq!(
            reply["result"]["isError"], true,
            "MCP tool `{tool}` MUST be blocked while ro-db is locked: {reply}"
        );
        let msg = reply["result"]["content"][0]["text"].as_str().unwrap_or("").to_lowercase();
        assert!(
            msg.contains("read-only") || msg.contains("read_only") || msg.contains("只读"),
            "MCP tool `{tool}` error should explain read-only gate, got: {msg}"
        );
    }

    // Unlock writes -> single-statement `insert_sql` and `insert_rows` succeed, but multi-statement piggyback STILL rejected!
    let (st, _) = invoke(&alice, &base, "db_unlock_writes", json!({ "connId": ro_conn, "durationSecs": 15, "reason": "test" })).await;
    assert_eq!(st, 200);

    let (_, multi_reply) = post_mcp(&base, &token, json!({
        "jsonrpc": "2.0", "id": 12, "method": "tools/call",
        "params": { "name": "insert_sql", "arguments": { "connection": "ro-db", "sql": "INSERT INTO orders VALUES (9, 'x'); DROP TABLE orders" } }
    })).await;
    assert_eq!(
        multi_reply["result"]["isError"], true,
        "insert_sql MUST reject multi-statement piggybacks even when unlocked: {multi_reply}"
    );

    let ins = mcp_tool_call(&base, &token, "insert_sql", json!({ "connection": "ro-db", "sql": "INSERT INTO orders VALUES (1, 'from-sql')" })).await;
    assert_eq!(ins["rowsAffected"], 1, "{ins}");

    let batch = mcp_tool_call(&base, &token, "insert_rows", json!({
        "connection": "ro-db", "schema": "main", "table": "orders",
        "columns": ["id", "note"],
        "rows": [[2, "from-rows"]]
    })).await;
    assert_eq!(batch["rowsAffected"], 1, "{batch}");

    // Re-lock -> `delete_sql` is blocked again!
    let (st, _) = invoke(&alice, &base, "db_lock_writes", json!({ "connId": ro_conn })).await;
    assert_eq!(st, 200);
    let (_, del_reply) = post_mcp(&base, &token, json!({
        "jsonrpc": "2.0", "id": 13, "method": "tools/call",
        "params": { "name": "delete_sql", "arguments": { "connection": "ro-db", "sql": "DELETE FROM orders WHERE id = 1" } }
    })).await;
    assert_eq!(del_reply["result"]["isError"], true, "delete_sql must be blocked after re-lock: {del_reply}");
}
