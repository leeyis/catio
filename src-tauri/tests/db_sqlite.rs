use catio_lib::db::driver::{connect, ConnectArgs};
use catio_lib::db::dml::{build_update, CellEdit};
use catio_lib::db::DatabaseType;

fn mem_args() -> ConnectArgs {
    ConnectArgs {
        db_type: DatabaseType::Sqlite,
        host: ":memory:".into(),
        port: 0,
        user: String::new(),
        database: None,
        driver_profile: None,
        options: None,
        secret: None,
        ssl: false,
        ssl_mode: None,
        ca_cert_path: None,
        ssl_reject_unauthorized: None, transport: None, tls_server_name: None,
        ..Default::default()
    }
}

#[tokio::test]
async fn sqlite_roundtrip_and_introspect() {
    let drv = connect(&mem_args()).await.expect("connect");
    drv.query("CREATE TABLE t (id INTEGER PRIMARY KEY, name TEXT, email TEXT UNIQUE)", 1).await.unwrap();
    drv.query("INSERT INTO t (name, email) VALUES ('alice', 'alice@example.com'), ('bob', 'bob@example.com')", 1).await.unwrap();
    let r = drv.query("SELECT id, name FROM t ORDER BY id", 100).await.unwrap();
    assert_eq!(r.columns.len(), 2);
    assert_eq!(r.rows.len(), 2);
    assert_eq!(r.rows[0][1], serde_json::json!("alice"));
    let st = drv.table_structure("main", "t").await.unwrap();
    assert!(st.columns.iter().any(|c| c.name == "id" && c.key == "PK"));
    // UNIQUE constraint on a non-PK column must be annotated as "UNI"
    assert!(st.columns.iter().any(|c| c.name == "email" && c.key == "UNI"),
        "expected email column to have key=UNI, got: {:?}",
        st.columns.iter().find(|c| c.name == "email"));
}

#[tokio::test]
async fn sqlite_edit_roundtrip() {
    let drv = connect(&mem_args()).await.unwrap();
    drv.query("CREATE TABLE t (id INTEGER PRIMARY KEY, name TEXT)", 1).await.unwrap();
    drv.query("INSERT INTO t (id, name) VALUES (1, 'old')", 1).await.unwrap();
    // build_update uses double-quote ident for SQLite: "main"."t"
    let sql = build_update(
        DatabaseType::Sqlite,
        Some("main"),
        "t",
        &[("id".into(), serde_json::json!(1))],
        &[CellEdit { column: "name".into(), new_value: serde_json::json!("new") }],
    );
    drv.query(&sql, 0).await.unwrap();
    let r = drv.query("SELECT name FROM t WHERE id = 1", 1).await.unwrap();
    assert_eq!(r.rows[0][0], serde_json::json!("new"));
}

