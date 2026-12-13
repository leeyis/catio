//! Multi-user data isolation (web head). Proves: the per-user `user_store` isolates a normal
//! user's items, an admin sees + can target ALL users' items, and the live-resource ownership gate
//! stops one user from using another's `connId` (the reported bug + its server-side enforcement).

use std::net::SocketAddr;

use catio_lib::server::{build_router, AppState};
use serde_json::{json, Value};

async fn start() -> String {
    let tmp = tempfile::tempdir().unwrap();
    let state = AppState::new(tmp.path().to_path_buf(), tmp.path().join("data")).unwrap();
    std::mem::forget(tmp);
    let addr: SocketAddr = ([127, 0, 0, 1], 0).into();
    let listener = tokio::net::TcpListener::bind(addr).await.unwrap();
    let bound = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, build_router(state)).await.unwrap(); });
    format!("http://{bound}")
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

/// admin + a normal user `bob`, each with their own client (cookie jar).
async fn admin_and_bob(base: &str) -> (reqwest::Client, reqwest::Client) {
    let admin = jar();
    invoke(&admin, base, "auth_bootstrap", json!({ "username": "admin", "password": "secret123" })).await;
    let bob = jar();
    invoke(&bob, base, "auth_register", json!({ "username": "bob", "password": "secret123" })).await;
    (admin, bob)
}

#[tokio::test]
async fn store_is_per_user_and_admin_sees_all() {
    let base = start().await;
    let (admin, bob) = admin_and_bob(&base).await;

    invoke(&admin, &base, "store_set", json!({ "store": "connections", "itemId": "c1", "payload": { "id": "c1", "name": "admin-host" } })).await;
    invoke(&bob, &base, "store_set", json!({ "store": "connections", "itemId": "c2", "payload": { "id": "c2", "name": "bob-host" } })).await;

    // bob sees ONLY his own.
    let (_, body) = invoke(&bob, &base, "store_list", json!({ "store": "connections" })).await;
    let arr = body.as_array().unwrap();
    assert_eq!(arr.len(), 1, "bob should see only his own: {body}");
    assert_eq!(arr[0]["id"], "c2");

    // admin sees BOTH, each tagged with its owner.
    let (_, body) = invoke(&admin, &base, "store_list", json!({ "store": "connections" })).await;
    let arr = body.as_array().unwrap();
    assert_eq!(arr.len(), 2, "admin should see all: {body}");
    assert!(arr.iter().any(|v| v["id"] == "c1" && v["__ownerName"] == "admin"));
    assert!(arr.iter().any(|v| v["id"] == "c2" && v["__ownerName"] == "bob"));
}

#[tokio::test]
async fn a_user_cannot_delete_or_overwrite_anothers_item() {
    let base = start().await;
    let (admin, bob) = admin_and_bob(&base).await;
    invoke(&admin, &base, "store_set", json!({ "store": "connections", "itemId": "c1", "payload": { "id": "c1", "name": "admin-host" } })).await;

    // bob deleting "c1" only touches bob's namespace (a no-op) — admin's survives.
    invoke(&bob, &base, "store_delete", json!({ "store": "connections", "itemId": "c1" })).await;
    let (_, body) = invoke(&admin, &base, "store_list", json!({ "store": "connections" })).await;
    assert!(body.as_array().unwrap().iter().any(|v| v["id"] == "c1"), "admin's item must survive bob's delete: {body}");

    // bob "overwriting" c1 creates HIS OWN c1, not touching admin's payload.
    invoke(&bob, &base, "store_set", json!({ "store": "connections", "itemId": "c1", "payload": { "id": "c1", "name": "bob-hijack" } })).await;
    let (_, body) = invoke(&admin, &base, "store_list", json!({ "store": "connections" })).await;
    let admins = body.as_array().unwrap().iter().find(|v| v["id"] == "c1" && v["__ownerName"] == "admin").cloned().unwrap();
    assert_eq!(admins["name"], "admin-host", "admin's payload must be untouched");
}

#[tokio::test]
async fn live_connection_ownership_gate_blocks_cross_user_use() {
    let base = start().await;
    let (admin, bob) = admin_and_bob(&base).await;

    // admin opens a SQLite :memory connection → conn id owned by admin.
    let (st, body) = invoke(&admin, &base, "db_connect",
        json!({ "args": { "dbType": "sqlite", "host": ":memory:", "port": 0, "user": "", "ssl": false } })).await;
    assert_eq!(st, 200, "{body}");
    let conn_id = body["connId"].as_str().unwrap().to_string();

    // bob (knowing/guessing the id) tries to query it → ownership gate → "connection not found".
    let (st, body) = invoke(&bob, &base, "db_query", json!({ "connId": conn_id, "sql": "SELECT 1" })).await;
    assert_eq!(st, 400);
    assert!(body["error"].as_str().unwrap_or("").contains("not found"), "bob must be denied: {body}");

    // admin can use its own connection.
    let (st, _) = invoke(&admin, &base, "db_query", json!({ "connId": conn_id, "sql": "SELECT 1+1 AS r" })).await;
    assert_eq!(st, 200);

    // and an admin may use ANY connection (management) — already covered: admin owns it. A second
    // admin would also pass via the is_admin bypass.
}

/// Two non-admin users (`alice` and `bob`), each with their own cookie jar, bootstrapped by an admin.
async fn alice_and_bob(base: &str) -> (reqwest::Client, reqwest::Client) {
    let admin = jar();
    invoke(&admin, base, "auth_bootstrap", json!({ "username": "admin", "password": "secret123" })).await;
    let alice = jar();
    invoke(&alice, base, "auth_register", json!({ "username": "alice", "password": "secret123" })).await;
    let bob = jar();
    invoke(&bob, base, "auth_register", json!({ "username": "bob", "password": "secret123" })).await;
    (alice, bob)
}

#[tokio::test]
async fn web_transport_rejects_proxy_command_and_key_path() {
    let base = start().await;
    let (alice, _bob) = alice_and_bob(&base).await;

    // 1. ProxyCommand rejected on db_connect / db_test_connection / db_test_transport
    let proxy_cmd_transport = json!({
        "mode": "sshTunnel",
        "host": "127.0.0.1",
        "port": 22,
        "user": "ops",
        "auth": { "method": "password" },
        "proxyCommand": "nc %h %p"
    });
    for cmd in ["db_connect", "db_test_connection"] {
        let (st, body) = invoke(&alice, &base, cmd, json!({
            "args": {
                "dbType": "postgres",
                "host": "10.0.0.5",
                "port": 5432,
                "user": "pg",
                "transport": proxy_cmd_transport,
            }
        })).await;
        assert_eq!(st, 400, "{cmd} must reject proxyCommand in web mode: {body}");
        assert_eq!(body["kind"], "Unsupported", "{body}");
    }
    let (st, body) = invoke(&alice, &base, "db_test_transport", json!({
        "transport": proxy_cmd_transport,
        "targetHost": "10.0.0.5",
        "targetPort": 5432,
    })).await;
    assert_eq!(st, 400, "db_test_transport must reject proxyCommand: {body}");
    assert_eq!(body["kind"], "Unsupported", "{body}");

    // 2. Server filesystem keyPath rejected on primary and jump SSH auth
    let key_path_transport = json!({
        "mode": "sshTunnel",
        "host": "127.0.0.1",
        "port": 22,
        "user": "ops",
        "auth": { "method": "keyFile", "path": "/etc/passwd" }
    });
    let (st, body) = invoke(&alice, &base, "db_test_transport", json!({
        "transport": key_path_transport,
        "targetHost": "10.0.0.5",
        "targetPort": 5432,
    })).await;
    assert_eq!(st, 400, "web mode must reject keyFile path: {body}");
    assert_eq!(body["kind"], "Unsupported", "{body}");

    let jump_key_transport = json!({
        "mode": "sshTunnel",
        "host": "127.0.0.1",
        "port": 22,
        "user": "ops",
        "auth": { "method": "password" },
        "jump": {
            "host": "127.0.0.1",
            "port": 22,
            "user": "jump",
            "auth": { "method": "keyFile", "path": "/root/.ssh/id_rsa" }
        }
    });
    let (st, body) = invoke(&alice, &base, "db_test_transport", json!({
        "transport": jump_key_transport,
        "targetHost": "10.0.0.5",
        "targetPort": 5432,
    })).await;
    assert_eq!(st, 400, "web mode must reject jump keyFile path: {body}");
    assert_eq!(body["kind"], "Unsupported", "{body}");
}

