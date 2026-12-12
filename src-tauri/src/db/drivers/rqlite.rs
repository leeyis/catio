// adapted from dbx crates/dbx-core/src/db/rqlite_driver.rs, Apache-2.0
use async_trait::async_trait;
use serde::Deserialize;

use crate::db::{DbError, DatabaseType};
use crate::db::driver::{ConnectArgs, Driver, TableInfo, TableStructure, ColumnDef, IndexDef, ForeignKeyDef, TriggerDef, ErRelation};
use crate::db::result::{ColumnInfo, QueryResult};
use crate::db::drivers::http::{HttpClient, check_response_query};

/// rqlite driver — SQLite-over-HTTP.
/// sql_console = true.
pub struct RqliteDriver {
    http: HttpClient,
}

impl RqliteDriver {
    pub async fn connect(args: &ConnectArgs) -> Result<Self, DbError> {
        let http = HttpClient::from_args(args)?;
        let driver = Self { http };
        driver.test().await?;
        Ok(driver)
    }
}

#[derive(Debug, Deserialize)]
struct RqliteResponse {
    results: Vec<RqliteResult>,
}

#[derive(Debug, Deserialize)]
struct RqliteResult {
    #[serde(default)]
    columns: Vec<String>,
    #[serde(default)]
    types: Vec<String>,
    #[serde(default)]
    values: Vec<Vec<serde_json::Value>>,
    #[serde(default)]
    rows_affected: Option<u64>,
    #[serde(default)]
    error: Option<String>,
}

fn is_read(sql: &str) -> bool {
    crate::db::pagination::returns_rows(DatabaseType::Rqlite, sql)
}

async fn rqlite_query(http: &HttpClient, sql: &str) -> Result<RqliteResult, DbError> {
    let body = serde_json::json!([sql]);
    let resp = http
        .post("/db/query?blob_array")
        .json(&body)
        .send()
        .await
        .map_err(|e| DbError::QueryFailed(format!("rqlite request failed: {e}")))?;
    let resp = check_response_query(resp).await?;
    let text = resp.text().await
        .map_err(|e| DbError::QueryFailed(format!("rqlite read failed: {e}")))?;
    let response: RqliteResponse = serde_json::from_str(&text)
        .map_err(|e| DbError::QueryFailed(format!("rqlite parse error: {e}; body: {text}")))?;
    extract_first_result(response)
}

async fn rqlite_execute(http: &HttpClient, sql: &str) -> Result<RqliteResult, DbError> {
    let body = serde_json::json!([sql]);
    let resp = http
        .post("/db/execute")
        .json(&body)
        .send()
        .await
        .map_err(|e| DbError::QueryFailed(format!("rqlite request failed: {e}")))?;
    let resp = check_response_query(resp).await?;
    let text = resp.text().await
        .map_err(|e| DbError::QueryFailed(format!("rqlite read failed: {e}")))?;
    let response: RqliteResponse = serde_json::from_str(&text)
        .map_err(|e| DbError::QueryFailed(format!("rqlite parse error: {e}; body: {text}")))?;
    extract_first_result(response)
}

fn extract_first_result(response: RqliteResponse) -> Result<RqliteResult, DbError> {
    let result = response.results.into_iter().next()
        .ok_or_else(|| DbError::QueryFailed("rqlite returned no result".into()))?;
    if let Some(ref err) = result.error {
        if !err.is_empty() {
            return Err(DbError::QueryFailed(format!("rqlite error: {err}")));
        }
    }
    Ok(result)
}

fn value_by_column(columns: &[String], row: &[serde_json::Value], name: &str) -> Option<String> {
    columns.iter().position(|c| c.eq_ignore_ascii_case(name))
        .and_then(|i| row.get(i))
        .and_then(|v| match v {
            serde_json::Value::Null => None,
            serde_json::Value::String(s) => Some(s.clone()),
            serde_json::Value::Number(n) => Some(n.to_string()),
            serde_json::Value::Bool(b) => Some(b.to_string()),
            other => Some(other.to_string()),
        })
}

fn sqlite_ident(value: &str) -> String {
    format!("\"{}\"", value.replace('"', "\"\""))
}

