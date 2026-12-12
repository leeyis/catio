//! M3 — WebSocket streaming channel integration tests. Proves the /ws plumbing without a real
//! SSH server: the upgrade is auth-gated, ping/pong works, and `cmd` envelopes route to the
//! terminal core and reply. (Full interactive I/O needs a live SSH host and is covered by the
//! browser e2e at deploy-verification time.)

use std::net::SocketAddr;

use catio_lib::server::{build_router, AppState};
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::header::COOKIE;
use tokio_tungstenite::tungstenite::Message;

type Ws = tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

async fn start() -> String {
    let tmp = tempfile::tempdir().unwrap();
    let state = AppState::new(tmp.path().to_path_buf(), tmp.path().join("data")).unwrap();
    std::mem::forget(tmp);
    let addr: SocketAddr = ([127, 0, 0, 1], 0).into();
    let listener = tokio::net::TcpListener::bind(addr).await.unwrap();
    let bound = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, build_router(state)).await.unwrap(); });
    bound.to_string()
}

/// Bootstrap an admin over HTTP and return the raw `catio_session=...` cookie pair.
async fn bootstrap_cookie(host: &str) -> String {
    let res = reqwest::Client::new()
        .post(format!("http://{host}/api/invoke"))
        .json(&json!({ "cmd": "auth_bootstrap", "args": { "username": "admin", "password": "secret123" } }))
        .send().await.unwrap();
    let sc = res.headers().get(reqwest::header::SET_COOKIE).expect("set-cookie").to_str().unwrap();
    sc.split(';').next().unwrap().to_string() // "catio_session=XXX"
}

async fn recv_json(ws: &mut Ws) -> Value {
    while let Some(msg) = ws.next().await {
        if let Ok(Message::Text(t)) = msg {
            return serde_json::from_str(&t).unwrap();
        }
    }
    panic!("ws closed without a text message");
}

#[tokio::test]
async fn ws_upgrade_requires_auth() {
    let host = start().await;
    let req = format!("ws://{host}/ws").into_client_request().unwrap();
    assert!(tokio_tungstenite::connect_async(req).await.is_err(), "unauthenticated /ws must be rejected");
}

#[tokio::test]
async fn ws_ping_pong_and_cmd_reply() {
    let host = start().await;
    let cookie = bootstrap_cookie(&host).await;
    let mut req = format!("ws://{host}/ws").into_client_request().unwrap();
    req.headers_mut().insert(COOKIE, cookie.parse().unwrap());
    let (mut ws, _resp) = tokio_tungstenite::connect_async(req).await.expect("authed ws connects");

    // Heartbeat.
    ws.send(Message::Text(json!({ "type": "ping" }).to_string())).await.unwrap();
    assert_eq!(recv_json(&mut ws).await["type"], "pong");

    // A cmd against a bogus SSH session routes to the terminal core and replies with the error —
    // proving envelope parsing, cmd dispatch, and the reply path all work end to end.
    ws.send(Message::Text(json!({
        "type": "cmd", "id": "c1", "cmd": "term_open",
        "args": { "sessionId": "nope", "cols": 80, "rows": 24 }
    }).to_string())).await.unwrap();
    let reply = recv_json(&mut ws).await;
    assert_eq!(reply["type"], "reply");
    assert_eq!(reply["id"], "c1");
    assert_eq!(reply["ok"], false, "{reply}");
    assert!(reply["error"].is_string());
}

#[tokio::test]
async fn ws_vnc_cmds_route_and_reply() {
    let host = start().await;
    let cookie = bootstrap_cookie(&host).await;
    let mut req = format!("ws://{host}/ws").into_client_request().unwrap();
    req.headers_mut().insert(COOKIE, cookie.parse().unwrap());
    let (mut ws, _) = tokio_tungstenite::connect_async(req).await.unwrap();

    // vnc_connect with an empty host errors immediately (no TCP attempt) — proves cmd routing.
    ws.send(Message::Text(json!({ "type": "cmd", "id": "v1", "cmd": "vnc_connect",
        "args": { "host": "", "port": 5900, "password": "" } }).to_string())).await.unwrap();
    let r = recv_json(&mut ws).await;
    assert_eq!(r["id"], "v1");
    assert_eq!(r["ok"], false, "{r}");

    // vnc_pointer against a bogus session → channel-closed error.
    ws.send(Message::Text(json!({ "type": "cmd", "id": "v2", "cmd": "vnc_pointer",
        "args": { "sessionId": "nope", "mask": 0, "x": 0, "y": 0 } }).to_string())).await.unwrap();
    let r = recv_json(&mut ws).await;
    assert_eq!(r["id"], "v2");
    assert_eq!(r["ok"], false);
}

