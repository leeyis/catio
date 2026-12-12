//! End-to-end browser data operations through the authenticated HTTP transport.
use catio_lib::server::{build_router, AppState};
use base64::{engine::general_purpose::STANDARD, Engine};
use serde_json::{json, Value};
use std::time::Duration;

struct Rig { base: String, task: tokio::task::JoinHandle<()>, _dir: tempfile::TempDir }
impl Drop for Rig { fn drop(&mut self) { self.task.abort(); } }
impl Rig {
    async fn start() -> (Self, reqwest::Client) {
        let dir = tempfile::tempdir().unwrap();
        let state = AppState::new(dir.path().into(), dir.path().join("data")).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let task = tokio::spawn(async move { axum::serve(listener, build_router(state)).await.unwrap(); });
        let rig = Self { base, task, _dir: dir };
        let client = Self::client();
        assert_eq!(rig.call(&client, "auth_bootstrap", json!({"username":"admin","password":"fixture-only-123"})).await.0, 200);
        (rig, client)
    }
    fn client() -> reqwest::Client { reqwest::Client::builder().cookie_store(true).timeout(Duration::from_secs(8)).build().unwrap() }
    async fn call(&self, client: &reqwest::Client, cmd: &str, args: Value) -> (u16, Value) {
        let r = client.post(format!("{}/api/invoke", self.base)).json(&json!({"cmd":cmd,"args":args})).send().await.unwrap();
        (r.status().as_u16(), r.json().await.unwrap())
    }
    async fn connection(&self, client: &reqwest::Client) -> String {
        let (status, value) = self.call(client, "db_connect", json!({"args":{"dbType":"sqlite","host":":memory:","port":0,"user":""}})).await;
        assert_eq!(status, 200, "{value}"); value["connId"].as_str().unwrap().into()
    }
    async fn sql(&self, client: &reqwest::Client, conn: &str, sql: &str) -> Value {
        let (status, value) = self.call(client, "db_query", json!({"connId":conn,"sql":sql})).await;
        assert_eq!(status, 200, "{value}"); value
    }
}

#[tokio::test]
async fn browser_import_has_confirmation_and_whole_file_rollback() {
    let (rig, client) = Rig::start().await;
    let conn = rig.connection(&client).await;
    rig.sql(&client, &conn, "CREATE TABLE target(id INTEGER PRIMARY KEY, name TEXT)").await;
    rig.sql(&client, &conn, "INSERT INTO target VALUES(9,'original')").await;
    let mut request = json!({"connId":conn,"table":"target","fileName":"rows.csv",
        "dataBase64":STANDARD.encode("id,name\n1,first\n1,duplicate"), "mode":"truncate", "batchSize":1,
        "mappings":[{"sourceColumn":"id","targetColumn":"id"},{"sourceColumn":"name","targetColumn":"name"}]});
    assert_eq!(rig.call(&client, "db_import_table_bytes", request.clone()).await.0, 400);
    request["allowDestructive"] = json!(true);
    assert_eq!(rig.call(&client, "db_import_table_bytes", request.clone()).await.0, 400);
    assert_eq!(rig.sql(&client, &conn, "SELECT id,name FROM target").await["rows"], json!([[9,"original"]]));
    request["dataBase64"] = json!(STANDARD.encode("id,name\n1,Ada\n2,Linus"));
    let (status, result) = rig.call(&client, "db_import_table_bytes", request).await;
    assert_eq!(status, 200, "{result}"); assert_eq!(result["rowsImported"], 2);
    assert_eq!(rig.sql(&client, &conn, "SELECT id,name FROM target ORDER BY id").await["rows"], json!([[1,"Ada"],[2,"Linus"]]));
}

