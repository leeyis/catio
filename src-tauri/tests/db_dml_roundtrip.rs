//! End-to-end DML round-trip against a real engine — proves the "table data
//! editing" feature (the dml.rs SQL builders + driver.query apply path) actually
//! mutates rows correctly. Gated by CATIO_TEST_PG_URL (host:port:user:pw:db);
//! skips when unset so CI without Docker still passes.
//!
//! `driver_profile` is set to exercise the protocol-family-variant code path
//! (here "cockroachdb" over the Postgres wire — the profile only changes the
//! default db name, so it is harmless against vanilla Postgres while still
//! proving the variant plumbing connects, queries and edits).

use catio_lib::db::driver::{connect, ConnectArgs};
use catio_lib::db::dml::{self, CellEdit};
use catio_lib::db::DatabaseType;
use serde_json::json;

fn pg_args(profile: Option<&str>) -> Option<ConnectArgs> {
    let raw = std::env::var("CATIO_TEST_PG_URL").ok()?;
    let parts: Vec<&str> = raw.splitn(5, ':').collect();
    if parts.len() != 5 { return None; }
    Some(ConnectArgs {
        db_type: DatabaseType::Postgres,
        host: parts[0].into(),
        port: parts[1].parse().ok()?,
        user: parts[2].into(),
        secret: Some(parts[3].into()),
        database: Some(parts[4].into()),
        driver_profile: profile.map(str::to_string),
        options: None,
        ssl: false,
        ssl_mode: None,
        ca_cert_path: None,
        ssl_reject_unauthorized: None, transport: None, tls_server_name: None,
        ..Default::default()
    })
}

#[tokio::test]
async fn pg_dml_insert_update_delete_roundtrip() {
    let Some(args) = pg_args(Some("cockroachdb")) else {
        eprintln!("SKIP pg_dml_insert_update_delete_roundtrip: set CATIO_TEST_PG_URL=host:port:user:pw:db");
        return;
    };
    let drv = connect(&args).await.expect("connect");
    let db = DatabaseType::Postgres;
    let schema = Some("public");
    let table = "catio_it_dml";

    drv.query("DROP TABLE IF EXISTS catio_it_dml", 1).await.ok();
    drv.query("CREATE TABLE catio_it_dml (id int PRIMARY KEY, name text, qty int)", 1)
        .await.expect("create");

    // INSERT
    let insert = dml::build_insert(db, schema, table, &[
        CellEdit { column: "id".into(),   new_value: json!(1) },
        CellEdit { column: "name".into(), new_value: json!("alpha") },
        CellEdit { column: "qty".into(),  new_value: json!(10) },
    ]);
    let n = drv.query(&insert, 0).await.expect("insert").rows_affected.unwrap_or(0);
    assert_eq!(n, 1, "insert should affect 1 row");

    // UPDATE name + qty WHERE id=1
    let update = dml::build_update(db, schema, table,
        &[("id".into(), json!(1))],
        &[
            CellEdit { column: "name".into(), new_value: json!("beta") },
            CellEdit { column: "qty".into(),  new_value: json!(42) },
        ]);
    let n = drv.query(&update, 0).await.expect("update").rows_affected.unwrap_or(0);
    assert_eq!(n, 1, "update should affect 1 row");

    // Verify the edit landed
    let r = drv.query("SELECT name, qty FROM catio_it_dml WHERE id = 1", 10).await.unwrap();
    assert_eq!(r.rows[0][0], json!("beta"));
    assert_eq!(r.rows[0][1], json!(42));

    // DELETE WHERE id=1
    let delete = dml::build_delete(db, schema, table, &[("id".into(), json!(1))]);
    let n = drv.query(&delete, 0).await.expect("delete").rows_affected.unwrap_or(0);
    assert_eq!(n, 1, "delete should affect 1 row");

    let r = drv.query("SELECT count(*) FROM catio_it_dml", 10).await.unwrap();
    assert_eq!(r.rows[0][0], json!(0), "table should be empty after delete");

    drv.query("DROP TABLE catio_it_dml", 1).await.ok();
}