#[tokio::test]
async fn sqlite_2mib_blob_chunked_sha256_and_disconnect_cleanup() {
    use base64::Engine as _;
    use catio_lib::db::large_value::DEFAULT_LARGE_VALUE_THRESHOLD;
    use catio_lib::db::manager::ConnManager;
    use catio_lib::db::DbError;
    use ring::digest::{digest, SHA256};

    const BLOB_SIZE: usize = 2 * 1024 * 1024;
    const CHUNK_SIZE: u64 = 64 * 1024;
    let payload: Vec<u8> = (0..BLOB_SIZE).map(|i| ((i.wrapping_mul(131).wrapping_add(17)) & 0xff) as u8).collect();
    let expected_sha = digest(&SHA256, &payload);
    let mut hex_literal = String::with_capacity(payload.len() * 2);
    for b in &payload {
        use std::fmt::Write;
        let _ = write!(&mut hex_literal, "{b:02x}");
    }

    let drv = connect(&mem_args()).await.expect("connect");
    drv.query("CREATE TABLE blobs (id INTEGER PRIMARY KEY, data BLOB)", 0).await.unwrap();
    drv.query(&format!("INSERT INTO blobs (id, data) VALUES (1, X'{hex_literal}')"), 0).await.unwrap();

    // Data integrity red line: raw Driver::query & Driver::table_data return full untruncated payload.
    let raw_query = drv.query("SELECT id, data FROM blobs WHERE id = 1", 10).await.unwrap();
    assert!(raw_query.large_values.is_empty());
    let raw_hex = raw_query.rows[0][1].as_str().unwrap();
    assert_eq!(raw_hex.len(), 2 + BLOB_SIZE * 2);

    let mut ui_res = drv.table_data(Some("main"), "blobs", 10, 0).await.unwrap();
    assert_eq!(ui_res.rows[0][1].as_str().unwrap().len(), 2 + BLOB_SIZE * 2);

    let mgr = ConnManager::default();
    let conn_id = "conn-sqlite-2m".to_string();
    mgr.insert(conn_id.clone(), std::sync::Arc::from(drv)).await;

    // UI exit externalization truncates preview and registers a 128-bit CSPRNG handle.
    mgr.externalize_large_values(&conn_id, None, &mut ui_res, DEFAULT_LARGE_VALUE_THRESHOLD);
    assert_eq!(ui_res.large_values.len(), 1);
    let lv = &ui_res.large_values[0];
    assert_eq!(lv.row, 0);
    assert_eq!(lv.column, 1);
    assert_eq!(lv.value_ref.byte_length, BLOB_SIZE as u64);
    assert!(lv.value_ref.is_binary);
    assert!(lv.value_ref.handle_id.len() >= 32);
    assert!(ui_res.rows[0][1].as_str().unwrap().len() < 1024, "preview in UI result must be truncated");

    // Reassemble 2 MiB via 64 KiB chunks and verify SHA-256 matches 100%.
    let mut assembled = Vec::with_capacity(BLOB_SIZE);
    let mut offset = 0u64;
    let mut chunks = 0usize;
    loop {
        let chunk = mgr
            .read_large_value_chunk(&conn_id, None, &lv.value_ref.handle_id, offset, CHUNK_SIZE)
            .expect("chunk read");
        assert_eq!(chunk.offset, offset);
        assert_eq!(chunk.total_bytes, BLOB_SIZE as u64);
        let decoded = base64::engine::general_purpose::STANDARD
            .decode(&chunk.data_base64)
            .expect("base64 chunk");
        assert_eq!(decoded.len() as u64, chunk.length);
        assembled.extend_from_slice(&decoded);
        offset += chunk.length;
        chunks += 1;
        if !chunk.has_more {
            break;
        }
    }
    assert_eq!(chunks, 32);
    assert_eq!(assembled.len(), BLOB_SIZE);
    assert_eq!(digest(&SHA256, &assembled).as_ref(), expected_sha.as_ref());

    // After disconnect (`mgr.remove`), reading the old handleId returns NotFound.
    assert!(mgr.remove(&conn_id).await);
    let err = mgr
        .read_large_value_chunk(&conn_id, None, &lv.value_ref.handle_id, 0, CHUNK_SIZE)
        .unwrap_err();
    assert!(matches!(err, DbError::NotFound(_)), "expected NotFound after disconnect, got {err:?}");
}

