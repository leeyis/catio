//! Reviewed imports use identical bytes/options in desktop and browser orchestration.
use catio_lib::db::{DatabaseType, driver::{connect,ConnectArgs}, table_import::ImportColumnMapping, write_ops};
use serde_json::json;

#[tokio::test]
async fn native_preview_reread_and_embedded_import_share_the_review_contract() {
    let file=tempfile::Builder::new().suffix(".csv").tempfile().unwrap();
    let original=b"report\nid;name\nunits;ignored\n1;  Ada  \n2;\"\"";
    std::fs::write(file.path(),original).unwrap();
    let options=serde_json::from_value(json!({"delimiter":";","headerRow":2,"dataStartRow":4,"trimValues":true,"emptyStringAsNull":false})).unwrap();
    let preview=catio_lib::db::commands::db_import_preview(file.path().to_str().unwrap().into(),Some(options),None).await.unwrap();
    assert_eq!(preview.rows,vec![vec![json!("1"),json!("Ada")],vec![json!("2"),json!("")]]);
    let options=preview.parse_options.as_ref();
    let mapping=vec![ImportColumnMapping{source_column:"id".into(),target_column:"id".into()},ImportColumnMapping{source_column:"name".into(),target_column:"name".into()}];
    for db_type in [DatabaseType::Sqlite,DatabaseType::Duckdb] {
        let drv=connect(&ConnectArgs{db_type,host:":memory:".into(),port:0,user:String::new(),database:None,driver_profile:None,options:None,secret:None,ssl:false,ssl_mode:None,ca_cert_path:None,ssl_reject_unauthorized:None, transport: None, tls_server_name: None, ..Default::default() }).await.unwrap();
        drv.query("CREATE TABLE target(id INTEGER PRIMARY KEY,name VARCHAR)",0).await.unwrap();
        drv.query("INSERT INTO target VALUES(9,'original')",0).await.unwrap();
        std::fs::write(file.path(),b"report\nid;name\nunits;ignored\n1;modified").unwrap();
        let bytes=std::fs::read(file.path()).unwrap();
        let mismatch = write_ops::import_bytes_reviewed(drv.as_ref(),None,"target","file.csv",&bytes,&mapping,"truncate",1,true,options,Some(&preview.source_fingerprint)).await.unwrap_err();
        assert!(matches!(mismatch, catio_lib::db::DbError::FingerprintMismatch { .. }), "expected FingerprintMismatch, got {mismatch:?}");
        assert_eq!(drv.query("SELECT id,name FROM target",10).await.unwrap().rows,vec![vec![json!(9),json!("original")]]);
        let result=write_ops::import_bytes_reviewed(drv.as_ref(),None,"target","file.csv",original,&mapping,"truncate",1,true,options,Some(&preview.source_fingerprint)).await.unwrap();
        assert_eq!(result.rows_imported,2);
        assert_eq!(drv.query("SELECT id,name FROM target ORDER BY id",10).await.unwrap().rows,vec![vec![json!(1),json!("Ada")],vec![json!(2),json!("")]]);
        // A different confirmed file may fail inside the second batch; replacement must roll back.
        let duplicate=b"report\nid;name\nunits;ignored\n1;first\n1;duplicate";
        let bad_preview=write_ops::import_preview_with_options("file.csv",duplicate,options).unwrap();
        assert!(write_ops::import_bytes_reviewed(drv.as_ref(),None,"target","file.csv",duplicate,&mapping,"truncate",1,true,options,Some(&bad_preview.source_fingerprint)).await.is_err());
        assert_eq!(drv.query("SELECT COUNT(*) FROM target",10).await.unwrap().rows[0][0],json!(2));
        assert_eq!(drv.query("SELECT name FROM target WHERE id=1",10).await.unwrap().rows[0][0],json!("Ada"));
        drv.close();
    }
}