#[tokio::test]
async fn bob_cannot_reference_alices_ssh_host_id() {
    let base = start().await;
    let (alice, bob) = alice_and_bob(&base).await;

    // Alice saves her own SSH bastion host in store="connections"
    let (st, _) = invoke(&alice, &base, "store_set", json!({
        "store": "connections",
        "itemId": "alice-bastion",
        "payload": { "id": "alice-bastion", "name": "alice-bastion", "host": "10.0.0.9", "port": 22, "user": "alice" }
    })).await;
    assert_eq!(st, 200);

    // Bob tries to reference Alice's sshHostId in db_connect and db_test_transport → denied!
    let bad_transport = json!({
        "mode": "sshTunnel",
        "sshHostId": "alice-bastion",
        "host": "10.0.0.9",
        "port": 22,
        "user": "alice",
        "auth": { "method": "password" },
        "secret": "pw"
    });
    let (st, body) = invoke(&bob, &base, "db_test_transport", json!({
        "transport": bad_transport,
        "targetHost": "10.0.0.5",
        "targetPort": 5432,
    })).await;
    assert_eq!(st, 400, "bob must not reference alice's sshHostId: {body}");
    assert_eq!(body["kind"], "NotFound", "{body}");

    let (st, body) = invoke(&bob, &base, "db_connect", json!({
        "args": {
            "dbType": "postgres",
            "host": "10.0.0.5",
            "port": 5432,
            "user": "pg",
            "transport": bad_transport,
        }
    })).await;
    assert_eq!(st, 400, "bob db_connect must not reference alice's sshHostId: {body}");
    assert_eq!(body["kind"], "NotFound", "{body}");
}

#[tokio::test]
async fn bob_cannot_unlock_lock_or_inspect_alices_read_only_connection() {
    let base = start().await;
    let (alice, bob) = alice_and_bob(&base).await;

    let (st, body) = invoke(&alice, &base, "db_connect", json!({
        "args": {
            "dbType": "sqlite",
            "host": ":memory:",
            "port": 0,
            "user": "",
            "ssl": false,
            "readOnly": true,
            "isProduction": true
        },
        "name": "alice-prod"
    })).await;
    assert_eq!(st, 200, "{body}");
    let alice_conn = body["connId"].as_str().unwrap().to_string();

    // Bob MUST NOT unlock, lock, query state, or inspect parameters of Alice's connection.
    for (cmd, args) in [
        ("db_unlock_writes", json!({ "connId": alice_conn, "durationSecs": 60, "reason": "hijack" })),
        ("db_lock_writes", json!({ "connId": alice_conn })),
        ("db_write_unlock_state", json!({ "connId": alice_conn })),
        ("db_connection_parameters", json!({ "connId": alice_conn })),
    ] {
        let (st, res) = invoke(&bob, &base, cmd, args).await;
        assert_eq!(st, 400, "bob must be denied `{cmd}` on alice's conn: {res}");
    }

    // Alice's connection remains locked and untouched.
    let (st, state) = invoke(&alice, &base, "db_write_unlock_state", json!({ "connId": alice_conn })).await;
    assert_eq!(st, 200, "{state}");
    assert_eq!(state["readOnly"], true);
    assert_eq!(state["unlocked"], false);
}

#[tokio::test]
async fn web_mode_blocks_host_file_db_catio_db_cert_paths_custom_jdbc_and_duckdb_external_access() {
    let base = start().await;
    let (alice, _bob) = alice_and_bob(&base).await;

    // 1. Opening `catio.db` or arbitrary host paths via sqlite / duckdb MUST be rejected in Web mode.
    for (db_type, bad_path) in [
        ("sqlite", "catio.db"),
        ("sqlite", "/etc/passwd"),
        ("sqlite", "../catio.db"),
        ("sqlite", "data/catio.db"),
        ("duckdb", "catio.db"),
        ("duckdb", "/etc/passwd"),
        ("duckdb", "../../etc/hosts"),
    ] {
        let (st, body) = invoke(&alice, &base, "db_connect", json!({
            "args": { "dbType": db_type, "host": bad_path, "port": 0, "user": "", "ssl": false }
        })).await;
        assert_eq!(st, 400, "web mode must reject {db_type} host path `{bad_path}`: {body}");
        assert_eq!(body["kind"], "Unsupported", "{body}");
    }

    // 2. Host certificate paths (`caCertPath`, `clientCertPath`, `clientKeyPath`) MUST be rejected in Web mode.
    for (field, val) in [
        ("caCertPath", "/etc/ssl/certs/ca.pem"),
        ("clientCertPath", "/etc/ssl/client.crt"),
        ("clientKeyPath", "/etc/ssl/client.key"),
    ] {
        let mut args = json!({
            "dbType": "postgres", "host": "127.0.0.1", "port": 5432, "user": "pg", "ssl": true
        });
        args.as_object_mut().unwrap().insert(field.into(), json!(val));
        for cmd in ["db_connect", "db_test_connection", "db_test_connection_info"] {
            let (st, body) = invoke(&alice, &base, cmd, json!({ "args": args })).await;
            assert_eq!(st, 400, "{cmd} must reject `{field}` in web mode: {body}");
            assert_eq!(body["kind"], "Unsupported", "{body}");
        }
    }

    // 3. `customJdbcUrl` & `customJdbcJars` MUST be rejected in Web mode.
    for extra in [
        json!({ "customJdbcUrl": "jdbc:h2:mem:evil" }),
        json!({ "customJdbcJars": ["/tmp/evil.jar"] }),
    ] {
        let mut args = json!({
            "dbType": "jdbc", "host": "127.0.0.1", "port": 0, "user": "sa", "ssl": false
        });
        for (k, v) in extra.as_object().unwrap() {
            args.as_object_mut().unwrap().insert(k.clone(), v.clone());
        }
        let (st, body) = invoke(&alice, &base, "db_connect", json!({ "args": args })).await;
        assert_eq!(st, 400, "web mode must reject custom JDBC: {body}");
        assert_eq!(body["kind"], "Unsupported", "{body}");
    }

    // 4. DuckDB `:memory:` succeeds in Web mode with `enable_external_access = false`.
    let (st, duck_body) = invoke(&alice, &base, "db_connect", json!({
        "args": { "dbType": "duckdb", "host": ":memory:", "port": 0, "user": "", "ssl": false },
        "name": "web-duck"
    })).await;
    assert_eq!(st, 200, "duckdb :memory: must succeed in web mode: {duck_body}");
    let duck_conn = duck_body["connId"].as_str().unwrap().to_string();

    // Verify `enable_external_access` setting is false AND reading host file fails!
    let (st, setting) = invoke(&alice, &base, "db_query", json!({
        "connId": duck_conn,
        "sql": "SELECT current_setting('enable_external_access') AS ext"
    })).await;
    assert_eq!(st, 200, "{setting}");
    let ext_val = setting["rows"][0][0].to_string();
    assert!(
        ext_val.contains("false"),
        "web DuckDB must set enable_external_access = false, got: {setting}"
    );

    let (st, read_err) = invoke(&alice, &base, "db_query", json!({
        "connId": duck_conn,
        "sql": "SELECT * FROM read_text('/etc/hosts')"
    })).await;
    assert_eq!(st, 400, "web DuckDB must block host file reads: {read_err}");
}

