//! Query-execution history + saved SQL snippets, persisted as JSON in the app
//! data dir. Structures mirror the frontend `HistoryItem` / `Snippet` types
//! (camelCase via serde). File-read/write helpers take a `&Path` dir so they are
//! unit-testable with a temp directory (no Tauri AppHandle needed).
//!
//! Simplified from dbx crates/dbx-core/src/history.rs & saved_sql.rs (Apache-2.0).

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::db::{
    dml::{build_delete, build_insert, build_update, CellEdit},
    driver::EditRequest,
    DatabaseType,
};

fn default_true() -> bool {
    true
}

fn default_activity_kind() -> String {
    "query".into()
}

/// One execution-history row. Mirrors the frontend `HistoryItem`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HistoryEntry {
    pub id: String,
    /// 'sql' | 'shell' — DB engines always record 'sql'.
    pub kind: String,
    /// The connection id the query ran against.
    pub target: String,
    /// The SQL text (sanitized to never persist passwords/secrets).
    pub text: String,
    /// Human-ish timestamp string (epoch seconds in DB backend).
    pub when: String,
    /// Elapsed time, e.g. "12ms".
    pub dur: String,
    /// Friendly connection name at record time (so closed connections still show
    /// a readable label instead of the internal `conn-N` id). Optional for
    /// backward compatibility with entries written before this field existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Database engine/dbType (e.g. "mysql", "mongodb") recorded at query time,
    /// used by the history panel to filter to the active tab's database type.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub engine: Option<String>,
    /// Stable saved-profile id — survives reconnects and process restarts (unlike
    /// the ephemeral `target` connId), so history can be deleted alongside its
    /// connection profile.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile_id: Option<String>,
    // ── WU-08 backward-compatible audit / rollback extensions ────────────────
    /// Whether the statement succeeded (`true` by default for legacy entries).
    #[serde(default = "default_true")]
    pub success: bool,
    /// Affected rows count for DML/import/transfer operations.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub affected_rows: Option<u64>,
    /// Sanitized error summary when `success == false`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Activity category: `query | data_change | schema_change | import | transfer`.
    #[serde(default = "default_activity_kind")]
    pub activity_kind: String,
    /// Optional compensating rollback SQL (never contains secrets; executed behind `useWriteGuard()`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rollback_sql: Option<String>,
}

/// Optional query filter for `db_history`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HistoryFilter {
    /// `"all" | "success" | "failed"`
    #[serde(default)]
    pub status: Option<String>,
    /// `"all" | "query" | "data_change" | "schema_change" | "import" | "transfer"`
    #[serde(default)]
    pub activity_kind: Option<String>,
    /// Inclusive lower bound (unix epoch seconds).
    #[serde(default)]
    pub since_ts: Option<u64>,
    /// Inclusive upper bound (unix epoch seconds).
    #[serde(default)]
    pub until_ts: Option<u64>,
    /// Substring match across SQL text, target/name, or error.
    #[serde(default)]
    pub keyword: Option<String>,
    #[serde(default)]
    pub profile_id: Option<String>,
    #[serde(default)]
    pub engine: Option<String>,
}

/// One saved SQL snippet. Mirrors the frontend `Snippet`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SnippetEntry {
    pub id: String,
    pub scope: String,
    pub desc: String,
    pub icon: String,
    pub code: String,
}

/// Default cap on retained history entries.
pub const MAX_HISTORY: usize = 200;

const HISTORY_FILE: &str = "history.json";
const SNIPPETS_FILE: &str = "snippets.json";

/// Classify SQL statement text into one of the standard activity kinds.
pub fn classify_activity_kind(sql: &str) -> &'static str {
    let trimmed = strip_leading_sql_comments(sql);
    let first = trimmed
        .split_whitespace()
        .next()
        .unwrap_or("")
        .to_ascii_uppercase();
    match first.as_str() {
        "CREATE" | "ALTER" | "DROP" | "TRUNCATE" | "RENAME" | "GRANT" | "REVOKE" => {
            "schema_change"
        }
        "INSERT" | "UPDATE" | "DELETE" | "MERGE" | "REPLACE" | "UPSERT" => "data_change",
        _ => "query",
    }
}

fn strip_leading_sql_comments(mut s: &str) -> &str {
    loop {
        s = s.trim_start();
        if let Some(rest) = s.strip_prefix("--") {
            s = rest.split_once('\n').map(|(_, after)| after).unwrap_or("");
            continue;
        }
        if let Some(rest) = s.strip_prefix("/*") {
            s = rest.split_once("*/").map(|(_, after)| after).unwrap_or("");
            continue;
        }
        return s;
    }
}

