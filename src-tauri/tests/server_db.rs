//! M1 — DB-over-HTTP dispatcher integration tests. Drives the full Data-grid +
//! Data-Compare-sync flow a LAN browser performs against `catio-server`: connect →
//! create/insert → query → introspect schema/structure → exec sync batch → preview/apply
//! edits → object admin → disconnect. Uses an in-memory SQLite kept alive by the shared
//! `ConnManager`, so every call reuses the same connection like the real session.

use std::net::SocketAddr;

use catio_lib::server::{build_router, AppState};
use serde_json::{json, Value};

/// Spin the axum app on an ephemeral port with throwaway static/data dirs and return its
/// base URL. The server task is detached; the OS reclaims the port when the test ends.
async fn start() -> String {
    let tmp = tempfile::tempdir().expect("tempdir");
    let state = AppState::new(tmp.path().to_path_buf(), tmp.path().join("data")).expect("state");
    // Keep the tempdir alive for the whole process (leak is fine in a test binary).
    std::mem::forget(tmp);
    let addr: SocketAddr = ([127, 0, 0, 1], 0).into();
    let listener = tokio::net::TcpListener::bind(addr).await.expect("bind");
    let bound = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, build_router(state)).await.unwrap();
    });
    format!("http://{bound}")
}

/// A client with a cookie jar, so the session cookie set by login/bootstrap rides every
/// subsequent request automatically (per host:port, matching the test's own server).
fn jar_client() -> reqwest::Client {
    reqwest::Client::builder().cookie_store(true).build().unwrap()
}

/// Start a server AND authenticate: M2 gates every command behind a session, so the DB flow
/// tests bootstrap a first admin (cookie lands in the jar) before doing anything.
async fn authed() -> (reqwest::Client, String) {
    let base = start().await;
    let cl = jar_client();
    let (st, body) = invoke(&cl, &base, "auth_bootstrap",
        json!({ "username": "admin", "password": "secret123" })).await;
    assert_eq!(st, 200, "bootstrap failed: {body}");
    (cl, base)
}

/// POST /api/invoke {cmd,args} with the (cookie-bearing) client; return (status, parsed body).
async fn invoke(cl: &reqwest::Client, base: &str, cmd: &str, args: Value) -> (u16, Value) {
    let res = cl
        .post(format!("{base}/api/invoke"))
        .json(&json!({ "cmd": cmd, "args": args }))
        .send()
        .await
        .expect("send");
    let status = res.status().as_u16();
    let body = res.json::<Value>().await.unwrap_or(Value::Null);
    (status, body)
}

/// db_connect with an in-memory SQLite; returns the connId.
async fn connect_mem(cl: &reqwest::Client, base: &str) -> String {
    let (st, body) = invoke(
        cl, base,
        "db_connect",
        json!({ "args": { "dbType": "sqlite", "host": ":memory:", "port": 0, "user": "", "ssl": false } }),
    )
    .await;
    assert_eq!(st, 200, "db_connect failed: {body}");
    body["connId"].as_str().expect("connId").to_string()
}

#[tokio::test]
async fn healthz_ok() {
    // /healthz is public (no auth) so a Docker healthcheck works pre-login.
    let base = start().await;
    let res = reqwest::get(format!("{base}/healthz")).await.unwrap();
    assert_eq!(res.status(), 200);
    assert_eq!(res.text().await.unwrap(), "ok");
}

#[tokio::test]
async fn unknown_command_is_400_with_error() {
    let (cl, base) = authed().await;
    let (st, body) = invoke(&cl, &base, "rdp_launch", json!({})).await;
    assert_eq!(st, 400);
    assert!(body["error"].as_str().unwrap_or("").contains("rdp_launch"), "body={body}");
}

