//! Catio database backend (sub-project 3). Multi-engine via Driver trait.
//! Per-dialect logic adapted from dbx crates/dbx-core/src, Apache-2.0.

pub mod ids;
pub mod result;
pub mod capabilities;
pub mod dialect;
pub mod pagination;
pub mod driver;
pub mod drivers;
pub mod manager;
pub mod metadata;
pub mod query_control;
pub mod query_session;
pub mod query_session_registry;
pub mod commands;
pub mod dml;
pub mod write_ops;
pub mod export;
pub mod xlsx_export;
pub mod table_import;
pub mod transfer;
pub mod sql_file;
pub mod sql_file_io;
pub mod query_explain_sql;
pub mod db_admin_sql;
pub mod object_source_sql;
pub mod history;
pub mod typed_value;
pub mod sql;
pub mod transport;
pub mod safety;
pub mod large_value;
pub mod dml_preview;
pub mod sql_library;
pub mod db_search;
pub mod native_ddl;
pub mod schema_diff_runner;
pub mod task_history;
pub mod streaming_export;
pub mod sqlite_rebuild;
pub mod data_compare;
pub mod transfer_structure_plan;
pub mod transfer_runner;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

/// SQL-file execution guards reuse scoped IDs, bounded early-cancel receipts and RAII cleanup.
pub type SqlFileState = query_control::RunningQueries;

/// 序列化成前端可判别标签联合：
/// - Tauri IPC: `{ kind, message, details? }`
/// - Web Server HTTP `/api/invoke`: `{ error, kind, details }`（向后兼容 `error: string`）
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum DbError {
    #[error("connect failed: {0}")]
    ConnectFailed(String),
    #[error("authentication failed")]
    AuthFailed,
    #[error("connection not found: {0}")]
    NotFound(String),
    #[error("query failed: {0}")]
    QueryFailed(String),
    #[error("unsupported for this engine: {0}")]
    Unsupported(String),
    #[error("query cancelled")]
    Cancelled,
    #[error("query timed out")]
    TimedOut,
    #[error("io error: {0}")]
    Io(String),
    // ── Phase 0–2 跨 WU 冻结结构化错误变体（§0.3B）────────────────────────
    #[error("unknown SSH host key for {host_port} ({fingerprint})")]
    HostKeyUnknown { host_port: String, fingerprint: String },
    #[error("SSH host key mismatch for {host_port}: expected {expected}, got {actual}")]
    HostKeyMismatch { host_port: String, expected: String, actual: String },
    #[error("write blocked on read-only connection {conn_id}: {reason}")]
    ReadOnlyBlocked { conn_id: String, reason: String },
    #[error("write timed out with unknown outcome: {0}")]
    WriteTimeoutUnknownOutcome(String),
    #[error("concurrency conflict at row {row_index}: {detail}")]
    ConcurrencyConflict { row_index: usize, detail: String },
    #[error("fingerprint mismatch: expected {expected}, got {actual}")]
    FingerprintMismatch { expected: String, actual: String },
    #[error("sync refused because comparison result is truncated: {0}")]
    SyncRefusedTruncated(String),
}