#[async_trait]
impl Driver for RqliteDriver {
    fn db_type(&self) -> DatabaseType { DatabaseType::Rqlite }

    async fn exec_statement_batch(&self, statements: crate::db::driver::StatementBatch) -> Result<u64,DbError> {
        // One HTTP request is one actual rqlite transaction. Never simulate it with
        // separate BEGIN/COMMIT requests (there is no pinned HTTP SQL session).
        const MAX_TRANSACTION_BYTES:usize=8*1024*1024;
        let mut body=vec![b'['];let mut count=0;
        for statement in statements {
            let encoded=serde_json::to_vec(&statement?).map_err(|e|DbError::QueryFailed(e.to_string()))?;
            if body.len()+encoded.len()+2>MAX_TRANSACTION_BYTES { return Err(DbError::Unsupported("rqlite atomic batch exceeds 8 MiB; target unchanged".into())); }
            if count>0 {body.push(b',');} body.extend_from_slice(&encoded);count+=1;
        }
        if count==0 {return Ok(0);}
        body.push(b']');
        let response=self.http.post("/db/execute?transaction").header(reqwest::header::CONTENT_TYPE,"application/json")
            .body(body).send().await.map_err(|e|DbError::QueryFailed(format!("rqlite transaction request failed; verify outcome before retry: {e}")))?;
        let response=check_response_query(response).await?;
        let response:RqliteResponse=response.json().await.map_err(|e|DbError::QueryFailed(format!("Invalid rqlite transaction receipt: {e}")))?;
        let mut affected=0;
        for result in &response.results {
            if let Some(error)=result.error.as_deref().filter(|e|!e.is_empty()) {return Err(DbError::QueryFailed(error.into()));}
            affected+=result.rows_affected.unwrap_or(0);
        }
        if response.results.len()!=count {return Err(DbError::QueryFailed("Incomplete rqlite transaction receipt; verify outcome before retry".into()));}
        Ok(affected)
    }

    async fn exec_checked_dml_batch(
        &self,
        statements: &[crate::db::driver::CheckedStatement],
    ) -> Result<Vec<u64>, DbError> {
        if statements.is_empty() {
            return Ok(Vec::new());
        }
        const MAX_TRANSACTION_BYTES: usize = 8 * 1024 * 1024;
        // Pack each DML statement followed by an in-transaction SQLite `changes()` guard
        // using `json()` (which raises a SQLite error on malformed JSON and rolls back the
        // entire `/db/execute?transaction` HTTP batch atomically before COMMIT).
        let mut payload_stmts: Vec<String> = Vec::with_capacity(statements.len() * 2);
        let mut stmt_result_indices: Vec<(usize, Option<usize>, Option<u64>)> =
            Vec::with_capacity(statements.len());
        for stmt in statements {
            let dml_idx = payload_stmts.len();
            payload_stmts.push(stmt.sql.clone());
            let guard_idx = if let Some(expected) = stmt.expected_rows {
                let idx = payload_stmts.len();
                payload_stmts.push(format!(
                    "SELECT json(CASE WHEN changes() = {expected} THEN '{{}}' ELSE 'CATIO_CONCURRENCY_CONFLICT' END)"
                ));
                Some(idx)
            } else {
                None
            };
            stmt_result_indices.push((dml_idx, guard_idx, stmt.expected_rows));
        }

        let body = serde_json::to_vec(&payload_stmts)
            .map_err(|e| DbError::QueryFailed(e.to_string()))?;
        if body.len() > MAX_TRANSACTION_BYTES {
            return Err(DbError::Unsupported(
                "rqlite atomic batch exceeds 8 MiB; target unchanged".into(),
            ));
        }

        let response = self
            .http
            .post("/db/execute?transaction")
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(body)
            .send()
            .await
            .map_err(|e| {
                DbError::QueryFailed(format!(
                    "rqlite transaction request failed; verify outcome before retry: {e}"
                ))
            })?;
        let response = check_response_query(response).await?;
        let response: RqliteResponse = response.json().await.map_err(|e| {
            DbError::QueryFailed(format!("Invalid rqlite transaction receipt: {e}"))
        })?;

        let mut affected = Vec::with_capacity(statements.len());
        for (row_index, (dml_idx, guard_idx, expected_rows)) in
            stmt_result_indices.iter().enumerate()
        {
            let dml_res = response.results.get(*dml_idx).ok_or_else(|| {
                DbError::QueryFailed(
                    "Incomplete rqlite transaction receipt; verify outcome before retry".into(),
                )
            })?;
            if let Some(error) = dml_res.error.as_deref().filter(|e| !e.is_empty()) {
                return Err(DbError::QueryFailed(error.into()));
            }
            let actual = dml_res.rows_affected.unwrap_or(0);
            if let (Some(g_idx), Some(expected)) = (guard_idx, expected_rows) {
                let guard_failed = response
                    .results
                    .get(*g_idx)
                    .and_then(|r| r.error.as_deref())
                    .is_some_and(|e| !e.is_empty());
                if guard_failed || actual != *expected {
                    return Err(DbError::ConcurrencyConflict {
                        row_index,
                        detail: format!(
                            "expected {expected} affected row(s), got {actual}; transaction rolled back"
                        ),
                    });
                }
            }
            affected.push(actual);
        }
        Ok(affected)
    }