#[tokio::test]
async fn bob_cannot_access_alices_large_value_handle_or_download_token_and_web_rejects_path() {
    use ring::digest::{digest, SHA256};

    let base = start().await;
    let (alice, bob) = alice_and_bob(&base).await;

    // 1. Alice connects to SQLite :memory: and inserts a 128 KiB deterministic BLOB (> 64 KiB threshold).
    let (st, alice_conn_body) = invoke(&alice, &base, "db_connect", json!({
        "args": { "dbType": "sqlite", "host": ":memory:", "port": 0, "user": "", "ssl": false }
    })).await;
    assert_eq!(st, 200, "{alice_conn_body}");
    let alice_conn = alice_conn_body["connId"].as_str().unwrap().to_string();

    let payload: Vec<u8> = (0..(128 * 1024)).map(|i| ((i * 53 + 11) & 0xff) as u8).collect();
    let expected_sha = digest(&SHA256, &payload);
    let mut hex_literal = String::with_capacity(payload.len() * 2);
    for b in &payload {
        use std::fmt::Write;
        let _ = write!(&mut hex_literal, "{b:02x}");
    }

    let (st, _) = invoke(&alice, &base, "db_query", json!({
        "connId": alice_conn,
        "sql": "CREATE TABLE lv_blobs (id INTEGER PRIMARY KEY, data BLOB)"
    })).await;
    assert_eq!(st, 200);

    let (st, _) = invoke(&alice, &base, "db_query", json!({
        "connId": alice_conn,
        "sql": format!("INSERT INTO lv_blobs (id, data) VALUES (1, X'{hex_literal}')")
    })).await;
    assert_eq!(st, 200);

    // 2. Alice queries via UI exit `db_query` -> externalized handleId + truncated preview.
    let (st, query_res) = invoke(&alice, &base, "db_query", json!({
        "connId": alice_conn,
        "sql": "SELECT id, data FROM lv_blobs WHERE id = 1"
    })).await;
    assert_eq!(st, 200, "{query_res}");
    let large_values = query_res["largeValues"].as_array().expect("largeValues array");
    assert_eq!(large_values.len(), 1, "{query_res}");
    let handle_id = large_values[0]["handleId"].as_str().unwrap().to_string();
    assert_eq!(large_values[0]["byteLength"].as_u64(), Some(128 * 1024));
    assert_eq!(large_values[0]["isBinary"].as_bool(), Some(true));

    // 3. Web mode MUST reject passing a local filesystem `path` to `db_download_large_value`.
    let (st, path_err) = invoke(&alice, &base, "db_download_large_value", json!({
        "connId": alice_conn,
        "handleId": handle_id,
        "path": "/tmp/should-be-blocked.bin"
    })).await;
    assert_eq!(st, 400, "web mode must reject local path: {path_err}");
    assert_eq!(path_err["kind"], "Unsupported", "{path_err}");

    // 4. Alice requests a Web downloadToken (no path).
    let (st, dl_res) = invoke(&alice, &base, "db_download_large_value", json!({
        "connId": alice_conn,
        "handleId": handle_id
    })).await;
    assert_eq!(st, 200, "{dl_res}");
    let token = dl_res["downloadToken"].as_str().expect("downloadToken").to_string();
    assert!(token.len() >= 32);

    // 5. Bob opens his own connection and tries using Alice's handleId with BOTH Alice's connId and Bob's own connId.
    let (st, bob_conn_body) = invoke(&bob, &base, "db_connect", json!({
        "args": { "dbType": "sqlite", "host": ":memory:", "port": 0, "user": "", "ssl": false }
    })).await;
    assert_eq!(st, 200, "{bob_conn_body}");
    let bob_conn = bob_conn_body["connId"].as_str().unwrap().to_string();

    for target_conn in [&alice_conn, &bob_conn] {
        let (st, body) = invoke(&bob, &base, "db_read_large_value_chunk", json!({
            "connId": target_conn,
            "handleId": handle_id,
            "offset": 0,
            "length": 65536
        })).await;
        assert!(st == 403 || st == 404, "bob chunk read via {target_conn} must be 403/404, got {st}: {body}");

        let (st, body) = invoke(&bob, &base, "db_download_large_value", json!({
            "connId": target_conn,
            "handleId": handle_id
        })).await;
        assert!(st == 403 || st == 404, "bob download via {target_conn} must be 403/404, got {st}: {body}");

        let (st, body) = invoke(&bob, &base, "db_release_large_value", json!({
            "connId": target_conn,
            "handleId": handle_id
        })).await;
        assert!(st == 403 || st == 404, "bob release via {target_conn} must be 403/404, got {st}: {body}");
    }

    // 6. Bob tries GET /api/db/large-value/:token -> MUST return 403/404 and NOT consume Alice's token!
    let bob_dl = bob.get(format!("{base}/api/db/large-value/{token}")).send().await.unwrap();
    let bob_st = bob_dl.status().as_u16();
    assert!(bob_st == 403 || bob_st == 404, "bob GET large-value token must be 403/404, got {bob_st}");

    // 7. Unauthenticated client tries GET /api/db/large-value/:token -> 401.
    let anon = jar();
    let anon_dl = anon.get(format!("{base}/api/db/large-value/{token}")).send().await.unwrap();
    assert_eq!(anon_dl.status().as_u16(), 401);

    // 8. Alice's own GET /api/db/large-value/:token succeeds and streams exact bytes matching SHA-256!
    let alice_dl = alice.get(format!("{base}/api/db/large-value/{token}")).send().await.unwrap();
    assert_eq!(alice_dl.status().as_u16(), 200);
    let downloaded = alice_dl.bytes().await.unwrap();
    assert_eq!(downloaded.len(), payload.len());
    assert_eq!(digest(&SHA256, &downloaded).as_ref(), expected_sha.as_ref());

    // 9. One-time token cannot be replayed after consumption -> 404.
    let replay = alice.get(format!("{base}/api/db/large-value/{token}")).send().await.unwrap();
    assert_eq!(replay.status().as_u16(), 404);

    // 10. Alice can explicitly release her handle; subsequent read fails with 404.
    let (st, _) = invoke(&alice, &base, "db_release_large_value", json!({
        "connId": alice_conn,
        "handleId": handle_id
    })).await;
    assert_eq!(st, 200);
    let (st, _) = invoke(&alice, &base, "db_read_large_value_chunk", json!({
        "connId": alice_conn,
        "handleId": handle_id,
        "offset": 0,
        "length": 1024
    })).await;
    assert!(st == 403 || st == 404, "released handle must return 404, got {st}");
}

#[tokio::test]
async fn user_delete_immediately_invalidates_large_value_handles_and_tokens() {
    let base = start().await;
    let (admin, bob) = admin_and_bob(&base).await;

    let (st, bob_conn_body) = invoke(&bob, &base, "db_connect", json!({
        "args": { "dbType": "sqlite", "host": ":memory:", "port": 0, "user": "", "ssl": false }
    })).await;
    assert_eq!(st, 200, "{bob_conn_body}");
    let bob_conn = bob_conn_body["connId"].as_str().unwrap().to_string();

    let (st, qres) = invoke(&bob, &base, "db_query", json!({
        "connId": bob_conn,
        "sql": "SELECT zeroblob(80000) AS big_blob"
    })).await;
    assert_eq!(st, 200, "{qres}");
    let handle_id = qres["largeValues"][0]["handleId"].as_str().unwrap().to_string();
    let (st, dl_res) = invoke(&bob, &base, "db_download_large_value", json!({
        "connId": bob_conn,
        "handleId": handle_id
    })).await;
    assert_eq!(st, 200, "{dl_res}");
    let token = dl_res["downloadToken"].as_str().unwrap().to_string();

    // Find bob's user id and delete bob as admin.
    let (st, users) = invoke(&admin, &base, "user_list", json!({})).await;
    assert_eq!(st, 200, "{users}");
    let bob_id = users
        .as_array()
        .unwrap()
        .iter()
        .find(|u| u["username"] == "bob")
        .unwrap()["id"]
        .as_i64()
        .unwrap();
    let (st, del_res) = invoke(&admin, &base, "user_delete", json!({ "id": bob_id })).await;
    assert_eq!(st, 200, "{del_res}");

    // Bob's session & token are both invalidated immediately (401 for deleted session, 404 for purged token if tried by admin).
    let bob_resp = bob.get(format!("{base}/api/db/large-value/{token}")).send().await.unwrap();
    assert_eq!(bob_resp.status().as_u16(), 401);
    let admin_resp = admin.get(format!("{base}/api/db/large-value/{token}")).send().await.unwrap();
    assert_eq!(admin_resp.status().as_u16(), 404, "user_delete must immediately purge download tokens");
}