#[tokio::test]
async fn full_query_and_introspect_flow() {
    let (cl, base) = authed().await;
    let conn = connect_mem(&cl, &base).await;

    // Create + seed via db_query (max_rows irrelevant for DDL/DML).
    let (st, _) = invoke(&cl, &base, "db_query", json!({
        "connId": conn, "sql": "CREATE TABLE t (id INTEGER PRIMARY KEY, name TEXT, email TEXT UNIQUE)"
    })).await;
    assert_eq!(st, 200);
    let (st, _) = invoke(&cl, &base, "db_query", json!({
        "connId": conn, "sql": "INSERT INTO t (name,email) VALUES ('alice','a@x'),('bob','b@x')"
    })).await;
    assert_eq!(st, 200);

    // db_query result shape (columns + rows).
    let (st, body) = invoke(&cl, &base, "db_query", json!({
        "connId": conn, "sql": "SELECT id,name FROM t ORDER BY id"
    })).await;
    assert_eq!(st, 200, "{body}");
    assert_eq!(body["rows"].as_array().unwrap().len(), 2);
    assert_eq!(body["rows"][0][1], json!("alice"));

    // db_schema lists the table.
    let (st, body) = invoke(&cl, &base, "db_schema", json!({ "connId": conn })).await;
    assert_eq!(st, 200);
    let found = body.as_array().unwrap().iter().any(|pair| {
        pair[1].as_array().map(|tables| tables.iter().any(|t| t["name"] == "t")).unwrap_or(false)
    });
    assert!(found, "db_schema missing table t: {body}");

    // db_table_structure annotates PK + UNIQUE.
    let (st, body) = invoke(&cl, &base, "db_table_structure", json!({
        "connId": conn, "schema": "main", "table": "t"
    })).await;
    assert_eq!(st, 200, "{body}");
    let cols = body["columns"].as_array().unwrap();
    assert!(cols.iter().any(|c| c["name"] == "id" && c["key"] == "PK"));

    // db_table_preview returns rows.
    let (st, body) = invoke(&cl, &base, "db_table_preview", json!({
        "connId": conn, "schema": "main", "table": "t", "limit": 100, "offset": 0
    })).await;
    assert_eq!(st, 200, "{body}");
    assert_eq!(body["rows"].as_array().unwrap().len(), 2);

    // db_table_query (server-side WHERE/ORDER BY).
    let (st, body) = invoke(&cl, &base, "db_table_query", json!({
        "connId": conn, "schema": "main", "table": "t",
        "whereClause": "id = 1", "orderBy": "id", "limit": 100, "offset": 0
    })).await;
    assert_eq!(st, 200, "{body}");
    assert_eq!(body["rows"].as_array().unwrap().len(), 1);

    // db_query_page windows results.
    let (st, body) = invoke(&cl, &base, "db_query_page", json!({
        "connId": conn, "sql": "SELECT id FROM t ORDER BY id", "limit": 1, "offset": 1
    })).await;
    assert_eq!(st, 200, "{body}");
    assert_eq!(body["rows"].as_array().unwrap().len(), 1);
    assert_eq!(body["rows"][0][0], json!(2));
}

#[tokio::test]
async fn data_compare_sync_via_exec_batch() {
    let (cl, base) = authed().await;
    let conn = connect_mem(&cl, &base).await;
    invoke(&cl, &base, "db_query", json!({ "connId": conn,
        "sql": "CREATE TABLE t (id INTEGER PRIMARY KEY, v TEXT)" })).await;

    // The Data-Compare panel ships its generated sync SQL through db_exec_batch (one txn).
    let (st, body) = invoke(&cl, &base, "db_exec_batch", json!({
        "connId": conn,
        "statements": ["INSERT INTO t (id,v) VALUES (1,'a')", "INSERT INTO t (id,v) VALUES (2,'b')"]
    })).await;
    assert_eq!(st, 200, "{body}");

    let (_, body) = invoke(&cl, &base, "db_query", json!({ "connId": conn,
        "sql": "SELECT COUNT(*) FROM t" })).await;
    assert_eq!(body["rows"][0][0], json!(2));
}