#[tokio::test]
async fn sqlite_dual_mode_search_data_structure_and_cancel() {
    use catio_lib::db::manager::ConnManager;

    let drv = connect(&mem_args()).await.expect("connect");
    drv.query(
        "CREATE TABLE orders (id INTEGER PRIMARY KEY, note TEXT, customer_code TEXT)",
        0,
    )
    .await
    .unwrap();
    drv.query(
        "CREATE TABLE refunds (id INTEGER PRIMARY KEY, reason TEXT)",
        0,
    )
    .await
    .unwrap();
    drv.query(
        "INSERT INTO orders (id, note, customer_code) VALUES (1, 'VIP20 promo', 'C100'), (2, 'VIP20 renewal', 'C101'), (3, 'regular', 'C102')",
        0,
    )
    .await
    .unwrap();
    drv.query(
        "INSERT INTO refunds (id, reason) VALUES (1, 'VIP20 duplicate charge')",
        0,
    )
    .await
    .unwrap();

    let mgr = ConnManager::default();
    let conn_id = "conn-sqlite-search".to_string();
    mgr.insert(conn_id.clone(), std::sync::Arc::from(drv)).await;

    // 1. Data search finds hits across tables and respects limit_per_table budget.
    let data_res = mgr
        .search_data(&conn_id, Some("main"), "VIP20", None, 1, Some("search-1"))
        .await
        .expect("search_data");
    assert!(!data_res.cancelled);
    assert_eq!(data_res.hits.len(), 2);
    let orders_hit = data_res.hits.iter().find(|h| h.table == "orders").unwrap();
    assert_eq!(orders_hit.matched_rows, 1);
    assert!(orders_hit.matched_columns.contains(&"note".to_string()));

    // 2. Early cancel via `cancel_metadata` cancels `search_data` cleanly.
    mgr.cancel_metadata(&conn_id, "search-cancel-1")
        .await
        .expect("cancel_metadata");
    let cancelled = mgr
        .search_data(
            &conn_id,
            Some("main"),
            "VIP20",
            None,
            20,
            Some("search-cancel-1"),
        )
        .await
        .expect("cancelled search_data");
    assert!(cancelled.cancelled);
    assert!(cancelled.hits.is_empty());

    // 3. Structure search finds both tables and columns across the database.
    let struct_res = mgr
        .search_structure(&conn_id, Some("main"), "customer_code", Some("struct-1"))
        .await
        .expect("search_structure");
    assert!(!struct_res.cancelled);
    assert!(struct_res
        .items
        .iter()
        .any(|it| it.object_name == "orders" && it.column_name.as_deref() == Some("customer_code")));
}

#[tokio::test]
async fn sqlite_column_distinct_values_includes_null_caps_at_200_and_blocks_injection() {
    use catio_lib::db::commands::column_distinct_values_core;
    use catio_lib::db::dialect::MAX_DISTINCT_VALUES_LIMIT;

    let drv = connect(&mem_args()).await.expect("connect");
    drv.query("CREATE TABLE events (id INTEGER PRIMARY KEY, status TEXT, score INT)", 0)
        .await
        .unwrap();
    drv.query(
        "INSERT INTO events (id, status, score) VALUES (1, 'paid', 100), (2, 'paid', 200), (3, 'pending', 50), (4, NULL, 10), (5, NULL, 20)",
        0,
    )
    .await
    .unwrap();

    // Includes NULL bucket with accurate counts and supports safe WHERE filter.
    let res = column_distinct_values_core(drv.as_ref(), Some("main"), "events", "status", None, 50)
        .await
        .expect("distinct values");
    assert!(!res.truncated);
    assert_eq!(res.items.len(), 3);
    assert!(res.items.iter().any(|b| b.value == serde_json::json!("paid") && b.count == 2));
    assert!(res.items.iter().any(|b| b.value.is_null() && b.count == 2));
    assert!(res.items.iter().any(|b| b.value == serde_json::json!("pending") && b.count == 1));

    let filtered = column_distinct_values_core(
        drv.as_ref(),
        Some("main"),
        "events",
        "status",
        Some("score >= 100"),
        50,
    )
    .await
    .expect("filtered distinct values");
    assert_eq!(filtered.items.len(), 1);
    assert_eq!(filtered.items[0].value, serde_json::json!("paid"));
    assert_eq!(filtered.items[0].count, 2);

    // Injection attempts must be rejected before executing any query.
    for malicious in [
        "1=1; DROP TABLE events",
        "1=1 -- bypass",
        "1=1 /* bypass */",
        "1=1) UNION SELECT sql, 1 FROM sqlite_master WHERE (1=1",
        "1=1; DELETE FROM events",
    ] {
        let err = column_distinct_values_core(
            drv.as_ref(),
            Some("main"),
            "events",
            "status",
            Some(malicious),
            50,
        )
        .await
        .expect_err(&format!("must reject injection: {malicious}"));
        let msg = err.to_string();
        assert!(!msg.is_empty());
    }
    // Verify table remained untouched.
    let check = drv.query("SELECT COUNT(*) FROM events", 1).await.unwrap();
    assert_eq!(check.rows[0][0], serde_json::json!(5));

    // Hard 200-item cap even when caller requests 500.
    drv.query("CREATE TABLE high_card (tag TEXT)", 0).await.unwrap();
    let mut vals = Vec::with_capacity(235);
    for i in 0..235 {
        vals.push(format!("('tag_{i:03}')"));
    }
    drv.query(&format!("INSERT INTO high_card (tag) VALUES {}", vals.join(",")), 0)
        .await
        .unwrap();
    let capped = column_distinct_values_core(drv.as_ref(), Some("main"), "high_card", "tag", None, 500)
        .await
        .expect("capped distinct values");
    assert_eq!(capped.limit, MAX_DISTINCT_VALUES_LIMIT);
    assert_eq!(capped.items.len(), 200);
    assert!(capped.truncated, "expected truncated=true when >200 distinct values exist");
}

