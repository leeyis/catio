//! End-to-end tests for WU-02 `GuardedDriver` full-path read-only gate,
//! temporary write unlock lifecycle, per-connId isolation, disconnect revocation,
//! non-SQL engine fail-closed classification, manual transaction auto-rollback,
//! and Web Server `/api/invoke` write branches.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use base64::{engine::general_purpose::STANDARD as B64, Engine};
use catio_lib::db::driver::{
    connect, ConnectArgs, Driver, ErRelation, TableInfo, TableStructure,
};
use catio_lib::db::manager::ConnManager;
use catio_lib::db::query_session::{TransactionAction, TransactionState};
use catio_lib::db::safety::{ConnectionSafetyConfig, ConnectionSafetyState, GuardedDriver};
use catio_lib::db::{result::QueryResult, DatabaseType, DbError};
use catio_lib::server::{build_router, AppState};
use serde_json::{json, Value};

fn sqlite_args(read_only: bool) -> ConnectArgs {
    ConnectArgs {
        db_type: DatabaseType::Sqlite,
        host: ":memory:".into(),
        port: 0,
        user: String::new(),
        read_only,
        is_production: read_only,
        ..Default::default()
    }
}

struct StubNonSqlDriver {
    db: DatabaseType,
}

#[async_trait]
impl Driver for StubNonSqlDriver {
    fn db_type(&self) -> DatabaseType {
        self.db
    }
    async fn test(&self) -> Result<String, DbError> {
        Ok("stub-1.0".into())
    }
    async fn query(&self, _sql: &str, _max_rows: u32) -> Result<QueryResult, DbError> {
        Ok(QueryResult {
            binary_cells: vec![],
            large_values: vec![],
            columns: vec![],
            rows: vec![],
            rows_affected: Some(1),
            truncated: false,
            ..Default::default()
        })
    }
    async fn list_schemas(&self) -> Result<Vec<String>, DbError> {
        Ok(vec!["default".into()])
    }
    async fn list_tables(&self, _schema: &str) -> Result<Vec<TableInfo>, DbError> {
        Ok(vec![])
    }
    async fn table_structure(&self, _schema: &str, _table: &str) -> Result<TableStructure, DbError> {
        Err(DbError::Unsupported("stub".into()))
    }
    async fn er_relations(&self, _schema: &str) -> Result<Vec<ErRelation>, DbError> {
        Ok(vec![])
    }
}

async fn start_web() -> String {
    let tmp = tempfile::tempdir().unwrap();
    let state = AppState::new(tmp.path().to_path_buf(), tmp.path().join("data")).unwrap();
    std::mem::forget(tmp);
    let addr: SocketAddr = ([127, 0, 0, 1], 0).into();
    let listener = tokio::net::TcpListener::bind(addr).await.unwrap();
    let bound = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, build_router(state)).await.unwrap();
    });
    format!("http://{bound}")
}

fn jar() -> reqwest::Client {
    reqwest::Client::builder().cookie_store(true).build().unwrap()
}

async fn invoke(cl: &reqwest::Client, base: &str, cmd: &str, args: Value) -> (u16, Value) {
    let res = cl
        .post(format!("{base}/api/invoke"))
        .json(&json!({ "cmd": cmd, "args": args }))
        .send()
        .await
        .unwrap();
    let status = res.status().as_u16();
    (status, res.json::<Value>().await.unwrap_or(Value::Null))
}

#[tokio::test]
async fn guarded_driver_blocks_sql_and_non_sql_writes_and_respects_unlock_lifecycle() {
    let mgr = ConnManager::default();
    let raw_a = connect(&sqlite_args(false)).await.unwrap();
    raw_a
        .query("CREATE TABLE items (id INTEGER PRIMARY KEY, name TEXT)", 0)
        .await
        .unwrap();
    raw_a
        .query("INSERT INTO items VALUES (1, 'seed')", 0)
        .await
        .unwrap();

    // Two distinct connIds (same engine / read-only protected) must NEVER share unlock state.
    let raw_b = connect(&sqlite_args(false)).await.unwrap();
    raw_b
        .query("CREATE TABLE items (id INTEGER PRIMARY KEY, name TEXT)", 0)
        .await
        .unwrap();

    let ro_cfg = ConnectionSafetyConfig {
        read_only: true,
        is_production: true,
        ..Default::default()
    };
    mgr.insert_with_config("conn-a".into(), raw_a, ro_cfg.clone(), None)
        .await;
    mgr.insert_with_config("conn-b".into(), raw_b, ro_cfg, None)
        .await;

    // Reads are allowed while locked
    let read_res = mgr
        .query("conn-a", "SELECT * FROM items", 10, None, None, None)
        .await
        .expect("SELECT must pass on read-only connection");
    assert_eq!(read_res.rows.len(), 1);

    // Table-driven SQL write & bypass payloads must ALL return ReadOnlyBlocked while locked
    let blocked_sqls = [
        "INSERT INTO items VALUES (2, 'x')",
        "UPDATE items SET name = 'hacked' WHERE id = 1",
        "DELETE FROM items WHERE id = 1",
        "DROP TABLE items",
        "SELECT 1; DELETE FROM items",
        "/* SELECT 1 */ DELETE FROM items",
        "WITH d AS (DELETE FROM items RETURNING *) SELECT * FROM d",
        "PRAGMA foreign_keys = OFF",
    ];
    for sql in blocked_sqls {
        let err = mgr
            .query("conn-a", sql, 10, None, None, None)
            .await
            .expect_err(&format!("expected ReadOnlyBlocked for `{sql}`"));
        assert!(
            matches!(err, DbError::ReadOnlyBlocked { ref conn_id, .. } if conn_id == "conn-a"),
            "expected ReadOnlyBlocked for `{sql}`, got {err:?}"
        );
    }

    // Forked query session inherits the exact same read-only lock!
    let sess = mgr.open_query_session("conn-a").await.unwrap();
    let fork_err = mgr
        .query_in_session(
            "conn-a",
            "INSERT INTO items VALUES (9, 'forked')",
            10,
            None,
            None,
            None,
            Some(&sess.id),
        )
        .await
        .expect_err("forked query session must inherit read-only guard");
    assert!(matches!(fork_err, DbError::ReadOnlyBlocked { .. }), "got {fork_err:?}");

    let tx_err = mgr
        .query_session_transaction("conn-a", &sess.id, TransactionAction::Begin)
        .await
        .expect_err("BEGIN must be blocked while read-only locked");
    assert!(matches!(tx_err, DbError::ReadOnlyBlocked { .. }), "got {tx_err:?}");

    // Unlock conn-a for 2 seconds -> conn-a writes (and forked session) succeed, conn-b stays LOCKED!
    let unlocked = mgr
        .unlock_writes("conn-a", 2, Some("hotfix".into()))
        .await
        .expect("unlock conn-a");
    assert!(unlocked.unlocked);
    assert!(unlocked.remaining_secs >= 1);

    mgr.query(
        "conn-a",
        "INSERT INTO items VALUES (2, 'allowed-during-unlock')",
        0,
        None,
        None,
        None,
    )
    .await
    .expect("write on unlocked conn-a must succeed");

    // conn-b is STILL blocked (zero cross-connId contamination)
    let err_b = mgr
        .query("conn-b", "INSERT INTO items VALUES (2, 'blocked')", 0, None, None, None)
        .await
        .expect_err("conn-b must remain locked when only conn-a is unlocked");
    assert!(
        matches!(err_b, DbError::ReadOnlyBlocked { ref conn_id, .. } if conn_id == "conn-b"),
        "got {err_b:?}"
    );

    // Wait for 2s unlock lease to expire -> automatically re-locks!
    tokio::time::sleep(Duration::from_millis(2200)).await;
    let state_after = mgr.write_unlock_state("conn-a").await.unwrap();
    assert!(!state_after.unlocked, "grant must auto-expire after 2s");
    let reblocked = mgr
        .query("conn-a", "INSERT INTO items VALUES (3, 'after-expiry')", 0, None, None, None)
        .await
        .expect_err("writes must be blocked again after expiry");
    assert!(matches!(reblocked, DbError::ReadOnlyBlocked { .. }), "got {reblocked:?}");

    // Unlock again then disconnect -> active grant is immediately revoked!
    let safety_handle = mgr.safety_state("conn-a").await.unwrap();
    mgr.unlock_writes("conn-a", 60, Some("before-disconnect".into()))
        .await
        .unwrap();
    assert!(safety_handle.has_active_unlock());
    assert!(mgr.remove("conn-a").await);
    assert!(
        !safety_handle.has_active_unlock(),
        "disconnect must immediately revoke active write unlock grant"
    );
}