#[tokio::test]
async fn reviewed_csv_options_reach_http_writes_and_mismatches_never_delete() {
    let (rig, client) = Rig::start().await;
    let conn = rig.connection(&client).await;
    rig.sql(&client, &conn, "CREATE TABLE reviewed(id INTEGER PRIMARY KEY, name TEXT)").await;
    rig.sql(&client, &conn, "INSERT INTO reviewed VALUES(9,'original')").await;
    let bytes = "1;\"  文;字\nline  \"\n2;\"\"\n3";
    let payload = json!({"fileName":"rows.csv","dataBase64":STANDARD.encode(bytes),
        "parseOptions":{"delimiter":";","headerRow":0,"dataStartRow":1,"trimValues":true,"emptyStringAsNull":false}});
    let (status, preview) = rig.call(&client, "db_import_preview_bytes", payload.clone()).await;
    assert_eq!(status, 200, "{preview}");
    assert_eq!(preview["columns"], json!(["column_1","column_2"]));
    assert_eq!(preview["rows"], json!([["1","文;字\nline"],["2",""],["3",null]]));
    assert_eq!(preview["totalRows"], 3);
    let mut request = payload.clone();
    request["connId"] = json!(conn); request["table"] = json!("reviewed");
    request["mode"] = json!("truncate"); request["allowDestructive"] = json!(true);
    request["sourceFingerprint"] = preview["sourceFingerprint"].clone();
    request["mappings"] = json!([{"sourceColumn":"column_1","targetColumn":"id"},{"sourceColumn":"column_2","targetColumn":"name"}]);
    for change in 0..5 {
        let mut bad = request.clone();
        match change {
            0 => bad["dataBase64"] = json!(STANDARD.encode("1;changed")),
            1 => bad["parseOptions"]["trimValues"] = json!(false),
            2 => bad["sourceFingerprint"] = Value::Null,
            3 => bad["sourceFingerprint"] = json!(1),
            _ => bad["parseOptions"]["sheetName"] = json!("unsupported"),
        }
        assert_eq!(rig.call(&client, "db_import_table_bytes", bad).await.0, 400);
        assert_eq!(rig.sql(&client, &conn, "SELECT id,name FROM reviewed").await["rows"], json!([[9,"original"]]));
    }
    let bob = Rig::client();
    assert_eq!(rig.call(&bob, "auth_register", json!({"username":"import-bob","password":"fixture-only-123"})).await.0, 200);
    assert_eq!(rig.call(&bob, "db_import_table_bytes", request.clone()).await.0, 400);
    let (status, result) = rig.call(&client, "db_import_table_bytes", request).await;
    assert_eq!(status, 200, "{result}"); assert_eq!(result["rowsImported"], 3);
    assert_eq!(rig.sql(&client, &conn, "SELECT id,name FROM reviewed ORDER BY id").await["rows"], json!([[1,"文;字\nline"],[2,""],[3,null]]));
}

#[tokio::test]
async fn ambiguous_hex_keys_never_modify_another_sqlite_row() {
    let (rig, client) = Rig::start().await;
    let conn = rig.connection(&client).await;
    rig.sql(&client, &conn, "CREATE TABLE binary_keys(id BLOB PRIMARY KEY, v TEXT)").await;
    rig.sql(&client, &conn, "INSERT INTO binary_keys VALUES(X'DEAD','binary'),('0xdead','text')").await;
    let request = json!({"table":"binary_keys","kind":"update","pk":[["id","0xdead"]],"cells":[["v","wrong-row"]]});
    let (status, _) = rig.call(&client, "db_apply_edits", json!({"connId":conn,"reqs":[request]})).await;
    assert_eq!(status, 400, "a hex display value must not be used as an untyped row key");
    assert_eq!(rig.sql(&client, &conn, "SELECT COUNT(*) FROM binary_keys WHERE v='wrong-row'").await["rows"][0][0], 0);
}

#[tokio::test]
async fn byte_preview_never_reads_a_server_path_and_requires_auth() {
    let (rig, client) = Rig::start().await;
    let payload = json!({"fileName":"../../never-read-this.csv","dataBase64":STANDARD.encode("id,name\n1,fixture")});
    let (status, value) = rig.call(&client, "db_import_preview_bytes", payload.clone()).await;
    assert_eq!(status, 200, "{value}"); assert_eq!(value["fileName"], "never-read-this.csv");
    assert_eq!(value["rows"], json!([["1","fixture"]]));
    assert_eq!(rig.call(&Rig::client(), "db_import_preview_bytes", payload).await.0, 401);
    assert_eq!(rig.call(&client, "db_import_preview_bytes", json!({"fileName":"x.csv","dataBase64":"invalid!"})).await.0, 400);
}

#[tokio::test]
async fn web_transfer_works_and_both_connection_owners_are_checked() {
    let (rig, admin) = Rig::start().await;
    let source = rig.connection(&admin).await;
    let target = rig.connection(&admin).await;
    rig.sql(&admin, &source, "CREATE TABLE s(id INTEGER PRIMARY KEY, name TEXT)").await;
    rig.sql(&admin, &source, "INSERT INTO s VALUES(1,'Ada'),(2,'Linus')").await;
    rig.sql(&admin, &target, "CREATE TABLE t(id INTEGER PRIMARY KEY, name TEXT)").await;
    let request = json!({"sourceConnId":source,"sourceTable":"s","targetConnId":target,"targetTable":"t","mode":"append","batchSize":1,
        "mappings":[{"sourceColumn":"id","targetColumn":"id"},{"sourceColumn":"name","targetColumn":"name"}]});
    let (status, value) = rig.call(&admin, "db_transfer_table", request.clone()).await;
    assert_eq!(status, 200, "{value}"); assert_eq!(value["rowsTransferred"], 2);
    assert_eq!(rig.sql(&admin, &target, "SELECT COUNT(*) FROM t").await["rows"][0][0], 2);
    let bob = Rig::client();
    assert_eq!(rig.call(&bob, "auth_register", json!({"username":"bob","password":"fixture-only-123"})).await.0, 200);
    let bob_conn = rig.connection(&bob).await;
    for foreign_source in [true, false] {
        let mut attack = request.clone();
        attack[if foreign_source { "targetConnId" } else { "sourceConnId" }] = json!(bob_conn);
        let (status, value) = rig.call(&bob, "db_transfer_table", attack).await;
        assert_eq!(status, 400); assert_eq!(value["error"], "connection not found");
    }
    let (status, _) = rig.call(&bob, "db_cancel_query", json!({"connId":source,"executionId":"cannot-cancel-other-user"})).await;
    assert_eq!(status, 400);
}

