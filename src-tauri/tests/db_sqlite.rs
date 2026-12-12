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