#[tokio::test]
async fn guarded_driver_blocks_non_sql_writes_for_redis_mongo_and_elasticsearch() {
    let cases: Vec<(DatabaseType, &[&str], &[&str])> = vec![
        (
            DatabaseType::Redis,
            &["GET user:1", "HGETALL order:1", "CONFIG GET maxmemory"],
            &["SET user:1 hacked", "DEL user:1", "FLUSHALL", "EVAL 'return 1' 0"],
        ),
        (
            DatabaseType::Mongodb,
            &[
                "db.orders.find({status: 'paid'})",
                "db.orders.aggregate([{$match: {status: 'paid'}}])",
            ],
            &[
                "db.orders.insertOne({a: 1})",
                "db.orders.deleteMany({})",
                "db.orders.aggregate([{$out: 'evil'}])",
                "db.orders.aggregate([{$merge: {into: 'evil'}}])",
            ],
        ),
        (
            DatabaseType::Elasticsearch,
            &[
                "GET /orders/_search",
                "POST /orders/_search\n{\"query\":{\"match_all\":{}}}",
                "POST /_sql\n{\"query\":\"SELECT * FROM orders\"}",
                "SELECT * FROM orders",
            ],
            &[
                "POST /_bulk\n{}",
                "POST /orders/_doc\n{\"a\":1}",
                "PUT /orders/_doc/1\n{\"a\":1}",
                "DELETE /orders",
            ],
        ),
    ];

    for (db, allowed_reads, blocked_writes) in cases {
        let safety = ConnectionSafetyState::new(
            format!("ro-{db:?}"),
            ConnectionSafetyConfig {
                read_only: true,
                is_production: true,
                ..Default::default()
            },
        );
        let guarded = GuardedDriver::new(Arc::new(StubNonSqlDriver { db }), safety);

        for read in allowed_reads {
            guarded
                .query(read, 10)
                .await
                .unwrap_or_else(|e| panic!("{db:?} read `{read}` should be allowed, got {e:?}"));
        }
        for write in blocked_writes {
            let err = guarded
                .query(write, 10)
                .await
                .expect_err(&format!("{db:?} write `{write}` must be blocked"));
            assert!(
                matches!(err, DbError::ReadOnlyBlocked { .. }),
                "{db:?} write `{write}` expected ReadOnlyBlocked, got {err:?}"
            );
        }
    }
}

#[tokio::test]
async fn guarded_driver_allows_read_only_cypher_and_blocks_cypher_writes() {
    let safety = ConnectionSafetyState::new(
        "ro-neo4j".into(),
        ConnectionSafetyConfig {
            read_only: true,
            is_production: true,
            ..Default::default()
        },
    );
    let guarded = GuardedDriver::new(Arc::new(StubNonSqlDriver { db: DatabaseType::Jdbc }), safety);

    for read in [
        "MATCH (n) RETURN n LIMIT 10",
        "OPTIONAL MATCH (n:User) WHERE n.created_at > '2024-01-01' RETURN n.offset LIMIT 5",
        "RETURN 1 AS ok",
        "UNWIND [1, 2, 3] AS x RETURN x",
    ] {
        guarded
            .query(read, 10)
            .await
            .unwrap_or_else(|e| panic!("read-only Cypher `{read}` must be allowed, got {e:?}"));
    }

    for write in [
        "CREATE (n:Test {name: 'x'})",
        "MATCH (n) DETACH DELETE n",
        "MATCH (n) SET n.a = 1",
        "MATCH (n) REMOVE n.a RETURN n",
        "CALL dbms.components() YIELD name RETURN name",
        "LOAD CSV FROM 'file:///etc/passwd' AS row RETURN row",
    ] {
        let err = guarded
            .query(write, 10)
            .await
            .expect_err(&format!("mutating Cypher `{write}` must be blocked"));
        assert!(
            matches!(err, DbError::ReadOnlyBlocked { .. }),
            "mutating Cypher `{write}` expected ReadOnlyBlocked, got {err:?}"
        );
    }
}

