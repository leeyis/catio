//! Shared desktop/Web write orchestration. No transport, AppHandle or user filesystem paths.
//! Never construct transactions by sending BEGIN/COMMIT through a pooled Driver::query.
use std::io::{BufRead, BufReader, BufWriter, Seek, SeekFrom, Write};
use crate::db::{DatabaseType, DbError, driver::{CheckedStatement, Driver, EditRequest, StatementBatch}, dialect::{is_internal_row_identity_column, qualified_table, verified_unique_key_candidates}};
use crate::db::dml::{
    self, ConditionalUpdateRequest, ConditionalUpdateResult, EditableColumnMapping,
    EditableTableTarget, ParsedSelectItem, QueryEditabilityAnalysis,
};
use crate::db::table_import::{self as ti, ImportColumnMapping};
use crate::db::transfer::{self as tr, TransferColumnMapping, TransferMode};
use crate::db::commands::{ImportPreview, ImportSummary, TransferSummary};

fn sql_writer(driver: &dyn Driver) -> Result<(), DbError> {
    if !driver.capabilities().writable {
        return Err(DbError::Unsupported("read-only engine".into()));
    }
    if matches!(driver.db_type(), DatabaseType::Redis | DatabaseType::Mongodb | DatabaseType::Elasticsearch) {
        return Err(DbError::Unsupported("Use the native document/key editor for this engine".into()));
    }
    Ok(())
}

pub async fn apply_edits(driver: &dyn Driver, edits: &[EditRequest]) -> Result<u64, DbError> {
    sql_writer(driver)?;
    // Validate EVERY request (including engine virtual-row-key rules such as SQLite WITHOUT ROWID)
    // BEFORE sending the first write.
    let mut checked = Vec::with_capacity(edits.len());
    for edit in edits {
        if edit.kind != "insert" {
            let pk_names: Vec<&str> = edit.pk.iter().map(|(k, _)| k.as_str()).collect();
            driver
                .validate_virtual_row_key(edit.schema.as_deref(), &edit.table, &pk_names)
                .await?;
        }
        let sql = crate::db::commands::build_sql(driver.db_type(), edit)?;
        // Every single-row UPDATE/DELETE MUST affect exactly 1 row (0 = concurrent conflict,
        // >1 = key matched multiple rows -> immediate ROLLBACK before COMMIT!).
        let expected_rows = match edit.kind.as_str() {
            "update" | "delete" => Some(1),
            _ => None,
        };
        checked.push(CheckedStatement { sql, expected_rows });
    }
    if checked.is_empty() {
        return Ok(0);
    }

    if driver.capabilities().transactions {
        let mut verified_tables = std::collections::HashSet::new();
        for edit in edits {
            if verified_tables.insert((edit.schema.as_deref(), edit.table.as_str())) {
                driver
                    .ensure_atomic_table(edit.schema.as_deref(), &edit.table)
                    .await?;
            }
        }
        // Single-row edits (especially with optimistic-lock `original_cells`) AND multi-row
        // edits BOTH run inside an explicit transaction via `exec_checked_dml_batch` so every
        // row count is verified BEFORE COMMIT — never autocommit!
        let counts = driver.exec_checked_dml_batch(&checked).await?;
        return Ok(counts.into_iter().sum());
    }

    // Non-transactional engines (e.g. ClickHouse single-row INSERT): only permit a single
    // non-optimistic insert; refuse multi-row or optimistic-locked writes that cannot roll back.
    if checked.len() == 1 && edits[0].kind == "insert" && edits[0].original_cells.is_empty() {
        return Ok(driver
            .query(&checked[0].sql, 0)
            .await?
            .rows_affected
            .unwrap_or(0));
    }
    Err(DbError::Unsupported(
        "This engine cannot atomically verify or save row edits in a transaction".into(),
    ))
}