#[tokio::test]
async fn preview_and_apply_edits() {
    let (cl, base) = authed().await;
    let conn = connect_mem(&cl, &base).await;
    invoke(&cl, &base, "db_query", json!({ "connId": conn,
        "sql": "CREATE TABLE t (id INTEGER PRIMARY KEY, v TEXT)" })).await;
    invoke(&cl, &base, "db_query", json!({ "connId": conn,
        "sql": "INSERT INTO t (id,v) VALUES (1,'old')" })).await;

    // Preview renders SQL without executing.
    let edit = json!({ "table": "t", "kind": "update",
        "pk": [["id", 1]], "cells": [["v", "new"]] });
    let (st, body) = invoke(&cl, &base, "db_preview_dml", json!({ "connId": conn, "req": edit })).await;
    assert_eq!(st, 200, "{body}");
    assert!(body.as_str().unwrap().contains("UPDATE"), "{body}");

    // Apply mutates the row.
    let (st, body) = invoke(&cl, &base, "db_apply_edits", json!({ "connId": conn, "reqs": [edit] })).await;
    assert_eq!(st, 200, "{body}");
    let (_, body) = invoke(&cl, &base, "db_query", json!({ "connId": conn,
        "sql": "SELECT v FROM t WHERE id=1" })).await;
    assert_eq!(body["rows"][0][0], json!("new"));
}

#[tokio::test]
async fn grid_batch_failure_rolls_back_all_edits() {
    let (cl, base) = authed().await;
    let conn = connect_mem(&cl, &base).await;
    invoke(&cl, &base, "db_query", json!({ "connId": conn,
        "sql": "CREATE TABLE atomic_grid(id INTEGER PRIMARY KEY, v TEXT)" })).await;
    invoke(&cl, &base, "db_query", json!({ "connId": conn,
        "sql": "INSERT INTO atomic_grid VALUES(1,'original')" })).await;
    let (st, _) = invoke(&cl, &base, "db_apply_edits", json!({ "connId": conn, "reqs": [
        { "table": "atomic_grid", "kind": "update", "pk": [["id",1]], "cells": [["v","changed"]] },
        { "table": "atomic_grid", "kind": "insert", "pk": [], "cells": [["id",1],["v","duplicate"]] }
    ]})).await;
    assert_eq!(st, 400);
    let (_, body) = invoke(&cl, &base, "db_query", json!({ "connId": conn,
        "sql": "SELECT v FROM atomic_grid WHERE id=1" })).await;
    assert_eq!(body["rows"][0][0], json!("original"), "partial grid save must never persist");
}

#[tokio::test]
async fn object_admin_truncate_and_drop() {
    let (cl, base) = authed().await;
    let conn = connect_mem(&cl, &base).await;
    invoke(&cl, &base, "db_query", json!({ "connId": conn,
        "sql": "CREATE TABLE t (id INTEGER PRIMARY KEY)" })).await;
    invoke(&cl, &base, "db_query", json!({ "connId": conn,
        "sql": "INSERT INTO t (id) VALUES (1),(2)" })).await;

    let (st, _) = invoke(&cl, &base, "db_truncate_table", json!({
        "connId": conn, "schema": Value::Null, "table": "t" })).await;
    assert_eq!(st, 200);
    let (_, body) = invoke(&cl, &base, "db_query", json!({ "connId": conn,
        "sql": "SELECT COUNT(*) FROM t" })).await;
    assert_eq!(body["rows"][0][0], json!(0));

    let (st, _) = invoke(&cl, &base, "db_drop_object", json!({
        "connId": conn, "objectType": "TABLE", "schema": Value::Null, "name": "t" })).await;
    assert_eq!(st, 200);
    // Dropping a now-absent table is idempotent (drop_or_absent) → still 200.
    let (st, _) = invoke(&cl, &base, "db_drop_object", json!({
        "connId": conn, "objectType": "TABLE", "schema": Value::Null, "name": "t" })).await;
    assert_eq!(st, 200);
}

#[tokio::test]
async fn export_database_returns_sql_script() {
    let (cl, base) = authed().await;
    let conn = connect_mem(&cl, &base).await;
    invoke(&cl, &base, "db_query", json!({ "connId": conn,
        "sql": "CREATE TABLE t (id INTEGER PRIMARY KEY, v TEXT)" })).await;
    invoke(&cl, &base, "db_query", json!({ "connId": conn,
        "sql": "INSERT INTO t (id,v) VALUES (1,'a')" })).await;

    // Whole-DB export is a pure request/response command (returns the SQL script as a string),
    // routed through the shared export_database_core — so the browser can export too.
    let (st, body) = invoke(&cl, &base, "db_export_database", json!({
        "connId": conn, "database": "main", "schema": "main",
        "selectedTables": ["t"], "tableDdls": {},
        "includeStructure": true, "includeData": true
    })).await;
    assert_eq!(st, 200, "{body}");
    assert!(body.as_str().unwrap().contains("INSERT INTO"), "{body}");
}