#[tokio::test]
async fn ws_unknown_cmd_replies_error() {
    let host = start().await;
    let cookie = bootstrap_cookie(&host).await;
    let mut req = format!("ws://{host}/ws").into_client_request().unwrap();
    req.headers_mut().insert(COOKIE, cookie.parse().unwrap());
    let (mut ws, _resp) = tokio_tungstenite::connect_async(req).await.unwrap();

    ws.send(Message::Text(json!({ "type": "cmd", "id": 7, "cmd": "bogus_cmd", "args": {} }).to_string())).await.unwrap();
    let reply = recv_json(&mut ws).await;
    assert_eq!(reply["ok"], false);
    assert!(reply["error"].as_str().unwrap().contains("bogus_cmd"));
}

async fn register_and_cookie(host: &str, username: &str) -> (reqwest::Client, String) {
    let cl = reqwest::Client::builder().cookie_store(true).build().unwrap();
    let res = cl
        .post(format!("http://{host}/api/invoke"))
        .json(&json!({ "cmd": "auth_register", "args": { "username": username, "password": "secret123" } }))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status().as_u16(), 200);
    let sc = res
        .headers()
        .get(reqwest::header::SET_COOKIE)
        .expect("set-cookie")
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_string();
    (cl, sc)
}

#[tokio::test]
async fn ws_owned_sink_isolates_db_liveness_between_non_admin_users() {
    let host = start().await;
    let _admin_cookie = bootstrap_cookie(&host).await;
    let (alice_http, alice_cookie) = register_and_cookie(&host, "alice").await;
    let (_bob_http, bob_cookie) = register_and_cookie(&host, "bob").await;

    let mut alice_req = format!("ws://{host}/ws").into_client_request().unwrap();
    alice_req.headers_mut().insert(COOKIE, alice_cookie.parse().unwrap());
    let (mut alice_ws, _) = tokio_tungstenite::connect_async(alice_req).await.expect("alice ws");

    let mut bob_req = format!("ws://{host}/ws").into_client_request().unwrap();
    bob_req.headers_mut().insert(COOKIE, bob_cookie.parse().unwrap());
    let (mut bob_ws, _) = tokio_tungstenite::connect_async(bob_req).await.expect("bob ws");

    // Both Alice and Bob subscribe to the SAME fixed `db://connection-liveness` topic.
    for (ws, sub_id) in [(&mut alice_ws, "sub-a"), (&mut bob_ws, "sub-b")] {
        ws.send(Message::Text(json!({
            "type": "sub",
            "id": sub_id,
            "topic": "db://connection-liveness"
        }).to_string())).await.unwrap();
        let ack = recv_json(ws).await;
        assert_eq!(ack["ok"], true, "sub must succeed: {ack}");
    }

    // Alice opens a SQLite connection with keepaliveIntervalSecs=1 -> triggers OwnedWsEventSink emit.
    let res = alice_http
        .post(format!("http://{host}/api/invoke"))
        .json(&json!({
            "cmd": "db_connect",
            "args": {
                "args": {
                    "dbType": "sqlite",
                    "host": ":memory:",
                    "port": 0,
                    "user": "",
                    "ssl": false,
                    "keepaliveIntervalSecs": 1
                },
                "name": "alice-liveness-db"
            }
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status().as_u16(), 200);
    let conn_body: Value = res.json().await.unwrap();
    let alice_conn = conn_body["connId"].as_str().unwrap().to_string();

    // Alice MUST receive her own `db://connection-liveness` event within 4 seconds.
    let alice_ev = tokio::time::timeout(std::time::Duration::from_secs(4), recv_json(&mut alice_ws))
        .await
        .expect("alice must receive db://connection-liveness within 4s");
    assert_eq!(alice_ev["type"], "event", "{alice_ev}");
    assert_eq!(alice_ev["topic"], "db://connection-liveness", "{alice_ev}");
    assert_eq!(alice_ev["payload"]["connId"], alice_conn, "{alice_ev}");
    assert_eq!(alice_ev["payload"]["status"], "healthy", "{alice_ev}");

    // Bob MUST NOT receive any `db://connection-liveness` event for Alice's connection!
    let bob_recv = tokio::time::timeout(std::time::Duration::from_millis(1400), bob_ws.next()).await;
    assert!(
        bob_recv.is_err(),
        "bob MUST NOT receive alice's db://connection-liveness event, got: {bob_recv:?}"
    );

    // Sanity check Bob's WS is still alive (ping -> pong).
    bob_ws.send(Message::Text(json!({ "type": "ping" }).to_string())).await.unwrap();
    assert_eq!(recv_json(&mut bob_ws).await["type"], "pong");
}

#[tokio::test]
async fn ws_owned_sink_isolates_sql_file_changed_events_between_non_admin_users() {
    let host = start().await;
    let _admin_cookie = bootstrap_cookie(&host).await;
    let (alice_http, alice_cookie) = register_and_cookie(&host, "alice_sql").await;
    let (_bob_http, bob_cookie) = register_and_cookie(&host, "bob_sql").await;

    let mut alice_req = format!("ws://{host}/ws").into_client_request().unwrap();
    alice_req.headers_mut().insert(COOKIE, alice_cookie.parse().unwrap());
    let (mut alice_ws, _) = tokio_tungstenite::connect_async(alice_req).await.expect("alice ws");

    let mut bob_req = format!("ws://{host}/ws").into_client_request().unwrap();
    bob_req.headers_mut().insert(COOKIE, bob_cookie.parse().unwrap());
    let (mut bob_ws, _) = tokio_tungstenite::connect_async(bob_req).await.expect("bob ws");

    // Both subscribe to the SAME fixed `db://sql-file-changed` topic.
    for (ws, sub_id) in [(&mut alice_ws, "sub-a"), (&mut bob_ws, "sub-b")] {
        ws.send(Message::Text(json!({
            "type": "sub",
            "id": sub_id,
            "topic": "db://sql-file-changed"
        }).to_string())).await.unwrap();
        let ack = recv_json(ws).await;
        assert_eq!(ack["ok"], true, "sub must succeed: {ack}");
    }

    // Alice starts watching her locked sandboxed sql_library (no custom dir allowed).
    let watch_res = alice_http
        .post(format!("http://{host}/api/invoke"))
        .json(&json!({ "cmd": "db_sql_lib_watch_dir", "args": {} }))
        .send()
        .await
        .unwrap();
    assert_eq!(watch_res.status().as_u16(), 200);

    // Alice saves a file -> emits db://sql-file-changed through OwnedWsEventSink.
    let save_res = alice_http
        .post(format!("http://{host}/api/invoke"))
        .json(&json!({
            "cmd": "db_sql_lib_save_file",
            "args": { "path": "audit/q1.sql", "content": "SELECT 1;" }
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(save_res.status().as_u16(), 200);

    let alice_ev = tokio::time::timeout(std::time::Duration::from_secs(3), recv_json(&mut alice_ws))
        .await
        .expect("alice must receive her own db://sql-file-changed event");
    assert_eq!(alice_ev["type"], "event", "{alice_ev}");
    assert_eq!(alice_ev["topic"], "db://sql-file-changed", "{alice_ev}");
    assert_eq!(alice_ev["payload"]["path"], "audit/q1.sql", "{alice_ev}");

    // Bob MUST NOT receive Alice's db://sql-file-changed event!
    let bob_recv = tokio::time::timeout(std::time::Duration::from_millis(600), bob_ws.next()).await;
    assert!(
        bob_recv.is_err(),
        "bob MUST NOT receive alice's db://sql-file-changed event, got: {bob_recv:?}"
    );

    // Stop watcher cleanly.
    let stop_res = alice_http
        .post(format!("http://{host}/api/invoke"))
        .json(&json!({ "cmd": "db_sql_lib_watch_dir", "args": { "stop": true } }))
        .send()
        .await
        .unwrap();
    assert_eq!(stop_res.status().as_u16(), 200);
}

// ── WU-13: OwnedWsEventSink isolates db://task-progress across users ─────────

#[tokio::test]
async fn ws_task_progress_isolated_by_owner_via_owned_ws_event_sink() {
    let host = start().await;
    let _admin_cookie = bootstrap_cookie(&host).await;
    let (alice_http, alice_cookie) = register_and_cookie(&host, "alice-jobs").await;
    let (_bob_http, bob_cookie) = register_and_cookie(&host, "bob-jobs").await;

    let mut alice_req = format!("ws://{host}/ws").into_client_request().unwrap();
    alice_req.headers_mut().insert(COOKIE, alice_cookie.parse().unwrap());
    let (mut alice_ws, _) = tokio_tungstenite::connect_async(alice_req).await.expect("alice ws");

    let mut bob_req = format!("ws://{host}/ws").into_client_request().unwrap();
    bob_req.headers_mut().insert(COOKIE, bob_cookie.parse().unwrap());
    let (mut bob_ws, _) = tokio_tungstenite::connect_async(bob_req).await.expect("bob ws");

    // Both subscribe to the SAME fixed `db://task-progress` topic.
    for (ws, sub_id) in [(&mut alice_ws, "sub-jobs-a"), (&mut bob_ws, "sub-jobs-b")] {
        ws.send(Message::Text(json!({
            "type": "sub",
            "id": sub_id,
            "topic": "db://task-progress"
        }).to_string())).await.unwrap();
        let ack = recv_json(ws).await;
        assert_eq!(ack["ok"], true, "sub must succeed: {ack}");
    }

    // Alice connects SQLite :memory:, seeds rows, and runs db_start_export.
    let conn_body: Value = alice_http
        .post(format!("http://{host}/api/invoke"))
        .json(&json!({
            "cmd": "db_connect",
            "args": { "args": { "dbType": "sqlite", "host": ":memory:", "port": 0, "user": "", "ssl": false } }
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let conn_id = conn_body["connId"].as_str().unwrap().to_string();

    let _ = alice_http
        .post(format!("http://{host}/api/invoke"))
        .json(&json!({
            "cmd": "db_query",
            "args": { "connId": conn_id, "sql": "CREATE TABLE t (id INTEGER PRIMARY KEY, name TEXT); INSERT INTO t VALUES (1, 'a'), (2, 'b')" }
        }))
        .send()
        .await
        .unwrap();

    let exp_res = alice_http
        .post(format!("http://{host}/api/invoke"))
        .json(&json!({
            "cmd": "db_start_export",
            "args": {
                "req": {
                    "connId": conn_id,
                    "database": "main",
                    "schema": "main",
                    "selectedTables": ["t"],
                    "format": "csv"
                },
                "operationId": "op-ws-alice-1"
            }
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(exp_res.status().as_u16(), 200);

    // Alice receives db://task-progress frames culminating in status="done".
    let mut saw_running = false;
    let mut saw_done = false;
    for _ in 0..20 {
        let ev = tokio::time::timeout(std::time::Duration::from_secs(3), recv_json(&mut alice_ws))
            .await
            .expect("alice must receive db://task-progress events");
        assert_eq!(ev["type"], "event");
        assert_eq!(ev["topic"], "db://task-progress");
        assert_eq!(ev["payload"]["operationId"], "op-ws-alice-1");
        assert_eq!(ev["payload"]["kind"], "export");
        match ev["payload"]["status"].as_str() {
            Some("running") => saw_running = true,
            Some("done") => {
                saw_done = true;
                assert!(ev["payload"]["downloadToken"].is_string());
                break;
            }
            _ => {}
        }
    }
    assert!(saw_running, "alice must observe running task-progress event");
    assert!(saw_done, "alice must observe terminal done task-progress event");

    // Bob MUST NOT receive ANY db://task-progress frame from Alice's export!
    let bob_recv = tokio::time::timeout(std::time::Duration::from_millis(600), bob_ws.next()).await;
    assert!(
        bob_recv.is_err(),
        "bob MUST NOT receive alice's db://task-progress event, got: {bob_recv:?}"
    );
}
