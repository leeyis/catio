use catio_lib::db::driver::{connect, ConnectArgs};
use catio_lib::db::DatabaseType;

fn mem_args() -> ConnectArgs {
    ConnectArgs {
        db_type: DatabaseType::Duckdb,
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
async fn duckdb_roundtrip_and_introspect() {
    let drv = connect(&mem_args()).await.expect("connect in-memory DuckDB");

    // DDL
    drv.query(
        "CREATE TABLE t (id INTEGER PRIMARY KEY, name TEXT)",
        1,
    ).await.unwrap();

    // DML
    drv.query(
        "INSERT INTO t VALUES (1, 'alice'), (2, 'bob')",
        1,
    ).await.unwrap();

    // SELECT: expect 2 columns, 2 rows, known value
    let r = drv.query("SELECT id, name FROM t ORDER BY id", 100).await.unwrap();
    assert_eq!(r.columns.len(), 2, "expected 2 columns, got {:?}", r.columns);
    assert_eq!(r.rows.len(), 2, "expected 2 rows");
    assert_eq!(r.rows[0][1], serde_json::json!("alice"), "first row name should be alice");
    assert_eq!(r.rows[1][1], serde_json::json!("bob"), "second row name should be bob");

    // SELECT 1 AS n — generic roundtrip
    let r1 = drv.query("SELECT 1 AS n", 100).await.unwrap();
    assert_eq!(r1.columns.len(), 1);
    assert_eq!(r1.rows.len(), 1);
    assert_eq!(r1.rows[0][0], serde_json::json!(1));

    // list_schemas: must contain "main"
    let schemas = drv.list_schemas().await.unwrap();
    assert!(
        schemas.iter().any(|s| s == "main"),
        "list_schemas should include 'main', got: {:?}",
        schemas
    );

    // list_tables("main"): must contain "t"
    let tables = drv.list_tables("main").await.unwrap();
    assert!(
        tables.iter().any(|t| t.name == "t"),
        "list_tables('main') should include 't', got: {:?}",
        tables
    );

    // table_structure: id column must be PK
    let st = drv.table_structure("main", "t").await.unwrap();
    assert!(
        st.columns.iter().any(|c| c.name == "id" && c.key == "PK"),
        "expected id column with key=PK, got: {:?}",
        st.columns
    );
    assert!(
        st.columns.iter().any(|c| c.name == "name"),
        "expected name column, got: {:?}",
        st.columns
    );
}

#[tokio::test]
async fn duckdb_native_ddl_comments_constraints_and_extended_objects() {
    let drv = connect(&mem_args()).await.expect("connect in-memory DuckDB");
    drv.query("CREATE SEQUENCE order_seq START 100 INCREMENT 5", 0)
        .await
        .unwrap();
    drv.query("CREATE TYPE order_status AS ENUM ('open', 'paid')", 0)
        .await
        .unwrap();
    drv.query(
        "CREATE TABLE orders (id INTEGER PRIMARY KEY, total DOUBLE CHECK (total >= 0), status order_status)",
        0,
    )
    .await
    .unwrap();
    drv.query("COMMENT ON TABLE orders IS 'Customer orders table'", 0)
        .await
        .unwrap();
    drv.query("COMMENT ON COLUMN orders.total IS 'Order total amount'", 0)
        .await
        .unwrap();

    let st = drv.table_structure("main", "orders").await.unwrap();
    assert!(
        st.constraints.iter().any(|c| c.kind.eq_ignore_ascii_case("CHECK") && c.expression.contains("total")),
        "expected CHECK constraint in DuckDB structure: {:?}",
        st.constraints
    );

    let ddl = drv.table_ddl("main", "orders", true).await.unwrap();
    assert_eq!(ddl.source, "native");
    assert!(ddl.ddl.contains("CREATE TABLE"), "{}", ddl.ddl);
    assert!(ddl.ddl.contains("CHECK"), "{}", ddl.ddl);
    assert!(ddl.ddl.contains("COMMENT ON TABLE"), "{}", ddl.ddl);
    assert!(ddl.ddl.contains("COMMENT ON COLUMN"), "{}", ddl.ddl);

    let ext = drv.list_extended_objects("main").await.unwrap();
    assert!(
        ext.sequences.iter().any(|s| s.name == "order_seq"),
        "expected order_seq in {:?}",
        ext.sequences
    );
    assert!(
        ext.custom_types.iter().any(|t| t.name == "order_status"),
        "expected order_status in {:?}",
        ext.custom_types
    );
}

// ── WU-15: End-to-end SQLite -> DuckDB multi-table transfer (FK, index, binary, WHERE, case, TOCTOU, cancel) ──

#[tokio::test]
async fn wu15_sqlite_to_duckdb_multi_table_transfer_fk_index_binary_where_case_fingerprint_and_cancel() {
    use catio_lib::db::manager::ConnManager;
    use catio_lib::db::task_history::{load_task_history, TaskStatus, DB_EVENT_TASK_PROGRESS};
    use catio_lib::db::transfer::TransferMode;
    use catio_lib::db::transfer_runner::{plan_transfer_core, start_transfer_core};
    use catio_lib::db::transfer_structure_plan::{
        CaseConversion, MultiObjectTransferPlanRequest, TransferObjectKind,
        TransferObjectSelection, TransferObjectStrategy,
    };
    use catio_lib::db::DbError;
    use catio_lib::events::EventSink;
    use serde_json::{json, Value};
    use std::collections::BTreeMap;
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    };

    let src = connect(&ConnectArgs {
        db_type: DatabaseType::Sqlite,
        host: ":memory:".into(),
        ..Default::default()
    })
    .await
    .expect("connect sqlite source");
    let dst = connect(&mem_args()).await.expect("connect duckdb target");

    // Seed source SQLite schema: parent `Customers` + child `Orders` (with FK, secondary index, BLOB) + view
    src.query(
        "CREATE TABLE Customers (Id INTEGER PRIMARY KEY, Name TEXT NOT NULL)",
        0,
    )
    .await
    .unwrap();
    src.query(
        "CREATE TABLE Orders (\
            Id INTEGER PRIMARY KEY, \
            CustomerId INTEGER NOT NULL REFERENCES Customers(Id), \
            Status TEXT NOT NULL, \
            Payload BLOB\
         )",
        0,
    )
    .await
    .unwrap();
    src.query("CREATE INDEX idx_orders_status ON Orders(Status)", 0)
        .await
        .unwrap();
    src.query(
        "INSERT INTO Customers VALUES (1, 'Alice'), (2, 'Bob')",
        0,
    )
    .await
    .unwrap();
    src.query(
        "INSERT INTO Orders VALUES \
            (10, 1, 'paid', X'DEADBEEF'), \
            (11, 2, 'pending', X'CAFEBABE'), \
            (12, 1, 'paid', X'01020304')",
        0,
    )
    .await
    .unwrap();

    let mgr = Arc::new(ConnManager::default());
    mgr.insert("src-sqlite".into(), src.clone()).await;
    mgr.insert("dst-duckdb".into(), dst.clone()).await;

    let tmp_dir = tempfile::tempdir().unwrap();
    let hist_dir = tmp_dir.path().join("history");

    // 1. Plan multi-object transfer passing child BEFORE parent deliberately -> planner must sort parent first!
    // Apply case conversion `lower` + per-table `WHERE` filter on Orders.
    let mut filters = BTreeMap::new();
    filters.insert("Orders".to_string(), "Status = 'paid'".to_string());
    let plan_req = MultiObjectTransferPlanRequest {
        source_conn_id: "src-sqlite".into(),
        source_schema: Some("main".into()),
        target_conn_id: "dst-duckdb".into(),
        target_schema: Some("main".into()),
        objects: vec![
            TransferObjectSelection {
                name: "Orders".into(),
                kind: TransferObjectKind::Table,
                target_name: None,
                strategy: TransferObjectStrategy::StructureAndData,
                where_clause: None,
                column_mappings: None,
            },
            TransferObjectSelection {
                name: "Customers".into(),
                kind: TransferObjectKind::Table,
                target_name: None,
                strategy: TransferObjectStrategy::StructureAndData,
                where_clause: None,
                column_mappings: None,
            },
        ],
        table_filters: filters,
        mode: TransferMode::Append,
        case_conversion: CaseConversion::Lower,
        include_indexes: true,
        include_foreign_keys: true,
        include_views: true,
        batch_size: Some(2),
        ..Default::default()
    };

    let plan = plan_transfer_core(&mgr, None, plan_req.clone())
        .await
        .expect("plan sqlite -> duckdb transfer");
    assert_eq!(plan.ordered_objects.len(), 2);
    assert_eq!(plan.ordered_objects[0].source_name, "Customers");
    assert_eq!(plan.ordered_objects[0].target_name, "customers");
    assert_eq!(plan.ordered_objects[1].source_name, "Orders");
    assert_eq!(plan.ordered_objects[1].target_name, "orders");

    // 2. Execute transfer -> verify structure, FK, secondary index, WHERE filtering, lowercase names, & binary fidelity!
    let receipt = start_transfer_core(
        &mgr,
        None,
        true,
        &plan.plan_id,
        &plan.target_fingerprint,
        Some("op-sqlite-duckdb-1".into()),
        Some(hist_dir.clone()),
        None,
    )
    .await
    .expect("execute sqlite -> duckdb transfer");
    assert_eq!(receipt.status, TaskStatus::Done);
    assert_eq!(receipt.objects_completed, 2);
    assert_eq!(receipt.rows_transferred, 4); // 2 customers + 2 paid orders

    let cust_rows = dst
        .query("SELECT id, name FROM customers ORDER BY id", 10)
        .await
        .unwrap();
    assert_eq!(cust_rows.rows.len(), 2);
    assert_eq!(cust_rows.rows[0][1], json!("Alice"));

    // Only `paid` orders (id 10 & 12) must exist, and BLOB bytes must match verbatim!
    let ord_rows = dst
        .query("SELECT id, customerid, status, hex(payload) FROM orders ORDER BY id", 10)
        .await
        .unwrap();
    assert_eq!(ord_rows.rows.len(), 2);
    assert_eq!(ord_rows.rows[0][0], json!(10));
    assert_eq!(ord_rows.rows[0][3], json!("DEADBEEF"));
    assert_eq!(ord_rows.rows[1][0], json!(12));
    assert_eq!(ord_rows.rows[1][3], json!("01020304"));

    // Verify secondary index was created on DuckDB target
    let dst_ord_st = dst.table_structure("main", "orders").await.unwrap();
    assert!(
        dst_ord_st
            .indexes
            .iter()
            .any(|ix| ix.name.eq_ignore_ascii_case("idx_orders_status")),
        "expected secondary index on DuckDB target, got {:?}",
        dst_ord_st.indexes
    );

    // 3. TOCTOU protection: concurrent DDL on DuckDB target invalidates targetFingerprint -> FingerprintMismatch!
    let plan2 = plan_transfer_core(
        &mgr,
        None,
        MultiObjectTransferPlanRequest {
            source_conn_id: "src-sqlite".into(),
            source_schema: Some("main".into()),
            target_conn_id: "dst-duckdb".into(),
            target_schema: Some("main".into()),
            objects: vec![TransferObjectSelection {
                name: "Customers".into(),
                kind: TransferObjectKind::Table,
                target_name: Some("customers_v2".into()),
                strategy: TransferObjectStrategy::StructureAndData,
                where_clause: None,
                column_mappings: None,
            }],
            ..Default::default()
        },
    )
    .await
    .unwrap();

    dst.query("CREATE TABLE concurrent_drift_tbl (id INTEGER)", 0)
        .await
        .unwrap();

    let drift_err = start_transfer_core(
        &mgr,
        None,
        true,
        &plan2.plan_id,
        &plan2.target_fingerprint,
        Some("op-drift-1".into()),
        Some(hist_dir.clone()),
        None,
    )
    .await
    .expect_err("target drift must return FingerprintMismatch");
    assert!(
        matches!(drift_err, DbError::FingerprintMismatch { .. }),
        "expected FingerprintMismatch, got {drift_err:?}"
    );

    // 4. Mid-flight cancellation via OperationRegistry -> returns DbError::Cancelled & persists `cancelled` history!
    src.query(
        "CREATE TABLE bulk_src (id INTEGER PRIMARY KEY, val TEXT)",
        0,
    )
    .await
    .unwrap();
    src.query(
        "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c WHERE x < 500) \
         INSERT INTO bulk_src SELECT x, 'row-' || x FROM c",
        0,
    )
    .await
    .unwrap();

    let plan3 = plan_transfer_core(
        &mgr,
        None,
        MultiObjectTransferPlanRequest {
            source_conn_id: "src-sqlite".into(),
            source_schema: Some("main".into()),
            target_conn_id: "dst-duckdb".into(),
            target_schema: Some("main".into()),
            objects: vec![TransferObjectSelection {
                name: "bulk_src".into(),
                kind: TransferObjectKind::Table,
                target_name: Some("bulk_dst".into()),
                strategy: TransferObjectStrategy::StructureAndData,
                where_clause: None,
                column_mappings: None,
            }],
            batch_size: Some(25),
            ..Default::default()
        },
    )
    .await
    .unwrap();

    struct CancelOnTransferSink {
        mgr: Arc<ConnManager>,
        op_id: String,
        fired: AtomicBool,
    }
    impl EventSink for CancelOnTransferSink {
        fn emit(&self, topic: &str, payload: Value) {
            if topic == DB_EVENT_TASK_PROGRESS
                && payload["operationId"].as_str() == Some(self.op_id.as_str())
                && payload["phase"]
                    .as_str()
                    .is_some_and(|p| p.starts_with("transferring"))
                && !self.fired.swap(true, Ordering::SeqCst)
            {
                let _ = self.mgr.cancel_operation_checked(&self.op_id, None);
            }
        }
    }

    let sink = Arc::new(CancelOnTransferSink {
        mgr: mgr.clone(),
        op_id: "op-cancel-transfer-1".into(),
        fired: AtomicBool::new(false),
    });

    let cancel_err = start_transfer_core(
        &mgr,
        None,
        true,
        &plan3.plan_id,
        &plan3.target_fingerprint,
        Some("op-cancel-transfer-1".into()),
        Some(hist_dir.clone()),
        Some(sink.clone()),
    )
    .await
    .expect_err("mid-flight cancel must return DbError::Cancelled");
    assert_eq!(cancel_err, DbError::Cancelled);
    assert!(sink.fired.load(Ordering::SeqCst));

    let hist = load_task_history(&hist_dir);
    assert!(
        hist.iter()
            .any(|h| h.operation_id == "op-sqlite-duckdb-1" && h.status == TaskStatus::Done),
        "done transfer must be persisted in history: {hist:?}"
    );
    assert!(
        hist.iter()
            .any(|h| h.operation_id == "op-cancel-transfer-1" && h.status == TaskStatus::Cancelled),
        "cancelled transfer must persist status=cancelled trace: {hist:?}"
    );
}