#[tokio::test]
async fn web_server_all_write_routes_enforce_read_only_gate() {
    let base = start_web().await;
    let admin = jar();
    invoke(
        &admin,
        &base,
        "auth_bootstrap",
        json!({ "username": "admin", "password": "secret123" }),
    )
    .await;

    // Source (writable) + Target (readOnly: true) SQLite :memory: connections
    let (st, src_body) = invoke(
        &admin,
        &base,
        "db_connect",
        json!({
            "args": { "dbType": "sqlite", "host": ":memory:", "port": 0, "user": "" },
            "name": "src-mem"
        }),
    )
    .await;
    assert_eq!(st, 200, "{src_body}");
    let src_conn = src_body["connId"].as_str().unwrap().to_string();

    let (st, ro_body) = invoke(
        &admin,
        &base,
        "db_connect",
        json!({
            "args": {
                "dbType": "sqlite",
                "host": ":memory:",
                "port": 0,
                "user": "",
                "readOnly": true,
                "isProduction": true
            },
            "name": "prod-ro"
        }),
    )
    .await;
    assert_eq!(st, 200, "{ro_body}");
    let ro_conn = ro_body["connId"].as_str().unwrap().to_string();

    // Seed `orders` on the read-only connection via an explicit temporary unlock -> lock cycle
    // (initScript can no longer bypass the read-only gate).
    let (st, _) = invoke(
        &admin,
        &base,
        "db_unlock_writes",
        json!({ "connId": ro_conn, "durationSecs": 30, "reason": "test-seed" }),
    )
    .await;
    assert_eq!(st, 200);
    let (st, _) = invoke(
        &admin,
        &base,
        "db_query",
        json!({ "connId": ro_conn, "sql": "CREATE TABLE orders (id INTEGER PRIMARY KEY, status TEXT)" }),
    )
    .await;
    assert_eq!(st, 200);
    let (st, _) = invoke(
        &admin,
        &base,
        "db_query",
        json!({ "connId": ro_conn, "sql": "INSERT INTO orders VALUES (1, 'open')" }),
    )
    .await;
    assert_eq!(st, 200);
    let (st, _) = invoke(&admin, &base, "db_lock_writes", json!({ "connId": ro_conn })).await;
    assert_eq!(st, 200);

    // Seed source table for transfer test
    invoke(
        &admin,
        &base,
        "db_query",
        json!({ "connId": src_conn, "sql": "CREATE TABLE orders (id INTEGER PRIMARY KEY, status TEXT)" }),
    )
    .await;
    invoke(
        &admin,
        &base,
        "db_query",
        json!({ "connId": src_conn, "sql": "INSERT INTO orders VALUES (10, 'new')" }),
    )
    .await;
    invoke(
        &admin,
        &base,
        "db_query",
        json!({ "connId": src_conn, "sql": "CREATE TABLE diff_ro_probe (id INTEGER PRIMARY KEY)" }),
    )
    .await;
    let (st, diff_snap) = invoke(
        &admin,
        &base,
        "db_prepare_schema_diff",
        json!({
            "sourceConnId": src_conn,
            "sourceSchema": "main",
            "targetConnId": ro_conn,
            "targetSchema": "main"
        }),
    )
    .await;
    assert_eq!(st, 200, "prepare schema diff against read-only target should succeed: {diff_snap}");
    let diff_id = diff_snap["diffId"].as_str().unwrap().to_string();
    let (st, diff_plan) = invoke(
        &admin,
        &base,
        "db_build_schema_sync_plan",
        json!({
            "diffId": diff_id,
            "selectedObjectIds": ["table:diff_ro_probe"],
            "enableRollback": true
        }),
    )
    .await;
    assert_eq!(st, 200, "build schema sync plan should succeed: {diff_plan}");
    let diff_plan_id = diff_plan["planId"].as_str().unwrap().to_string();
    let diff_fp = diff_plan["targetFingerprint"].as_str().unwrap().to_string();

    // WU-15: Plan a multi-object transfer into read-only target (planning is read-only -> 200 OK)
    let (st, tr_plan) = invoke(
        &admin,
        &base,
        "db_plan_transfer",
        json!({
            "req": {
                "sourceConnId": src_conn,
                "sourceSchema": "main",
                "targetConnId": ro_conn,
                "targetSchema": "main",
                "objects": [{ "name": "orders", "kind": "table", "strategy": "dataOnly" }],
                "mode": "append"
            }
        }),
    )
    .await;
    assert_eq!(st, 200, "db_plan_transfer against read-only target should succeed: {tr_plan}");
    let tr_plan_id = tr_plan["planId"].as_str().unwrap().to_string();
    let tr_fp = tr_plan["targetFingerprint"].as_str().unwrap().to_string();

    // Preview CSV & SQL files first so fingerprint checks pass and only ReadOnlyBlocked triggers
    let csv_b64 = B64.encode("id,status\n2,paid\n");
    let (st, imp_prev) = invoke(
        &admin,
        &base,
        "db_import_preview_bytes",
        json!({ "fileName": "orders.csv", "dataBase64": csv_b64 }),
    )
    .await;
    assert_eq!(st, 200, "{imp_prev}");
    let imp_fp = imp_prev["sourceFingerprint"].as_str().unwrap().to_string();

    let sql_b64 = B64.encode("INSERT INTO orders VALUES (3, 'sqlfile');");
    let (st, sql_prev) = invoke(
        &admin,
        &base,
        "db_sql_file_preview_bytes",
        json!({ "connId": ro_conn, "fileName": "seed.sql", "dataBase64": sql_b64 }),
    )
    .await;
    assert_eq!(st, 200, "{sql_prev}");
    let sql_fp = sql_prev["fingerprint"].as_str().unwrap().to_string();

    let (st, sess) = invoke(
        &admin,
        &base,
        "db_open_query_session",
        json!({ "connId": ro_conn }),
    )
    .await;
    assert_eq!(st, 200, "{sess}");
    let sess_id = sess["id"].as_str().unwrap().to_string();

    // Table-driven check across EVERY Web Server write branch
    let write_routes: Vec<(&str, Value)> = vec![
        ("db_query", json!({ "connId": ro_conn, "sql": "DELETE FROM orders WHERE id = 1" })),
        (
            "db_apply_edits",
            json!({
                "connId": ro_conn,
                "reqs": [{
                    "table": "orders",
                    "kind": "update",
                    "pk": [["id", 1]],
                    "cells": [["status", "closed"]]
                }]
            }),
        ),
        (
            "db_exec_batch",
            json!({ "connId": ro_conn, "statements": ["UPDATE orders SET status = 'x' WHERE id = 1"] }),
        ),
        (
            "db_drop_object",
            json!({ "connId": ro_conn, "objectType": "TABLE", "name": "orders" }),
        ),
        (
            "db_drop_table_child_object",
            json!({ "connId": ro_conn, "objectType": "INDEX", "table": "orders", "name": "idx_none" }),
        ),
        (
            "db_rename_object",
            json!({ "connId": ro_conn, "objectType": "TABLE", "oldName": "orders", "newName": "orders_2" }),
        ),
        (
            "db_truncate_table",
            json!({ "connId": ro_conn, "table": "orders" }),
        ),
        (
            "db_duplicate_table_structure",
            json!({ "connId": ro_conn, "source": "orders", "target": "orders_copy" }),
        ),
        (
            "db_save_object_source",
            json!({ "connId": ro_conn, "kind": "view", "name": "v_orders", "source": "CREATE VIEW v_orders AS SELECT * FROM orders" }),
        ),
        (
            "db_import_table_bytes",
            json!({
                "connId": ro_conn,
                "table": "orders",
                "fileName": "orders.csv",
                "dataBase64": csv_b64,
                "mappings": [
                    { "sourceColumn": "id", "targetColumn": "id" },
                    { "sourceColumn": "status", "targetColumn": "status" }
                ],
                "mode": "append",
                "sourceFingerprint": imp_fp
            }),
        ),
        (
            "db_transfer_table",
            json!({
                "sourceConnId": src_conn,
                "sourceTable": "orders",
                "targetConnId": ro_conn,
                "targetTable": "orders",
                "mappings": [
                    { "sourceColumn": "id", "targetColumn": "id" },
                    { "sourceColumn": "status", "targetColumn": "status" }
                ],
                "mode": "append"
            }),
        ),
        (
            "db_run_sql_file_bytes",
            json!({
                "connId": ro_conn,
                "fileName": "seed.sql",
                "dataBase64": sql_b64,
                "executionId": "exec-ro-1",
                "expectedFingerprint": sql_fp
            }),
        ),
        (
            "db_query_session_transaction",
            json!({ "connId": ro_conn, "querySessionId": sess_id, "action": "begin" }),
        ),
        (
            "db_execute_conditional_update",
            json!({
                "connId": ro_conn,
                "req": {
                    "table": "orders",
                    "updates": [["status", "closed"]],
                    "filters": [{ "column": "id", "operator": "eq", "value": 1 }],
                    "dryRun": false
                }
            }),
        ),
        // WU-09: All 11 new management/write commands MUST enforce the read-only gate!
        (
            "db_create_database",
            json!({ "connId": ro_conn, "name": "ro_new_db" }),
        ),
        (
            "db_drop_database",
            json!({ "connId": ro_conn, "name": "ro_old_db" }),
        ),
        (
            "db_alter_database",
            json!({ "connId": ro_conn, "name": "ro_old_db", "newName": "ro_renamed_db" }),
        ),
        (
            "db_attach_database",
            json!({ "connId": ro_conn, "path": ":memory:", "alias": "ro_aux" }),
        ),
        (
            "db_create_schema",
            json!({ "connId": ro_conn, "name": "ro_new_schema" }),
        ),
        (
            "db_drop_schema",
            json!({ "connId": ro_conn, "name": "ro_old_schema" }),
        ),
        (
            "db_empty_table",
            json!({ "connId": ro_conn, "table": "orders" }),
        ),
        (
            "db_duplicate_table_with_data",
            json!({ "connId": ro_conn, "source": "orders", "target": "orders_full_copy" }),
        ),
        (
            "db_refresh_materialized_view",
            json!({ "connId": ro_conn, "name": "mv_orders" }),
        ),
        (
            "db_vacuum_table",
            json!({ "connId": ro_conn, "table": "orders" }),
        ),
        (
            "db_execute_procedure",
            json!({ "connId": ro_conn, "name": "sp_orders", "params": [] }),
        ),
        // WU-11: Schema Diff deploy MUST enforce the WU-02 read-only gate!
        (
            "db_deploy_schema_sync",
            json!({
                "diffId": diff_id,
                "planId": diff_plan_id,
                "expectedTargetFingerprint": diff_fp
            }),
        ),
        // WU-10: Table create & multi-change alter MUST enforce the read-only gate!
        (
            "db_apply_create_table",
            json!({
                "connId": ro_conn,
                "schema": "main",
                "plan": {
                    "tableName": "ro_created_tbl",
                    "columns": [{ "name": "id", "dataType": "INTEGER", "nullable": false, "primaryKey": true }]
                }
            }),
        ),
        (
            "db_apply_table_alter",
            json!({
                "connId": ro_conn,
                "schema": "main",
                "table": "orders",
                "plan": {
                    "addColumns": [{ "name": "note", "dataType": "TEXT", "nullable": true }]
                },
                "expectedFingerprint": "any-fp-blocked-before-write"
            }),
        ),
        // WU-15: Multi-object transfer & query-result transfer MUST enforce the WU-02 read-only gate!
        (
            "db_start_transfer",
            json!({
                "planId": tr_plan_id,
                "expectedTargetFingerprint": tr_fp,
                "operationId": "op-ro-transfer-1"
            }),
        ),
        (
            "db_transfer_query_result",
            json!({
                "req": {
                    "targetConnId": ro_conn,
                    "targetSchema": "main",
                    "targetTable": "ro_qr_out",
                    "createTable": true,
                    "mode": "append",
                    "columns": [{ "name": "id", "typeName": "integer" }],
                    "rows": [[1]]
                },
                "operationId": "op-ro-qr-1"
            }),
        ),
        // WU-14: Multi-file SQL execution MUST enforce the read-only gate!
        (
            "db_run_sql_files_bytes",
            json!({
                "connId": ro_conn,
                "executionId": "exec-ro-multi-1",
                "files": [{
                    "fileName": "seed.sql",
                    "dataBase64": sql_b64,
                    "expectedFingerprint": sql_fp
                }]
            }),
        ),
    ];

    for (cmd, args) in write_routes {
        let (st, body) = invoke(&admin, &base, cmd, args).await;
        assert_eq!(st, 400, "route `{cmd}` must fail with 400 while read-only locked: {body}");
        assert_eq!(
            body["kind"], "ReadOnlyBlocked",
            "route `{cmd}` must return kind=ReadOnlyBlocked: {body}"
        );
    }

    // Unlock via Web RPC -> write succeeds -> lock via Web RPC -> blocked again
    let (st, unlock_state) = invoke(
        &admin,
        &base,
        "db_unlock_writes",
        json!({ "connId": ro_conn, "durationSecs": 10, "reason": "web-maintenance" }),
    )
    .await;
    assert_eq!(st, 200, "{unlock_state}");
    assert_eq!(unlock_state["unlocked"], true);

    let (st, upd) = invoke(
        &admin,
        &base,
        "db_query",
        json!({ "connId": ro_conn, "sql": "UPDATE orders SET status = 'paid' WHERE id = 1" }),
    )
    .await;
    assert_eq!(st, 200, "write after unlock must succeed: {upd}");

    let (st, locked) = invoke(&admin, &base, "db_lock_writes", json!({ "connId": ro_conn })).await;
    assert_eq!(st, 200, "{locked}");
    assert_eq!(locked["unlocked"], false);

    let (st, blocked_again) = invoke(
        &admin,
        &base,
        "db_query",
        json!({ "connId": ro_conn, "sql": "DELETE FROM orders WHERE id = 1" }),
    )
    .await;
    assert_eq!(st, 400);
    assert_eq!(blocked_again["kind"], "ReadOnlyBlocked");
}