/// NULL handling + paginated table preview window — the grid's read path.
#[tokio::test]
async fn pg_paginated_query_windows_rows() {
    let Some(args) = pg_args(None) else { return; };
    let drv = connect(&args).await.unwrap();
    // rows 6..=10 (offset 5, limit 5) of a 1..20 series
    let r = drv.paginated_query("SELECT g AS n FROM generate_series(1,20) g ORDER BY g", 5, 5)
        .await.unwrap();
    assert_eq!(r.rows.len(), 5);
    assert_eq!(r.rows[0][0], json!(6));
    assert_eq!(r.rows[4][0], json!(10));
}

// ── MySQL family (MariaDB/TiDB/…) ────────────────────────────────────────────
// Same DML-builder round-trip on a real MySQL-protocol engine, proving table
// data editing works for the MySQL family (driver_profile "mariadb" is harmless
// to the driver — it only matters to the frontend catalog). Gated by
// CATIO_TEST_MYSQL_URL=host:port:user:pw:db.

fn mysql_args(profile: Option<&str>) -> Option<ConnectArgs> {
    let raw = std::env::var("CATIO_TEST_MYSQL_URL").ok()?;
    let parts: Vec<&str> = raw.splitn(5, ':').collect();
    if parts.len() != 5 { return None; }
    Some(ConnectArgs {
        db_type: DatabaseType::Mysql,
        host: parts[0].into(),
        port: parts[1].parse().ok()?,
        user: parts[2].into(),
        secret: Some(parts[3].into()),
        database: Some(parts[4].into()),
        driver_profile: profile.map(str::to_string),
        options: None,
        ssl: false,
        ssl_mode: None,
        ca_cert_path: None,
        ssl_reject_unauthorized: None, transport: None, tls_server_name: None,
        ..Default::default()
    })
}

#[tokio::test]
async fn mysql_dml_insert_update_delete_roundtrip() {
    let Some(args) = mysql_args(Some("mariadb")) else {
        eprintln!("SKIP mysql_dml_insert_update_delete_roundtrip: set CATIO_TEST_MYSQL_URL=host:port:user:pw:db");
        return;
    };
    let drv = connect(&args).await.expect("connect");
    let db = DatabaseType::Mysql;
    // MySQL has no schema namespace (capabilities.schemas=false); the table lives
    // in the connected database, so DML is built unqualified.
    let schema: Option<&str> = None;
    let table = "catio_it_dml";

    drv.query("DROP TABLE IF EXISTS catio_it_dml", 1).await.ok();
    drv.query("CREATE TABLE catio_it_dml (id INT PRIMARY KEY, name VARCHAR(40), qty INT)", 1)
        .await.expect("create");

    let insert = dml::build_insert(db, schema, table, &[
        CellEdit { column: "id".into(),   new_value: json!(1) },
        CellEdit { column: "name".into(), new_value: json!("alpha") },
        CellEdit { column: "qty".into(),  new_value: json!(10) },
    ]);
    assert_eq!(drv.query(&insert, 0).await.expect("insert").rows_affected, Some(1));

    let update = dml::build_update(db, schema, table,
        &[("id".into(), json!(1))],
        &[CellEdit { column: "qty".into(), new_value: json!(42) }]);
    assert_eq!(drv.query(&update, 0).await.expect("update").rows_affected, Some(1));

    let r = drv.query("SELECT qty FROM catio_it_dml WHERE id = 1", 10).await.unwrap();
    assert_eq!(r.rows[0][0], json!(42), "qty should be updated to 42");

    let delete = dml::build_delete(db, schema, table, &[("id".into(), json!(1))]);
    assert_eq!(drv.query(&delete, 0).await.expect("delete").rows_affected, Some(1));
    let r = drv.query("SELECT COUNT(*) FROM catio_it_dml", 10).await.unwrap();
    // MySQL COUNT(*) comes back as a BIGINT → JSON number 0
    assert_eq!(r.rows[0][0], json!(0), "table empty after delete");

    drv.query("DROP TABLE catio_it_dml", 1).await.ok();
}

// ── WU-05 Docker-free SQLite & DuckDB optimistic-locking / virtual row ID / JOIN writeback ──

fn mem_args(db_type: DatabaseType) -> ConnectArgs {
    ConnectArgs {
        db_type,
        host: ":memory:".into(),
        port: 0,
        user: String::new(),
        ..Default::default()
    }
}