impl DbError {
    /// Stable PascalCase variant discriminator shared between Tauri IPC and Web Server HTTP.
    pub fn kind(&self) -> &'static str {
        match self {
            DbError::ConnectFailed(_) => "ConnectFailed",
            DbError::AuthFailed => "AuthFailed",
            DbError::NotFound(_) => "NotFound",
            DbError::QueryFailed(_) => "QueryFailed",
            DbError::Unsupported(_) => "Unsupported",
            DbError::Io(_) => "Io",
            DbError::Cancelled => "Cancelled",
            DbError::TimedOut => "TimedOut",
            DbError::HostKeyUnknown { .. } => "HostKeyUnknown",
            DbError::HostKeyMismatch { .. } => "HostKeyMismatch",
            DbError::ReadOnlyBlocked { .. } => "ReadOnlyBlocked",
            DbError::WriteTimeoutUnknownOutcome(_) => "WriteTimeoutUnknownOutcome",
            DbError::ConcurrencyConflict { .. } => "ConcurrencyConflict",
            DbError::FingerprintMismatch { .. } => "FingerprintMismatch",
            DbError::SyncRefusedTruncated(_) => "SyncRefusedTruncated",
        }
    }

    /// Structured camelCase details payload for variants carrying machine-readable fields.
    pub fn details(&self) -> Option<Value> {
        match self {
            DbError::HostKeyUnknown { host_port, fingerprint } => Some(json!({
                "hostPort": host_port,
                "fingerprint": fingerprint,
            })),
            DbError::HostKeyMismatch { host_port, expected, actual } => Some(json!({
                "hostPort": host_port,
                "expected": expected,
                "actual": actual,
            })),
            DbError::ReadOnlyBlocked { conn_id, reason } => Some(json!({
                "connId": conn_id,
                "reason": reason,
            })),
            DbError::WriteTimeoutUnknownOutcome(detail) => Some(json!({
                "detail": detail,
            })),
            DbError::ConcurrencyConflict { row_index, detail } => Some(json!({
                "rowIndex": row_index,
                "detail": detail,
            })),
            DbError::FingerprintMismatch { expected, actual } => Some(json!({
                "expected": expected,
                "actual": actual,
            })),
            DbError::SyncRefusedTruncated(detail) => Some(json!({
                "detail": detail,
            })),
            _ => None,
        }
    }

    /// Structured HTTP error body for `server.rs` (`{ error, kind, details }`).
    pub fn to_http_json(&self) -> Value {
        json!({
            "error": self.to_string(),
            "kind": self.kind(),
            "details": self.details().unwrap_or_else(|| json!({})),
        })
    }

    /// Reconstruct a `DbError` from either Tauri `{ kind, message, details? }` or
    /// Web Server `{ error, kind, details }` JSON.
    pub fn from_structured_json(v: &Value) -> Option<Self> {
        let kind = v.get("kind")?.as_str()?;
        let msg = v
            .get("message")
            .or_else(|| v.get("error"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let details = v.get("details");
        let d_str = |k: &str| details.and_then(|d| d.get(k)).and_then(Value::as_str);

        match kind {
            "ConnectFailed" => Some(Self::ConnectFailed(
                msg.strip_prefix("connect failed: ").unwrap_or(msg).to_string(),
            )),
            "AuthFailed" => Some(Self::AuthFailed),
            "NotFound" => Some(Self::NotFound(
                msg.strip_prefix("connection not found: ").unwrap_or(msg).to_string(),
            )),
            "QueryFailed" => Some(Self::QueryFailed(
                msg.strip_prefix("query failed: ").unwrap_or(msg).to_string(),
            )),
            "Unsupported" => Some(Self::Unsupported(
                msg.strip_prefix("unsupported for this engine: ").unwrap_or(msg).to_string(),
            )),
            "Cancelled" => Some(Self::Cancelled),
            "TimedOut" => Some(Self::TimedOut),
            "Io" => Some(Self::Io(
                msg.strip_prefix("io error: ").unwrap_or(msg).to_string(),
            )),
            "HostKeyUnknown" => Some(Self::HostKeyUnknown {
                host_port: d_str("hostPort")?.to_string(),
                fingerprint: d_str("fingerprint")?.to_string(),
            }),
            "HostKeyMismatch" => Some(Self::HostKeyMismatch {
                host_port: d_str("hostPort")?.to_string(),
                expected: d_str("expected")?.to_string(),
                actual: d_str("actual")?.to_string(),
            }),
            "ReadOnlyBlocked" => Some(Self::ReadOnlyBlocked {
                conn_id: d_str("connId")?.to_string(),
                reason: d_str("reason")?.to_string(),
            }),
            "WriteTimeoutUnknownOutcome" => Some(Self::WriteTimeoutUnknownOutcome(
                d_str("detail")
                    .or_else(|| msg.strip_prefix("write timed out with unknown outcome: "))
                    .unwrap_or(msg)
                    .to_string(),
            )),
            "ConcurrencyConflict" => Some(Self::ConcurrencyConflict {
                row_index: details?.get("rowIndex")?.as_u64()? as usize,
                detail: d_str("detail")?.to_string(),
            }),
            "FingerprintMismatch" => Some(Self::FingerprintMismatch {
                expected: d_str("expected")?.to_string(),
                actual: d_str("actual")?.to_string(),
            }),
            "SyncRefusedTruncated" => Some(Self::SyncRefusedTruncated(
                d_str("detail")
                    .or_else(|| msg.strip_prefix("sync refused because comparison result is truncated: "))
                    .unwrap_or(msg)
                    .to_string(),
            )),
            _ => None,
        }
    }
}

impl Serialize for DbError {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let details = self.details();
        let fields = if details.is_some() { 3 } else { 2 };
        let mut st = s.serialize_struct("DbError", fields)?;
        st.serialize_field("kind", self.kind())?;
        st.serialize_field("message", &self.to_string())?;
        if let Some(d) = details {
            st.serialize_field("details", &d)?;
        }
        st.end()
    }
}