/// Redact credential literals (`IDENTIFIED BY '...'`, `PASSWORD '...'`, `password=...`,
/// `passphrase=...`, `token=...`, `secret=...`) before writing history to disk.
pub fn redact_history_secrets(text: &str) -> String {
    static PATTERNS: OnceLock<Vec<(Regex, &'static str)>> = OnceLock::new();
    let regs = PATTERNS.get_or_init(|| {
        vec![
            (
                Regex::new(r"(?i)(IDENTIFIED\s+BY\s+)'([^']|'')*'").unwrap(),
                "$1'[REDACTED]'",
            ),
            (
                Regex::new(r"(?i)(PASSWORD\s*=?\s*)'([^']|'')*'").unwrap(),
                "$1'[REDACTED]'",
            ),
            (
                Regex::new(r#"(?i)(password|passwd|passphrase|secret|api_?key|token)\s*[:=]\s*("[^"]*"|'[^']*'|[^\s;,)\]]+)"#).unwrap(),
                "$1=[REDACTED]",
            ),
            (
                Regex::new(r"(?i)(://[^/\s:@]+:)([^/\s@]+)(@)").unwrap(),
                "$1[REDACTED]$3",
            ),
        ]
    });

    let mut out = text.to_string();
    for (re, repl) in regs {
        out = re.replace_all(&out, *repl).into_owned();
    }
    out
}

/// Sanitize all free-text fields on a `HistoryEntry` so no secret is ever persisted.
pub fn sanitize_history_entry(mut entry: HistoryEntry) -> HistoryEntry {
    entry.text = redact_history_secrets(&entry.text);
    entry.error = entry.error.map(|e| redact_history_secrets(&e));
    entry.rollback_sql = entry.rollback_sql.map(|r| redact_history_secrets(&r));
    entry
}

/// Best-effort rollback SQL generator for grid `EditRequest` batches when original cell values are present.
pub fn build_edits_rollback_sql(db_type: DatabaseType, reqs: &[EditRequest]) -> Option<String> {
    let mut stmts = Vec::new();
    for req in reqs.iter().rev() {
        let schema = req.schema.as_deref();
        match req.kind.as_str() {
            "update" => {
                if req.original_cells.is_empty() || req.pk.is_empty() {
                    continue;
                }
                let revert_edits: Vec<CellEdit> = req
                    .cells
                    .iter()
                    .filter_map(|(col, _)| {
                        req.original_cells
                            .iter()
                            .find(|(ocol, _)| ocol == col)
                            .map(|(ocol, orig)| CellEdit {
                                column: ocol.clone(),
                                new_value: orig.clone(),
                            })
                    })
                    .collect();
                if revert_edits.is_empty() {
                    continue;
                }
                // If a key column itself was edited, match on the new key value when rolling back.
                let rollback_key: Vec<(String, serde_json::Value)> = req
                    .pk
                    .iter()
                    .map(|(kcol, kval)| {
                        let updated = req
                            .cells
                            .iter()
                            .find(|(ccol, _)| ccol == kcol)
                            .map(|(_, val)| val.clone())
                            .unwrap_or_else(|| kval.clone());
                        (kcol.clone(), updated)
                    })
                    .collect();
                let sql = build_update(db_type, schema, &req.table, &rollback_key, &revert_edits);
                if !sql.is_empty() {
                    stmts.push(sql);
                }
            }
            "delete" => {
                if req.original_cells.is_empty() {
                    continue;
                }
                let insert_cells: Vec<CellEdit> = req
                    .original_cells
                    .iter()
                    .map(|(col, val)| CellEdit {
                        column: col.clone(),
                        new_value: val.clone(),
                    })
                    .collect();
                let sql = build_insert(db_type, schema, &req.table, &insert_cells);
                if !sql.is_empty() {
                    stmts.push(sql);
                }
            }
            "insert" => {
                if req.pk.is_empty() {
                    continue;
                }
                let sql = build_delete(db_type, schema, &req.table, &req.pk);
                if !sql.is_empty() {
                    stmts.push(sql);
                }
            }
            _ => {}
        }
    }
    if stmts.is_empty() {
        None
    } else {
        Some(redact_history_secrets(&format!("{};", stmts.join(";\n"))))
    }
}

/// Filter history entries by status, activity kind, timestamp window, keyword, profile, or engine.
pub fn filter_history(entries: &[HistoryEntry], filter: &HistoryFilter) -> Vec<HistoryEntry> {
    let status = filter
        .status
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("all"));
    let kind = filter
        .activity_kind
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("all"));
    let kw = filter
        .keyword
        .as_deref()
        .map(|s| s.trim().to_lowercase())
        .filter(|s| !s.is_empty());

    entries
        .iter()
        .filter(|entry| {
            if let Some(st) = status {
                match st {
                    "success" if !entry.success => return false,
                    "failed" if entry.success => return false,
                    _ => {}
                }
            }
            if let Some(ak) = kind {
                if !entry.activity_kind.eq_ignore_ascii_case(ak) {
                    return false;
                }
            }
            if filter.since_ts.is_some() || filter.until_ts.is_some() {
                let ts = entry.when.trim().parse::<u64>().ok();
                match ts {
                    Some(t) => {
                        if let Some(since) = filter.since_ts {
                            if t < since {
                                return false;
                            }
                        }
                        if let Some(until) = filter.until_ts {
                            if t > until {
                                return false;
                            }
                        }
                    }
                    None => return false,
                }
            }
            if let Some(ref pid) = filter.profile_id {
                if entry.profile_id.as_deref() != Some(pid.as_str()) {
                    return false;
                }
            }
            if let Some(ref eng) = filter.engine {
                if entry
                    .engine
                    .as_deref()
                    .is_some_and(|e| !e.eq_ignore_ascii_case(eng))
                {
                    return false;
                }
            }
            if let Some(ref needle) = kw {
                let matches = entry.text.to_lowercase().contains(needle)
                    || entry.target.to_lowercase().contains(needle)
                    || entry
                        .name
                        .as_deref()
                        .is_some_and(|n| n.to_lowercase().contains(needle))
                    || entry
                        .error
                        .as_deref()
                        .is_some_and(|e| e.to_lowercase().contains(needle));
                if !matches {
                    return false;
                }
            }
            true
        })
        .cloned()
        .collect()
}