#[tokio::test]
async fn sqlite_and_duckdb_optimistic_lock_zero_rows_rolls_back_entire_batch() {
    use catio_lib::db::driver::EditRequest;
    use catio_lib::db::{write_ops, DbError};

    for db in [DatabaseType::Sqlite, DatabaseType::Duckdb] {
        let drv = connect(&mem_args(db)).await.expect("connect");
        drv.query("CREATE TABLE accounts (id INTEGER PRIMARY KEY, owner VARCHAR, balance DOUBLE)", 0)
            .await
            .unwrap();
        drv.query("INSERT INTO accounts VALUES (1, 'Alice', 100.5), (2, 'Bob', 200.25)", 0)
            .await
            .unwrap();

        // Single-row edit with stale original_cells must run in transaction & return ConcurrencyConflict (not autocommit!)
        let single_stale = EditRequest {
            schema: None,
            table: "accounts".into(),
            kind: "update".into(),
            pk: vec![("id".into(), json!(1))],
            cells: vec![("owner".into(), json!("Alice-New"))],
            original_cells: vec![("owner".into(), json!("STALE_NAME"))],
            ..Default::default()
        };
        let single_err = write_ops::apply_edits(drv.as_ref(), &[single_stale])
            .await
            .expect_err(&format!("{db:?}: single stale row must conflict"));
        assert!(
            matches!(single_err, DbError::ConcurrencyConflict { row_index: 0, .. }),
            "{db:?}: expected ConcurrencyConflict(row_index=0), got {single_err:?}"
        );

        // 2-row batch: row 0 matches, row 1 has stale original_cells -> rows_affected == 0 rolls back row 0 too!
        let batch = vec![
            EditRequest {
                schema: None,
                table: "accounts".into(),
                kind: "update".into(),
                pk: vec![("id".into(), json!(1))],
                cells: vec![("owner".into(), json!("Alice-Updated"))],
                original_cells: vec![("owner".into(), json!("Alice")), ("balance".into(), json!(100.5))],
                ..Default::default()
            },
            EditRequest {
                schema: None,
                table: "accounts".into(),
                kind: "update".into(),
                pk: vec![("id".into(), json!(2))],
                cells: vec![("owner".into(), json!("Bob-Updated"))],
                original_cells: vec![("owner".into(), json!("Bob-Concurrent"))],
                ..Default::default()
            },
        ];
        let err = write_ops::apply_edits(drv.as_ref(), &batch)
            .await
            .expect_err(&format!("{db:?}: batch conflict must fail"));
        assert!(
            matches!(err, DbError::ConcurrencyConflict { row_index: 1, .. }),
            "{db:?}: expected ConcurrencyConflict(row_index=1), got {err:?}"
        );

        // Verify row 1 (index 0) was rolled back and stayed 'Alice'!
        let check = drv.query("SELECT id, owner FROM accounts ORDER BY id", 10).await.unwrap();
        assert_eq!(check.rows, vec![vec![json!(1), json!("Alice")], vec![json!(2), json!("Bob")]]);
    }
}

#[tokio::test]
async fn sqlite_and_duckdb_multi_row_match_rolls_back_to_prevent_corruption() {
    use catio_lib::db::driver::{CheckedStatement, EditRequest};
    use catio_lib::db::{write_ops, DbError};

    for db in [DatabaseType::Sqlite, DatabaseType::Duckdb] {
        let drv = connect(&mem_args(db)).await.expect("connect");
        drv.query("CREATE TABLE dup_keys (code VARCHAR, val VARCHAR)", 0).await.unwrap();
        drv.query("INSERT INTO dup_keys VALUES ('k1', 'old1'), ('k1', 'old2'), ('k2', 'keep')", 0)
            .await
            .unwrap();

        // Direct checked batch: statement 0 updates 1 row ('k2'), statement 1 matches 2 rows ('k1') -> ROLLBACK BOTH!
        let stmts = vec![
            CheckedStatement {
                sql: r#"UPDATE "dup_keys" SET "val" = 'changed-k2' WHERE "code" = 'k2'"#.into(),
                expected_rows: Some(1),
            },
            CheckedStatement {
                sql: r#"UPDATE "dup_keys" SET "val" = 'corrupted' WHERE "code" = 'k1'"#.into(),
                expected_rows: Some(1),
            },
        ];
        let err = drv
            .exec_checked_dml_batch(&stmts)
            .await
            .expect_err(&format!("{db:?}: rows_affected > 1 must roll back"));
        assert!(
            matches!(err, DbError::ConcurrencyConflict { row_index: 1, .. }),
            "{db:?}: expected ConcurrencyConflict(row_index=1), got {err:?}"
        );

        // Also via apply_edits single row matching 2 rows
        let bad_edit = EditRequest {
            schema: None,
            table: "dup_keys".into(),
            kind: "update".into(),
            pk: vec![("code".into(), json!("k1"))],
            cells: vec![("val".into(), json!("corrupted"))],
            ..Default::default()
        };
        let err2 = write_ops::apply_edits(drv.as_ref(), &[bad_edit])
            .await
            .expect_err(&format!("{db:?}: apply_edits > 1 row match must roll back"));
        assert!(matches!(err2, DbError::ConcurrencyConflict { row_index: 0, .. }), "{err2:?}");

        // Database must be 100% untouched!
        let rows = drv.query("SELECT code, val FROM dup_keys ORDER BY code, val", 10).await.unwrap().rows;
        assert_eq!(
            rows,
            vec![
                vec![json!("k1"), json!("old1")],
                vec![json!("k1"), json!("old2")],
                vec![json!("k2"), json!("keep")],
            ]
        );
    }
}