#[tokio::test]
async fn web_sql_library_is_isolated_per_user_and_rejects_arbitrary_host_paths() {
    let base = start().await;
    let (alice, bob) = alice_and_bob(&base).await;

    // 1. Alice saves a SQL file in her sandboxed library.
    let (st, saved) = invoke(&alice, &base, "db_sql_lib_save_file", json!({
        "path": "daily/alice_secret.sql",
        "content": "SELECT 'ALICE_ONLY_TOKEN';",
        "connectionName": "alice-pg",
        "schema": "public"
    })).await;
    assert_eq!(st, 200, "alice save_file failed: {saved}");
    assert_eq!(saved["path"], "daily/alice_secret.sql");

    // 2. Bob lists and searches his own library -> MUST NOT see Alice's file or content.
    let (st, bob_list) = invoke(&bob, &base, "db_sql_lib_list", json!({})).await;
    assert_eq!(st, 200, "{bob_list}");
    assert_eq!(bob_list["files"].as_array().unwrap().len(), 0, "bob must not see alice's sql files: {bob_list}");

    let (st, bob_hits) = invoke(&bob, &base, "db_sql_lib_search_content", json!({
        "keyword": "ALICE_ONLY_TOKEN"
    })).await;
    assert_eq!(st, 200, "{bob_hits}");
    assert_eq!(bob_hits.as_array().unwrap().len(), 0, "bob must not search alice's sql files: {bob_hits}");

    // 3. Web mode MUST reject arbitrary host paths on watch_dir, list, save_file, delete_file, and traversal paths.
    for (cmd, payload) in [
        ("db_sql_lib_watch_dir", json!({ "dir": "/etc" })),
        ("db_sql_lib_list", json!({ "dir": "/tmp" })),
        ("db_sql_lib_save_file", json!({ "dir": "/tmp", "path": "a.sql", "content": "SELECT 1" })),
        ("db_sql_lib_save_file", json!({ "path": "../escape.sql", "content": "SELECT 1" })),
        ("db_sql_lib_save_folder", json!({ "path": "../../escape" })),
    ] {
        let (st, body) = invoke(&alice, &base, cmd, payload).await;
        assert_ne!(st, 200, "{cmd} must reject host/traversal path, got 200: {body}");
    }

    // 4. db_search_data / db_search_structure enforce connId ownership between Alice and Bob.
    let (st, alice_conn_body) = invoke(&alice, &base, "db_connect", json!({
        "args": { "dbType": "sqlite", "host": ":memory:", "port": 0, "user": "", "ssl": false }
    })).await;
    assert_eq!(st, 200, "{alice_conn_body}");
    let alice_conn = alice_conn_body["connId"].as_str().unwrap().to_string();

    let (st, body) = invoke(&bob, &base, "db_search_data", json!({
        "connId": alice_conn,
        "schema": "main",
        "keyword": "test"
    })).await;
    assert_ne!(st, 200, "bob must not run db_search_data on alice's conn: {body}");

    let (st, body) = invoke(&bob, &base, "db_search_structure", json!({
        "connId": alice_conn,
        "schema": "main",
        "keyword": "test"
    })).await;
    assert_ne!(st, 200, "bob must not run db_search_structure on alice's conn: {body}");
}

#[tokio::test]
async fn web_attach_database_blocks_host_paths_and_enforces_ownership() {
    let base = start().await;
    let (alice, bob) = alice_and_bob(&base).await;

    let (st, alice_conn_body) = invoke(&alice, &base, "db_connect", json!({
        "args": { "dbType": "sqlite", "host": ":memory:", "port": 0, "user": "", "ssl": false }
    })).await;
    assert_eq!(st, 200, "{alice_conn_body}");
    let alice_conn = alice_conn_body["connId"].as_str().unwrap().to_string();

    // P0 Web security redline: arbitrary host paths (especially catio.db) MUST be rejected!
    for bad_path in [
        "catio.db",
        "./catio.db",
        "../catio.db",
        "data/catio.db",
        "/etc/passwd",
        "/tmp/evil.sqlite",
        "file:catio.db?mode=ro",
        "",
    ] {
        let (st, body) = invoke(&alice, &base, "db_attach_database", json!({
            "connId": alice_conn,
            "path": bad_path,
            "alias": "pwn"
        })).await;
        assert_eq!(st, 400, "web db_attach_database must reject host path `{bad_path}`: {body}");
        assert_eq!(body["kind"], "Unsupported", "expected Unsupported for `{bad_path}`: {body}");
    }

    // `:memory:` IS allowed in Web mode for the connection owner.
    let (st, ok_body) = invoke(&alice, &base, "db_attach_database", json!({
        "connId": alice_conn,
        "path": ":memory:",
        "alias": "aux_mem"
    })).await;
    assert_eq!(st, 200, "web db_attach_database :memory: must succeed: {ok_body}");

    // Cross-user isolation: Bob MUST NOT call WU-09 metadata or admin commands on Alice's connId.
    for (cmd, payload) in [
        ("db_attach_database", json!({ "connId": alice_conn, "path": ":memory:", "alias": "bob_aux" })),
        ("db_table_ddl", json!({ "connId": alice_conn, "schema": "main", "table": "t", "includeStorage": true })),
        ("db_list_extended_objects", json!({ "connId": alice_conn, "schema": "main" })),
        ("db_object_dependencies", json!({ "connId": alice_conn, "schema": "main", "name": "t" })),
        ("db_table_stats", json!({ "connId": alice_conn, "schema": "main", "table": "t" })),
        ("db_empty_table", json!({ "connId": alice_conn, "table": "t" })),
        ("db_vacuum_table", json!({ "connId": alice_conn, "table": "t" })),
    ] {
        let (st, body) = invoke(&bob, &base, cmd, payload).await;
        assert_eq!(st, 400, "bob must be denied `{cmd}` on alice's conn: {body}");
        assert_eq!(body["kind"], "NotFound", "expected NotFound for bob on `{cmd}`: {body}");
    }
}

#[tokio::test]
async fn wu11_schema_diff_enforces_cross_user_isolation_for_conns_diff_id_and_plan_id() {
    let base = start().await;
    let (alice, bob) = alice_and_bob(&base).await;

    // Alice opens source + target SQLite :memory: connections; Bob opens his own connection.
    let (st, a_src_b) = invoke(&alice, &base, "db_connect", json!({
        "args": { "dbType": "sqlite", "host": ":memory:", "port": 0, "user": "", "ssl": false }
    })).await;
    assert_eq!(st, 200, "{a_src_b}");
    let alice_src = a_src_b["connId"].as_str().unwrap().to_string();

    let (st, a_tgt_b) = invoke(&alice, &base, "db_connect", json!({
        "args": { "dbType": "sqlite", "host": ":memory:", "port": 0, "user": "", "ssl": false }
    })).await;
    assert_eq!(st, 200, "{a_tgt_b}");
    let alice_tgt = a_tgt_b["connId"].as_str().unwrap().to_string();

    let (st, b_conn_b) = invoke(&bob, &base, "db_connect", json!({
        "args": { "dbType": "sqlite", "host": ":memory:", "port": 0, "user": "", "ssl": false }
    })).await;
    assert_eq!(st, 200, "{b_conn_b}");
    let bob_conn = b_conn_b["connId"].as_str().unwrap().to_string();

    let (st, _) = invoke(&alice, &base, "db_query", json!({
        "connId": alice_src,
        "sql": "CREATE TABLE secret_ledger (id INTEGER PRIMARY KEY, amount INTEGER NOT NULL)"
    })).await;
    assert_eq!(st, 200);

    // 1. Bob MUST NOT call db_prepare_schema_diff using Alice's sourceConnId or targetConnId!
    for payload in [
        json!({ "sourceConnId": alice_src, "sourceSchema": "main", "targetConnId": bob_conn, "targetSchema": "main" }),
        json!({ "sourceConnId": bob_conn, "sourceSchema": "main", "targetConnId": alice_tgt, "targetSchema": "main" }),
        json!({ "sourceConnId": alice_src, "sourceSchema": "main", "targetConnId": alice_tgt, "targetSchema": "main" }),
    ] {
        let (st, body) = invoke(&bob, &base, "db_prepare_schema_diff", payload).await;
        assert_eq!(st, 400, "bob must be denied prepare_schema_diff on alice's conn: {body}");
        assert_eq!(body["kind"], "NotFound", "{body}");
    }

    // 2. Alice prepares diff and builds sync plan
    let (st, snap) = invoke(&alice, &base, "db_prepare_schema_diff", json!({
        "sourceConnId": alice_src,
        "sourceSchema": "main",
        "targetConnId": alice_tgt,
        "targetSchema": "main"
    })).await;
    assert_eq!(st, 200, "{snap}");
    let alice_diff_id = snap["diffId"].as_str().unwrap().to_string();

    let (st, plan) = invoke(&alice, &base, "db_build_schema_sync_plan", json!({
        "diffId": alice_diff_id,
        "selectedObjectIds": ["table:secret_ledger"],
        "enableRollback": true
    })).await;
    assert_eq!(st, 200, "{plan}");
    let alice_plan_id = plan["planId"].as_str().unwrap().to_string();
    let alice_fp = plan["targetFingerprint"].as_str().unwrap().to_string();

    // 3. Bob MUST NOT build a plan from Alice's diffId or deploy Alice's planId!
    let (st, bob_plan_err) = invoke(&bob, &base, "db_build_schema_sync_plan", json!({
        "diffId": alice_diff_id,
        "selectedObjectIds": ["table:secret_ledger"],
        "enableRollback": true
    })).await;
    assert_eq!(st, 400, "bob must not access alice's diffId: {bob_plan_err}");
    assert_eq!(bob_plan_err["kind"], "NotFound", "{bob_plan_err}");

    let (st, bob_deploy_err) = invoke(&bob, &base, "db_deploy_schema_sync", json!({
        "diffId": alice_diff_id,
        "planId": alice_plan_id,
        "expectedTargetFingerprint": alice_fp
    })).await;
    assert_eq!(st, 400, "bob must not deploy alice's planId: {bob_deploy_err}");
    assert_eq!(bob_deploy_err["kind"], "NotFound", "{bob_deploy_err}");

    // 4. Alice's target is untouched until Alice deploys herself
    let (st, dep_ok) = invoke(&alice, &base, "db_deploy_schema_sync", json!({
        "diffId": alice_diff_id,
        "planId": alice_plan_id,
        "expectedTargetFingerprint": alice_fp
    })).await;
    assert_eq!(st, 200, "alice must be able to deploy her own plan: {dep_ok}");
    assert_eq!(dep_ok["executedStatements"], 1);
}