#[tokio::test]
async fn manual_transaction_timeout_auto_rolls_back_despite_session_pings() {
    let mgr = ConnManager::default();
    let raw = connect(&sqlite_args(false)).await.unwrap();
    raw.query("CREATE TABLE tx_guard (id INTEGER PRIMARY KEY)", 0)
        .await
        .unwrap();

    let cfg = ConnectionSafetyConfig {
        manual_transaction_timeout_secs: Some(1),
        ..Default::default()
    };
    mgr.insert_with_config("tx-conn".into(), raw, cfg, None)
        .await;

    let sess = mgr.open_query_session("tx-conn").await.unwrap();
    mgr.query_session_transaction("tx-conn", &sess.id, TransactionAction::Begin)
        .await
        .unwrap();
    mgr.query_in_session(
        "tx-conn",
        "INSERT INTO tx_guard VALUES (42)",
        0,
        None,
        None,
        None,
        Some(&sess.id),
    )
    .await
    .unwrap();

    // Keep pinging the session — ping MUST NOT extend `tx_started_at`!
    for _ in 0..5 {
        tokio::time::sleep(Duration::from_millis(400)).await;
        let _ = mgr.touch_query_session("tx-conn", &sess.id).await;
    }

    let status = mgr.query_session_status("tx-conn", &sess.id).await.unwrap();
    assert_eq!(
        status.transaction_state,
        TransactionState::AutoRolledBack,
        "manual transaction must auto-rollback and report AutoRolledBack even with pings"
    );

    // Uncommitted row must be rolled back on the real SQLite database
    let cnt = mgr
        .query("tx-conn", "SELECT COUNT(*) FROM tx_guard", 1, None, None, None)
        .await
        .unwrap();
    assert_eq!(cnt.rows[0][0], json!(0));
}