#[tokio::test]
async fn disconnect_then_query_is_error() {
    let (cl, base) = authed().await;
    let conn = connect_mem(&cl, &base).await;
    let (st, _) = invoke(&cl, &base, "db_disconnect", json!({ "connId": conn })).await;
    assert_eq!(st, 200);
    let (st, body) = invoke(&cl, &base, "db_query", json!({ "connId": conn, "sql": "SELECT 1" })).await;
    assert_eq!(st, 400);
    assert!(body["error"].is_string(), "{body}");
}

#[tokio::test]
async fn export_xlsx_bytes_returns_a_zip_workbook() {
    // Server mode builds the .xlsx server-side and returns base64 bytes for the browser to save.
    let (cl, base) = authed().await;
    let (st, body) = invoke(&cl, &base, "db_export_xlsx_bytes",
        json!({ "columns": ["id", "name"], "rows": [[1, "alice"], [2, "bob"]], "sheetName": "t" })).await;
    assert_eq!(st, 200, "{body}");
    let b64 = body.as_str().expect("base64 string");
    // .xlsx is a ZIP container → first bytes "PK\x03\x04" → base64 begins "UEsD".
    assert!(b64.starts_with("UEsD"), "not a zip workbook: {}", &b64[..b64.len().min(12)]);
}

#[tokio::test]
async fn db_connect_returns_full_camel_case_capabilities() {
    let (cl, base) = authed().await;
    let (st, body) = invoke(
        &cl, &base,
        "db_connect",
        json!({ "args": { "dbType": "sqlite", "host": ":memory:", "port": 0, "user": "", "ssl": false } }),
    )
    .await;
    assert_eq!(st, 200, "db_connect failed: {body}");
    let caps = body["capabilities"].as_object().expect("capabilities object");
    for key in [
        "querySessions", "writable", "transactions", "schemas", "sqlConsole",
        "er", "structureEdit", "views", "functions",
        "mtls", "nativeDdl", "tableDesigner", "sqliteRebuild", "constraints",
        "partitions", "sequences", "materializedViews", "triggers", "schemaDiff",
        "dataCompare", "structureTransfer", "explainPlan", "streamingExport",
        "largeValueChunks", "rowIdentity",
    ] {
        assert!(caps.contains_key(key), "missing capability key `{key}` in {caps:?}");
    }
    assert_eq!(caps["sqliteRebuild"], json!(true));
    assert_eq!(caps["mtls"], json!(false));
    assert_eq!(caps["nativeDdl"], json!(true));
    assert_eq!(caps["rowIdentity"], json!(true));
    assert_eq!(caps["triggers"], json!(true));
}

#[tokio::test]
async fn server_passes_through_structured_db_error() {
    let (cl, base) = authed().await;
    let conn = connect_mem(&cl, &base).await;

    // 1. Invalid SQL → QueryFailed with structured kind & details object + legacy error string.
    let (st, body) = invoke(&cl, &base, "db_query", json!({
        "connId": conn, "sql": "SELECT FROM nonexistent_syntax_error"
    })).await;
    assert_eq!(st, 400, "{body}");
    assert!(body["error"].is_string(), "missing error string: {body}");
    assert_eq!(body["kind"], json!("QueryFailed"), "body={body}");
    assert!(body["details"].is_object(), "missing details object: {body}");

    // 2. Unsupported operation on SQLite (keyspace_info) → Unsupported.
    let (st, body) = invoke(&cl, &base, "db_keyspace_info", json!({
        "connId": conn, "schema": "main"
    })).await;
    assert_eq!(st, 400, "{body}");
    assert!(body["error"].is_string(), "missing error string: {body}");
    assert_eq!(body["kind"], json!("Unsupported"), "body={body}");
    assert!(body["details"].is_object(), "missing details object: {body}");

    // 3. Disconnected connection → NotFound.
    let (st, _) = invoke(&cl, &base, "db_disconnect", json!({ "connId": conn })).await;
    assert_eq!(st, 200);
    let (st, body) = invoke(&cl, &base, "db_query", json!({ "connId": conn, "sql": "SELECT 1" })).await;
    assert_eq!(st, 400, "{body}");
    assert!(body["error"].is_string(), "missing error string: {body}");
    assert_eq!(body["kind"], json!("NotFound"), "body={body}");
    assert!(body["details"].is_object(), "missing details object: {body}");
}