#[tokio::test]
async fn sqlite_keyless_rowid_roundtrip_and_without_rowid_composite_pk() {
    use catio_lib::db::driver::EditRequest;
    use catio_lib::db::{write_ops, DbError};

    let drv = connect(&mem_args(DatabaseType::Sqlite)).await.expect("connect");

    // 1. Keyless SQLite table -> exposes _rowid_ AS __rowid
    drv.query("CREATE TABLE notes (title TEXT, body TEXT)", 0).await.unwrap();
    drv.query("INSERT INTO notes VALUES ('same', 'first'), ('same', 'second')", 0).await.unwrap();
    assert!(drv.table_has_row_identity(Some("main"), "notes").await.unwrap());
    let preview = drv.table_data(Some("main"), "notes", 10, 0).await.unwrap();
    assert_eq!(preview.columns[0].name, "__rowid");
    let rowid_2 = preview.rows[1][0].clone();

    let edit = EditRequest {
        schema: Some("main".into()),
        table: "notes".into(),
        kind: "update".into(),
        pk: vec![("_rowid_".into(), rowid_2.clone())],
        cells: vec![("body".into(), json!("second-edited"))],
        original_cells: vec![("body".into(), json!("second"))],
        ..Default::default()
    };
    assert_eq!(write_ops::apply_edits(drv.as_ref(), &[edit]).await.unwrap(), 1);
    let rows = drv.query("SELECT title, body FROM notes ORDER BY _rowid_", 10).await.unwrap().rows;
    assert_eq!(rows, vec![vec![json!("same"), json!("first")], vec![json!("same"), json!("second-edited")]]);

    // 2. WITHOUT ROWID table with composite PK -> refuses _rowid_, allows composite PK writeback
    drv.query(
        "CREATE TABLE kv (ns TEXT NOT NULL, k TEXT NOT NULL, v TEXT, PRIMARY KEY (ns, k)) WITHOUT ROWID",
        0,
    )
    .await
    .unwrap();
    drv.query("INSERT INTO kv VALUES ('app', 'theme', 'dawn'), ('app', 'lang', 'zh')", 0)
        .await
        .unwrap();
    assert!(
        !drv.table_has_row_identity(Some("main"), "kv").await.unwrap(),
        "WITHOUT ROWID table must never advertise rowid identity"
    );

    let bad_rowid_edit = EditRequest {
        schema: Some("main".into()),
        table: "kv".into(),
        kind: "update".into(),
        pk: vec![("_rowid_".into(), json!(1))],
        cells: vec![("v".into(), json!("amber"))],
        ..Default::default()
    };
    let err = write_ops::apply_edits(drv.as_ref(), &[bad_rowid_edit])
        .await
        .expect_err("WITHOUT ROWID table must reject _rowid_ write");
    assert!(matches!(err, DbError::Unsupported(_)), "expected Unsupported, got {err:?}");

    let composite_edit = EditRequest {
        schema: Some("main".into()),
        table: "kv".into(),
        kind: "update".into(),
        pk: vec![("ns".into(), json!("app")), ("k".into(), json!("theme"))],
        cells: vec![("v".into(), json!("grove"))],
        original_cells: vec![("v".into(), json!("dawn"))],
        ..Default::default()
    };
    assert_eq!(write_ops::apply_edits(drv.as_ref(), &[composite_edit]).await.unwrap(), 1);
    let kv_rows = drv.query("SELECT ns, k, v FROM kv ORDER BY ns, k", 10).await.unwrap().rows;
    assert_eq!(
        kv_rows,
        vec![
            vec![json!("app"), json!("lang"), json!("zh")],
            vec![json!("app"), json!("theme"), json!("grove")],
        ]
    );
}