/// Pure helper: prepend sanitized `item` (most-recent first) and truncate to the `cap`
/// most-recent entries. Unit-testable without files.
pub fn append_capped(
    mut list: Vec<HistoryEntry>,
    item: HistoryEntry,
    cap: usize,
) -> Vec<HistoryEntry> {
    list.insert(0, sanitize_history_entry(item));
    if list.len() > cap {
        list.truncate(cap);
    }
    list
}

fn history_path(dir: &Path) -> PathBuf {
    dir.join(HISTORY_FILE)
}

fn snippets_path(dir: &Path) -> PathBuf {
    dir.join(SNIPPETS_FILE)
}

/// Read `history.json` from `dir`. Returns an empty vec when missing or on parse
/// failure (history is best-effort — never fatal).
pub fn load_history(dir: &Path) -> Vec<HistoryEntry> {
    read_json(&history_path(dir))
}

/// Overwrite `history.json` in `dir` with `entries`.
pub fn save_history(dir: &Path, entries: &[HistoryEntry]) -> std::io::Result<()> {
    write_json(dir, &history_path(dir), entries)
}

/// Read `snippets.json` from `dir`. Empty vec when missing / unparseable.
pub fn load_snippets(dir: &Path) -> Vec<SnippetEntry> {
    read_json(&snippets_path(dir))
}

/// Overwrite `snippets.json` in `dir` with `entries`.
pub fn save_snippets(dir: &Path, entries: &[SnippetEntry]) -> std::io::Result<()> {
    write_json(dir, &snippets_path(dir), entries)
}