#[tokio::test]
async fn server_db_search_and_enhanced_history_filtering_work_end_to_end() {
    let (cl, base) = authed().await;
    let conn = connect_mem(&cl, &base).await;

    let (st, _) = invoke(&cl, &base, "db_query", json!({
        "connId": conn,
        "sql": "CREATE TABLE items (id INTEGER PRIMARY KEY, label TEXT)"
    })).await;
    assert_eq!(st, 200);
    let (st, _) = invoke(&cl, &base, "db_query", json!({
        "connId": conn,
        "sql": "INSERT INTO items (id, label) VALUES (1, 'needle-alpha'), (2, 'other-beta')"
    })).await;
    assert_eq!(st, 200);
    // Deliberate error query -> recorded in history with success=false and sanitized error.
    let (st, _) = invoke(&cl, &base, "db_query", json!({
        "connId": conn,
        "sql": "SELECT * FROM missing_table_xyz"
    })).await;
    assert_eq!(st, 400);

    // Dual-mode search over HTTP /api/invoke.
    let (st, data_res) = invoke(&cl, &base, "db_search_data", json!({
        "connId": conn,
        "schema": "main",
        "keyword": "needle-alpha",
        "limitPerTable": 10,
        "executionId": "srv-search-1"
    })).await;
    assert_eq!(st, 200, "{data_res}");
    assert_eq!(data_res["hits"].as_array().unwrap().len(), 1);
    assert_eq!(data_res["hits"][0]["table"], "items");

    let (st, struct_res) = invoke(&cl, &base, "db_search_structure", json!({
        "connId": conn,
        "schema": "main",
        "keyword": "label"
    })).await;
    assert_eq!(st, 200, "{struct_res}");
    assert!(struct_res["items"]
        .as_array()
        .unwrap()
        .iter()
        .any(|it| it["objectName"] == "items" && it["columnName"] == "label"));

    // Filtered history: failed only.
    let (st, failed_hist) = invoke(&cl, &base, "db_history", json!({
        "filter": { "status": "failed" }
    })).await;
    assert_eq!(st, 200, "{failed_hist}");
    let failed_arr = failed_hist.as_array().unwrap();
    assert!(!failed_arr.is_empty());
    assert!(failed_arr.iter().all(|h| h["success"] == false));

    // Apply an edit with originalCells -> history records data_change + rollbackSql!
    let (st, _) = invoke(&cl, &base, "db_apply_edits", json!({
        "connId": conn,
        "reqs": [{
            "schema": "main",
            "table": "items",
            "kind": "update",
            "pk": [["id", 1]],
            "cells": [["label", "updated-alpha"]],
            "binaryPkColumns": [],
            "originalCells": [["id", 1], ["label", "needle-alpha"]]
        }]
    })).await;
    assert_eq!(st, 200);

    let (st, dml_hist) = invoke(&cl, &base, "db_history", json!({
        "filter": { "activityKind": "data_change" }
    })).await;
    assert_eq!(st, 200, "{dml_hist}");
    let dml_arr = dml_hist.as_array().unwrap();
    assert!(
        dml_arr.iter().any(|h| h["rollbackSql"].as_str().is_some_and(|s| s.contains("needle-alpha"))),
        "expected rollbackSql in data_change history, got: {dml_hist}"
    );
}