#[tokio::test]
async fn sqlserver_mtls_fails_closed_with_unsupported() {
    let args = ConnectArgs {
        db_type: DatabaseType::Sqlserver,
        host: "127.0.0.1".into(),
        port: 1433,
        user: "sa".into(),
        ssl: true,
        client_cert_path: Some("/tmp/client.crt".into()),
        client_key_path: Some("/tmp/client.key".into()),
        ..Default::default()
    };
    let err = connect(&args).await.err().expect("sqlserver mTLS must fail closed");
    assert!(
        matches!(err, DbError::Unsupported(_)),
        "expected DbError::Unsupported for sqlserver mTLS, got {err:?}"
    );
}

// ── WU-12: db_apply_data_compare_sync read-only gate (Desktop Core + Web) ────

#[tokio::test]
async fn data_compare_apply_sync_enforces_read_only_gate_desktop_and_web() {
    use catio_lib::db::data_compare::{
        apply_data_compare_sync_core, build_data_compare_sync_sql_core, run_batch_compare_core,
        BatchCompareRequest, BatchCompareTableSpec,
    };

    // 1. Desktop Core: read_only=true target blocks apply_data_compare_sync_core
    let mgr = ConnManager::default();
    let src_raw = connect(&sqlite_args(false)).await.unwrap();
    src_raw.query("CREATE TABLE orders (id INTEGER PRIMARY KEY, status TEXT)", 0).await.unwrap();
    src_raw.query("INSERT INTO orders VALUES (1, 'paid')", 0).await.unwrap();
    let tgt_raw = connect(&sqlite_args(false)).await.unwrap();
    tgt_raw.query("CREATE TABLE orders (id INTEGER PRIMARY KEY, status TEXT)", 0).await.unwrap();
    tgt_raw.query("INSERT INTO orders VALUES (1, 'pending')", 0).await.unwrap();

    mgr.insert("ro-cmp-src".into(), Arc::from(src_raw)).await;
    mgr.insert_with_config(
        "ro-cmp-tgt".into(),
        Arc::from(tgt_raw),
        ConnectionSafetyConfig {
            read_only: true,
            is_production: true,
            ..Default::default()
        },
        None,
    )
    .await;

    let cmp = run_batch_compare_core(
        &mgr,
        None,
        BatchCompareRequest {
            source_conn_id: "ro-cmp-src".into(),
            source_schema: "main".into(),
            target_conn_id: "ro-cmp-tgt".into(),
            target_schema: "main".into(),
            tables: vec![BatchCompareTableSpec {
                source_table: "orders".into(),
                ..Default::default()
            }],
            ..Default::default()
        },
        None,
        None,
        None,
    )
    .await
    .expect("read-only compare must succeed");

    // Previewing SQL is read-only and must succeed even while target is read-only locked.
    let preview = build_data_compare_sync_sql_core(&mgr, None, true, &cmp.compare_id, None)
        .await
        .expect("build sync sql preview must succeed on read-only target");
    assert_eq!(preview.statements.len(), 1);

    // Applying sync MUST be blocked by WU-02 read-only gate!
    let blocked = apply_data_compare_sync_core(&mgr, None, true, &cmp.compare_id, None, None, None, None)
        .await
        .expect_err("apply_data_compare_sync_core must fail with ReadOnlyBlocked");
    assert!(
        matches!(blocked, DbError::ReadOnlyBlocked { ref conn_id, .. } if conn_id == "ro-cmp-tgt"),
        "expected ReadOnlyBlocked, got {blocked:?}"
    );

    // Target row must remain untouched
    let row = mgr.query("ro-cmp-tgt", "SELECT status FROM orders WHERE id = 1", 1, None, None, None).await.unwrap();
    assert_eq!(row.rows[0][0], json!("pending"));

    // Unlock target -> apply succeeds!
    mgr.unlock_writes("ro-cmp-tgt", 60, Some("approved sync".into())).await.unwrap();
    let ok = apply_data_compare_sync_core(&mgr, None, true, &cmp.compare_id, None, None, None, None)
        .await
        .expect("apply must succeed after unlock");
    assert_eq!(ok.affected_rows, 1);
    let row2 = mgr.query("ro-cmp-tgt", "SELECT status FROM orders WHERE id = 1", 1, None, None, None).await.unwrap();
    assert_eq!(row2.rows[0][0], json!("paid"));

    // 2. Web `/api/invoke`: db_apply_data_compare_sync enforces command-level ReadOnlyBlocked
    let base = start_web().await;
    let admin = jar();
    invoke(&admin, &base, "auth_bootstrap", json!({ "username": "admin", "password": "secret123" })).await;

    let (st, s_res) = invoke(&admin, &base, "db_connect", json!({
        "args": { "dbType": "sqlite", "host": ":memory:", "port": 0, "user": "", "ssl": false }
    })).await;
    assert_eq!(st, 200, "{s_res}");
    let web_src = s_res["connId"].as_str().unwrap().to_string();

    let (st, t_res) = invoke(&admin, &base, "db_connect", json!({
        "args": { "dbType": "sqlite", "host": ":memory:", "port": 0, "user": "", "ssl": false, "readOnly": true, "isProduction": true }
    })).await;
    assert_eq!(st, 200, "{t_res}");
    let web_tgt = t_res["connId"].as_str().unwrap().to_string();

    invoke(&admin, &base, "db_query", json!({ "connId": web_src, "sql": "CREATE TABLE items (id INTEGER PRIMARY KEY, v TEXT)" })).await;
    invoke(&admin, &base, "db_query", json!({ "connId": web_src, "sql": "INSERT INTO items VALUES (1, 'new')" })).await;

    invoke(&admin, &base, "db_unlock_writes", json!({ "connId": web_tgt, "durationSecs": 30 })).await;
    invoke(&admin, &base, "db_query", json!({ "connId": web_tgt, "sql": "CREATE TABLE items (id INTEGER PRIMARY KEY, v TEXT)" })).await;
    invoke(&admin, &base, "db_query", json!({ "connId": web_tgt, "sql": "INSERT INTO items VALUES (1, 'old')" })).await;
    invoke(&admin, &base, "db_lock_writes", json!({ "connId": web_tgt })).await;

    let (st, w_cmp) = invoke(&admin, &base, "db_data_compare_batch", json!({
        "req": {
            "sourceConnId": web_src,
            "sourceSchema": "main",
            "targetConnId": web_tgt,
            "targetSchema": "main",
            "tables": [{ "sourceTable": "items" }]
        }
    })).await;
    assert_eq!(st, 200, "{w_cmp}");
    let compare_id = w_cmp["compareId"].as_str().unwrap().to_string();

    let (st_block, block_body) = invoke(&admin, &base, "db_apply_data_compare_sync", json!({
        "compareId": compare_id
    })).await;
    assert_eq!(st_block, 400, "web db_apply_data_compare_sync must block when readOnly=true: {block_body}");
    assert_eq!(block_body["kind"], "ReadOnlyBlocked");

    invoke(&admin, &base, "db_unlock_writes", json!({ "connId": web_tgt, "durationSecs": 30 })).await;
    let (st_ok, ok_body) = invoke(&admin, &base, "db_apply_data_compare_sync", json!({
        "compareId": compare_id
    })).await;
    assert_eq!(st_ok, 200, "web db_apply_data_compare_sync must pass after unlock: {ok_body}");
    assert_eq!(ok_body["affectedRows"], 1);
}