/// Analyze whether a single-table or JOIN `SELECT` query's result columns can safely be written
/// back to their base tables (requiring all PK / verified unique-key / physical row-id columns
/// for each editable base table to be present in the projection).
pub async fn analyze_query_editability(
    driver: &dyn Driver,
    sql: &str,
) -> Result<QueryEditabilityAnalysis, DbError> {
    if !driver.capabilities().writable
        || matches!(
            driver.db_type(),
            DatabaseType::Redis | DatabaseType::Mongodb | DatabaseType::Elasticsearch | DatabaseType::Clickhouse
        )
    {
        return Ok(QueryEditabilityAnalysis {
            editable: false,
            is_join: false,
            reason: Some("Result writeback is not supported for this engine".into()),
            tables: Vec::new(),
            columns: Vec::new(),
        });
    }

    let parsed = dml::parse_select_editability(driver.db_type(), sql);
    if !parsed.editable_shape {
        return Ok(QueryEditabilityAnalysis {
            editable: false,
            is_join: parsed.tables.len() > 1,
            reason: parsed.reason,
            tables: Vec::new(),
            columns: Vec::new(),
        });
    }

    let default_ns = driver.default_namespace().await.ok().flatten().unwrap_or_default();
    let mut table_structures = Vec::with_capacity(parsed.tables.len());
    for tbl in &parsed.tables {
        let lookup_schema = tbl.schema.as_deref().unwrap_or(default_ns.as_str());
        let st = driver.table_structure(lookup_schema, &tbl.table).await.ok();
        table_structures.push(st);
    }

    // Expand SELECT items into concrete result column mappings.
    let mut columns: Vec<EditableColumnMapping> = Vec::new();
    let mut res_idx = 0usize;
    for item in &parsed.items {
        match item {
            ParsedSelectItem::AllStar => {
                for (t_idx, tbl) in parsed.tables.iter().enumerate() {
                    if let Some(st) = &table_structures[t_idx] {
                        for col in &st.columns {
                            columns.push(EditableColumnMapping {
                                result_index: res_idx,
                                output_name: col.name.clone(),
                                table_alias: Some(tbl.alias.clone()),
                                schema: tbl.schema.clone(),
                                table: Some(tbl.table.clone()),
                                column_name: Some(col.name.clone()),
                                editable: false,
                                is_pk: col.key == "PK",
                                reason: None,
                            });
                            res_idx += 1;
                        }
                    }
                }
            }
            ParsedSelectItem::TableStar { qualifier } => {
                if let Some(t_idx) = parsed.tables.iter().position(|t| {
                    t.alias.eq_ignore_ascii_case(qualifier) || t.table.eq_ignore_ascii_case(qualifier)
                }) {
                    let tbl = &parsed.tables[t_idx];
                    if let Some(st) = &table_structures[t_idx] {
                        for col in &st.columns {
                            columns.push(EditableColumnMapping {
                                result_index: res_idx,
                                output_name: col.name.clone(),
                                table_alias: Some(tbl.alias.clone()),
                                schema: tbl.schema.clone(),
                                table: Some(tbl.table.clone()),
                                column_name: Some(col.name.clone()),
                                editable: false,
                                is_pk: col.key == "PK",
                                reason: None,
                            });
                            res_idx += 1;
                        }
                    }
                }
            }
            ParsedSelectItem::QualifiedColumn { qualifier, column, output_name } => {
                let matched = parsed.tables.iter().enumerate().find(|(_, t)| {
                    t.alias.eq_ignore_ascii_case(qualifier) || t.table.eq_ignore_ascii_case(qualifier)
                });
                if let Some((t_idx, tbl)) = matched {
                    let is_pk = table_structures[t_idx]
                        .as_ref()
                        .and_then(|st| st.columns.iter().find(|c| c.name.eq_ignore_ascii_case(column)))
                        .is_some_and(|c| c.key == "PK");
                    columns.push(EditableColumnMapping {
                        result_index: res_idx,
                        output_name: output_name.clone(),
                        table_alias: Some(tbl.alias.clone()),
                        schema: tbl.schema.clone(),
                        table: Some(tbl.table.clone()),
                        column_name: Some(column.clone()),
                        editable: false,
                        is_pk,
                        reason: None,
                    });
                } else {
                    columns.push(EditableColumnMapping {
                        result_index: res_idx,
                        output_name: output_name.clone(),
                        table_alias: None,
                        schema: None,
                        table: None,
                        column_name: None,
                        editable: false,
                        is_pk: false,
                        reason: Some(format!("Unknown table qualifier '{qualifier}'")),
                    });
                }
                res_idx += 1;
            }
            ParsedSelectItem::BareColumn { column, output_name } => {
                let mut owners = Vec::new();
                for (t_idx, tbl) in parsed.tables.iter().enumerate() {
                    if let Some(st) = &table_structures[t_idx] {
                        if let Some(cdef) = st.columns.iter().find(|c| c.name.eq_ignore_ascii_case(column)) {
                            owners.push((tbl, cdef));
                        }
                    }
                }
                if owners.len() == 1 {
                    let (tbl, cdef) = owners[0];
                    columns.push(EditableColumnMapping {
                        result_index: res_idx,
                        output_name: output_name.clone(),
                        table_alias: Some(tbl.alias.clone()),
                        schema: tbl.schema.clone(),
                        table: Some(tbl.table.clone()),
                        column_name: Some(cdef.name.clone()),
                        editable: false,
                        is_pk: cdef.key == "PK",
                        reason: None,
                    });
                } else if parsed.tables.len() == 1
                    && matches!(column.to_ascii_lowercase().as_str(), "ctid" | "_rowid_" | "rowid")
                {
                    let tbl = &parsed.tables[0];
                    columns.push(EditableColumnMapping {
                        result_index: res_idx,
                        output_name: output_name.clone(),
                        table_alias: Some(tbl.alias.clone()),
                        schema: tbl.schema.clone(),
                        table: Some(tbl.table.clone()),
                        column_name: Some(column.clone()),
                        editable: false,
                        is_pk: false,
                        reason: Some("physical row locator".into()),
                    });
                } else {
                    columns.push(EditableColumnMapping {
                        result_index: res_idx,
                        output_name: output_name.clone(),
                        table_alias: None,
                        schema: None,
                        table: None,
                        column_name: None,
                        editable: false,
                        is_pk: false,
                        reason: Some(if owners.is_empty() {
                            format!("Column '{column}' not found in base table metadata")
                        } else {
                            format!("Ambiguous column '{column}' across multiple joined tables")
                        }),
                    });
                }
                res_idx += 1;
            }
            ParsedSelectItem::Expression { output_name } => {
                columns.push(EditableColumnMapping {
                    result_index: res_idx,
                    output_name: output_name.clone(),
                    table_alias: None,
                    schema: None,
                    table: None,
                    column_name: None,
                    editable: false,
                    is_pk: false,
                    reason: Some("Computed expression column is read-only".into()),
                });
                res_idx += 1;
            }
        }
    }

    // Determine editability for each base table (requires complete PK, verified non-null UNIQUE index,
    // or explicitly projected physical row locator).
    let mut targets = Vec::with_capacity(parsed.tables.len());
    for (t_idx, tbl) in parsed.tables.iter().enumerate() {
        let Some(st) = &table_structures[t_idx] else {
            targets.push(EditableTableTarget {
                alias: tbl.alias.clone(),
                schema: tbl.schema.clone(),
                table: tbl.table.clone(),
                pk_columns: Vec::new(),
                pk_result_indexes: Vec::new(),
                row_id_column: None,
                row_id_result_index: None,
                editable: false,
                reason: Some(format!("Table '{}' metadata unavailable", tbl.table)),
            });
            continue;
        };

        let find_projected_col = |name: &str| -> Option<usize> {
            columns
                .iter()
                .find(|c| {
                    c.table_alias.as_deref().is_some_and(|a| a.eq_ignore_ascii_case(&tbl.alias))
                        && c.column_name.as_deref().is_some_and(|cn| cn.eq_ignore_ascii_case(name))
                })
                .map(|c| c.result_index)
        };

        let mut pk_cols: Vec<String> = st
            .columns
            .iter()
            .filter(|c| c.key == "PK")
            .map(|c| c.name.clone())
            .collect();

        // If no declared PK, check verified non-null unique index candidates.
        if pk_cols.is_empty() {
            for candidate in verified_unique_key_candidates(st) {
                if candidate.iter().all(|c| find_projected_col(c).is_some()) {
                    pk_cols = candidate;
                    break;
                }
            }
        }

        let pk_indexes: Vec<usize> = pk_cols.iter().filter_map(|c| find_projected_col(c)).collect();
        let pk_complete = !pk_cols.is_empty() && pk_indexes.len() == pk_cols.len();

        let (row_id_column, row_id_result_index) = if !pk_complete {
            let physical = match driver.db_type() {
                DatabaseType::Postgres => Some("ctid"),
                DatabaseType::Sqlite => Some("_rowid_"),
                DatabaseType::Jdbc if driver.driver_profile().is_some_and(|p| p.eq_ignore_ascii_case("oracle")) => {
                    Some("ROWID")
                }
                _ => None,
            };
            if let Some(pcol) = physical {
                if let Some(idx) = find_projected_col(pcol).or_else(|| {
                    if pcol == "_rowid_" { find_projected_col("rowid") } else { None }
                }) {
                    (Some(pcol.to_string()), Some(idx))
                } else {
                    (None, None)
                }
            } else {
                (None, None)
            }
        } else {
            (None, None)
        };

        let table_editable = pk_complete || row_id_result_index.is_some();
        let reason = if table_editable {
            None
        } else if pk_cols.is_empty() {
            Some(format!("Table '{}' has no primary key or projected row identifier", tbl.table))
        } else {
            Some(format!(
                "Primary key column(s) [{}] of '{}' must be included in SELECT to enable writeback",
                pk_cols.join(", "),
                tbl.table
            ))
        };

        targets.push(EditableTableTarget {
            alias: tbl.alias.clone(),
            schema: tbl.schema.clone(),
            table: tbl.table.clone(),
            pk_columns: pk_cols,
            pk_result_indexes: pk_indexes,
            row_id_column,
            row_id_result_index,
            editable: table_editable,
            reason,
        });
    }

    // Mark mapped base columns editable iff their owning base table is editable and it's not a locator.
    for col in &mut columns {
        if col.column_name.is_none() || col.reason.is_some() {
            continue;
        }
        if let Some(alias) = &col.table_alias {
            if let Some(target) = targets.iter().find(|t| t.alias.eq_ignore_ascii_case(alias)) {
                if target.editable {
                    col.editable = true;
                } else {
                    col.reason = target.reason.clone();
                }
            }
        }
    }

    let editable = targets.iter().any(|t| t.editable) && columns.iter().any(|c| c.editable);
    let reason = if editable {
        None
    } else {
        targets
            .iter()
            .find_map(|t| t.reason.clone())
            .or_else(|| Some("No editable base table columns found in query".into()))
    };

    Ok(QueryEditabilityAnalysis {
        editable,
        is_join: targets.len() > 1,
        reason,
        tables: targets,
        columns,
    })
}

