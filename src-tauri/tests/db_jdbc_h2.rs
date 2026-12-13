//! End-to-end JDBC sidecar test: catio JdbcDriver → Java plugin → embedded H2.
//! Proves the whole bridge (connect, query, DML edit round-trip, introspection)
//! with NO external server — H2 is bundled in the plugin jar.
//!
//! Gated by CATIO_TEST_JDBC=1 (needs a JVM). The harness also honours
//! CATIO_JAVA_BIN / CATIO_JDBC_PLUGIN_JAR for locating the runtime + jar.

use catio_lib::db::driver::{connect, ConnectArgs};
use catio_lib::db::dml::{self, CellEdit};
use catio_lib::db::DatabaseType;
use serde_json::json;

fn h2_args() -> Option<ConnectArgs> {
    if std::env::var("CATIO_TEST_JDBC").ok().as_deref() != Some("1") {
        eprintln!("SKIP db_jdbc_h2: set CATIO_TEST_JDBC=1 (and a JVM) to run");
        return None;
    }
    Some(ConnectArgs {
        db_type: DatabaseType::Jdbc,
        driver_profile: Some("h2".into()),
        options: None,
        ssl: false,
        ssl_mode: None,
        ca_cert_path: None,
        ssl_reject_unauthorized: None,
        transport: None,
        tls_server_name: None,
        host: String::new(),
        port: 0,
        user: "sa".into(),
        secret: Some(String::new()),
        // shared in-memory DB kept alive for the connection's lifetime
        database: Some("mem:catio_it;DB_CLOSE_DELAY=-1".into()),
        ..Default::default()
    })
}