#[tokio::test]
async fn wu14_guarded_driver_blocks_copy_in_and_bulk_import_while_read_only() {
    use catio_lib::db::driver::BulkImportRequest;
    use tokio_util::sync::CancellationToken;

    let raw = connect(&sqlite_args(false)).await.unwrap();
    let safety = ConnectionSafetyState::new(
        "ro-bulk-conn".into(),
        ConnectionSafetyConfig {
            read_only: true,
            is_production: true,
            ..Default::default()
        },
    );
    let guarded = GuardedDriver::new(raw, safety);

    let copy_err = guarded
        .copy_in("COPY t FROM STDIN", vec![bytes::Bytes::from_static(b"1\ta\n")], CancellationToken::new())
        .await
        .unwrap_err();
    assert!(
        matches!(copy_err, DbError::ReadOnlyBlocked { ref conn_id, .. } if conn_id == "ro-bulk-conn"),
        "expected ReadOnlyBlocked for copy_in, got {copy_err:?}"
    );

    let bulk_err = guarded
        .bulk_import(
            &BulkImportRequest {
                schema: Some("public".into()),
                table: "orders".into(),
                columns: vec!["id".into()],
                truncate_first: false,
                create_table_ddl: None,
                rows: vec![vec![json!(1)]],
                binary_cells: vec![],
            },
            CancellationToken::new(),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(bulk_err, DbError::ReadOnlyBlocked { ref conn_id, .. } if conn_id == "ro-bulk-conn"),
        "expected ReadOnlyBlocked for bulk_import, got {bulk_err:?}"
    );
}