/// Preview (`dry_run: true`) or execute (`dry_run: false`) a parameterized/injection-safe
/// conditional batch UPDATE. Respects `GuardedDriver` read-only protection and transactional rollback.
pub async fn execute_conditional_update(
    driver: &dyn Driver,
    req: &ConditionalUpdateRequest,
) -> Result<ConditionalUpdateResult, DbError> {
    sql_writer(driver)?;
    let (count_sql, update_sql) = dml::build_conditional_update_sql(driver.db_type(), req)?;

    let count_res = driver.query(&count_sql, 1).await?;
    let matched_rows = count_res
        .rows
        .first()
        .and_then(|r| r.first())
        .and_then(|v| {
            v.as_u64()
                .or_else(|| v.as_i64().and_then(|n| u64::try_from(n).ok()))
                .or_else(|| v.as_str().and_then(|s| s.parse::<u64>().ok()))
        })
        .unwrap_or(0);

    if req.dry_run {
        return Ok(ConditionalUpdateResult {
            sql: update_sql,
            dry_run: true,
            matched_rows,
            affected_rows: 0,
        });
    }

    if let Some(max_rows) = req.expected_max_rows {
        if matched_rows > max_rows {
            return Err(DbError::ConcurrencyConflict {
                row_index: 0,
                detail: format!(
                    "conditional update matched {matched_rows} rows, exceeding safety cap {max_rows}"
                ),
            });
        }
    }

    let affected_rows = if driver.capabilities().transactions {
        driver
            .ensure_atomic_table(req.schema.as_deref(), &req.table)
            .await?;
        let stmt = CheckedStatement {
            sql: update_sql.clone(),
            expected_rows: req.expected_max_rows.map(|_| matched_rows),
        };
        let counts = driver.exec_checked_dml_batch(&[stmt]).await?;
        counts.into_iter().sum()
    } else {
        driver.query(&update_sql, 0).await?.rows_affected.unwrap_or(0)
    };

    Ok(ConditionalUpdateResult {
        sql: update_sql,
        dry_run: false,
        matched_rows,
        affected_rows,
    })
}