#[tokio::test]
async fn distinct_values_and_fk_preview_enforce_ownership_and_anti_injection() {
    let base = start().await;
    let admin = jar_client();
    let (st, _) = invoke(
        &admin,
        &base,
        "auth_bootstrap",
        json!({ "username": "admin", "password": "secret123" }),
    )
    .await;
    assert_eq!(st, 200);

    let alice = jar_client();
    let (st, body) = invoke(
        &alice,
        &base,
        "auth_register",
        json!({ "username": "alice", "password": "secret123" }),
    )
    .await;
    assert_eq!(st, 200, "register alice: {body}");

    let bob = jar_client();
    let (st, body) = invoke(
        &bob,
        &base,
        "auth_register",
        json!({ "username": "bob", "password": "secret123" }),
    )
    .await;
    assert_eq!(st, 200, "register bob: {body}");

    let alice_conn = connect_mem(&alice, &base).await;
    invoke(
        &alice,
        &base,
        "db_query",
        json!({
            "connId": alice_conn,
            "sql": "CREATE TABLE customers (tenant_id INT, code TEXT, company TEXT, PRIMARY KEY (tenant_id, code))"
        }),
    )
    .await;
    invoke(
        &alice,
        &base,
        "db_query",
        json!({
            "connId": alice_conn,
            "sql": "INSERT INTO customers VALUES (1, 'C1', 'Acme Corp'), (1, 'C2', 'Beta LLC')"
        }),
    )
    .await;
    invoke(
        &alice,
        &base,
        "db_query",
        json!({
            "connId": alice_conn,
            "sql": "CREATE TABLE orders (id INT PRIMARY KEY, status TEXT, tenant_id INT, cust_code TEXT)"
        }),
    )
    .await;
    invoke(
        &alice,
        &base,
        "db_query",
        json!({
            "connId": alice_conn,
            "sql": "INSERT INTO orders VALUES (1, 'paid', 1, 'C1'), (2, 'paid', 1, 'C2'), (3, NULL, 1, 'C1')"
        }),
    )
    .await;

    // 1. Owner succeeds on db_column_distinct_values (with NULL bucket).
    let (st, body) = invoke(
        &alice,
        &base,
        "db_column_distinct_values",
        json!({
            "connId": alice_conn,
            "schema": "main",
            "table": "orders",
            "column": "status",
            "limit": 100
        }),
    )
    .await;
    assert_eq!(st, 200, "distinct failed: {body}");
    let items = body["items"].as_array().expect("items array");
    assert_eq!(items.len(), 2);
    assert!(items.iter().any(|x| x["value"] == "paid" && x["count"] == 2));
    assert!(items.iter().any(|x| x["value"].is_null() && x["count"] == 1));

    // 2. Owner injection attempt in whereClause is rejected.
    let (st, body) = invoke(
        &alice,
        &base,
        "db_column_distinct_values",
        json!({
            "connId": alice_conn,
            "schema": "main",
            "table": "orders",
            "column": "status",
            "whereClause": "1=1; DROP TABLE orders"
        }),
    )
    .await;
    assert_eq!(st, 400, "injection must be rejected: {body}");

    // 3. Owner succeeds on composite FK preview via db_fetch_fk_preview.
    let (st, body) = invoke(
        &alice,
        &base,
        "db_fetch_fk_preview",
        json!({
            "connId": alice_conn,
            "refSchema": "main",
            "refTable": "customers",
            "keyPairs": [["tenant_id", 1], ["code", "C2"]]
        }),
    )
    .await;
    assert_eq!(st, 200, "fk preview failed: {body}");
    assert_eq!(body["rows"].as_array().unwrap().len(), 1);
    assert_eq!(body["rows"][0][2], json!("Beta LLC"));

    // 4. Cross-user ownership gate: Bob cannot query Alice's connection on either command.
    let (st, body) = invoke(
        &bob,
        &base,
        "db_column_distinct_values",
        json!({
            "connId": alice_conn,
            "schema": "main",
            "table": "orders",
            "column": "status"
        }),
    )
    .await;
    assert_eq!(st, 400, "bob must be blocked on distinct values: {body}");
    assert_eq!(body["kind"], json!("NotFound"), "body={body}");

    let (st, body) = invoke(
        &bob,
        &base,
        "db_fetch_fk_preview",
        json!({
            "connId": alice_conn,
            "refSchema": "main",
            "refTable": "customers",
            "keyPairs": [["tenant_id", 1], ["code", "C1"]]
        }),
    )
    .await;
    assert_eq!(st, 400, "bob must be blocked on fk preview: {body}");
    assert_eq!(body["kind"], json!("NotFound"), "body={body}");
}