#[tokio::test]
async fn wu14_gb18030_create_new_table_skip_upsert_and_continue_on_error() {
    use catio_lib::db::table_import::{ImportConflictStrategy, ImportParseOptions, ImportTargetMode};
    use catio_lib::db::write_ops::ImportExecutionOptions;
    use tokio_util::sync::CancellationToken;

    let (gb18030_bytes, _, _) = encoding_rs::GB18030.encode("id,city,score\n1,杭州𠮷,95.5\n2,成都,88.0\n");
    let opts = ImportParseOptions {
        encoding: Some("gb18030".into()),
        ..Default::default()
    };

    for db_type in [DatabaseType::Sqlite, DatabaseType::Duckdb] {
        let drv = connect(&ConnectArgs {
            db_type,
            host: ":memory:".into(),
            ..Default::default()
        })
        .await
        .unwrap();

        // 1. Auto-infer & CreateNewTable from GB18030 CSV
        let pv = write_ops::import_preview_with_options_for_db(
            "cities.csv",
            &gb18030_bytes,
            Some(&opts),
            Some(db_type),
        )
        .unwrap();
        assert!(pv.inferred_columns.as_ref().unwrap().len() == 3);
        let create_summary = write_ops::import_bytes_advanced(
            drv.as_ref(),
            None,
            "auto_cities",
            "cities.csv",
            &gb18030_bytes,
            &[],
            "append",
            100,
            false,
            pv.parse_options.as_ref(),
            Some(&pv.source_fingerprint),
            &ImportExecutionOptions {
                target_mode: ImportTargetMode::CreateNewTable,
                ..Default::default()
            },
            CancellationToken::new(),
            &|_, _| {},
        )
        .await
        .unwrap();
        assert!(create_summary.created_table);
        assert_eq!(create_summary.rows_imported, 2);
        let rows = drv
            .query("SELECT id, city FROM auto_cities ORDER BY id", 10)
            .await
            .unwrap()
            .rows;
        assert_eq!(rows[0][1], json!("杭州𠮷"));
        assert_eq!(rows[1][1], json!("成都"));

        // 2. Conflict strategies: Skip & Upsert
        drv.query("CREATE TABLE items (id INTEGER PRIMARY KEY, name TEXT)", 0)
            .await
            .unwrap();
        drv.query("INSERT INTO items VALUES (1, 'orig')", 0)
            .await
            .unwrap();
        let mapping = vec![
            ImportColumnMapping { source_column: "id".into(), target_column: "id".into() },
            ImportColumnMapping { source_column: "name".into(), target_column: "name".into() },
        ];
        let dup_csv = b"id,name\n1,new_name\n2,added\n";
        let dup_pv = write_ops::import_preview_with_options("items.csv", dup_csv, None).unwrap();

        let skip_res = write_ops::import_bytes_advanced(
            drv.as_ref(),
            None,
            "items",
            "items.csv",
            dup_csv,
            &mapping,
            "append",
            50,
            false,
            dup_pv.parse_options.as_ref(),
            Some(&dup_pv.source_fingerprint),
            &ImportExecutionOptions {
                conflict_strategy: ImportConflictStrategy::Skip,
                conflict_keys: vec!["id".into()],
                ..Default::default()
            },
            CancellationToken::new(),
            &|_, _| {},
        )
        .await
        .unwrap();
        assert_eq!(skip_res.rows_imported, 1);
        assert_eq!(skip_res.rows_skipped, 1);
        assert_eq!(
            drv.query("SELECT name FROM items WHERE id = 1", 1).await.unwrap().rows[0][0],
            json!("orig")
        );

        let upsert_res = write_ops::import_bytes_advanced(
            drv.as_ref(),
            None,
            "items",
            "items.csv",
            dup_csv,
            &mapping,
            "append",
            50,
            false,
            dup_pv.parse_options.as_ref(),
            Some(&dup_pv.source_fingerprint),
            &ImportExecutionOptions {
                conflict_strategy: ImportConflictStrategy::Upsert,
                conflict_keys: vec!["id".into()],
                ..Default::default()
            },
            CancellationToken::new(),
            &|_, _| {},
        )
        .await
        .unwrap();
        assert_eq!(upsert_res.rows_imported, 2);
        assert_eq!(
            drv.query("SELECT name FROM items WHERE id = 1", 1).await.unwrap().rows[0][0],
            json!("new_name")
        );

        // 3. continue_on_error: isolates failing rows (duplicate PK) inside batch, commits valid rows,
        //    and returns RFC 4180 error CSV.
        let mixed_csv = b"id,name\n1,dup_fail\n3,ok_three\n2,dup_fail_two\n4,ok_four\n";
        let mixed_pv = write_ops::import_preview_with_options("mixed.csv", mixed_csv, None).unwrap();
        let coe_res = write_ops::import_bytes_advanced(
            drv.as_ref(),
            None,
            "items",
            "mixed.csv",
            mixed_csv,
            &mapping,
            "append",
            2,
            false,
            mixed_pv.parse_options.as_ref(),
            Some(&mixed_pv.source_fingerprint),
            &ImportExecutionOptions {
                continue_on_error: true,
                ..Default::default()
            },
            CancellationToken::new(),
            &|_, _| {},
        )
        .await
        .unwrap();
        assert_eq!(coe_res.rows_imported, 2);
        assert_eq!(coe_res.rows_failed, 2);
        assert_eq!(coe_res.error_rows.len(), 2);
        assert_eq!(coe_res.error_rows[0].row_number, 1);
        assert_eq!(coe_res.error_rows[1].row_number, 3);
        let err_csv = coe_res.error_csv_content.as_deref().unwrap();
        assert!(err_csv.starts_with("row_number,error,id,name"));
        assert!(err_csv.contains("dup_fail"));
        assert_eq!(
            drv.query("SELECT COUNT(*) FROM items", 1).await.unwrap().rows[0][0],
            json!(4)
        );
        drv.close();
    }
}