fn read_json<T: for<'de> Deserialize<'de>>(path: &Path) -> Vec<T> {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn write_json<T: Serialize>(dir: &Path, path: &Path, entries: &[T]) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let json = serde_json::to_string_pretty(entries)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    std::fs::write(path, json)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn entry(id: &str) -> HistoryEntry {
        HistoryEntry {
            id: id.into(),
            kind: "sql".into(),
            target: "conn-1".into(),
            text: "SELECT 1".into(),
            when: "1700000100".into(),
            dur: "1ms".into(),
            name: None,
            engine: None,
            profile_id: None,
            success: true,
            affected_rows: None,
            error: None,
            activity_kind: "query".into(),
            rollback_sql: None,
        }
    }

    #[test]
    fn append_capped_prepends_and_truncates_to_cap() {
        let mut list = vec![];
        for i in 0..5 {
            list = append_capped(list, entry(&format!("h-{i}")), 3);
        }
        // Most-recent first, capped at 3.
        assert_eq!(list.len(), 3);
        assert_eq!(list[0].id, "h-4");
        assert_eq!(list[1].id, "h-3");
        assert_eq!(list[2].id, "h-2");
    }

    #[test]
    fn history_round_trips_through_a_temp_dir() {
        let dir = std::env::temp_dir().join(format!("catio-hist-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);

        // Missing file → empty.
        assert!(load_history(&dir).is_empty());

        let entries = vec![entry("h-1"), entry("h-2")];
        save_history(&dir, &entries).unwrap();
        let back = load_history(&dir);
        assert_eq!(back, entries);

        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn legacy_history_json_without_wu08_fields_deserializes_with_safe_defaults() {
        let legacy_json = r#"[{
            "id": "legacy-1",
            "kind": "sql",
            "target": "conn-1",
            "text": "SELECT * FROM orders",
            "when": "1700000000",
            "dur": "8ms"
        }]"#;
        let parsed: Vec<HistoryEntry> = serde_json::from_str(legacy_json).unwrap();
        assert_eq!(parsed.len(), 1);
        assert!(parsed[0].success);
        assert_eq!(parsed[0].activity_kind, "query");
        assert_eq!(parsed[0].affected_rows, None);
        assert_eq!(parsed[0].error, None);
        assert_eq!(parsed[0].rollback_sql, None);
    }

    #[test]
    fn redacts_passwords_and_secrets_before_persisting_history() {
        let mut e = entry("sec-1");
        e.text = "ALTER USER app IDENTIFIED BY 'MyUltraSecret99!'".into();
        e.error = Some("failed connecting to postgres://admin:LeakPass42@db.internal:5432/prod".into());
        e.rollback_sql = Some("SET password='AnotherSecret!'".into());

        let list = append_capped(vec![], e, MAX_HISTORY);
        let serialized = serde_json::to_string(&list).unwrap();
        assert!(!serialized.contains("MyUltraSecret99!"), "{serialized}");
        assert!(!serialized.contains("LeakPass42"), "{serialized}");
        assert!(!serialized.contains("AnotherSecret!"), "{serialized}");
        assert!(serialized.contains("[REDACTED]"), "{serialized}");
    }

    #[test]
    fn filters_history_by_status_activity_kind_time_range_and_keyword() {
        let mut ok_dml = entry("h-dml");
        ok_dml.text = "UPDATE orders SET amount = 1320 WHERE id = 1".into();
        ok_dml.when = "1700000200".into();
        ok_dml.activity_kind = "data_change".into();
        ok_dml.affected_rows = Some(1);
        ok_dml.rollback_sql = Some("UPDATE orders SET amount = 1200 WHERE id = 1".into());

        let mut err_ddl = entry("h-ddl-err");
        err_ddl.text = "ALTER TABLE orders ADD COLUMN foo TEXT".into();
        err_ddl.when = "1700000500".into();
        err_ddl.success = false;
        err_ddl.error = Some("permission denied".into());
        err_ddl.activity_kind = "schema_change".into();

        let entries = vec![err_ddl.clone(), ok_dml.clone(), entry("h-q")];

        let failed = filter_history(
            &entries,
            &HistoryFilter {
                status: Some("failed".into()),
                ..Default::default()
            },
        );
        assert_eq!(failed.len(), 1);
        assert_eq!(failed[0].id, "h-ddl-err");

        let dml = filter_history(
            &entries,
            &HistoryFilter {
                activity_kind: Some("data_change".into()),
                ..Default::default()
            },
        );
        assert_eq!(dml.len(), 1);
        assert_eq!(dml[0].id, "h-dml");

        let window = filter_history(
            &entries,
            &HistoryFilter {
                since_ts: Some(1700000150),
                until_ts: Some(1700000300),
                ..Default::default()
            },
        );
        assert_eq!(window.len(), 1);
        assert_eq!(window[0].id, "h-dml");
    }

    #[test]
    fn classifies_activity_kind_and_generates_edit_rollback_sql() {
        assert_eq!(classify_activity_kind("-- comment\nSELECT 1"), "query");
        assert_eq!(classify_activity_kind("UPDATE orders SET amount = 10"), "data_change");
        assert_eq!(classify_activity_kind("CREATE TABLE t (id INT)"), "schema_change");

        let req = EditRequest {
            kind: "update".into(),
            schema: Some("public".into()),
            table: "orders".into(),
            pk: vec![("id".into(), json!(7))],
            cells: vec![("amount".into(), json!(999))],
            binary_columns: vec![],
            binary_pk_columns: Some(vec![]),
            original_cells: vec![("id".into(), json!(7)), ("amount".into(), json!(500))],
            binary_original_columns: vec![],
        };
        let rollback = build_edits_rollback_sql(DatabaseType::Postgres, &[req]).unwrap();
        assert!(rollback.contains("UPDATE \"public\".\"orders\" SET \"amount\" = 500 WHERE \"id\" = 7"), "{rollback}");
    }

    #[test]
    fn snippets_round_trip_through_a_temp_dir() {
        let dir = std::env::temp_dir().join(format!("catio-snip-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);

        assert!(load_snippets(&dir).is_empty());

        let snips = vec![SnippetEntry {
            id: "s-1".into(),
            scope: "global".into(),
            desc: "count rows".into(),
            icon: "table".into(),
            code: "SELECT count(*) FROM t".into(),
        }];
        save_snippets(&dir, &snips).unwrap();
        assert_eq!(load_snippets(&dir), snips);

        std::fs::remove_dir_all(&dir).unwrap();
    }
}