#[tokio::test]
async fn init_script_cannot_bypass_read_only_gate_but_allows_safe_session_config() {
    let base = start_web().await;
    let admin = jar();
    invoke(
        &admin,
        &base,
        "auth_bootstrap",
        json!({ "username": "admin", "password": "secret123" }),
    )
    .await;

    // Seed a sandboxed SQLite file db with an `orders` table so a failed read-only connect
    // proves the table was NOT mutated by a malicious `initScript`.
    let (st, seed_body) = invoke(
        &admin,
        &base,
        "db_connect",
        json!({
            "args": { "dbType": "sqlite", "host": "init_guard.db", "port": 0, "user": "" }
        }),
    )
    .await;
    assert_eq!(st, 200, "{seed_body}");
    let seed_conn = seed_body["connId"].as_str().unwrap().to_string();
    let (st, _) = invoke(
        &admin,
        &base,
        "db_query",
        json!({ "connId": seed_conn, "sql": "CREATE TABLE orders (id INTEGER PRIMARY KEY, status TEXT)" }),
    )
    .await;
    assert_eq!(st, 200);
    let (st, _) = invoke(
        &admin,
        &base,
        "db_query",
        json!({ "connId": seed_conn, "sql": "INSERT INTO orders VALUES (1, 'open')" }),
    )
    .await;
    assert_eq!(st, 200);

    // Malicious write initScripts MUST be blocked with ReadOnlyBlocked on readOnly: true!
    for bad_init in [
        "DELETE FROM orders",
        "CREATE TABLE pwned(id INT)",
        "PRAGMA busy_timeout; DELETE FROM orders",
        "PRAGMA foreign_keys = OFF",
    ] {
        let (st, body) = invoke(
            &admin,
            &base,
            "db_connect",
            json!({
                "args": {
                    "dbType": "sqlite",
                    "host": "init_guard.db",
                    "port": 0,
                    "user": "",
                    "readOnly": true,
                    "isProduction": true,
                    "initScript": bad_init
                }
            }),
        )
        .await;
        assert_eq!(st, 400, "malicious initScript `{bad_init}` must be rejected: {body}");
        assert_eq!(body["kind"], "ReadOnlyBlocked", "expected ReadOnlyBlocked for `{bad_init}`: {body}");
    }

    // Verify `orders` row is STILL intact and `pwned` table does NOT exist!
    let (st, rows) = invoke(
        &admin,
        &base,
        "db_query",
        json!({ "connId": seed_conn, "sql": "SELECT COUNT(*) FROM orders" }),
    )
    .await;
    assert_eq!(st, 200, "{rows}");
    assert_eq!(rows["rows"][0][0], json!(1), "orders row must remain untouched");

    // Safe read-only PRAGMA initScript MUST be allowed!
    let (st, ok_body) = invoke(
        &admin,
        &base,
        "db_connect",
        json!({
            "args": {
                "dbType": "sqlite",
                "host": "init_guard.db",
                "port": 0,
                "user": "",
                "readOnly": true,
                "isProduction": true,
                "initScript": "PRAGMA busy_timeout"
            }
        }),
    )
    .await;
    assert_eq!(st, 200, "safe read-only initScript `PRAGMA busy_timeout` must pass: {ok_body}");

    // Safe session `SET search_path TO public` must pass validation, while `SET GLOBAL` / write SQL fails!
    let pg_stub = StubNonSqlDriver { db: DatabaseType::Postgres };
    let mut pg_ok_args = ConnectArgs {
        db_type: DatabaseType::Postgres,
        read_only: true,
        init_script: Some("SET search_path TO public".into()),
        ..Default::default()
    };
    catio_lib::db::commands::run_init_script(&pg_stub, &pg_ok_args)
        .await
        .expect("safe `SET search_path TO public` must be allowed on read_only Postgres");

    pg_ok_args.init_script = Some("SET search_path TO public; DELETE FROM orders".into());
    let pg_bad = catio_lib::db::commands::run_init_script(&pg_stub, &pg_ok_args)
        .await
        .expect_err("mixed safe + write init_script must be blocked");
    assert!(matches!(pg_bad, DbError::ReadOnlyBlocked { .. }), "got {pg_bad:?}");

    // Non-SQL Redis init_script: write blocked, read allowed
    let redis_stub = StubNonSqlDriver { db: DatabaseType::Redis };
    let redis_bad_args = ConnectArgs {
        db_type: DatabaseType::Redis,
        read_only: true,
        init_script: Some("FLUSHALL".into()),
        ..Default::default()
    };
    let redis_err = catio_lib::db::commands::run_init_script(&redis_stub, &redis_bad_args)
        .await
        .expect_err("Redis FLUSHALL init_script must be blocked when read_only=true");
    assert!(matches!(redis_err, DbError::ReadOnlyBlocked { .. }), "got {redis_err:?}");
}