#[tokio::test]
async fn sqlite_join_query_editability_and_grouped_base_table_writeback() {
    use catio_lib::db::dml::{group_join_edits_by_table, RowCellChange};
    use catio_lib::db::{write_ops, DbError};

    let drv = connect(&mem_args(DatabaseType::Sqlite)).await.expect("connect");
    drv.query("CREATE TABLE customers (id INTEGER PRIMARY KEY, name TEXT)", 0).await.unwrap();
    drv.query("CREATE TABLE orders (id INTEGER PRIMARY KEY, customer_id INTEGER, status TEXT, amount REAL)", 0)
        .await
        .unwrap();
    drv.query("INSERT INTO customers VALUES (10, 'Alice')", 0).await.unwrap();
    drv.query("INSERT INTO orders VALUES (100, 10, 'open', 55.5)", 0).await.unwrap();

    let sql = "SELECT o.id AS order_id, o.status, c.id AS customer_id, c.name, o.amount * 2 AS doubled \
               FROM orders o INNER JOIN customers c ON o.customer_id = c.id";
    let analysis = write_ops::analyze_query_editability(drv.as_ref(), sql)
        .await
        .expect("analyze join query");
    assert!(analysis.editable);
    assert!(analysis.is_join);
    assert_eq!(analysis.tables.len(), 2);
    assert!(analysis.tables.iter().all(|t| t.editable));
    // Computed expression column `doubled` must NOT be editable
    assert!(!analysis.columns[4].editable);
    assert!(analysis.columns[1].editable); // o.status
    assert!(analysis.columns[3].editable); // c.name

    let qr = drv.query(sql, 10).await.unwrap();
    let row = &qr.rows[0];

    // Edit BOTH orders.status and customers.name on the same JOIN result row -> grouped into 2 EditRequests!
    let changes = vec![
        RowCellChange {
            result_index: 1,
            column_name: "status".into(),
            original_value: json!("open"),
            new_value: json!("paid"),
            is_binary: false,
        },
        RowCellChange {
            result_index: 3,
            column_name: "name".into(),
            original_value: json!("Alice"),
            new_value: json!("Alice Chen"),
            is_binary: false,
        },
    ];
    let reqs = group_join_edits_by_table(&analysis, row, &changes).expect("group by base table");
    assert_eq!(reqs.len(), 2);
    assert_eq!(write_ops::apply_edits(drv.as_ref(), &reqs).await.unwrap(), 2);

    assert_eq!(drv.query("SELECT status FROM orders WHERE id = 100", 1).await.unwrap().rows[0][0], json!("paid"));
    assert_eq!(drv.query("SELECT name FROM customers WHERE id = 10", 1).await.unwrap().rows[0][0], json!("Alice Chen"));

    // Now simulate concurrent conflict on the 2nd base table -> 1st base table edit MUST also roll back!
    let conflict_changes = vec![
        RowCellChange {
            result_index: 1,
            column_name: "status".into(),
            original_value: json!("paid"),
            new_value: json!("shipped"),
            is_binary: false,
        },
        RowCellChange {
            result_index: 3,
            column_name: "name".into(),
            original_value: json!("STALE_CUSTOMER"),
            new_value: json!("Should Not Apply"),
            is_binary: false,
        },
    ];
    let conflict_reqs = group_join_edits_by_table(&analysis, row, &conflict_changes).unwrap();
    let err = write_ops::apply_edits(drv.as_ref(), &conflict_reqs).await.unwrap_err();
    assert!(matches!(err, DbError::ConcurrencyConflict { .. }), "got {err:?}");
    // orders.status must still be 'paid' (rolled back!)
    assert_eq!(drv.query("SELECT status FROM orders WHERE id = 100", 1).await.unwrap().rows[0][0], json!("paid"));
}