pub fn import_preview(file_name: &str, bytes: &[u8]) -> Result<ImportPreview, DbError> {
    import_preview_with_options(file_name, bytes, None)
}
pub fn import_preview_with_options(file_name: &str, bytes: &[u8], options: Option<&ti::ImportParseOptions>) -> Result<ImportPreview, DbError> {
    ti::check_import_size(bytes.len()).map_err(DbError::QueryFailed)?;
    let kind = ti::import_file_kind(file_name).map_err(DbError::QueryFailed)?;
    let parsed = ti::parse_import_bytes_with_options(kind, bytes, ti::DEFAULT_PREVIEW_LIMIT, options).map_err(DbError::QueryFailed)?;
    Ok(ImportPreview {
        parse_options: ti::resolve_import_options(kind, options).map_err(DbError::QueryFailed)?,
        source_fingerprint: ti::import_fingerprint(kind, bytes, options).map_err(DbError::QueryFailed)?,
        binary_cells: parsed.binary_cells,
        file_name: file_name.rsplit(['/', '\\']).next().unwrap_or(file_name).to_string(),
        file_type: kind.label().to_string(), size_bytes: bytes.len() as u64,
        truncated: parsed.rows.len() < parsed.total_rows,
        columns: parsed.columns, rows: parsed.rows, total_rows: parsed.total_rows,
    })
}