#[tokio::test]
async fn production_databases_fallback_default_database_and_apply_edits_all_schemas() {
    let base = start_web().await;
    let admin = jar();
    invoke(
        &admin,
        &base,
        "auth_bootstrap",
        json!({ "username": "admin", "password": "secret123" }),
    )
    .await;

    // 1. read_only=false, is_production=true, database=Some("prod_db"), production_databases=["prod_db"]
    let (st, prod_body) = invoke(
        &admin,
        &base,
        "db_connect",
        json!({
            "args": {
                "dbType": "sqlite",
                "host": ":memory:",
                "port": 0,
                "user": "",
                "readOnly": false,
                "isProduction": true,
                "database": "prod_db",
                "productionDatabases": ["prod_db"]
            }
        }),
    )
    .await;
    assert_eq!(st, 200, "{prod_body}");
    let prod_conn = prod_body["connId"].as_str().unwrap().to_string();

    // Seed table while temporarily unlocked
    let (st, _) = invoke(
        &admin,
        &base,
        "db_unlock_writes",
        json!({ "connId": prod_conn, "durationSecs": 30 }),
    )
    .await;
    assert_eq!(st, 200);
    invoke(&admin, &base, "db_query", json!({ "connId": prod_conn, "sql": "CREATE TABLE orders (id INTEGER PRIMARY KEY, status TEXT)" })).await;
    invoke(&admin, &base, "db_query", json!({ "connId": prod_conn, "sql": "INSERT INTO orders VALUES (1, 'open')" })).await;
    invoke(&admin, &base, "db_lock_writes", json!({ "connId": prod_conn })).await;

    // query("DELETE ...") with namespace=None MUST fall back to default_database ("prod_db") -> ReadOnlyBlocked!
    let (st, del_err) = invoke(
        &admin,
        &base,
        "db_query",
        json!({ "connId": prod_conn, "sql": "DELETE FROM orders WHERE id = 1" }),
    )
    .await;
    assert_eq!(st, 400, "DELETE with default_database in productionDatabases must be blocked: {del_err}");
    assert_eq!(del_err["kind"], "ReadOnlyBlocked", "{del_err}");

    // exec_batch MUST also fall back to default_database -> ReadOnlyBlocked!
    let (st, batch_err) = invoke(
        &admin,
        &base,
        "db_exec_batch",
        json!({ "connId": prod_conn, "statements": ["DELETE FROM orders WHERE id = 1"] }),
    )
    .await;
    assert_eq!(st, 400, "exec_batch with default_database in productionDatabases must be blocked: {batch_err}");
    assert_eq!(batch_err["kind"], "ReadOnlyBlocked", "{batch_err}");

    // 2. db_apply_edits where 1st item targets `staging` and 2nd item targets `prod_db`
    //    even on a connection whose default database is `staging` (not in productionDatabases)!
    let (st, stg_body) = invoke(
        &admin,
        &base,
        "db_connect",
        json!({
            "args": {
                "dbType": "sqlite",
                "host": ":memory:",
                "port": 0,
                "user": "",
                "readOnly": false,
                "isProduction": true,
                "database": "staging",
                "productionDatabases": ["prod_db"]
            }
        }),
    )
    .await;
    assert_eq!(st, 200, "{stg_body}");
    let stg_conn = stg_body["connId"].as_str().unwrap().to_string();

    let (st, edit_err) = invoke(
        &admin,
        &base,
        "db_apply_edits",
        json!({
            "connId": stg_conn,
            "reqs": [
                {
                    "schema": "staging",
                    "table": "orders",
                    "kind": "update",
                    "pk": [["id", 1]],
                    "cells": [["status", "ok"]]
                },
                {
                    "schema": "prod_db",
                    "table": "orders",
                    "kind": "update",
                    "pk": [["id", 1]],
                    "cells": [["status", "pwned"]]
                }
            ]
        }),
    )
    .await;
    assert_eq!(st, 400, "db_apply_edits must check ALL req schemas, not only first: {edit_err}");
    assert_eq!(edit_err["kind"], "ReadOnlyBlocked", "{edit_err}");
}

#[tokio::test]
async fn db_unlock_writes_verifies_in_memory_password_digest() {
    let base = start_web().await;
    let admin = jar();
    invoke(
        &admin,
        &base,
        "auth_bootstrap",
        json!({ "username": "admin", "password": "secret123" }),
    )
    .await;

    let (st, ro_body) = invoke(
        &admin,
        &base,
        "db_connect",
        json!({
            "args": {
                "dbType": "sqlite",
                "host": ":memory:",
                "port": 0,
                "user": "ops",
                "secret": "CorrectHorseBattery99!",
                "savePassword": false,
                "readOnly": true,
                "isProduction": true
            }
        }),
    )
    .await;
    assert_eq!(st, 200, "{ro_body}");
    let conn_id = ro_body["connId"].as_str().unwrap().to_string();

    // 1. Wrong password "x" MUST fail with AuthFailed and keep connection locked!
    let (st, wrong_pw) = invoke(
        &admin,
        &base,
        "db_unlock_writes",
        json!({
            "connId": conn_id,
            "durationSecs": 60,
            "reason": "attempt",
            "password": "x"
        }),
    )
    .await;
    assert_eq!(st, 400, "wrong unlock password must fail: {wrong_pw}");
    assert_eq!(wrong_pw["kind"], "AuthFailed", "{wrong_pw}");

    let (st, state_locked) = invoke(&admin, &base, "db_write_unlock_state", json!({ "connId": conn_id })).await;
    assert_eq!(st, 200);
    assert_eq!(state_locked["unlocked"], false, "connection must stay locked after bad password");

    // 2. Omitting password when savePassword=false MUST also fail with AuthFailed!
    let (st, missing_pw) = invoke(
        &admin,
        &base,
        "db_unlock_writes",
        json!({
            "connId": conn_id,
            "durationSecs": 60,
            "reason": "omit-bypass"
        }),
    )
    .await;
    assert_eq!(st, 400, "missing password when savePassword=false must fail: {missing_pw}");
    assert_eq!(missing_pw["kind"], "AuthFailed", "{missing_pw}");

    // 3. Correct password unlocks writes!
    let (st, ok_unlock) = invoke(
        &admin,
        &base,
        "db_unlock_writes",
        json!({
            "connId": conn_id,
            "durationSecs": 60,
            "reason": "verified",
            "password": "CorrectHorseBattery99!"
        }),
    )
    .await;
    assert_eq!(st, 200, "correct password must unlock writes: {ok_unlock}");
    assert_eq!(ok_unlock["unlocked"], true);
}