// ── WU-13: Nested req.connId, export-download/:token & task_history isolation ─

#[tokio::test]
async fn web_streaming_export_nested_conn_id_task_cancel_and_download_isolation() {
    let base = start().await;
    let (alice, bob) = alice_and_bob(&base).await;

    let (st, conn_body) = invoke(&alice, &base, "db_connect", json!({
        "args": { "dbType": "sqlite", "host": ":memory:", "port": 0, "user": "", "ssl": false }
    })).await;
    assert_eq!(st, 200, "{conn_body}");
    let alice_conn = conn_body["connId"].as_str().unwrap().to_string();

    let (st, _) = invoke(&alice, &base, "db_query", json!({
        "connId": alice_conn,
        "sql": "CREATE TABLE secrets (id INTEGER PRIMARY KEY, val TEXT)"
    })).await;
    assert_eq!(st, 200);
    let (st, _) = invoke(&alice, &base, "db_query", json!({
        "connId": alice_conn,
        "sql": "INSERT INTO secrets (id, val) VALUES (1, 'alice-only')"
    })).await;
    assert_eq!(st, 200);

    // 1. Nested `req.connId` ownership gate: Bob MUST NOT export Alice's connection!
    let (st_bob_exp, bob_exp_body) = invoke(&bob, &base, "db_start_export", json!({
        "req": {
            "connId": alice_conn,
            "database": "main",
            "schema": "main",
            "selectedTables": ["secrets"],
            "format": "csv"
        }
    })).await;
    assert_eq!(st_bob_exp, 400, "bob must not export alice's nested req.connId: {bob_exp_body}");
    assert_eq!(bob_exp_body["kind"], "NotFound");

    // 2. Alice exports successfully -> receives 128-bit CSPRNG downloadToken.
    let (st_ok, exp) = invoke(&alice, &base, "db_start_export", json!({
        "req": {
            "connId": alice_conn,
            "database": "main",
            "schema": "main",
            "selectedTables": ["secrets"],
            "format": "csv",
            "path": "/etc/passwd"
        },
        "operationId": "op-alice-private-1"
    })).await;
    assert_eq!(st_ok, 200, "{exp}");
    let dl_url = exp["downloadUrl"].as_str().unwrap();

    // 3. Unauthenticated GET /api/db/export-download/:token MUST return 401.
    let anon = reqwest::Client::new();
    let anon_res = anon.get(format!("{base}{dl_url}")).send().await.unwrap();
    assert_eq!(anon_res.status().as_u16(), 401);

    // 4. Bob's GET /api/db/export-download/:token MUST return 403 WITHOUT burning Alice's token!
    let bob_dl = bob.get(format!("{base}{dl_url}")).send().await.unwrap();
    assert_eq!(bob_dl.status().as_u16(), 403);

    // 5. Alice can still download her own file -> 200 OK; second download -> 404 (cleaned up).
    let alice_dl = alice.get(format!("{base}{dl_url}")).send().await.unwrap();
    assert_eq!(alice_dl.status().as_u16(), 200);
    assert!(alice_dl.text().await.unwrap().contains("alice-only"));

    let alice_dl2 = alice.get(format!("{base}{dl_url}")).send().await.unwrap();
    assert_eq!(alice_dl2.status().as_u16(), 404);

    // 6. Cross-user `db_task_cancel` on Alice's operationId MUST be rejected with 403.
    let (st_bob_cancel, cancel_body) = invoke(&bob, &base, "db_task_cancel", json!({
        "operationId": "op-alice-private-1"
    })).await;
    assert_eq!(st_bob_cancel, 403, "bob must get 403 cancelling alice's operationId: {cancel_body}");

    // 7. Per-user `db_task_history_list` isolation: Bob sees NONE of Alice's history!
    let (st_ah, alice_hist) = invoke(&alice, &base, "db_task_history_list", json!({})).await;
    assert_eq!(st_ah, 200);
    assert!(serde_json::to_string(&alice_hist).unwrap().contains("op-alice-private-1"));

    let (st_bh, bob_hist) = invoke(&bob, &base, "db_task_history_list", json!({})).await;
    assert_eq!(st_bh, 200);
    assert!(!serde_json::to_string(&bob_hist).unwrap().contains("op-alice-private-1"));
}

// ── WU-12: Nested req.sourceConnId/targetConnId, compareId & operationId isolation ─