#[tokio::test]
async fn server_wu09_native_ddl_deps_stats_and_admin_ops_roundtrip() {
    let (cl, base) = authed().await;
    let conn = connect_mem(&cl, &base).await;

    let (st, _) = invoke(&cl, &base, "db_query", json!({
        "connId": conn,
        "sql": "CREATE TABLE accounts (id INT PRIMARY KEY, balance INT CHECK (balance >= 0))"
    })).await;
    assert_eq!(st, 200);
    let (st, _) = invoke(&cl, &base, "db_query", json!({
        "connId": conn,
        "sql": "INSERT INTO accounts VALUES (1, 100), (2, 250)"
    })).await;
    assert_eq!(st, 200);
    let (st, _) = invoke(&cl, &base, "db_query", json!({
        "connId": conn,
        "sql": "CREATE VIEW v_rich AS SELECT id FROM accounts WHERE balance > 200"
    })).await;
    assert_eq!(st, 200);

    // 1. db_table_ddl
    let (st, ddl) = invoke(&cl, &base, "db_table_ddl", json!({
        "connId": conn, "schema": "main", "table": "accounts", "includeStorage": true
    })).await;
    assert_eq!(st, 200, "{ddl}");
    assert_eq!(ddl["source"], json!("native"));
    assert!(ddl["ddl"].as_str().unwrap().contains("CHECK (balance >= 0)"), "{ddl}");

    // 2. db_list_extended_objects
    let (st, ext) = invoke(&cl, &base, "db_list_extended_objects", json!({
        "connId": conn, "schema": "main"
    })).await;
    assert_eq!(st, 200, "{ext}");
    assert!(ext["sequences"].is_array());

    // 3. db_object_dependencies
    let (st, deps) = invoke(&cl, &base, "db_object_dependencies", json!({
        "connId": conn, "schema": "main", "name": "accounts", "objectType": "TABLE"
    })).await;
    assert_eq!(st, 200, "{deps}");
    assert!(
        deps.as_array().unwrap().iter().any(|d| d["name"] == "v_rich" && d["direction"] == "referenced_by"),
        "expected v_rich dependency: {deps}"
    );

    // 4. db_table_stats
    let (st, stats) = invoke(&cl, &base, "db_table_stats", json!({
        "connId": conn, "schema": "main", "table": "accounts"
    })).await;
    assert_eq!(st, 200, "{stats}");
    assert_eq!(stats["rowCountEstimate"], json!(2));

    // 5. db_duplicate_table_with_data -> copies both structure and rows
    let (st, _) = invoke(&cl, &base, "db_duplicate_table_with_data", json!({
        "connId": conn, "schema": "main", "source": "accounts", "target": "accounts_copy"
    })).await;
    assert_eq!(st, 200);
    let (st, cnt) = invoke(&cl, &base, "db_query", json!({
        "connId": conn, "sql": "SELECT COUNT(*) FROM accounts_copy"
    })).await;
    assert_eq!(st, 200, "{cnt}");
    assert_eq!(cnt["rows"][0][0], json!(2));

    // 6. db_empty_table (DELETE FROM)
    let (st, _) = invoke(&cl, &base, "db_empty_table", json!({
        "connId": conn, "schema": "main", "table": "accounts_copy"
    })).await;
    assert_eq!(st, 200);
    let (st, cnt2) = invoke(&cl, &base, "db_query", json!({
        "connId": conn, "sql": "SELECT COUNT(*) FROM accounts_copy"
    })).await;
    assert_eq!(st, 200, "{cnt2}");
    assert_eq!(cnt2["rows"][0][0], json!(0));

    // 7. db_vacuum_table
    let (st, vac) = invoke(&cl, &base, "db_vacuum_table", json!({
        "connId": conn, "schema": "main", "table": "accounts"
    })).await;
    assert_eq!(st, 200, "{vac}");

    // 8. db_attach_database :memory:
    let (st, att) = invoke(&cl, &base, "db_attach_database", json!({
        "connId": conn, "path": ":memory:", "alias": "aux_srv"
    })).await;
    assert_eq!(st, 200, "{att}");
}