fn parse_pg_test_args() -> Option<ConnectArgs> {
    let raw = std::env::var("CATIO_TEST_PG_URL").ok()?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(stripped) = trimmed
        .strip_prefix("postgres://")
        .or_else(|| trimmed.strip_prefix("postgresql://"))
    {
        let (auth, rest) = stripped.split_once('@')?;
        let (user, pass) = auth.split_once(':').unwrap_or((auth, ""));
        let (host_port, db_part) = rest.split_once('/').unwrap_or((rest, "postgres"));
        let db_name = db_part.split('?').next().unwrap_or("postgres");
        let (host, port_str) = host_port.split_once(':').unwrap_or((host_port, "5432"));
        let port: u16 = port_str.parse().unwrap_or(5432);
        return Some(ConnectArgs {
            db_type: DatabaseType::Postgres,
            host: host.into(),
            port,
            user: user.into(),
            database: Some(db_name.into()),
            secret: Some(pass.into()),
            ..Default::default()
        });
    }
    // Project convention from deploy/test/README.md: "host:port:user:password:dbname"
    let parts: Vec<&str> = trimmed.splitn(5, ':').collect();
    if parts.len() != 5 {
        return None;
    }
    Some(ConnectArgs {
        db_type: DatabaseType::Postgres,
        host: parts[0].into(),
        port: parts[1].parse().ok()?,
        user: parts[2].into(),
        secret: Some(parts[3].into()),
        database: Some(parts[4].into()),
        ..Default::default()
    })
}

#[tokio::test]
async fn wu14_postgres_copy_50k_and_savepoint_continue_on_error_no_25p02() {
    let Some(args) = parse_pg_test_args() else {
        return; // Env-gated Tier 2 PG test; skips cleanly when Docker PG is absent.
    };

    let drv = connect(&args).await.unwrap();

    let tbl = format!("wu14_copy_{:x}", rand::random::<u32>());
    drv.query(
        &format!(r#"CREATE TABLE "public"."{tbl}" (id INT PRIMARY KEY, label TEXT NOT NULL)"#),
        0,
    )
    .await
    .unwrap();

    // 1. 50,000-row COPY FROM STDIN high-speed import
    let mut csv_50k = String::from("id,label\n");
    for i in 1..=50_000 {
        use std::fmt::Write;
        let _ = writeln!(&mut csv_50k, "{i},row_{i}");
    }
    let mapping = vec![
        ImportColumnMapping { source_column: "id".into(), target_column: "id".into() },
        ImportColumnMapping { source_column: "label".into(), target_column: "label".into() },
    ];
    let pv = write_ops::import_preview_with_options("big.csv", csv_50k.as_bytes(), None).unwrap();
    let copy_res = write_ops::import_bytes_advanced(
        drv.as_ref(),
        Some("public"),
        &tbl,
        "big.csv",
        csv_50k.as_bytes(),
        &mapping,
        "append",
        500,
        false,
        pv.parse_options.as_ref(),
        Some(&pv.source_fingerprint),
        &write_ops::ImportExecutionOptions::default(),
        tokio_util::sync::CancellationToken::new(),
        &|_, _| {},
    )
    .await
    .unwrap();
    assert!(copy_res.used_copy, "PostgreSQL import must use COPY FROM STDIN fast path");
    assert_eq!(copy_res.rows_imported, 50_000);

    // 2. SAVEPOINT continue_on_error: duplicate PK + invalid integer MUST NOT trigger 25P02 avalanche!
    let mixed = b"id,label\n1,dup_pk\n50001,valid_after_dup\nbad_int,bad_type\n50002,valid_after_type_err\n";
    let pv2 = write_ops::import_preview_with_options("mixed.csv", mixed, None).unwrap();
    let coe = write_ops::import_bytes_advanced(
        drv.as_ref(),
        Some("public"),
        &tbl,
        "mixed.csv",
        mixed,
        &mapping,
        "append",
        2,
        false,
        pv2.parse_options.as_ref(),
        Some(&pv2.source_fingerprint),
        &write_ops::ImportExecutionOptions {
            continue_on_error: true,
            ..Default::default()
        },
        tokio_util::sync::CancellationToken::new(),
        &|_, _| {},
    )
    .await
    .unwrap();
    assert_eq!(coe.rows_imported, 2);
    assert_eq!(coe.rows_failed, 2);
    assert!(coe.error_rows.iter().all(|r| !r.error.contains("25P02")));
    assert_eq!(
        drv.query(&format!(r#"SELECT COUNT(*) FROM "public"."{tbl}""#), 1)
            .await
            .unwrap()
            .rows[0][0],
        json!(50_002)
    );
    let _ = drv.query(&format!(r#"DROP TABLE "public"."{tbl}""#), 0).await;
    drv.close();
}