#[tokio::test]
async fn web_data_compare_nested_conn_id_compare_id_and_operation_id_isolation() {
    let base = start().await;
    let (alice, bob) = alice_and_bob(&base).await;

    let (st, a_src_body) = invoke(&alice, &base, "db_connect", json!({
        "args": { "dbType": "sqlite", "host": ":memory:", "port": 0, "user": "", "ssl": false }
    })).await;
    assert_eq!(st, 200, "{a_src_body}");
    let alice_src = a_src_body["connId"].as_str().unwrap().to_string();

    let (st, a_tgt_body) = invoke(&alice, &base, "db_connect", json!({
        "args": { "dbType": "sqlite", "host": ":memory:", "port": 0, "user": "", "ssl": false }
    })).await;
    assert_eq!(st, 200, "{a_tgt_body}");
    let alice_tgt = a_tgt_body["connId"].as_str().unwrap().to_string();

    let (st, b_conn_body) = invoke(&bob, &base, "db_connect", json!({
        "args": { "dbType": "sqlite", "host": ":memory:", "port": 0, "user": "", "ssl": false }
    })).await;
    assert_eq!(st, 200, "{b_conn_body}");
    let bob_conn = b_conn_body["connId"].as_str().unwrap().to_string();

    for cid in [&alice_src, &alice_tgt] {
        let (st, _) = invoke(&alice, &base, "db_query", json!({
            "connId": cid,
            "sql": "CREATE TABLE accounts (id INTEGER PRIMARY KEY, balance INTEGER)"
        })).await;
        assert_eq!(st, 200);
    }
    invoke(&alice, &base, "db_query", json!({ "connId": alice_src, "sql": "INSERT INTO accounts VALUES (1, 500)" })).await;
    invoke(&alice, &base, "db_query", json!({ "connId": alice_tgt, "sql": "INSERT INTO accounts VALUES (1, 100)" })).await;
    invoke(&bob, &base, "db_query", json!({ "connId": bob_conn, "sql": "CREATE TABLE accounts (id INTEGER PRIMARY KEY, balance INTEGER)" })).await;

    // 1. Nested req.sourceConnId / req.targetConnId ownership checks: Bob CANNOT cross-compare with Alice's connections!
    for (s, t) in [
        (alice_src.as_str(), bob_conn.as_str()),
        (bob_conn.as_str(), alice_tgt.as_str()),
        (alice_src.as_str(), alice_tgt.as_str()),
    ] {
        let (st_bad, body_bad) = invoke(&bob, &base, "db_data_compare_batch", json!({
            "req": {
                "sourceConnId": s,
                "sourceSchema": "main",
                "targetConnId": t,
                "targetSchema": "main",
                "tables": [{ "sourceTable": "accounts" }]
            }
        })).await;
        assert_eq!(st_bad, 400, "bob must be denied comparing ({s} -> {t}): {body_bad}");
        assert_eq!(body_bad["kind"], "NotFound");
    }

    // 2. Alice runs batch compare with explicit operationId -> gets CSPRNG compareId
    let (st_ok, cmp) = invoke(&alice, &base, "db_data_compare_batch", json!({
        "req": {
            "sourceConnId": alice_src,
            "sourceSchema": "main",
            "targetConnId": alice_tgt,
            "targetSchema": "main",
            "tables": [{ "sourceTable": "accounts" }]
        },
        "operationId": "op-alice-cmp-priv-1"
    })).await;
    assert_eq!(st_ok, 200, "{cmp}");
    let compare_id = cmp["compareId"].as_str().unwrap().to_string();
    assert!(compare_id.len() >= 32, "compareId must carry 128-bit CSPRNG entropy");

    // 3. Bob CANNOT preview SQL or apply sync using Alice's compareId!
    let (st_bob_sql, bob_sql) = invoke(&bob, &base, "db_build_data_compare_sync_sql", json!({
        "compareId": compare_id
    })).await;
    assert_eq!(st_bob_sql, 400, "bob must not preview alice's compareId: {bob_sql}");
    assert_eq!(bob_sql["kind"], "NotFound");

    let (st_bob_apply, bob_apply) = invoke(&bob, &base, "db_apply_data_compare_sync", json!({
        "compareId": compare_id
    })).await;
    assert_eq!(st_bob_apply, 400, "bob must not apply alice's compareId: {bob_apply}");
    assert_eq!(bob_apply["kind"], "NotFound");

    // 4. Bob CANNOT cancel Alice's compare operationId (403)!
    let (st_bob_cancel, bob_cancel) = invoke(&bob, &base, "db_task_cancel", json!({
        "operationId": "op-alice-cmp-priv-1"
    })).await;
    assert_eq!(st_bob_cancel, 403, "bob must get 403 cancelling alice's compare op: {bob_cancel}");

    // 5. Alice's target balance is still untouched (100), and Alice can preview & apply her own compareId!
    let (st_chk, chk) = invoke(&alice, &base, "db_query", json!({
        "connId": alice_tgt,
        "sql": "SELECT balance FROM accounts WHERE id = 1"
    })).await;
    assert_eq!(st_chk, 200);
    assert_eq!(chk["rows"][0][0], json!(100));

    let (st_a_sql, a_sql) = invoke(&alice, &base, "db_build_data_compare_sync_sql", json!({
        "compareId": compare_id
    })).await;
    assert_eq!(st_a_sql, 200, "{a_sql}");
    assert_eq!(a_sql["updateCount"], 1);

    let (st_a_apply, a_apply) = invoke(&alice, &base, "db_apply_data_compare_sync", json!({
        "compareId": compare_id
    })).await;
    assert_eq!(st_a_apply, 200, "{a_apply}");
    assert_eq!(a_apply["affectedRows"], 1);

    let (_, chk2) = invoke(&alice, &base, "db_query", json!({
        "connId": alice_tgt,
        "sql": "SELECT balance FROM accounts WHERE id = 1"
    })).await;
    assert_eq!(chk2["rows"][0][0], json!(500));
}

// ── WU-15: Multi-object transfer & query-result transfer cross-user isolation ──

#[tokio::test]
async fn wu15_transfer_enforces_cross_user_isolation_for_nested_conns_plan_id_and_operation_id() {
    let base = start().await;
    let (alice, bob) = alice_and_bob(&base).await;

    let (st, a_src_b) = invoke(&alice, &base, "db_connect", json!({
        "args": { "dbType": "sqlite", "host": ":memory:", "port": 0, "user": "", "ssl": false }
    })).await;
    assert_eq!(st, 200, "{a_src_b}");
    let alice_src = a_src_b["connId"].as_str().unwrap().to_string();

    let (st, a_tgt_b) = invoke(&alice, &base, "db_connect", json!({
        "args": { "dbType": "sqlite", "host": ":memory:", "port": 0, "user": "", "ssl": false }
    })).await;
    assert_eq!(st, 200, "{a_tgt_b}");
    let alice_tgt = a_tgt_b["connId"].as_str().unwrap().to_string();

    let (st, b_conn_b) = invoke(&bob, &base, "db_connect", json!({
        "args": { "dbType": "sqlite", "host": ":memory:", "port": 0, "user": "", "ssl": false }
    })).await;
    assert_eq!(st, 200, "{b_conn_b}");
    let bob_conn = b_conn_b["connId"].as_str().unwrap().to_string();

    let (st, _) = invoke(&alice, &base, "db_query", json!({
        "connId": alice_src,
        "sql": "CREATE TABLE alice_orders (id INTEGER PRIMARY KEY, note TEXT)"
    })).await;
    assert_eq!(st, 200);
    let (st, _) = invoke(&alice, &base, "db_query", json!({
        "connId": alice_src,
        "sql": "INSERT INTO alice_orders VALUES (1, 'private')"
    })).await;
    assert_eq!(st, 200);

    // 1. Bob MUST NOT plan a transfer referencing Alice's nested sourceConnId or targetConnId!
    for req_payload in [
        json!({ "sourceConnId": alice_src, "targetConnId": bob_conn, "objects": [{ "name": "alice_orders" }] }),
        json!({ "sourceConnId": bob_conn, "targetConnId": alice_tgt, "objects": [{ "name": "alice_orders" }] }),
        json!({ "sourceConnId": alice_src, "targetConnId": alice_tgt, "objects": [{ "name": "alice_orders" }] }),
    ] {
        let (st, body) = invoke(&bob, &base, "db_plan_transfer", json!({ "req": req_payload })).await;
        assert_eq!(st, 400, "bob must be denied db_plan_transfer on alice's conn: {body}");
        assert_eq!(body["kind"], "NotFound", "{body}");
    }

    // 2. Alice plans transfer -> gets CSPRNG planId bound to Alice.
    let (st, plan) = invoke(&alice, &base, "db_plan_transfer", json!({
        "req": {
            "sourceConnId": alice_src,
            "sourceSchema": "main",
            "targetConnId": alice_tgt,
            "targetSchema": "main",
            "objects": [{ "name": "alice_orders", "kind": "table", "strategy": "structureAndData" }],
            "mode": "append"
        }
    })).await;
    assert_eq!(st, 200, "{plan}");
    let alice_plan_id = plan["planId"].as_str().unwrap().to_string();
    let alice_fp = plan["targetFingerprint"].as_str().unwrap().to_string();

    // 3. Bob MUST NOT start Alice's planId!
    let (st, bob_start_err) = invoke(&bob, &base, "db_start_transfer", json!({
        "planId": alice_plan_id,
        "expectedTargetFingerprint": alice_fp,
        "operationId": "op-bob-hijack"
    })).await;
    assert_eq!(st, 400, "bob must not start alice's planId: {bob_start_err}");
    assert_eq!(bob_start_err["kind"], "NotFound", "{bob_start_err}");

    // 4. Bob MUST NOT call db_transfer_query_result targeting Alice's nested req.targetConnId!
    let (st, bob_qr_err) = invoke(&bob, &base, "db_transfer_query_result", json!({
        "req": {
            "targetConnId": alice_tgt,
            "targetSchema": "main",
            "targetTable": "pwned",
            "createTable": true,
            "columns": [{ "name": "id", "typeName": "integer" }],
            "rows": [[1]]
        }
    })).await;
    assert_eq!(st, 400, "bob must not transfer query result into alice's conn: {bob_qr_err}");
    assert_eq!(bob_qr_err["kind"], "NotFound", "{bob_qr_err}");

    // 5. Alice executes her own transfer with an operationId -> succeeds, and Bob gets 403 cancelling it!
    let (st, ok_res) = invoke(&alice, &base, "db_start_transfer", json!({
        "planId": alice_plan_id,
        "expectedTargetFingerprint": alice_fp,
        "operationId": "op-alice-transfer-priv"
    })).await;
    assert_eq!(st, 200, "alice must execute her own transfer: {ok_res}");
    assert_eq!(ok_res["rowsTransferred"], 1);

    let (st, bob_cancel) = invoke(&bob, &base, "db_task_cancel", json!({
        "operationId": "op-alice-transfer-priv"
    })).await;
    assert_eq!(st, 403, "bob must get 403 cancelling alice's transfer operationId: {bob_cancel}");
}