#[tokio::test]
async fn sqlite_native_ddl_check_partial_index_deps_stats_and_attach_db() {
    use catio_lib::db::native_ddl::{object_dependencies_for, table_stats_for};

    let drv = connect(&mem_args()).await.expect("connect");
    drv.query(
        "CREATE TABLE parents (id INTEGER PRIMARY KEY, code TEXT NOT NULL)",
        0,
    )
    .await
    .unwrap();
    drv.query(
        "CREATE TABLE items (\
            id INTEGER PRIMARY KEY, \
            parent_id INTEGER REFERENCES parents(id), \
            price REAL NOT NULL CONSTRAINT chk_price CHECK (price >= 0), \
            sku TEXT\
         ) WITHOUT ROWID",
        0,
    )
    .await
    .unwrap();
    drv.query(
        "CREATE UNIQUE INDEX idx_items_sku_active ON items (sku DESC) WHERE sku IS NOT NULL",
        0,
    )
    .await
    .unwrap();
    drv.query(
        "CREATE VIEW v_expensive_items AS SELECT id, price FROM items WHERE price > 10",
        0,
    )
    .await
    .unwrap();
    drv.query(
        "CREATE TRIGGER trg_items_ins AFTER INSERT ON items BEGIN SELECT 1; END",
        0,
    )
    .await
    .unwrap();
    drv.query("INSERT INTO parents VALUES (1, 'P1')", 0).await.unwrap();
    drv.query("INSERT INTO items VALUES (1, 1, 25.5, 'SKU-1'), (2, 1, 5.0, NULL)", 0)
        .await
        .unwrap();

    // 1. TableStructure includes CHECK constraints, structured index column_defs & partial predicate, and options.
    let st = drv.table_structure("main", "items").await.unwrap();
    assert!(
        st.constraints.iter().any(|c| c.kind == "CHECK" && c.name == "chk_price" && c.expression.contains("price >= 0")),
        "expected CHECK constraint, got: {:?}",
        st.constraints
    );
    let sku_idx = st
        .indexes
        .iter()
        .find(|i| i.name == "idx_items_sku_active")
        .expect("partial unique index");
    assert_eq!(sku_idx.predicate.as_deref(), Some("sku IS NOT NULL"));
    assert_eq!(sku_idx.column_defs.len(), 1);
    assert_eq!(sku_idx.column_defs[0].name, "sku");
    assert_eq!(sku_idx.column_defs[0].order.as_deref(), Some("DESC"));
    assert_eq!(sku_idx.column_defs[0].nullable, Some(true));
    assert!(
        st.options.as_ref().is_some_and(|o| o.storage_parameters.iter().any(|p| p == "WITHOUT ROWID")),
        "expected WITHOUT ROWID in options: {:?}",
        st.options
    );

    // 2. Native DDL includes CHECK, index, trigger, and toggles WITHOUT ROWID with include_storage.
    let ddl_full = drv.table_ddl("main", "items", true).await.unwrap();
    assert_eq!(ddl_full.source, "native");
    assert!(ddl_full.ddl.contains("WITHOUT ROWID"), "{}", ddl_full.ddl);
    assert!(ddl_full.ddl.contains("CHECK (price >= 0)"), "{}", ddl_full.ddl);
    assert!(ddl_full.ddl.contains("idx_items_sku_active"), "{}", ddl_full.ddl);
    assert!(ddl_full.ddl.contains("trg_items_ins"), "{}", ddl_full.ddl);

    let ddl_no_storage = drv.table_ddl("main", "items", false).await.unwrap();
    assert_eq!(ddl_no_storage.source, "native");
    assert!(!ddl_no_storage.ddl.to_ascii_uppercase().contains("WITHOUT ROWID"), "{}", ddl_no_storage.ddl);

    // 3. Dependencies & stats.
    let deps = object_dependencies_for(drv.as_ref(), "main", "items", Some("TABLE"))
        .await
        .unwrap();
    assert!(
        deps.iter().any(|d| d.direction == "depends_on" && d.name == "parents"),
        "expected FK dependency on parents: {deps:?}"
    );
    assert!(
        deps.iter().any(|d| d.direction == "referenced_by" && d.name == "v_expensive_items"),
        "expected view dependency: {deps:?}"
    );
    assert!(
        deps.iter().any(|d| d.direction == "referenced_by" && d.name == "trg_items_ins"),
        "expected trigger dependency: {deps:?}"
    );

    let stats = table_stats_for(drv.as_ref(), "main", "items").await.unwrap();
    assert_eq!(stats.row_count_estimate, Some(2));

    // 4. ATTACH DATABASE shows up in list_schemas.
    drv.query("ATTACH DATABASE ':memory:' AS \"aux_mem\"", 0).await.unwrap();
    let schemas = drv.list_schemas().await.unwrap();
    assert!(schemas.iter().any(|s| s == "aux_mem"), "expected aux_mem in {schemas:?}");
}