/// Replacement uses DELETE, not MySQL TRUNCATE (which implicitly commits). Identity
/// counters are intentionally retained. Unsupported transactional engines fail BEFORE
/// modifying the target, not after a misleading promise of rollback.
fn replacement_sql(driver: &dyn Driver, schema: Option<&str>, table: &str) -> Result<String, DbError> {
    if !driver.capabilities().transactions {
        return Err(DbError::Unsupported("Atomic replacement is unavailable for this engine; use append or a native backup/restore workflow".into()));
    }
    Ok(format!("DELETE FROM {}", qualified_table(driver.db_type(), true, schema, table)))
}

#[allow(clippy::too_many_arguments)]
pub async fn import_bytes(
    driver: &dyn Driver, schema: Option<&str>, table: &str, file_name: &str, bytes: &[u8],
    mappings: &[ImportColumnMapping], mode: &str, batch_size: usize, allow_destructive: bool,
) -> Result<ImportSummary, DbError> {
    import_bytes_reviewed(driver, schema, table, file_name, bytes, mappings, mode, batch_size, allow_destructive, None, None).await
}

#[allow(clippy::too_many_arguments)]
pub async fn import_bytes_reviewed(
    driver: &dyn Driver, schema: Option<&str>, table: &str, file_name: &str, bytes: &[u8],
    mappings: &[ImportColumnMapping], mode: &str, batch_size: usize, allow_destructive: bool,
    options: Option<&ti::ImportParseOptions>, source_fingerprint: Option<&str>,
) -> Result<ImportSummary, DbError> {
    sql_writer(driver)?;
    if !matches!(mode, "append" | "truncate") {
        return Err(DbError::QueryFailed("Import mode must be append or truncate".into()));
    }
    if mode == "truncate" && !allow_destructive {
        return Err(DbError::QueryFailed("Replacing table data requires explicit confirmation".into()));
    }
    ti::check_import_size(bytes.len()).map_err(DbError::QueryFailed)?;
    let kind = ti::import_file_kind(file_name).map_err(DbError::QueryFailed)?;
    if options.is_some() && source_fingerprint.is_none() {
        return Err(DbError::QueryFailed("Parsing options require a preview fingerprint; preview and review before importing".into()));
    }
    let fingerprint = ti::import_fingerprint(kind, bytes, options).map_err(DbError::QueryFailed)?;
    if source_fingerprint.is_some_and(|expected| expected != fingerprint) {
        return Err(DbError::QueryFailed("Import source or parsing options changed after preview; no write was sent. Preview and review again.".into()));
    }
    let parsed = ti::parse_import_bytes_with_options(kind, bytes, usize::MAX, options).map_err(DbError::QueryFailed)?;
    let total_rows = parsed.total_rows;
    let schema = schema.filter(|s| !s.trim().is_empty());
    let batches = ti::build_import_insert_batches(driver.db_type(), true, schema, table, &parsed,
        mappings, batch_size.clamp(1, 1000)).map_err(DbError::QueryFailed)?;
    if driver.capabilities().transactions { driver.ensure_atomic_table(schema, table).await?; }
    // Parse and map first, then compose the replacement in the same physical transaction.
    let mut statements = Vec::with_capacity(batches.len() + 1);
    if mode == "truncate" { statements.push(replacement_sql(driver, schema, table)?); }
    statements.extend(batches.iter().map(|b| b.sql.clone()));
    if driver.capabilities().transactions {
        driver.exec_batch(&statements).await?;
    } else {
        let mut imported = 0;
        for batch in batches {
            driver.query(&batch.sql, 0).await.map_err(|e| DbError::QueryFailed(format!(
                "Import stopped after {imported} committed rows (non-transactional engine): {e}")))?;
            imported += batch.row_count;
        }
    }
    Ok(ImportSummary { rows_imported: total_rows, total_rows })
}