async fn start_with_data_dir() -> (String, std::path::PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let data_dir = tmp.path().join("data");
    let state = AppState::new(tmp.path().to_path_buf(), data_dir.clone()).unwrap();
    std::mem::forget(tmp);
    let addr: SocketAddr = ([127, 0, 0, 1], 0).into();
    let listener = tokio::net::TcpListener::bind(addr).await.unwrap();
    let bound = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, build_router(state)).await.unwrap(); });
    (format!("http://{bound}"), data_dir)
}

#[tokio::test]
async fn web_sqlite_sandbox_blocks_raw_attach_vacuum_into_and_sanitizes_sql_library_paths() {
    let (base, data_dir) = start_with_data_dir().await;
    let (alice, _bob) = alice_and_bob(&base).await;

    let (st, conn_body) = invoke(&alice, &base, "db_connect", json!({
        "args": { "dbType": "sqlite", "host": ":memory:", "port": 0, "user": "", "ssl": false }
    })).await;
    assert_eq!(st, 200, "{conn_body}");
    let conn_id = conn_body["connId"].as_str().unwrap().to_string();

    let catio_db_path = data_dir.join("catio.db");
    assert!(catio_db_path.exists(), "expected catio.db at {}", catio_db_path.display());
    let catio_db_str = catio_db_path.to_string_lossy().replace('\'', "''");

    // 1. Raw SQL ATTACH DATABASE '<catio.db>' MUST be blocked!
    let (st, attach_err) = invoke(&alice, &base, "db_query", json!({
        "connId": conn_id,
        "sql": format!("ATTACH DATABASE '{catio_db_str}' AS s")
    })).await;
    assert_eq!(st, 400, "web sqlite sandbox must block raw ATTACH catio.db: {attach_err}");

    // Expression-based ATTACH bypass must also be blocked!
    let (st, expr_attach_err) = invoke(&alice, &base, "db_query", json!({
        "connId": conn_id,
        "sql": format!("ATTACH DATABASE ('{}' || '/catio.db') AS s2", data_dir.to_string_lossy().replace('\'', "''"))
    })).await;
    assert_eq!(st, 400, "web sqlite sandbox must block expression ATTACH: {expr_attach_err}");

    // 2. Raw SQL VACUUM INTO '<tmp_file>' MUST be blocked and MUST NOT create the host file!
    let vacuum_dir = tempfile::tempdir().unwrap();
    let pwn_target = vacuum_dir.path().join("pwn_vacuum.db");
    let pwn_str = pwn_target.to_string_lossy().replace('\'', "''");
    let (st, vac_err) = invoke(&alice, &base, "db_query", json!({
        "connId": conn_id,
        "sql": format!("VACUUM INTO '{pwn_str}'")
    })).await;
    assert_eq!(st, 400, "web sqlite sandbox must block VACUUM INTO: {vac_err}");
    assert!(!pwn_target.exists(), "VACUUM INTO must NOT create host file {}", pwn_target.display());

    // 3. Forked query session MUST also enforce SQLite web_sandbox!
    let (st, sess) = invoke(&alice, &base, "db_open_query_session", json!({ "connId": conn_id })).await;
    assert_eq!(st, 200, "{sess}");
    let sess_id = sess["id"].as_str().unwrap().to_string();
    let (st, fork_attach) = invoke(&alice, &base, "db_query", json!({
        "connId": conn_id,
        "querySessionId": sess_id,
        "sql": format!("ATTACH DATABASE '{catio_db_str}' AS sfork")
    })).await;
    assert_eq!(st, 400, "forked sqlite session must block raw ATTACH: {fork_attach}");
    let (st, fork_vac) = invoke(&alice, &base, "db_query", json!({
        "connId": conn_id,
        "querySessionId": sess_id,
        "sql": format!("VACUUM INTO '{pwn_str}'")
    })).await;
    assert_eq!(st, 400, "forked sqlite session must block VACUUM INTO: {fork_vac}");
    assert!(!pwn_target.exists());

    // 4. Legitimate db_attach_database(:memory:) MUST still work!
    let (st, ok_attach) = invoke(&alice, &base, "db_attach_database", json!({
        "connId": conn_id,
        "path": ":memory:",
        "alias": "legit_mem"
    })).await;
    assert_eq!(st, 200, "legitimate :memory: attach must still work: {ok_attach}");

    // 5. Web sql_library responses MUST NOT leak host <CATIO_DATA> absolute path!
    let data_dir_str = data_dir.to_string_lossy().to_string();
    let (st, list_body) = invoke(&alice, &base, "db_sql_lib_list", json!({})).await;
    assert_eq!(st, 200, "{list_body}");
    let list_json = serde_json::to_string(&list_body).unwrap();
    assert!(
        !list_json.contains(&data_dir_str),
        "db_sql_lib_list must NOT leak host data dir `{data_dir_str}`: {list_body}"
    );
    assert_eq!(list_body["root"], "sql_library", "{list_body}");

    let (st, watch_body) = invoke(&alice, &base, "db_sql_lib_watch_dir", json!({})).await;
    assert_eq!(st, 200, "{watch_body}");
    let watch_json = serde_json::to_string(&watch_body).unwrap();
    assert!(
        !watch_json.contains(&data_dir_str),
        "db_sql_lib_watch_dir must NOT leak host data dir `{data_dir_str}`: {watch_body}"
    );
    assert_eq!(watch_body["dir"], "sql_library", "{watch_body}");
}

#[tokio::test]
async fn web_mode_blocks_embedded_jdbc_profiles_and_remote_jdbc_url_injection() {
    let base = start().await;
    let (alice, _bob) = alice_and_bob(&base).await;

    let blocked_cases = [
        json!({ "dbType": "jdbc", "driverProfile": "h2", "host": "", "port": 0, "user": "sa", "database": "mem:x;INIT=CREATE ALIAS EXEC AS 'void e(){}'" }),
        json!({ "dbType": "jdbc", "driverProfile": "H2", "host": "", "port": 0, "user": "sa", "database": "mem:test" }),
        json!({ "dbType": "jdbc", "driverProfile": "access", "host": "", "port": 0, "user": "", "database": "/etc/passwd" }),
        json!({ "dbType": "jdbc", "driverProfile": "ucanaccess", "host": "", "port": 0, "user": "", "database": "/tmp/a.mdb" }),
        json!({ "dbType": "jdbc", "driverProfile": "sqlite", "host": "", "port": 0, "user": "", "database": "catio.db" }),
        json!({ "dbType": "jdbc", "driverProfile": "derby", "host": "", "port": 0, "user": "", "database": "mem:test" }),
        json!({ "dbType": "jdbc", "driverProfile": "oracle", "host": "10.0.0.5", "port": 1521, "user": "sys", "database": "ORCL;INIT=RUNSCRIPT FROM '/tmp/x.sql'" }),
        json!({ "dbType": "jdbc", "driverProfile": "db2", "host": "10.0.0.5;file:/etc/passwd", "port": 50000, "user": "db2", "database": "SAMPLE" }),
    ];

    for args in blocked_cases {
        for cmd in ["db_connect", "db_test_connection", "db_test_connection_info"] {
            let (st, body) = invoke(&alice, &base, cmd, json!({ "args": args })).await;
            assert_eq!(st, 400, "{cmd} must reject embedded/injected JDBC `{args}`: {body}");
            assert_eq!(body["kind"], "Unsupported", "{cmd} `{args}`: {body}");
        }
    }
}