#[tokio::test]
async fn wu11_dual_sqlite_schema_diff_deploy_zero_diff_rollback_and_toctou_mismatch() {
    use catio_lib::db::manager::ConnManager;
    use catio_lib::db::schema_diff_runner::{
        build_schema_sync_plan_core, deploy_schema_sync_core, prepare_schema_diff_core,
    };
    use catio_lib::db::DbError;

    let mgr = ConnManager::default();
    let src = connect(&mem_args()).await.unwrap();
    let tgt = connect(&mem_args()).await.unwrap();

    // Seed SOURCE SQLite: parent table, self-referencing FK table, child table, index, view, trigger
    src.query("CREATE TABLE customers (id INTEGER PRIMARY KEY, name TEXT NOT NULL)", 0)
        .await
        .unwrap();
    src.query(
        "CREATE TABLE categories (id INTEGER PRIMARY KEY, parent_id INTEGER REFERENCES categories(id), title TEXT NOT NULL)",
        0,
    )
    .await
    .unwrap();
    src.query(
        "CREATE TABLE orders (id INTEGER PRIMARY KEY, customer_id INTEGER NOT NULL REFERENCES customers(id), amount REAL NOT NULL DEFAULT 0, note TEXT)",
        0,
    )
    .await
    .unwrap();
    src.query("CREATE INDEX idx_orders_customer ON orders (customer_id)", 0)
        .await
        .unwrap();
    src.query(
        "CREATE VIEW v_orders_summary AS SELECT id, customer_id, amount FROM orders",
        0,
    )
    .await
    .unwrap();
    src.query(
        "CREATE TRIGGER trg_orders_ins AFTER INSERT ON orders BEGIN SELECT 1; END",
        0,
    )
    .await
    .unwrap();

    // Seed TARGET SQLite: customers matches, orders has legacy_note (to drop) & lacks note, plus obsolete_audit (to drop)
    tgt.query("CREATE TABLE customers (id INTEGER PRIMARY KEY, name TEXT NOT NULL)", 0)
        .await
        .unwrap();
    tgt.query(
        "CREATE TABLE orders (id INTEGER PRIMARY KEY, customer_id INTEGER NOT NULL REFERENCES customers(id), amount REAL NOT NULL DEFAULT 0, legacy_note TEXT)",
        0,
    )
    .await
    .unwrap();
    tgt.query("CREATE TABLE obsolete_audit (id INTEGER PRIMARY KEY, detail TEXT)", 0)
        .await
        .unwrap();

    mgr.insert("sqlite-src".into(), src.clone()).await;
    mgr.insert("sqlite-tgt".into(), tgt.clone()).await;

    // 1. Prepare diff (self-referencing FK on categories MUST succeed!)
    let snap = prepare_schema_diff_core(&mgr, None, "sqlite-src", "main", "sqlite-tgt", "main", None)
        .await
        .expect("schema diff should succeed");
    assert!(snap.objects.iter().any(|o| o.id == "table:categories"));
    assert!(snap.objects.iter().any(|o| o.id == "table:orders" && o.destructive));
    assert!(snap.objects.iter().any(|o| o.id == "table:obsolete_audit" && o.destructive));
    assert!(snap.objects.iter().any(|o| o.id == "index:orders.idx_orders_customer"));
    assert!(snap.objects.iter().any(|o| o.id == "view:v_orders_summary"));
    assert!(snap.objects.iter().any(|o| o.id == "trigger:orders.trg_orders_ins"));

    // 2. Build server-side cached sync + rollback plan
    let all_ids: Vec<String> = snap.objects.iter().map(|o| o.id.clone()).collect();
    let plan = build_schema_sync_plan_core(&mgr, None, true, &snap.diff_id, all_ids, true)
        .await
        .expect("plan build should succeed");
    assert!(!plan.ordered_statements.is_empty());
    assert!(!plan.rollback_statements.is_empty());
    assert!(
        plan.missing_rollback_objects.iter().any(|m| m.name == "obsolete_audit"),
        "DROP TABLE must be flagged as irreversible: {:?}",
        plan.missing_rollback_objects
    );
    assert!(
        plan.missing_rollback_objects.iter().any(|m| m.name == "orders"),
        "DROP COLUMN legacy_note must be flagged as irreversible: {:?}",
        plan.missing_rollback_objects
    );

    // 3. Deploy via tamper-proof server plan_id (executes DDL on forked query session)
    let receipt = deploy_schema_sync_core(
        &mgr,
        None,
        true,
        &snap.diff_id,
        &plan.plan_id,
        &plan.target_fingerprint,
    )
    .await
    .expect("deploy should succeed");
    assert!(receipt.executed_statements >= 6);
    assert!(receipt.transactional_ddl);
    assert_ne!(receipt.new_target_fingerprint, plan.target_fingerprint);

    // 4. Re-compare source vs target -> ZERO differences!
    let re_snap = prepare_schema_diff_core(&mgr, None, "sqlite-src", "main", "sqlite-tgt", "main", None)
        .await
        .expect("re-compare should succeed");
    assert!(
        re_snap.objects.is_empty(),
        "expected ZERO diff after deploy, got: {:?}",
        re_snap.objects
    );

    // 5. Execute rollback statements on target -> reversible objects (trigger, view, index, note col, categories) undone!
    for rstmt in &plan.rollback_statements {
        tgt.query(rstmt, 0)
            .await
            .unwrap_or_else(|e| panic!("rollback stmt `{rstmt}` failed: {e}"));
    }
    let after_rb_tables = tgt.list_tables("main").await.unwrap();
    assert!(
        !after_rb_tables.iter().any(|t| t.name == "categories"),
        "rollback must drop newly created categories table"
    );
    assert!(
        !after_rb_tables.iter().any(|t| t.name == "v_orders_summary"),
        "rollback must drop newly created view"
    );
    let orders_after_rb = tgt.table_structure("main", "orders").await.unwrap();
    assert!(
        !orders_after_rb.columns.iter().any(|c| c.name == "note"),
        "rollback must drop added column orders.note"
    );
    assert!(
        !orders_after_rb.indexes.iter().any(|i| i.name == "idx_orders_customer"),
        "rollback must drop added index"
    );
    assert!(
        !orders_after_rb.triggers.iter().any(|tr| tr.name == "trg_orders_ins"),
        "rollback must drop added trigger"
    );

    // 6. TOCTOU protection: concurrent DDL on target invalidates cached fingerprint -> FingerprintMismatch!
    let snap2 = prepare_schema_diff_core(&mgr, None, "sqlite-src", "main", "sqlite-tgt", "main", None)
        .await
        .unwrap();
    let plan2 = build_schema_sync_plan_core(
        &mgr,
        None,
        true,
        &snap2.diff_id,
        vec!["table:categories".into()],
        true,
    )
    .await
    .unwrap();

    // Concurrent external mutation on target BEFORE deploy!
    tgt.query("CREATE TABLE concurrent_drift (id INTEGER PRIMARY KEY)", 0)
        .await
        .unwrap();

    let toctou_err = deploy_schema_sync_core(
        &mgr,
        None,
        true,
        &snap2.diff_id,
        &plan2.plan_id,
        &plan2.target_fingerprint,
    )
    .await
    .expect_err("concurrent target drift must trigger FingerprintMismatch");
    assert!(
        matches!(toctou_err, DbError::FingerprintMismatch { .. }),
        "expected DbError::FingerprintMismatch, got: {toctou_err:?}"
    );
}