#[tokio::test]
async fn jdbc_h2_full_roundtrip() {
    let Some(args) = h2_args() else { return; };
    let drv = connect(&args).await.expect("connect via JDBC sidecar");

    // test() surfaces the product version
    let version = drv.test().await.expect("test()");
    assert!(version.to_uppercase().contains("H2"), "expected H2 version, got: {version}");

    // Quote identifiers in DDL so H2 stores them exactly as the DML builder
    // (which quotes) will reference them — H2 folds *unquoted* names to upper
    // case. In the real app the grid uses names from introspection, which are
    // already consistent; this just makes the hand-written fixture round-trip.
    drv.query(r#"DROP TABLE IF EXISTS "items""#, 1).await.ok();
    drv.query(r#"CREATE TABLE "items" ("id" INT PRIMARY KEY, "name" VARCHAR(40), "qty" INT)"#, 1)
        .await.expect("create");

    // INSERT via the DML builder (the "table data editing" path)
    let db = DatabaseType::Jdbc;
    let insert = dml::build_insert(db, None, "items", &[
        CellEdit { column: "id".into(),   new_value: json!(1) },
        CellEdit { column: "name".into(), new_value: json!("widget") },
        CellEdit { column: "qty".into(),  new_value: json!(7) },
    ]);
    assert_eq!(drv.query(&insert, 0).await.expect("insert").rows_affected, Some(1));

    // UPDATE via the DML builder
    let update = dml::build_update(db, None, "items",
        &[("id".into(), json!(1))],
        &[CellEdit { column: "qty".into(), new_value: json!(99) }]);
    assert_eq!(drv.query(&update, 0).await.expect("update").rows_affected, Some(1));

    // SELECT and verify the edited value
    let r = drv.query(r#"SELECT "id", "name", "qty" FROM "items""#, 100).await.expect("select");
    assert_eq!(r.columns.len(), 3);
    assert_eq!(r.rows.len(), 1);
    assert_eq!(r.rows[0][2], json!(99), "qty should be updated to 99");

    // Introspection: H2 exposes the table + its PK column
    let tables = drv.list_tables("PUBLIC").await.expect("list_tables");
    assert!(tables.iter().any(|t| t.name.eq_ignore_ascii_case("items")), "items missing: {tables:?}");
    let st = drv.table_structure("PUBLIC", "items").await.expect("table_structure");
    assert!(st.columns.iter().any(|c| c.name.eq_ignore_ascii_case("id") && c.key == "PK"),
        "expected id PK, got: {:?}", st.columns);

    // DELETE via the DML builder
    let delete = dml::build_delete(db, None, "items", &[("id".into(), json!(1))]);
    assert_eq!(drv.query(&delete, 0).await.expect("delete").rows_affected, Some(1));
    let r = drv.query(r#"SELECT COUNT(*) FROM "items""#, 10).await.expect("count");
    assert_eq!(r.rows[0][0], json!(0));

    drv.query(r#"DROP TABLE "items""#, 1).await.ok();
}

#[tokio::test]
async fn jdbc_h2_metadata_types_and_atomic_edits() {
    let Some(args) = h2_args() else { return; };
    let drv = connect(&args).await.unwrap();
    assert!(drv.capabilities().transactions && drv.capabilities().er);
    drv.query(r#"CREATE TABLE "parent" ("id" INT PRIMARY KEY)"#, 0).await.unwrap();
    drv.query(r#"CREATE TABLE "child" ("id" INT PRIMARY KEY, "pid" INT, "note" VARCHAR, CONSTRAINT "fk_child" FOREIGN KEY ("pid") REFERENCES "parent"("id") ON DELETE CASCADE)"#, 0).await.unwrap();
    drv.query(r#"CREATE UNIQUE INDEX "uq_child" ON "child"("pid", "note")"#, 0).await.unwrap();
    drv.query(r#"INSERT INTO "parent" VALUES(1)"#, 0).await.unwrap();
    drv.query(r#"INSERT INTO "child" VALUES(1,1,'original')"#, 0).await.unwrap();
    let structure = drv.table_structure("PUBLIC", "child").await.unwrap();
    assert!(structure.indexes.iter().any(|i| i.name == "uq_child" && i.columns == "pid, note" && i.unique));
    assert!(structure.fks.iter().any(|f| f.constraint_name.as_deref() == Some("fk_child") && f.on_delete == "CASCADE"));
    assert!(drv.er_relations("PUBLIC").await.unwrap().iter().any(|r| r.from == "child" && r.to == "parent"));
    let r = drv.query("SELECT CAST(9007199254740993 AS BIGINT) AS N, CAST(12345678901234567890.123456789012 AS DECIMAL(38,12)) AS AMOUNT", 10).await.unwrap();
    assert!(!r.columns[0].type_name.is_empty());
    assert_eq!(r.rows[0][0], json!("9007199254740993"));
    assert_eq!(r.rows[0][1], json!("12345678901234567890.123456789012"));
    let edits = vec![
        catio_lib::db::driver::EditRequest { schema: Some("PUBLIC".into()), table: "child".into(), kind: "update".into(), pk: vec![("id".into(), json!(1))], cells: vec![("note".into(), json!("changed"))], ..Default::default() },
        catio_lib::db::driver::EditRequest { schema: Some("PUBLIC".into()), table: "child".into(), kind: "insert".into(), pk: vec![], cells: vec![("id".into(), json!(1))], ..Default::default() },
    ];
    assert!(catio_lib::db::write_ops::apply_edits(drv.as_ref(), &edits).await.is_err());
    assert_eq!(drv.query(r#"SELECT "note" FROM "child" WHERE "id"=1"#, 1).await.unwrap().rows[0][0], json!("original"));
    let page = drv.table_data(Some("PUBLIC"), "child", 1, 0).await.unwrap();
    assert_eq!(page.rows.len(), 1); assert!(!page.truncated);
}

#[tokio::test]
async fn jdbc_disconnect_closes_a_busy_sidecar_without_waiting_for_its_io_lock() {
    let Some(args) = h2_args() else { return; };
    let drv = connect(&args).await.unwrap();
    drv.query("CREATE ALIAS SLEEP FOR 'java.lang.Thread.sleep'", 0).await.unwrap();
    let mgr = std::sync::Arc::new(catio_lib::db::manager::ConnManager::default());
    mgr.insert("jdbc".into(), drv).await;
    let work = mgr.clone();
    let task = tokio::spawn(async move { work.query("jdbc", "CALL SLEEP(10000)", 1, None, Some("busy-jdbc"), None).await });
    tokio::time::sleep(std::time::Duration::from_millis(150)).await;
    assert!(tokio::time::timeout(std::time::Duration::from_secs(2), mgr.remove("jdbc")).await.unwrap());
    assert!(tokio::time::timeout(std::time::Duration::from_secs(2), task).await.unwrap().unwrap().is_err());
    assert_eq!(mgr.running.active_count(), 0);
}

#[tokio::test]
async fn jdbc_unknown_engine_is_unsupported() {
    if std::env::var("CATIO_TEST_JDBC").ok().as_deref() != Some("1") { return; }
    let args = ConnectArgs {
        db_type: DatabaseType::Jdbc,
        driver_profile: Some("not-a-real-engine".into()),
        options: None,
        ssl: false,
        ssl_mode: None,
        ca_cert_path: None,
        ssl_reject_unauthorized: None,
        transport: None,
        tls_server_name: None,
        host: "h".into(), port: 1, user: "u".into(), secret: None,
        database: None,
        ..Default::default()
    };
    let err = connect(&args).await.err().expect("should fail for unknown engine");
    assert!(matches!(err, catio_lib::db::DbError::Unsupported(_)), "got: {err:?}");
}

#[tokio::test]
async fn custom_jdbc_connects_to_h2_end_to_end() {
    if std::env::var("CATIO_TEST_JDBC").ok().as_deref() != Some("1") {
        eprintln!("SKIP custom_jdbc_connects_to_h2_end_to_end: set CATIO_TEST_JDBC=1 to run");
        return;
    }
    let args = ConnectArgs {
        db_type: DatabaseType::Jdbc,
        driver_profile: Some("custom_jdbc".into()),
        user: "sa".into(),
        secret: Some(String::new()),
        custom_jdbc_url: Some("jdbc:h2:mem:catio_custom_jdbc;DB_CLOSE_DELAY=-1".into()),
        custom_jdbc_class: Some("org.h2.Driver".into()),
        ..Default::default()
    };
    let drv = connect(&args).await.expect("connect via custom_jdbc to H2");
    let version = drv.test().await.expect("custom_jdbc test()");
    assert!(
        version.to_uppercase().contains("H2"),
        "expected H2 version via custom_jdbc, got: {version}"
    );
    let r = drv
        .query("SELECT 42 AS ANSWER", 10)
        .await
        .expect("custom_jdbc query");
    assert_eq!(r.rows.len(), 1);
    assert_eq!(r.rows[0][0], json!(42));
}

#[tokio::test]
async fn jdbc_h2_introspects_constraints_triggers_native_ddl_and_extended_objects() {
    if std::env::var("CATIO_TEST_JDBC").ok().as_deref() != Some("1") {
        eprintln!("SKIP jdbc_h2_introspects_constraints_triggers_native_ddl_and_extended_objects: set CATIO_TEST_JDBC=1 to run");
        return;
    }
    let args = ConnectArgs {
        db_type: DatabaseType::Jdbc,
        driver_profile: Some("custom_jdbc".into()),
        user: "sa".into(),
        secret: Some(String::new()),
        custom_jdbc_url: Some("jdbc:h2:mem:catio_wu09_meta;DB_CLOSE_DELAY=-1".into()),
        custom_jdbc_class: Some("org.h2.Driver".into()),
        ..Default::default()
    };
    let drv = connect(&args).await.expect("connect via JDBC H2");
    drv.query("CREATE SEQUENCE IF NOT EXISTS INV_SEQ START WITH 10", 0)
        .await
        .unwrap();
    drv.query(
        "CREATE TABLE INVOICES (ID INT PRIMARY KEY, AMOUNT INT NOT NULL, CONSTRAINT CHK_AMT CHECK (AMOUNT >= 0))",
        0,
    )
    .await
    .unwrap();
    drv.query("CREATE INDEX IDX_INV_AMT ON INVOICES (AMOUNT DESC)", 0)
        .await
        .unwrap();
    drv.query(
        "CREATE TRIGGER TRG_INV_AUDIT AFTER INSERT ON INVOICES FOR EACH ROW CALL \"app.catio.jdbc.CatioJdbcParityTest$NoopTrigger\"",
        0,
    )
    .await
    .ok(); // Trigger class is in test classpath only; table_structure still verifies getTriggers RPC succeeds cleanly.

    let st = drv.table_structure("PUBLIC", "INVOICES").await.unwrap();
    assert!(
        st.constraints.iter().any(|c| c.kind.eq_ignore_ascii_case("CHECK") && c.expression.contains("AMOUNT")),
        "expected CHECK constraint from JDBC sidecar: {:?}",
        st.constraints
    );
    assert!(
        st.indexes.iter().any(|i| i.name == "IDX_INV_AMT" && !i.column_defs.is_empty()),
        "expected structured column_defs on JDBC index: {:?}",
        st.indexes
    );

    let ddl_full = drv.table_ddl("PUBLIC", "INVOICES", true).await.unwrap();
    assert_eq!(ddl_full.source, "native");
    assert!(ddl_full.ddl.contains("CREATE"), "{}", ddl_full.ddl);
    assert!(ddl_full.ddl.contains("INVOICES"), "{}", ddl_full.ddl);

    let ddl_clean = drv.table_ddl("PUBLIC", "INVOICES", false).await.unwrap();
    assert_eq!(ddl_clean.source, "native");
    assert!(ddl_clean.ddl.contains("INVOICES"), "{}", ddl_clean.ddl);

    let ext = drv.list_extended_objects("PUBLIC").await.unwrap();
    assert!(
        ext.sequences.iter().any(|s| s.name == "INV_SEQ"),
        "expected INV_SEQ in {:?}",
        ext.sequences
    );
}

#[tokio::test]
async fn jdbc_h2_forwards_options_url_params_and_streams_export_without_limit() {
    if std::env::var("CATIO_TEST_JDBC").ok().as_deref() != Some("1") {
        eprintln!("SKIP jdbc_h2_forwards_options_url_params_and_streams_export_without_limit: set CATIO_TEST_JDBC=1 to run");
        return;
    }
    // Pass H2 options via `args.options` -> `connection["url_params"]` -> Java appendJdbcUrlParams
    let args = ConnectArgs {
        db_type: DatabaseType::Jdbc,
        driver_profile: Some("h2".into()),
        user: "sa".into(),
        secret: Some(String::new()),
        database: Some("mem:catio_opts_export".into()),
        options: Some("DB_CLOSE_DELAY=-1&MODE=Oracle".into()),
        ..Default::default()
    };
    let drv = connect(&args).await.expect("connect H2 with options forwarded");
    // In H2 MODE=Oracle, DUAL is available and VARCHAR2 works — proves options reached JDBC URL!
    let dual = drv.query("SELECT 1 AS OK FROM DUAL", 1).await.expect("Oracle-mode DUAL query via forwarded options");
    assert_eq!(dual.rows[0][0], json!(1));

    drv.query(r#"CREATE TABLE "EXPORT_ITEMS" ("ID" INT PRIMARY KEY, "LABEL" VARCHAR2(40))"#, 0).await.unwrap();
    drv.query(r#"INSERT INTO "EXPORT_ITEMS" VALUES (1, 'one')"#, 0).await.unwrap();
    drv.query(r#"INSERT INTO "EXPORT_ITEMS" VALUES (2, 'two')"#, 0).await.unwrap();

    let mgr = catio_lib::db::manager::ConnManager::default();
    mgr.insert("h2-exp".into(), drv).await;
    let tmp = tempfile::tempdir().unwrap();
    let out = tmp.path().join("export.csv");
    let res = catio_lib::db::streaming_export::start_streaming_export(
        &mgr,
        catio_lib::db::streaming_export::StreamingExportRequest {
            conn_id: "h2-exp".into(),
            database: "PUBLIC".into(),
            schema: "PUBLIC".into(),
            selected_tables: vec!["EXPORT_ITEMS".into()],
            format: catio_lib::db::streaming_export::ExportFormat::Csv,
            path: Some(out.to_string_lossy().into_owned()),
            include_structure: false,
            include_data: true,
            ..Default::default()
        },
        None,
        None,
        None,
        catio_lib::db::streaming_export::ExportDestination::Desktop { path: out.clone() },
        None,
    )
    .await
    .expect("streaming export over JDBC H2 (Oracle mode) must succeed via paginated_query");
    assert_eq!(res.exported_rows, 2);
    let csv = std::fs::read_to_string(&out).unwrap();
    assert!(csv.contains("1,one") && csv.contains("2,two"), "{csv}");
}