#[tokio::test]
async fn metadata_catalog_scoped_load_search_and_owner_gate() {
    let (rig,admin)=Rig::start().await;let conn=rig.connection(&admin).await;
    rig.sql(&admin,&conn,"CREATE TABLE metadata_needle(id INT)").await;
    let (status,catalog)=rig.call(&admin,"db_schema_catalog",json!({"connId":conn})).await;
    assert_eq!(status,200,"{catalog}");assert_eq!(catalog["defaultNamespace"],"main");assert!(catalog.get("tables").is_none());
    let (status,objects)=rig.call(&admin,"db_schema_namespace",json!({"connId":conn,"schema":"main"})).await;
    assert_eq!(status,200,"{objects}");assert_eq!(objects["tables"][0]["name"],"metadata_needle");
    let (status,columns)=rig.call(&admin,"db_column_catalog",json!({"connId":conn,"schema":"main"})).await;
    assert_eq!(status,200,"{columns}");assert_eq!(columns["tables"][0],json!(["metadata_needle",["id"]]));
    let search=json!({"connId":conn,"pattern":"needle","executionId":"metadata-one","limit":20});
    let (status,result)=rig.call(&admin,"db_search_objects",search.clone()).await;
    assert_eq!(status,200,"{result}");assert_eq!(result["objects"][0]["schema"],"main");
    rig.call(&admin,"db_cancel_metadata",json!({"connId":conn,"executionId":"metadata-early"})).await;
    let (_,cancelled)=rig.call(&admin,"db_search_objects",json!({"connId":conn,"pattern":"needle","executionId":"metadata-early"})).await;
    assert_eq!(cancelled["cancelled"],true);
    let bob=Rig::client();rig.call(&bob,"auth_register",json!({"username":"meta-bob","password":"fixture-only-123"})).await;
    for command in ["db_schema_catalog","db_schema_namespace","db_search_objects","db_cancel_metadata","db_column_catalog"] {
        let mut args=search.clone();args["schema"]=json!("main");assert_eq!(rig.call(&bob,command,args).await.0,400,"{command}");
    }
}

#[tokio::test]
async fn http_query_session_transaction_paging_and_close_rollback() {
    let (rig,client)=Rig::start().await;let conn=rig.connection(&client).await;
    rig.sql(&client,&conn,"CREATE TABLE scoped_rows(id INTEGER)").await;
    let (status,session)=rig.call(&client,"db_open_query_session",json!({"connId":conn})).await;
    assert_eq!(status,200,"{session}");let id=session["id"].as_str().unwrap();
    let args=json!({"connId":conn,"querySessionId":id});
    let mut begin=args.clone();begin["action"]=json!("begin");
    let (_,state)=rig.call(&client,"db_query_session_transaction",begin).await;
    assert_eq!(state["transactionState"],"active");
    let mut sql=args.clone();sql["sql"]=json!("INSERT INTO scoped_rows VALUES(1),(2),(3)");
    assert_eq!(rig.call(&client,"db_query",sql).await.0,200);
    let mut page=args.clone();page["sql"]=json!("SELECT id FROM scoped_rows ORDER BY id");page["limit"]=json!(1);page["offset"]=json!(1);
    let (status,rows)=rig.call(&client,"db_query_page",page).await;assert_eq!(status,200,"{rows}");assert_eq!(rows["rows"],json!([[2]]));
    assert_eq!(rig.call(&client,"db_close_query_session",args.clone()).await.0,200);
    assert_eq!(rig.call(&client,"db_close_query_session",args).await.0,200);
    assert_eq!(rig.sql(&client,&conn,"SELECT COUNT(*) FROM scoped_rows").await["rows"],json!([[0]]));
}

#[tokio::test]
async fn http_sql_session_requires_both_connection_owner_and_matching_parent() {
    let (rig,admin)=Rig::start().await;let alice_conn=rig.connection(&admin).await;
    let (_,session)=rig.call(&admin,"db_open_query_session",json!({"connId":alice_conn})).await;
    let id=session["id"].as_str().unwrap();
    let bob=Rig::client();assert_eq!(rig.call(&bob,"auth_register",json!({"username":"bob","password":"fixture-only-123"})).await.0,200);
    let bob_conn=rig.connection(&bob).await;
    for conn in [&alice_conn,&bob_conn] {
        let args=json!({"connId":conn,"querySessionId":id,"sql":"SELECT 1","action":"commit","executionId":"foreign-session"});
        for command in ["db_query","db_query_session_status","db_query_session_ping","db_query_session_transaction","db_close_query_session","db_cancel_query"] {
            assert_eq!(rig.call(&bob,command,args.clone()).await.0,400,"{command}");
        }
    }
    let (_,state)=rig.call(&admin,"db_query_session_status",json!({"connId":alice_conn,"querySessionId":id})).await;
    assert_eq!(state["transactionState"],"idle");
}