    async fn test(&self) -> Result<String, DbError> {
        // Validate with SELECT 1 via /db/query
        let result = rqlite_query(&self.http, "SELECT 1 AS n").await
            .map_err(|e| DbError::ConnectFailed(format!("rqlite connect failed: {e}")))?;
        let val = result.values.first()
            .and_then(|row| row.first())
            .map(|v| v.to_string())
            .unwrap_or_else(|| "1".to_string());
        Ok(format!("rqlite ok (SELECT 1 = {val})"))
    }

    async fn query(&self, sql: &str, max_rows: u32) -> Result<QueryResult, DbError> {
        if is_read(sql) {
            let result = rqlite_query(&self.http, sql).await?;
            let columns: Vec<ColumnInfo> = result.columns.iter().enumerate().map(|(index,c)| ColumnInfo {
                name: c.clone(),
                type_name: result.types.get(index).cloned().unwrap_or_default(),
                pk: false,
            }).collect();
            let mut rows = result.values;
            let truncated = rows.len() > max_rows as usize;
            if truncated {
                rows.truncate(max_rows as usize);
            }
            // With blob_array, the API represents BLOB as a byte array; SQL text,
            // including JSON and base64-looking strings, remains a JSON string.
            let mut binary_cells=Vec::new();
            for (r,row) in rows.iter_mut().enumerate() {
                for (c,value) in row.iter_mut().enumerate() {
                    if let Some(array)=value.as_array() {
                        let bytes=array.iter().map(|v|v.as_u64().and_then(|n|u8::try_from(n).ok())
                            .ok_or_else(||DbError::QueryFailed("Invalid rqlite BLOB byte array".into())))
                            .collect::<Result<Vec<_>,_>>()?;
                        *value=crate::db::result::binary_to_json(&bytes);binary_cells.push([r,c]);
                    }
                }
            }
            Ok(QueryResult { binary_cells, large_values: Vec::new(), columns, rows, rows_affected: None, truncated, ..Default::default() })
        } else {
            let result = rqlite_execute(&self.http, sql).await?;
            Ok(QueryResult {
                binary_cells: Vec::new(),
                large_values: Vec::new(),
                columns: vec![],
                rows: vec![],
                rows_affected: result.rows_affected,
                truncated: false,
                ..Default::default()
            })
        }
    }

    async fn default_namespace(&self)->Result<Option<String>,DbError>{Ok(Some("main".into()))}
    async fn list_schemas(&self) -> Result<Vec<String>, DbError> {
        Ok(vec!["main".to_string()])
    }

    async fn list_tables(&self, _schema: &str) -> Result<Vec<TableInfo>, DbError> {
        let result = rqlite_query(
            &self.http,
            "SELECT name, type FROM sqlite_master \
             WHERE type IN ('table', 'view') AND name NOT LIKE 'sqlite_%' \
             ORDER BY name",
        ).await?;

        let tables: Vec<TableInfo> = result.values.iter().map(|row| {
            let name = row.first().and_then(|v| v.as_str()).unwrap_or("").to_string();
            let kind_raw = row.get(1).and_then(|v| v.as_str()).unwrap_or("table");
            let kind = if kind_raw.eq_ignore_ascii_case("view") { "view" } else { "table" };
            TableInfo { name, kind: kind.into(), rows_estimate: None }
        }).collect();
        Ok(tables)
    }