/// 引擎类型。协议族内差异由 driver_profile 区分（照搬 dbx models/connection.rs）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum DatabaseType {
    Postgres,
    Mysql,
    Sqlite,
    Duckdb,
    Sqlserver,
    Clickhouse,
    Elasticsearch,
    Rqlite,
    Mongodb,
    Redis,
    /// Generic JDBC, served by the Java sidecar plugin. The concrete engine
    /// (Oracle/DB2/Snowflake/Hive/…) is carried in `driver_profile`.
    Jdbc,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn structured_error_roundtrip() {
        let cases = vec![
            DbError::ConnectFailed("refused".into()),
            DbError::AuthFailed,
            DbError::NotFound("conn-1".into()),
            DbError::QueryFailed("syntax error".into()),
            DbError::Unsupported("no mtls".into()),
            DbError::Cancelled,
            DbError::TimedOut,
            DbError::Io("eof".into()),
            DbError::HostKeyUnknown {
                host_port: "bastion.internal:22".into(),
                fingerprint: "SHA256:abcdef123456".into(),
            },
            DbError::HostKeyMismatch {
                host_port: "bastion.internal:22".into(),
                expected: "SHA256:old".into(),
                actual: "SHA256:new".into(),
            },
            DbError::ReadOnlyBlocked {
                conn_id: "c-prod-1".into(),
                reason: "production read-only lock active".into(),
            },
            DbError::WriteTimeoutUnknownOutcome("statement timed out after 30s".into()),
            DbError::ConcurrencyConflict {
                row_index: 4,
                detail: "expected 1 affected row, got 0".into(),
            },
            DbError::FingerprintMismatch {
                expected: "aaa111".into(),
                actual: "bbb222".into(),
            },
            DbError::SyncRefusedTruncated("source_truncated=true".into()),
        ];

        for err in cases {
            // 1. Tauri IPC Serialize roundtrip (`{ kind, message, details? }`)
            let tauri_json = serde_json::to_value(&err).expect("serialize DbError");
            assert_eq!(tauri_json["kind"], json!(err.kind()));
            assert_eq!(tauri_json["message"], json!(err.to_string()));
            let decoded_tauri = DbError::from_structured_json(&tauri_json)
                .unwrap_or_else(|| panic!("failed to decode tauri json: {tauri_json}"));
            assert_eq!(decoded_tauri, err);

            // 2. Web Server HTTP JSON roundtrip (`{ error, kind, details }`)
            let http_json = err.to_http_json();
            assert_eq!(http_json["error"], json!(err.to_string()));
            assert_eq!(http_json["kind"], json!(err.kind()));
            assert!(http_json["details"].is_object());
            let decoded_http = DbError::from_structured_json(&http_json)
                .unwrap_or_else(|| panic!("failed to decode http json: {http_json}"));
            assert_eq!(decoded_http, err);
        }
    }
}