// ── WU-13: 100k-row streaming export, exclusive snapshot & <1s cancel ────────

#[tokio::test]
async fn streaming_export_100k_rows_consistent_snapshot_and_cancel_zero_leftovers() {
    use catio_lib::db::driver::{connect, ConnectArgs};
    use catio_lib::db::manager::ConnManager;
    use catio_lib::db::safety::ConnectionSafetyConfig;
    use catio_lib::db::streaming_export::{
        start_streaming_export, ExportDestination, ExportFormat, StreamingExportRequest,
    };
    use catio_lib::db::task_history::{load_task_history, TaskStatus, DB_EVENT_TASK_PROGRESS};
    use catio_lib::db::{DatabaseType, DbError};
    use catio_lib::events::EventSink;
    use serde_json::Value;
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    };
    use std::time::{Duration, Instant};

    // 1. Seed a real SQLite table with 100,000 rows in a single recursive CTE (very fast!).
    let drv = connect(&ConnectArgs {
        db_type: DatabaseType::Sqlite,
        host: ":memory:".into(),
        ..Default::default()
    })
    .await
    .unwrap();
    drv.query(
        "CREATE TABLE big_orders (id INTEGER PRIMARY KEY, snowflake_id INTEGER NOT NULL, note TEXT NOT NULL)",
        0,
    )
    .await
    .unwrap();
    drv.query(
        "WITH RECURSIVE cnt(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM cnt WHERE x < 100000) \
         INSERT INTO big_orders (id, snowflake_id, note) \
         SELECT x, 9007199254740993000 + x, 'order, \"item\" #' || x FROM cnt",
        0,
    )
    .await
    .unwrap();

    // Register connection with `read_only = true` to prove consistent_snapshot export
    // still works cleanly on read-only PROD connections without weakening write guards!
    let mgr = Arc::new(ConnManager::default());
    mgr.insert_with_config(
        "conn-100k".into(),
        drv.clone(),
        ConnectionSafetyConfig {
            read_only: true,
            is_production: true,
            ..Default::default()
        },
        None,
    )
    .await;

    let tmp_dir = tempfile::tempdir().unwrap();
    let hist_dir = tmp_dir.path().join("history");
    let out_csv = tmp_dir.path().join("big_orders.csv");

    // 2. Full 100,000-row streaming CSV export with `consistent_snapshot = true`.
    let res = start_streaming_export(
        &mgr,
        StreamingExportRequest {
            conn_id: "conn-100k".into(),
            database: "main".into(),
            schema: "main".into(),
            selected_tables: vec!["big_orders".into()],
            format: ExportFormat::Csv,
            path: Some(out_csv.to_string_lossy().into_owned()),
            consistent_snapshot: true,
            batch_size: Some(2000),
            ..Default::default()
        },
        Some("op-full-100k".into()),
        None,
        Some(hist_dir.clone()),
        ExportDestination::Desktop {
            path: out_csv.clone(),
        },
        None,
    )
    .await
    .expect("100k streaming export must succeed");
    assert_eq!(res.status, TaskStatus::Done);
    assert_eq!(res.exported_rows, 100_000);
    assert_eq!(res.total_rows, Some(100_000));
    assert!(res.consistent_snapshot);
    assert!(out_csv.exists());
    // Verify 100,001 lines (header + 100,000 data rows)
    let line_count = std::fs::read_to_string(&out_csv).unwrap().lines().count();
    assert_eq!(line_count, 100_001);

    // 3. Cancel during COUNTING phase -> exits in < 1s, 0 temp leftovers, status="cancelled" persisted.
    struct PhaseCancelSink {
        target_phase: &'static str,
        mgr: Arc<ConnManager>,
        op_id: String,
        fired: AtomicBool,
    }
    impl EventSink for PhaseCancelSink {
        fn emit(&self, topic: &str, payload: Value) {
            if topic == DB_EVENT_TASK_PROGRESS
                && payload["operationId"].as_str() == Some(self.op_id.as_str())
                && payload["phase"].as_str() == Some(self.target_phase)
                && !self.fired.swap(true, Ordering::SeqCst)
            {
                let _ = self.mgr.cancel_operation_checked(&self.op_id, None);
            }
        }
    }

    let count_cancel_dir = tmp_dir.path().join("cancel_count");
    std::fs::create_dir_all(&count_cancel_dir).unwrap();
    let count_target = count_cancel_dir.join("cancelled_count.csv");
    let count_sink = Arc::new(PhaseCancelSink {
        target_phase: "counting",
        mgr: mgr.clone(),
        op_id: "op-cancel-counting".into(),
        fired: AtomicBool::new(false),
    });
    let t0 = Instant::now();
    let count_err = start_streaming_export(
        &mgr,
        StreamingExportRequest {
            conn_id: "conn-100k".into(),
            database: "main".into(),
            schema: "main".into(),
            selected_tables: vec!["big_orders".into()],
            format: ExportFormat::Csv,
            consistent_snapshot: true,
            ..Default::default()
        },
        Some("op-cancel-counting".into()),
        None,
        Some(hist_dir.clone()),
        ExportDestination::Desktop {
            path: count_target.clone(),
        },
        Some(count_sink.clone()),
    )
    .await
    .expect_err("counting-phase cancel must return Cancelled");
    assert_eq!(count_err, DbError::Cancelled);
    assert!(
        t0.elapsed() < Duration::from_secs(1),
        "counting-phase cancel took too long: {:?}",
        t0.elapsed()
    );
    assert!(count_sink.fired.load(Ordering::SeqCst));
    assert!(!count_target.exists());
    assert_eq!(
        std::fs::read_dir(&count_cancel_dir).unwrap().count(),
        0,
        "zero temp leftovers allowed after counting-phase cancel"
    );

    // 4. Cancel during WRITING phase -> exits in < 1s, 0 temp leftovers, status="cancelled" persisted.
    let write_cancel_dir = tmp_dir.path().join("cancel_write");
    std::fs::create_dir_all(&write_cancel_dir).unwrap();
    let write_target = write_cancel_dir.join("cancelled_write.zip");
    let write_sink = Arc::new(PhaseCancelSink {
        target_phase: "writing",
        mgr: mgr.clone(),
        op_id: "op-cancel-writing".into(),
        fired: AtomicBool::new(false),
    });
    let t1 = Instant::now();
    let write_err = start_streaming_export(
        &mgr,
        StreamingExportRequest {
            conn_id: "conn-100k".into(),
            database: "main".into(),
            schema: "main".into(),
            selected_tables: vec!["big_orders".into()],
            format: ExportFormat::Csv,
            consistent_snapshot: true,
            zip_by_table: true,
            batch_size: Some(500),
            ..Default::default()
        },
        Some("op-cancel-writing".into()),
        None,
        Some(hist_dir.clone()),
        ExportDestination::Desktop {
            path: write_target.clone(),
        },
        Some(write_sink.clone()),
    )
    .await
    .expect_err("writing-phase cancel must return Cancelled");
    assert_eq!(write_err, DbError::Cancelled);
    assert!(
        t1.elapsed() < Duration::from_secs(1),
        "writing-phase cancel took too long: {:?}",
        t1.elapsed()
    );
    assert!(write_sink.fired.load(Ordering::SeqCst));
    assert!(!write_target.exists());
    assert_eq!(
        std::fs::read_dir(&write_cancel_dir).unwrap().count(),
        0,
        "zero temp leftovers allowed after writing-phase cancel"
    );

    // 5. Verify durable task_history trace records done + both cancelled operations.
    let history = load_task_history(&hist_dir);
    assert!(history.iter().any(|h| h.operation_id == "op-full-100k" && h.status == TaskStatus::Done));
    assert!(history.iter().any(|h| h.operation_id == "op-cancel-counting" && h.status == TaskStatus::Cancelled));
    assert!(history.iter().any(|h| h.operation_id == "op-cancel-writing" && h.status == TaskStatus::Cancelled));
}