/// Prepare the entire source into a secure, auto-deleted spool BEFORE any target write.
/// This handles same-connection copies without deadlocking single-client drivers, bounds
/// memory, and keeps source read failures/disk-full from destroying the original target.
/// The source must be stable during preparation; this is not a cross-database snapshot.
#[allow(clippy::too_many_arguments)]
pub async fn transfer_table(
    source: &dyn Driver, source_schema: Option<&str>, source_table: &str,
    target: &dyn Driver, target_schema: Option<&str>, target_table: &str,
    mappings: &[TransferColumnMapping], mode: TransferMode, upsert_keys: &[String],
    batch_size: usize, allow_destructive: bool,
    progress: &(dyn Fn(u64, bool) + Send + Sync),
) -> Result<TransferSummary, DbError> {
    if matches!(source.db_type(), DatabaseType::Redis | DatabaseType::Mongodb | DatabaseType::Elasticsearch) {
        return Err(DbError::Unsupported("SQL table transfer requires a relational source".into()));
    }
    sql_writer(target)?;
    if target.capabilities().transactions { target.ensure_atomic_table(target_schema, target_table).await?; }
    let targets: Vec<_> = mappings.iter().filter(|m| !m.target_column.trim().is_empty())
        .map(|m| m.target_column.clone()).collect();
    tr::check_transfer_preconditions(mode, target.db_type(), &targets, upsert_keys, allow_destructive)
        .map_err(DbError::QueryFailed)?;
    let replacement = if mode == TransferMode::Overwrite {
        Some(replacement_sql(target, target_schema, target_table)?)
    } else { None };
    let batch = batch_size.clamp(1, 1000) as u32;
    let mut spool = tempfile::tempfile().map_err(|e| DbError::Io(e.to_string()))?;
    let (mut offset, mut transferred, mut written) = (0u32, 0usize, 0u64);
    const MAX_SPOOL_BYTES: u64 = 1024 * 1024 * 1024;
    // Stable PK order where available. Keyless source tables still require a quiescent
    // source; do not claim a consistent snapshot under concurrent source modifications.
    let structure = source.table_structure(source_schema.unwrap_or(""), source_table).await?;
    let order = structure.columns.iter().filter(|c| c.key == "PK")
        .map(|c| crate::db::dialect::quote_ident(source.db_type(), &c.name)).collect::<Vec<_>>().join(", ");
    let has_locator = source.table_has_row_identity(source_schema, source_table).await?;
    let mut expected_columns: Option<Vec<String>> = None;
    let mut mapped = Vec::new();
    {
        let mut out = BufWriter::new(&mut spool);
        if let Some(sql) = replacement { written += write_record(&mut out, &sql, MAX_SPOOL_BYTES - written)?; }
        loop {
            let result = source.table_query(source_schema, source_table, None,
                (!order.is_empty()).then_some(order.as_str()), batch, offset).await?;
            let locator = if has_locator { result.columns.iter().position(|c| is_internal_row_identity_column(&c.name)) } else { None };
            let columns: Vec<_> = result.columns.iter().enumerate().filter(|(i, _)| Some(*i) != locator)
                .map(|(_, c)| c.name.clone()).collect();
            if let Some(expected) = &expected_columns {
                if expected != &columns { return Err(DbError::QueryFailed("Source structure changed during transfer preparation".into())); }
            } else {
                mapped = tr::resolve_transfer_mapping(&columns, mappings).map_err(DbError::QueryFailed)?;
                expected_columns = Some(columns);
            }
            let count = result.rows.len();
            let binary_cells: Vec<_> = result.binary_cells.into_iter().filter_map(|[r,c]| {
                if locator==Some(c) { None } else { Some([r,c-usize::from(locator.is_some_and(|i|i<c))]) }
            }).collect();
            let rows = result.rows.into_iter().map(|row| row.into_iter().enumerate()
                .filter(|(i, _)| Some(*i) != locator).map(|(_, value)| value).collect::<Vec<_>>()).collect::<Vec<_>>();
            // Scalar bytes are now tagged. Nested binary needs a recursive typed serializer;
            // never reinterpret JSON text just because it happens to contain a hex string.
            if result.columns.iter().any(|c| {
                let ty=c.type_name.to_ascii_lowercase();
                (ty.contains("list") || ty.contains("struct") || ty.contains("map")) && (ty.contains("binary") || ty.contains("blob"))
            }) { return Err(DbError::Unsupported("Nested binary collection transfer requires a recursive typed serializer".into())); }
            if count > 0 {
                let sql = tr::build_transfer_write_sql_typed(mode, target.db_type(), true, target_schema,
                    target_table, &mapped, &rows, upsert_keys, &binary_cells)?;
                written += write_record(&mut out, &sql, MAX_SPOOL_BYTES - written)?;
                transferred += count;
            }
            if !result.truncated { break; }
            if count == 0 { return Err(DbError::QueryFailed("Source returned an empty page with more rows indicated".into())); }
            offset = offset.checked_add(count as u32).ok_or_else(|| DbError::QueryFailed("Transfer offset overflow".into()))?;
        }
        out.flush().map_err(|e| DbError::Io(e.to_string()))?;
    }
    spool.seek(SeekFrom::Start(0)).map_err(|e| DbError::Io(e.to_string()))?;
    let statements: StatementBatch = Box::new(BufReader::new(spool).lines().map(|line| {
        let line = line.map_err(|e| DbError::Io(e.to_string()))?;
        serde_json::from_str::<String>(&line).map_err(|e| DbError::Io(e.to_string()))
    }));
    progress(0, false); // no rows are reported committed before the transaction commits
    if target.capabilities().transactions {
        target.exec_statement_batch(statements).await?;
    } else {
        let mut batches = 0;
        for sql in statements {
            target.query(&sql?, 0).await.map_err(|e| DbError::QueryFailed(format!(
                "Transfer stopped after {batches} committed batches (non-transactional engine): {e}")))?;
            batches += 1;
        }
    }
    progress(transferred as u64, true);
    Ok(TransferSummary { rows_transferred: transferred })
}