#[tokio::test]
async fn web_mode_sanitizes_connect_args_options_against_host_file_reads() {
    let base = start().await;
    let (alice, _bob) = alice_and_bob(&base).await;

    let blocked_cases = [
        json!({ "dbType": "mongodb", "host": "127.0.0.1", "port": 27017, "user": "", "ssl": false, "options": "tls=true&tlsCAFile=/etc/passwd" }),
        json!({ "dbType": "mongodb", "host": "127.0.0.1", "port": 27017, "user": "", "ssl": false, "options": "tlsCertificateKeyFile=/etc/shadow" }),
        json!({ "dbType": "mongodb", "host": "127.0.0.1", "port": 27017, "user": "", "ssl": false, "options": "tls%43AFile=/etc/passwd" }),
        json!({ "dbType": "mysql", "host": "127.0.0.1", "port": 3306, "user": "root", "ssl": false, "options": "socket=/var/run/mysqld/mysqld.sock" }),
        json!({ "dbType": "mysql", "host": "127.0.0.1", "port": 3306, "user": "root", "ssl": false, "options": "ssl_ca=/etc/ssl/ca.pem;local_infile=1" }),
        json!({ "dbType": "postgres", "host": "127.0.0.1", "port": 5432, "user": "pg", "ssl": false, "options": "sslrootcert=/etc/passwd" }),
        json!({ "dbType": "jdbc", "driverProfile": "trino", "host": "127.0.0.1", "port": 8080, "user": "trino", "ssl": false, "options": ":socketFactory=evil.Factory" }),
        json!({ "dbType": "jdbc", "driverProfile": "trino", "host": "127.0.0.1", "port": 8080, "user": "trino", "ssl": false, "options": "SSLTrustStorePath=/etc/passwd" }),
        json!({ "dbType": "jdbc", "driverProfile": "oracle", "host": "127.0.0.1", "port": 1521, "user": "sys", "ssl": false, "options": "oracle.net.wallet_location=/etc/wallet" }),
        json!({ "dbType": "jdbc", "driverProfile": "gbase8s", "host": "127.0.0.1", "port": 9088, "user": "gbasedbt", "ssl": false, "options": "GBASEDBTSERVER=gbase01;SQLH_FILE=/etc/passwd" }),
    ];

    for args in blocked_cases {
        for cmd in ["db_connect", "db_test_connection"] {
            let (st, body) = invoke(&alice, &base, cmd, json!({ "args": args })).await;
            assert_eq!(st, 400, "{cmd} must reject dangerous options `{args}`: {body}");
            assert_eq!(body["kind"], "Unsupported", "{cmd} `{args}`: {body}");
        }
    }
}

#[tokio::test]
async fn web_ssh_connect_and_ssh_test_reject_host_key_file_auth() {
    let base = start().await;
    let (alice, _bob) = alice_and_bob(&base).await;

    let primary_keyfile = json!({
        "host": "127.0.0.1",
        "port": 22,
        "user": "root",
        "auth": { "method": "keyFile", "path": "/root/.ssh/id_rsa" }
    });
    let jump_keyfile = json!({
        "host": "10.0.0.5",
        "port": 22,
        "user": "ops",
        "auth": { "method": "password" },
        "secret": "pw",
        "jump": {
            "host": "10.0.0.1",
            "port": 22,
            "user": "bastion",
            "auth": { "method": "keyFile", "path": "/etc/passwd" }
        }
    });

    for args in [primary_keyfile, jump_keyfile] {
        for cmd in ["ssh_connect", "ssh_test"] {
            let (st, body) = invoke(&alice, &base, cmd, json!({ "args": args })).await;
            assert_eq!(st, 400, "{cmd} must reject host keyFile auth `{args}`: {body}");
            assert_eq!(body["kind"], "Unsupported", "{cmd} `{args}`: {body}");
        }
    }
}

#[tokio::test]
async fn disconnect_and_user_delete_evict_data_compare_and_transfer_plan_caches() {
    let base = start().await;
    let (admin, bob) = admin_and_bob(&base).await;

    // Bob creates two sqlite connections + data compare snapshot + transfer plan
    let (st, s_b) = invoke(&bob, &base, "db_connect", json!({
        "args": { "dbType": "sqlite", "host": ":memory:", "port": 0, "user": "", "ssl": false }
    })).await;
    assert_eq!(st, 200);
    let bob_src = s_b["connId"].as_str().unwrap().to_string();

    let (st, t_b) = invoke(&bob, &base, "db_connect", json!({
        "args": { "dbType": "sqlite", "host": ":memory:", "port": 0, "user": "", "ssl": false }
    })).await;
    assert_eq!(st, 200);
    let bob_tgt = t_b["connId"].as_str().unwrap().to_string();

    for cid in [&bob_src, &bob_tgt] {
        invoke(&bob, &base, "db_query", json!({ "connId": cid, "sql": "CREATE TABLE items (id INTEGER PRIMARY KEY, v TEXT)" })).await;
    }
    invoke(&bob, &base, "db_query", json!({ "connId": bob_src, "sql": "INSERT INTO items VALUES (1, 'a')" })).await;

    let (st, cmp) = invoke(&bob, &base, "db_data_compare_batch", json!({
        "req": {
            "sourceConnId": bob_src, "sourceSchema": "main",
            "targetConnId": bob_tgt, "targetSchema": "main",
            "tables": [{ "sourceTable": "items" }]
        }
    })).await;
    assert_eq!(st, 200, "{cmp}");
    let compare_id = cmp["compareId"].as_str().unwrap().to_string();

    let (st, tr) = invoke(&bob, &base, "db_plan_transfer", json!({
        "req": {
            "sourceConnId": bob_src, "sourceSchema": "main",
            "targetConnId": bob_tgt, "targetSchema": "main",
            "objects": [{ "name": "items", "kind": "table", "strategy": "dataOnly" }],
            "mode": "append"
        }
    })).await;
    assert_eq!(st, 200, "{tr}");
    let plan_id = tr["planId"].as_str().unwrap().to_string();

    // Disconnecting bob_src MUST immediately evict compare_id and plan_id!
    let (st, _) = invoke(&bob, &base, "db_disconnect", json!({ "connId": bob_src })).await;
    assert_eq!(st, 200);
    assert!(
        catio_lib::db::data_compare::global_store()
            .compare_connections(&compare_id, None, true)
            .is_err(),
        "db_disconnect must immediately evict data_compare cache"
    );
    assert!(
        catio_lib::db::transfer_runner::transfer_plans()
            .plan_connections(&plan_id, None, true)
            .is_err(),
        "db_disconnect must immediately evict transfer_plan cache"
    );

    // Re-create a compare & plan, then verify user_delete evicts them immediately!
    let (st, s_b2) = invoke(&bob, &base, "db_connect", json!({
        "args": { "dbType": "sqlite", "host": ":memory:", "port": 0, "user": "", "ssl": false }
    })).await;
    assert_eq!(st, 200);
    let bob_src2 = s_b2["connId"].as_str().unwrap().to_string();
    invoke(&bob, &base, "db_query", json!({ "connId": bob_src2, "sql": "CREATE TABLE items (id INTEGER PRIMARY KEY, v TEXT)" })).await;

    let (st, cmp2) = invoke(&bob, &base, "db_data_compare_batch", json!({
        "req": {
            "sourceConnId": bob_src2, "sourceSchema": "main",
            "targetConnId": bob_tgt, "targetSchema": "main",
            "tables": [{ "sourceTable": "items" }]
        }
    })).await;
    assert_eq!(st, 200, "{cmp2}");
    let compare_id2 = cmp2["compareId"].as_str().unwrap().to_string();

    let (st, tr2) = invoke(&bob, &base, "db_plan_transfer", json!({
        "req": {
            "sourceConnId": bob_src2, "sourceSchema": "main",
            "targetConnId": bob_tgt, "targetSchema": "main",
            "objects": [{ "name": "items", "kind": "table", "strategy": "dataOnly" }],
            "mode": "append"
        }
    })).await;
    assert_eq!(st, 200, "{tr2}");
    let plan_id2 = tr2["planId"].as_str().unwrap().to_string();

    let (_, users) = invoke(&admin, &base, "user_list", json!({})).await;
    let bob_id = users.as_array().unwrap().iter().find(|u| u["username"] == "bob").unwrap()["id"].as_i64().unwrap();
    let (st, _) = invoke(&admin, &base, "user_delete", json!({ "id": bob_id })).await;
    assert_eq!(st, 200);

    assert!(
        catio_lib::db::data_compare::global_store()
            .compare_connections(&compare_id2, None, true)
            .is_err(),
        "user_delete must immediately evict data_compare cache"
    );
    assert!(
        catio_lib::db::transfer_runner::transfer_plans()
            .plan_connections(&plan_id2, None, true)
            .is_err(),
        "user_delete must immediately evict transfer_plan cache"
    );
}