#[tokio::test]
async fn web_conditional_update_and_query_editability_enforce_owner_and_readonly() {
    let (rig, admin) = Rig::start().await;
    let conn = rig.connection(&admin).await;
    rig.sql(&admin, &conn, "CREATE TABLE customers (id INTEGER PRIMARY KEY, name TEXT)").await;
    rig.sql(&admin, &conn, "CREATE TABLE orders (id INTEGER PRIMARY KEY, customer_id INTEGER, status TEXT)").await;
    rig.sql(&admin, &conn, "INSERT INTO customers VALUES (1, 'Alice'), (2, 'Bob')").await;
    rig.sql(&admin, &conn, "INSERT INTO orders VALUES (10, 1, 'pending'), (11, 2, 'pending'), (12, 1, 'paid')").await;

    // 1. Analyze JOIN query editability
    let (st, analysis) = rig.call(&admin, "db_analyze_query_editability", json!({
        "connId": conn,
        "sql": "SELECT o.id AS order_id, o.status, c.id AS customer_id, c.name FROM orders o JOIN customers c ON o.customer_id = c.id"
    })).await;
    assert_eq!(st, 200, "{analysis}");
    assert_eq!(analysis["editable"], true);
    assert_eq!(analysis["isJoin"], true);

    // 2. Conditional update dry-run previews without mutating
    let cond_req = json!({
        "table": "orders",
        "updates": [["status", "shipped"]],
        "filters": [{ "column": "status", "operator": "eq", "value": "pending" }],
        "dryRun": true
    });
    let (st, preview) = rig.call(&admin, "db_execute_conditional_update", json!({
        "connId": conn, "req": cond_req
    })).await;
    assert_eq!(st, 200, "{preview}");
    assert_eq!(preview["dryRun"], true);
    assert_eq!(preview["matchedRows"], 2);
    assert_eq!(preview["affectedRows"], 0);

    // 3. Injection payload in whereClause is rejected
    let (st, _) = rig.call(&admin, "db_execute_conditional_update", json!({
        "connId": conn,
        "req": {
            "table": "orders",
            "updates": [["status", "hacked"]],
            "whereClause": "1=1; DROP TABLE orders",
            "dryRun": false
        }
    })).await;
    assert_eq!(st, 400, "SQL injection in whereClause must be rejected");

    // 4. Non-owner Bob cannot access Admin's connection via either new command
    let bob = Rig::client();
    assert_eq!(rig.call(&bob, "auth_register", json!({"username":"wu05-bob","password":"fixture-only-123"})).await.0, 200);
    for (cmd, args) in [
        ("db_analyze_query_editability", json!({"connId": conn, "sql": "SELECT id FROM orders"})),
        ("db_execute_conditional_update", json!({"connId": conn, "req": cond_req})),
    ] {
        let (st, body) = rig.call(&bob, cmd, args).await;
        assert_eq!(st, 400, "{cmd} must reject non-owner: {body}");
        assert_eq!(body["error"], "connection not found");
    }

    // 5. Read-only connection blocks non-dry-run conditional update with ReadOnlyBlocked
    let (st, ro_res) = rig.call(&admin, "db_connect", json!({
        "args": {
            "dbType": "sqlite", "host": ":memory:", "port": 0, "user": "",
            "readOnly": true, "isProduction": true
        }
    })).await;
    assert_eq!(st, 200, "{ro_res}");
    let ro_conn = ro_res["connId"].as_str().unwrap().to_string();
    assert_eq!(rig.call(&admin, "db_unlock_writes", json!({"connId": ro_conn, "durationSecs": 30})).await.0, 200);
    rig.sql(&admin, &ro_conn, "CREATE TABLE t (id INTEGER PRIMARY KEY, v TEXT)").await;
    rig.sql(&admin, &ro_conn, "INSERT INTO t VALUES (1, 'a')").await;
    assert_eq!(rig.call(&admin, "db_lock_writes", json!({"connId": ro_conn})).await.0, 200);
    let (st, ro_err) = rig.call(&admin, "db_execute_conditional_update", json!({
        "connId": ro_conn,
        "req": {
            "table": "t",
            "updates": [["v", "b"]],
            "filters": [{ "column": "id", "operator": "eq", "value": 1 }],
            "dryRun": false
        }
    })).await;
    assert_eq!(st, 400, "{ro_err}");
    assert_eq!(ro_err["kind"], "ReadOnlyBlocked");

    // 6. Real execute updates the 2 matched rows on writable connection
    let (st, applied) = rig.call(&admin, "db_execute_conditional_update", json!({
        "connId": conn,
        "req": {
            "table": "orders",
            "updates": [["status", "shipped"]],
            "filters": [{ "column": "status", "operator": "eq", "value": "pending" }],
            "dryRun": false
        }
    })).await;
    assert_eq!(st, 200, "{applied}");
    assert_eq!(applied["affectedRows"], 2);
    assert_eq!(rig.sql(&admin, &conn, "SELECT COUNT(*) FROM orders WHERE status = 'shipped'").await["rows"][0][0], 2);
}