fn write_record(writer: &mut impl Write, sql: &str, remaining: u64) -> Result<u64, DbError> {
    // Account for UTF-8, JSON escaping and the record delimiter, not just raw SQL length.
    let encoded = serde_json::to_vec(sql).map_err(|e| DbError::Io(e.to_string()))?;
    let bytes = encoded.len() as u64 + 1;
    if bytes > remaining {
        return Err(DbError::Unsupported("Transfer staging exceeds 1 GiB; narrow the source or use a native bulk-transfer tool. Target unchanged".into()));
    }
    writer.write_all(&encoded).map_err(|e| DbError::Io(e.to_string()))?;
    writer.write_all(b"\n").map_err(|e| DbError::Io(e.to_string()))?;
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spool_budget_includes_json_escaping_and_never_writes_an_oversized_record() {
        let sql = "SELECT '猫\n\"\\'";
        let bytes = serde_json::to_vec(sql).unwrap().len() as u64 + 1;
        assert!(bytes > sql.len() as u64);
        let mut output = Vec::new();
        assert!(write_record(&mut output, sql, bytes - 1).is_err());
        assert!(output.is_empty());
        assert_eq!(write_record(&mut output, sql, bytes).unwrap(), bytes);
        assert_eq!(output.len() as u64, bytes);
        assert_eq!(serde_json::from_slice::<String>(&output).unwrap(), sql);
    }

}