    async fn table_structure(&self, _schema: &str, table: &str) -> Result<TableStructure, DbError> {
        // columns via PRAGMA table_info
        let col_result = rqlite_query(
            &self.http,
            &format!("PRAGMA table_info({})", sqlite_ident(table)),
        ).await?;

        let columns: Vec<ColumnDef> = col_result.values.iter().map(|row| {
            let name = value_by_column(&col_result.columns, row, "name").unwrap_or_default();
            let type_name = value_by_column(&col_result.columns, row, "type").unwrap_or_default();
            let notnull: i64 = value_by_column(&col_result.columns, row, "notnull")
                .and_then(|s| s.parse().ok()).unwrap_or(0);
            let nullable = notnull == 0;
            let default = value_by_column(&col_result.columns, row, "dflt_value");
            let pk: i64 = value_by_column(&col_result.columns, row, "pk")
                .and_then(|s| s.parse().ok()).unwrap_or(0);
            let key = if pk > 0 { "PK" } else { "" };
            ColumnDef { name, type_name, nullable, default, key: key.into(), comment: String::new() }
        }).collect();

        // indexes via PRAGMA index_list
        let idx_list = rqlite_query(
            &self.http,
            &format!("PRAGMA index_list({})", sqlite_ident(table)),
        ).await.unwrap_or_else(|_| RqliteResult {
            types: Vec::new(),
            columns: vec![], values: vec![], rows_affected: None, error: None
        });

        let mut indexes: Vec<IndexDef> = Vec::new();
        for row in &idx_list.values {
            let idx_name = match value_by_column(&idx_list.columns, row, "name") {
                Some(n) if !n.is_empty() => n,
                _ => continue,
            };
            let unique: i64 = value_by_column(&idx_list.columns, row, "unique")
                .and_then(|s| s.parse().ok()).unwrap_or(0);

            // Get columns for this index
            let idx_info = rqlite_query(
                &self.http,
                &format!("PRAGMA index_info({})", sqlite_ident(&idx_name)),
            ).await.unwrap_or_else(|_| RqliteResult {
                types: Vec::new(),
                columns: vec![], values: vec![], rows_affected: None, error: None
            });
            let idx_cols: Vec<String> = idx_info.values.iter()
                .filter_map(|r| value_by_column(&idx_info.columns, r, "name"))
                .collect();

            let cols_csv = idx_cols.join(", ");
            let column_defs = crate::db::native_ddl::build_index_column_defs(&cols_csv, &columns);
            indexes.push(IndexDef {
                name: idx_name,
                columns: cols_csv,
                unique: unique != 0,
                method: "btree".into(),
                column_defs,
                predicate: None,
            });
        }

        // foreign keys via PRAGMA foreign_key_list
        let fk_list = rqlite_query(
            &self.http,
            &format!("PRAGMA foreign_key_list({})", sqlite_ident(table)),
        ).await.unwrap_or_else(|_| RqliteResult {
            types: Vec::new(),
            columns: vec![], values: vec![], rows_affected: None, error: None
        });

        let fks: Vec<ForeignKeyDef> = fk_list.values.iter().map(|row| {
            let _id = value_by_column(&fk_list.columns, row, "id").unwrap_or_else(|| "0".to_string());
            let from_col = value_by_column(&fk_list.columns, row, "from").unwrap_or_default();
            let ref_table = value_by_column(&fk_list.columns, row, "table").unwrap_or_default();
            let ref_col = value_by_column(&fk_list.columns, row, "to").unwrap_or_default();
            ForeignKeyDef {
                column: from_col,
                references: format!("main.{}.{}", ref_table, ref_col),
                on_delete: value_by_column(&fk_list.columns, row, "on_delete")
                    .unwrap_or_else(|| "NO ACTION".into()),
                on_update: value_by_column(&fk_list.columns, row, "on_update")
                    .unwrap_or_else(|| "NO ACTION".into()),
                // rqlite=SQLite over HTTP:FK 无可 ALTER DROP 的命名约束,留空。
                constraint_name: None,
            }
        }).collect();

        // triggers via sqlite_master（按表过滤）
        let trg = rqlite_query(
            &self.http,
            &format!(
                "SELECT name FROM sqlite_master WHERE type = 'trigger' AND tbl_name = '{}' ORDER BY name",
                table.replace('\'', "''"),
            ),
        ).await.unwrap_or_else(|_| RqliteResult {
            types: Vec::new(),
            columns: vec![], values: vec![], rows_affected: None, error: None
        });
        let triggers: Vec<TriggerDef> = trg.values.iter()
            .filter_map(|row| value_by_column(&trg.columns, row, "name"))
            .filter(|n| !n.is_empty())
            .map(|name| TriggerDef { name, timing: None, event: None })
            .collect();

        Ok(TableStructure {
            comment: String::new(),
            columns,
            indexes,
            fks,
            triggers,
            ..Default::default()
        })
    }