#[tokio::test]
async fn http_dml_preview_wildcard_and_multi_db_owner_and_readonly_gates() {
    let (rig, admin) = Rig::start().await;

    // 1. Two connections owned by admin: one writable, one read-only.
    let rw_conn = rig.connection(&admin).await;
    rig.sql(&admin, &rw_conn, "CREATE TABLE orders(id INTEGER PRIMARY KEY, region TEXT, amount INTEGER)").await;
    rig.sql(&admin, &rw_conn, "INSERT INTO orders VALUES (1,'east',100),(2,'west',200)").await;

    let (st_ro, ro_val) = rig
        .call(
            &admin,
            "db_connect",
            json!({"args":{"dbType":"sqlite","host":":memory:","port":0,"user":"","readOnly":true}}),
        )
        .await;
    assert_eq!(st_ro, 200, "{ro_val}");
    let ro_conn = ro_val["connId"].as_str().unwrap().to_string();

    // 2. DML change preview is strictly read-only and leaves table untouched.
    let (st_prev, prev) = rig
        .call(
            &admin,
            "db_preview_dml_changes",
            json!({"connId":rw_conn,"sql":"UPDATE orders SET amount = 999 WHERE region = 'east'","maxRows":50}),
        )
        .await;
    assert_eq!(st_prev, 200, "{prev}");
    assert_eq!(prev["operation"], "UPDATE");
    assert_eq!(prev["estimatedRows"], 1);
    assert_eq!(prev["sample"]["rows"], json!([[1, "east", 100]]));
    assert_eq!(
        rig.sql(&admin, &rw_conn, "SELECT amount FROM orders WHERE id = 1").await["rows"],
        json!([[100]])
    );

    // Complex CTE UPDATE is explicitly rejected without executing.
    let (st_cte, _) = rig
        .call(
            &admin,
            "db_preview_dml_changes",
            json!({"connId":rw_conn,"sql":"WITH c AS (SELECT 1) UPDATE orders SET amount = 0"}),
        )
        .await;
    assert_eq!(st_cte, 400);

    // 3. SELECT * wildcard expansion returns dialect-safely quoted columns.
    let (st_exp, exp) = rig
        .call(
            &admin,
            "db_expand_wildcard",
            json!({"connId":rw_conn,"schema":"main","table":"orders"}),
        )
        .await;
    assert_eq!(st_exp, 200, "{exp}");
    assert_eq!(exp["columns"], json!(["id", "region", "amount"]));
    assert_eq!(exp["columnListSql"], r#""id", "region", "amount""#);

    // 4. Multi-DB per-connection read-only gate:
    //    - Read query succeeds on both rw_conn and ro_conn (and includes timing breakdown).
    let (s1, r1) = rig.call(&admin, "db_query", json!({"connId":rw_conn,"sql":"SELECT 1 AS v"})).await;
    let (s2, r2) = rig.call(&admin, "db_query", json!({"connId":ro_conn,"sql":"SELECT 2 AS v"})).await;
    assert_eq!(s1, 200, "{r1}");
    assert_eq!(s2, 200, "{r2}");
    assert!(r1["timing"]["totalMs"].is_number());
    //    - Write query succeeds on rw_conn, MUST be blocked with ReadOnlyBlocked on ro_conn.
    let (sw1, rw1) = rig.call(&admin, "db_query", json!({"connId":rw_conn,"sql":"UPDATE orders SET amount = 150 WHERE id = 1"})).await;
    let (sw2, rw2) = rig.call(&admin, "db_query", json!({"connId":ro_conn,"sql":"CREATE TABLE blocked_tbl(id INT)"})).await;
    assert_eq!(sw1, 200, "{rw1}");
    assert_eq!(sw2, 400, "{rw2}");
    assert_eq!(rw2["kind"], "ReadOnlyBlocked");

    // 5. Multi-DB per-connection ownership gate: Bob cannot query, preview, or expand admin's connections.
    let bob = Rig::client();
    assert_eq!(
        rig.call(&bob, "auth_register", json!({"username":"multi-bob","password":"fixture-only-123"})).await.0,
        200
    );
    let bob_conn = rig.connection(&bob).await;
    let (sb_own, _) = rig.call(&bob, "db_query", json!({"connId":bob_conn,"sql":"SELECT 1"})).await;
    assert_eq!(sb_own, 200);
    for (cmd, payload) in [
        ("db_query", json!({"connId":rw_conn,"sql":"SELECT * FROM orders"})),
        ("db_preview_dml_changes", json!({"connId":rw_conn,"sql":"DELETE FROM orders WHERE id = 1"})),
        ("db_expand_wildcard", json!({"connId":rw_conn,"schema":"main","table":"orders"})),
    ] {
        let (st, body) = rig.call(&bob, cmd, payload).await;
        assert_eq!(st, 400, "{cmd}: {body}");
        assert_eq!(body["error"], "connection not found", "{cmd}: {body}");
    }
}

// ── WU-13: Web streaming export, download token, ZIP/XLSX & task history ────

#[tokio::test]
async fn web_streaming_export_download_and_task_history_workflow() {
    let (rig, admin) = Rig::start().await;
    let conn = rig.connection(&admin).await;

    rig.sql(
        &admin,
        &conn,
        "CREATE TABLE invoices (id INTEGER PRIMARY KEY, snowflake INTEGER, label TEXT)",
    )
    .await;
    rig.sql(
        &admin,
        &conn,
        "INSERT INTO invoices (id, snowflake, label) VALUES \
         (1, 9223372036854775807, 'hello, \"world\"'), \
         (2, 42, 'ok')",
    )
    .await;

    // 1. Streaming CSV export in Web mode ignores client-supplied `path`, issues downloadToken & streams cleanly.
    let (st, exp) = rig
        .call(
            &admin,
            "db_start_export",
            json!({
                "req": {
                    "connId": conn,
                    "database": "main",
                    "schema": "main",
                    "selectedTables": ["invoices"],
                    "format": "csv",
                    "path": "/tmp/should-be-ignored-by-web-server.csv",
                    "consistentSnapshot": true
                },
                "operationId": "op-web-csv-1"
            }),
        )
        .await;
    assert_eq!(st, 200, "db_start_export failed: {exp}");
    assert_eq!(exp["operationId"], "op-web-csv-1");
    assert_eq!(exp["status"], "done");
    assert_eq!(exp["exportedRows"], 2);
    assert!(exp.get("path").is_none() || exp["path"].is_null(), "Web export must never expose server path: {exp}");
    let token = exp["downloadToken"].as_str().expect("downloadToken required");
    assert_eq!(token.len(), 32);
    let url = exp["downloadUrl"].as_str().expect("downloadUrl required");
    assert_eq!(url, format!("/api/db/export-download/{token}"));

    // Download bytes once -> 200 OK with attachment header & RFC 4180 CSV content.
    let dl = admin
        .get(format!("{}{}", rig.base, url))
        .send()
        .await
        .unwrap();
    assert_eq!(dl.status().as_u16(), 200);
    let cd = dl
        .headers()
        .get(reqwest::header::CONTENT_DISPOSITION)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(cd.contains("attachment;"), "expected attachment disposition, got {cd}");
    let body_text = dl.text().await.unwrap();
    assert!(body_text.contains("id,snowflake,label"));
    assert!(body_text.contains("9223372036854775807"));
    assert!(body_text.contains("\"hello, \"\"world\"\"\""));

    // Second GET with same token -> 404 Not Found (one-time download + temp file cleaned up).
    let dl2 = admin
        .get(format!("{}{}", rig.base, url))
        .send()
        .await
        .unwrap();
    assert_eq!(dl2.status().as_u16(), 404);

    // 2. Deflate ZIP + XLSX with bigintAsText & includeColumnComments.
    let (st_zip, exp_zip) = rig
        .call(
            &admin,
            "db_start_export",
            json!({
                "req": {
                    "connId": conn,
                    "database": "main",
                    "schema": "main",
                    "selectedTables": ["invoices"],
                    "format": "xlsx",
                    "zipByTable": true,
                    "bigintAsText": true,
                    "includeColumnComments": true
                }
            }),
        )
        .await;
    assert_eq!(st_zip, 200, "zip+xlsx export failed: {exp_zip}");
    let zip_url = exp_zip["downloadUrl"].as_str().unwrap();
    let zip_bytes = admin
        .get(format!("{}{}", rig.base, zip_url))
        .send()
        .await
        .unwrap()
        .bytes()
        .await
        .unwrap();
    let mut outer = zip::ZipArchive::new(std::io::Cursor::new(zip_bytes)).unwrap();
    let mut xlsx_entry = outer.by_name("invoices.xlsx").unwrap();
    assert_eq!(xlsx_entry.compression(), zip::CompressionMethod::Deflated);
    let mut xlsx_buf = Vec::new();
    std::io::Read::read_to_end(&mut xlsx_entry, &mut xlsx_buf).unwrap();
    let mut wb = zip::ZipArchive::new(std::io::Cursor::new(xlsx_buf)).unwrap();
    let mut sheet = wb.by_name("xl/worksheets/sheet1.xml").unwrap();
    let mut xml = String::new();
    std::io::Read::read_to_string(&mut sheet, &mut xml).unwrap();
    assert!(xml.contains("9223372036854775807"));
    assert!(xml.contains("t=\"inlineStr\""));

    // 3. Task history lists completed jobs and NEVER leaks downloadToken!
    let (st_hist, hist) = rig.call(&admin, "db_task_history_list", json!({})).await;
    assert_eq!(st_hist, 200, "{hist}");
    let hist_str = serde_json::to_string(&hist).unwrap();
    assert!(hist_str.contains("op-web-csv-1"), "history missing completed job: {hist}");
    assert!(!hist_str.contains(token), "task_history_list must NEVER contain downloadToken!");
}

// ── WU-10: Web Server create/alter table workflows, fingerprint drift, ownership & read-only gate ──

#[tokio::test]
async fn http_table_create_and_alter_enforce_fingerprint_ownership_and_readonly() {
    let (rig, admin) = Rig::start().await;
    let rw_conn = rig.connection(&admin).await;

    // 1. Preview & apply visual CREATE TABLE over HTTP `/api/invoke`
    let create_plan = json!({
        "tableName": "ledger",
        "columns": [
            { "name": "id", "dataType": "INTEGER", "nullable": false, "primaryKey": true },
            { "name": "code", "dataType": "TEXT", "nullable": false }
        ],
        "indexes": [
            { "name": "idx_ledger_code", "columns": ["code"], "unique": true }
        ]
    });
    let (st, prev_create) = rig
        .call(
            &admin,
            "db_preview_create_table",
            json!({ "connId": rw_conn, "schema": "main", "plan": create_plan }),
        )
        .await;
    assert_eq!(st, 200, "{prev_create}");
    assert_eq!(prev_create["transactionalDdl"], true);
    assert_eq!(prev_create["statements"].as_array().unwrap().len(), 2);

    let (st, applied_create) = rig
        .call(
            &admin,
            "db_apply_create_table",
            json!({ "connId": rw_conn, "schema": "main", "plan": create_plan }),
        )
        .await;
    assert_eq!(st, 200, "{applied_create}");
    assert_eq!(applied_create["statementsExecuted"], 2);

    rig.sql(&admin, &rw_conn, "INSERT INTO ledger VALUES (1, 'L-01')").await;

    // 2. Preview & apply multi-change ALTER TABLE triggering SQLite safe rebuild
    let alter_plan = json!({
        "modifyColumns": [
            { "originalName": "code", "dataType": "VARCHAR(64)", "nullable": false }
        ],
        "addColumns": [
            { "name": "note", "dataType": "TEXT", "nullable": true }
        ]
    });
    let (st, alter_prev) = rig
        .call(
            &admin,
            "db_preview_table_alter",
            json!({ "connId": rw_conn, "schema": "main", "table": "ledger", "plan": alter_plan }),
        )
        .await;
    assert_eq!(st, 200, "{alter_prev}");
    assert_eq!(alter_prev["requiresRebuild"], true);
    let fp = alter_prev["fingerprint"].as_str().unwrap().to_string();
    assert_eq!(fp.len(), 64);

    // 3. Stale expectedFingerprint returns structured `FingerprintMismatch` without mutating
    let (st, mismatch) = rig
        .call(
            &admin,
            "db_apply_table_alter",
            json!({
                "connId": rw_conn,
                "schema": "main",
                "table": "ledger",
                "plan": alter_plan,
                "expectedFingerprint": "0000000000000000000000000000000000000000000000000000000000000000"
            }),
        )
        .await;
    assert_eq!(st, 400, "{mismatch}");
    assert_eq!(mismatch["kind"], "FingerprintMismatch");

    // 4. Matching expectedFingerprint applies SQLite safe rebuild and keeps data intact
    let (st, alter_applied) = rig
        .call(
            &admin,
            "db_apply_table_alter",
            json!({
                "connId": rw_conn,
                "schema": "main",
                "table": "ledger",
                "plan": alter_plan,
                "expectedFingerprint": fp
            }),
        )
        .await;
    assert_eq!(st, 200, "{alter_applied}");
    assert_eq!(alter_applied["usedRebuild"], true);
    assert_eq!(
        rig.sql(&admin, &rw_conn, "SELECT id, code, note FROM ledger").await["rows"],
        json!([[1, "L-01", null]])
    );

    // 5. Ownership isolation: non-owner Bob is rejected on ALL 4 commands
    let bob = Rig::client();
    assert_eq!(
        rig.call(
            &bob,
            "auth_register",
            json!({"username":"wu10-bob","password":"fixture-only-123"})
        )
        .await
        .0,
        200
    );
    for (cmd, payload) in [
        ("db_preview_create_table", json!({"connId": rw_conn, "schema": "main", "plan": create_plan})),
        ("db_apply_create_table", json!({"connId": rw_conn, "schema": "main", "plan": create_plan})),
        ("db_preview_table_alter", json!({"connId": rw_conn, "schema": "main", "table": "ledger", "plan": alter_plan})),
        ("db_apply_table_alter", json!({"connId": rw_conn, "schema": "main", "table": "ledger", "plan": alter_plan, "expectedFingerprint": fp})),
    ] {
        let (status, body) = rig.call(&bob, cmd, payload).await;
        assert_eq!(status, 400, "{cmd}: {body}");
        assert_eq!(body["error"], "connection not found", "{cmd}: {body}");
    }
}

// ── WU-14: Web multi-encoding / create-new-table / continue-on-error CSV download ──

#[tokio::test]
async fn wu14_web_import_gb18030_create_table_error_csv_download_and_owner_gate() {
    let (rig, admin) = Rig::start().await;
    let conn = rig.connection(&admin).await;

    // 1. Preview GB18030 CSV with inferred columns + db_preview_import_ddl
    let (gb_bytes, _, _) = encoding_rs::GB18030.encode("id,city,amount\n1,杭州𠮷,12.5\n2,深圳,20.0\n");
    let parse_opts = json!({"delimiter": ",", "headerRow": 1, "dataStartRow": 2, "trimValues": false, "emptyStringAsNull": true, "encoding": "gb18030"});
    let (st, pv) = rig
        .call(
            &admin,
            "db_import_preview_bytes",
            json!({"fileName": "cities.csv", "dataBase64": STANDARD.encode(&gb_bytes), "parseOptions": parse_opts, "dbType": "sqlite"}),
        )
        .await;
    assert_eq!(st, 200, "{pv}");
    assert_eq!(pv["rows"][0][1], "杭州𠮷");
    let inferred = pv["inferredColumns"].clone();
    let (st_ddl, ddl) = rig
        .call(
            &admin,
            "db_preview_import_ddl",
            json!({"connId": conn, "schema": "main", "table": "web_cities", "columns": inferred}),
        )
        .await;
    assert_eq!(st_ddl, 200, "{ddl}");
    assert!(ddl.as_str().unwrap().contains("CREATE TABLE"));

    // 2. Import with targetMode=createNewTable
    let (st_imp, imp) = rig
        .call(
            &admin,
            "db_import_table_bytes",
            json!({
                "connId": conn,
                "schema": "main",
                "table": "web_cities",
                "fileName": "cities.csv",
                "dataBase64": STANDARD.encode(&gb_bytes),
                "mappings": [],
                "mode": "append",
                "targetMode": "createNewTable",
                "createColumns": inferred,
                "parseOptions": parse_opts,
                "sourceFingerprint": pv["sourceFingerprint"]
            }),
        )
        .await;
    assert_eq!(st_imp, 200, "{imp}");
    assert_eq!(imp["createdTable"], true);
    assert_eq!(imp["rowsImported"], 2);
    assert_eq!(
        rig.sql(&admin, &conn, "SELECT city FROM web_cities ORDER BY id").await["rows"],
        json!([["杭州𠮷"], ["深圳"]])
    );

    // 3. continueOnError collects failed rows & issues owner-scoped errorCsvDownloadUrl
    rig.sql(&admin, &conn, "CREATE TABLE uniq_tbl (id INTEGER PRIMARY KEY, label TEXT)").await;
    rig.sql(&admin, &conn, "INSERT INTO uniq_tbl VALUES (1, 'seed')").await;
    let err_csv_src = b"id,label\n1,dup\n2,ok\n";
    let (st_p2, p2) = rig
        .call(
            &admin,
            "db_import_preview_bytes",
            json!({"fileName": "err.csv", "dataBase64": STANDARD.encode(err_csv_src)}),
        )
        .await;
    assert_eq!(st_p2, 200);
    let (st_coe, coe) = rig
        .call(
            &admin,
            "db_import_table_bytes",
            json!({
                "connId": conn,
                "table": "uniq_tbl",
                "fileName": "err.csv",
                "dataBase64": STANDARD.encode(err_csv_src),
                "mappings": [
                    {"sourceColumn": "id", "targetColumn": "id"},
                    {"sourceColumn": "label", "targetColumn": "label"}
                ],
                "mode": "append",
                "continueOnError": true,
                "parseOptions": p2["parseOptions"],
                "sourceFingerprint": p2["sourceFingerprint"]
            }),
        )
        .await;
    assert_eq!(st_coe, 200, "{coe}");
    assert_eq!(coe["rowsImported"], 1);
    assert_eq!(coe["rowsFailed"], 1);
    let dl_url = coe["errorCsvDownloadUrl"].as_str().expect("errorCsvDownloadUrl");

    // Non-owner Bob cannot download admin's error CSV or call db_preview_import_ddl on admin's conn
    let bob = Rig::client();
    assert_eq!(
        rig.call(&bob, "auth_register", json!({"username": "wu14-bob", "password": "fixture-only-123"})).await.0,
        200
    );
    let bob_dl = bob.get(format!("{}{}", rig.base, dl_url)).send().await.unwrap();
    assert_eq!(bob_dl.status().as_u16(), 403);
    let (st_bob_ddl, _) = rig
        .call(&bob, "db_preview_import_ddl", json!({"connId": conn, "table": "x", "columns": inferred}))
        .await;
    assert_eq!(st_bob_ddl, 400);

    // Admin downloads error CSV once, second attempt is 404
    let ok_dl = admin.get(format!("{}{}", rig.base, dl_url)).send().await.unwrap();
    assert_eq!(ok_dl.status().as_u16(), 200);
    let body = ok_dl.text().await.unwrap();
    assert!(body.contains("row_number,error,id,label"));
    assert!(body.contains("dup"));
    let again = admin.get(format!("{}{}", rig.base, dl_url)).send().await.unwrap();
    assert_eq!(again.status().as_u16(), 404);
}