    async fn table_ddl(
        &self,
        schema: &str,
        table: &str,
        include_storage: bool,
    ) -> Result<crate::db::driver::NativeDdlResult, DbError> {
        let res = rqlite_query(
            &self.http,
            &format!(
                "SELECT sql FROM sqlite_master WHERE type IN ('table', 'view') AND name = '{}'",
                table.replace('\'', "''")
            ),
        )
        .await;
        if let Ok(r) = res {
            if let Some(raw) = r
                .values
                .first()
                .and_then(|row| value_by_column(&r.columns, row, "sql"))
                .filter(|s| !s.trim().is_empty())
            {
                let formatted = if include_storage {
                    raw.trim().to_string()
                } else {
                    crate::db::native_ddl::strip_sqlite_storage_options(&raw)
                };
                let ddl = if formatted.ends_with(';') { formatted } else { format!("{formatted};") };
                return Ok(crate::db::driver::NativeDdlResult {
                    source: "native".into(),
                    ddl,
                    warnings: Vec::new(),
                    engine_detail: Some("sqlite_master".into()),
                });
            }
        }
        let st = self.table_structure(schema, table).await?;
        Ok(crate::db::native_ddl::reconstruct_table_ddl(
            DatabaseType::Rqlite,
            Some(schema),
            table,
            &st,
            include_storage,
        ))
    }

    async fn er_relations(&self, _schema: &str) -> Result<Vec<ErRelation>, DbError> {
        let tables=self.list_tables("main").await?;
        let mut relations=Vec::new();
        for table in tables.iter().filter(|t|t.kind=="table"){
            let keys=rqlite_query(&self.http,&format!("PRAGMA foreign_key_list({})",sqlite_ident(&table.name))).await?;
            for row in &keys.values{
                let value=|name|value_by_column(&keys.columns,row,name).unwrap_or_default();
                let target=value("table");let mut to_col=value("to");
                let seq=value("seq").parse::<u32>().ok();let id=value("id");
                if to_col.is_empty(){
                    let primary=rqlite_query(&self.http,&format!("PRAGMA table_info({})",sqlite_ident(&target))).await?;
                    let mut columns:Vec<_>=primary.values.iter().filter_map(|r|{
                        let pos=value_by_column(&primary.columns,r,"pk")?.parse::<u32>().ok()?;
                        (pos>0).then(||(pos,value_by_column(&primary.columns,r,"name").unwrap_or_default()))
                    }).collect();columns.sort_by_key(|(pos,_)|*pos);
                    let width=keys.values.iter().filter(|r|value_by_column(&keys.columns,r,"id").as_deref()==Some(id.as_str())).count();
                    if columns.len()==width{to_col=seq.and_then(|i|columns.get(i as usize).map(|(_,name)|name.clone())).unwrap_or_default();}
                }
                relations.push(ErRelation{from:table.name.clone(),from_col:value("from"),to:target,to_col,
                    from_schema:Some("main".into()),to_schema:Some("main".into()),constraint_id:Some(format!("sqlite-fk-{id}")),ordinal:seq.map(|v|v+1),column_count:None});
            }
        }
        Ok(ErRelation::complete_groups(relations))
    }
}
