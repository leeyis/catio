//! Bounded, owner-scoped, CSPRNG-keyed store for externalized large cell values (> 64 KiB).
//!
//! **Data Integrity Red Line (P0)**:
//! `Driver::query` / `Driver::table_data` MUST continue returning full un-truncated values so
//! exports, migrations, data compare, and MCP tools never observe truncated data.
//! ONLY UI display RPC exits (`db_query`, `db_query_page`, `db_table_preview`, `db_table_query`)
//! invoke `ConnManager::externalize_large_values` to replace oversized cells with compact previews
//! plus out-of-band `LargeValueRef` handles.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::Write as _;
use std::sync::Arc;
use std::time::{Duration, Instant};

use base64::Engine as _;
use parking_lot::Mutex;
use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::db::result::{binary_to_json, LargeValueCell, LargeValueRef, QueryResult};
use crate::db::DbError;

/// Default threshold above which UI RPC exits externalize cell values (64 KiB).
pub const DEFAULT_LARGE_VALUE_THRESHOLD: usize = 64 * 1024;
/// Default entry TTL (15 minutes).
pub const DEFAULT_LARGE_VALUE_TTL: Duration = Duration::from_secs(15 * 60);
/// Default one-time Web download token TTL (5 minutes).
pub const DEFAULT_DOWNLOAD_TOKEN_TTL: Duration = Duration::from_secs(5 * 60);
/// Default memory budget across all cached large values in a `ConnManager` (128 MiB).
pub const DEFAULT_MAX_TOTAL_BYTES: usize = 128 * 1024 * 1024;
/// Hard per-chunk upper bound to prevent single-RPC memory amplification (4 MiB).
pub const MAX_CHUNK_BYTES: usize = 4 * 1024 * 1024;
/// Preview size kept inline in `QueryResult.rows` for externalized binary values.
pub const PREVIEW_BINARY_BYTES: usize = 128;
/// Preview size kept inline in `QueryResult.rows` for externalized text/JSON values.
pub const PREVIEW_TEXT_BYTES: usize = 512;

/// A single streamed chunk returned by `db_read_large_value_chunk`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LargeValueChunk {
    pub handle_id: String,
    pub offset: u64,
    pub length: u64,
    pub total_bytes: u64,
    pub is_binary: bool,
    pub mime_hint: String,
    pub has_more: bool,
    /// Exact raw bytes of this slice, Base64-encoded for lossless binary & UTF-8 streaming.
    pub data_base64: String,
    /// Convenience UTF-8 projection for non-binary chunks.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
}

/// Result of `db_download_large_value`: Desktop writes to `path`; Web issues `downloadToken`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LargeValueDownloadResult {
    pub byte_length: u64,
    pub mime_hint: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub download_token: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub download_url: Option<String>,
}

/// Access failure distinguishing missing/expired entries (404) from cross-owner attempts (403).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LargeValueAccessError {
    NotFound(String),
    Forbidden(String),
}

impl LargeValueAccessError {
    pub fn message(&self) -> &str {
        match self {
            Self::NotFound(m) | Self::Forbidden(m) => m,
        }
    }
}

impl From<LargeValueAccessError> for DbError {
    fn from(err: LargeValueAccessError) -> Self {
        match err {
            LargeValueAccessError::NotFound(m) | LargeValueAccessError::Forbidden(m) => {
                DbError::NotFound(m)
            }
        }
    }
}

struct LargeValueEntry {
    conn_id: String,
    owner_id: Option<i64>,
    data: Arc<Vec<u8>>,
    mime_hint: String,
    is_binary: bool,
    access_seq: u64,
    expires_at: Instant,
}

struct DownloadTokenEntry {
    handle_id: String,
    conn_id: String,
    owner_id: Option<i64>,
    expires_at: Instant,
}

struct LargeValueInner {
    entries: HashMap<String, LargeValueEntry>,
    /// Monotonic LRU ordering `(access_seq, handle_id)` for O(log N) touch and eviction.
    lru: BTreeMap<(u64, String), ()>,
    download_tokens: HashMap<String, DownloadTokenEntry>,
    total_bytes: usize,
    next_seq: u64,
}

/// Thread-safe, bounded LRU + TTL cache of externalized large cell payloads.
pub struct LargeValueStore {
    max_total_bytes: usize,
    ttl: Duration,
    download_token_ttl: Duration,
    inner: Mutex<LargeValueInner>,
}

impl Default for LargeValueStore {
    fn default() -> Self {
        Self::with_limits(
            DEFAULT_MAX_TOTAL_BYTES,
            DEFAULT_LARGE_VALUE_TTL,
            DEFAULT_DOWNLOAD_TOKEN_TTL,
        )
    }
}

fn generate_csprng_hex_128() -> String {
    let rng = SystemRandom::new();
    let mut bytes = [0u8; 16];
    rng.fill(&mut bytes).expect("OS CSPRNG unavailable");
    let mut out = String::with_capacity(32);
    for b in bytes {
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

fn decode_hex_bytes(text: &str) -> Option<Vec<u8>> {
    let raw = text.strip_prefix("0x").or_else(|| text.strip_prefix("0X"))?;
    if raw.len() % 2 != 0 {
        return None;
    }
    let mut out = Vec::with_capacity(raw.len() / 2);
    let bytes = raw.as_bytes();
    for pair in bytes.chunks_exact(2) {
        let hi = hex_nibble(pair[0])?;
        let lo = hex_nibble(pair[1])?;
        out.push((hi << 4) | lo);
    }
    Some(out)
}

#[inline]
fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn detect_binary_mime(bytes: &[u8]) -> &'static str {
    if bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]) {
        "image/png"
    } else if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        "image/jpeg"
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        "image/gif"
    } else if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        "image/webp"
    } else if bytes.starts_with(b"%PDF-") {
        "application/pdf"
    } else if bytes.starts_with(&[b'P', b'K', 0x03, 0x04]) {
        "application/zip"
    } else if bytes.starts_with(&[0x1f, 0x8b]) {
        "application/gzip"
    } else {
        "application/octet-stream"
    }
}

fn detect_text_mime(text: &str, col_type: &str) -> &'static str {
    let t = col_type.to_ascii_lowercase();
    let trimmed = text.trim();
    if t.contains("json")
        || (trimmed.starts_with('{') && trimmed.ends_with('}'))
        || (trimmed.starts_with('[') && trimmed.ends_with(']'))
    {
        "application/json"
    } else if t.contains("xml") || (trimmed.starts_with('<') && trimmed.ends_with('>')) {
        "application/xml"
    } else {
        "text/plain; charset=utf-8"
    }
}

/// Truncate `s` to at most `max_bytes` bytes without splitting a UTF-8 code point.
pub fn truncate_utf8_preview(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    let mut out = String::with_capacity(end + 3);
    out.push_str(&s[..end]);
    out.push('…');
    out
}

/// Safe filename extension derived from a MIME hint for HTTP download headers.
pub fn extension_for_mime(mime: &str) -> &'static str {
    match mime.split(';').next().unwrap_or("").trim() {
        "image/png" => "png",
        "image/jpeg" => "jpg",
        "image/gif" => "gif",
        "image/webp" => "webp",
        "application/pdf" => "pdf",
        "application/zip" => "zip",
        "application/gzip" => "gz",
        "application/json" => "json",
        "application/xml" => "xml",
        "text/plain" => "txt",
        _ => "bin",
    }
}

impl LargeValueStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_limits(
        max_total_bytes: usize,
        ttl: Duration,
        download_token_ttl: Duration,
    ) -> Self {
        Self {
            max_total_bytes,
            ttl,
            download_token_ttl,
            inner: Mutex::new(LargeValueInner {
                entries: HashMap::new(),
                lru: BTreeMap::new(),
                download_tokens: HashMap::new(),
                total_bytes: 0,
                next_seq: 1,
            }),
        }
    }

    pub fn total_bytes(&self) -> usize {
        self.inner.lock().total_bytes
    }

    pub fn entry_count(&self) -> usize {
        let mut inner = self.inner.lock();
        Self::prune_expired(&mut inner, Instant::now());
        inner.entries.len()
    }

    fn prune_expired(inner: &mut LargeValueInner, now: Instant) {
        let expired_handles: Vec<String> = inner
            .entries
            .iter()
            .filter(|(_, e)| e.expires_at <= now)
            .map(|(k, _)| k.clone())
            .collect();
        for id in expired_handles {
            Self::remove_entry_inner(inner, &id);
        }
        inner.download_tokens.retain(|_, tok| tok.expires_at > now);
    }

    fn remove_entry_inner(inner: &mut LargeValueInner, handle_id: &str) -> bool {
        if let Some(removed) = inner.entries.remove(handle_id) {
            inner.lru.remove(&(removed.access_seq, handle_id.to_string()));
            inner.total_bytes = inner.total_bytes.saturating_sub(removed.data.len());
            inner.download_tokens.retain(|_, tok| tok.handle_id != handle_id);
            true
        } else {
            false
        }
    }

    fn evict_lru_one(inner: &mut LargeValueInner) -> bool {
        let oldest = inner.lru.keys().next().cloned();
        if let Some((_, handle_id)) = oldest {
            Self::remove_entry_inner(inner, &handle_id)
        } else {
            false
        }
    }

    fn touch_entry(inner: &mut LargeValueInner, handle_id: &str, now: Instant, ttl: Duration) {
        if let Some(entry) = inner.entries.get_mut(handle_id) {
            inner.lru.remove(&(entry.access_seq, handle_id.to_string()));
            let seq = inner.next_seq;
            inner.next_seq = inner.next_seq.saturating_add(1);
            entry.access_seq = seq;
            entry.expires_at = now + ttl;
            inner.lru.insert((seq, handle_id.to_string()), ());
        }
    }

    /// Insert a single large payload into the store and return its `LargeValueRef`.
    pub fn insert(
        &self,
        conn_id: &str,
        owner_id: Option<i64>,
        data: Vec<u8>,
        mime_hint: String,
        is_binary: bool,
    ) -> LargeValueRef {
        let now = Instant::now();
        let byte_length = data.len() as u64;
        let len = data.len();
        let mut inner = self.inner.lock();
        Self::prune_expired(&mut inner, now);

        while !inner.entries.is_empty() && inner.total_bytes.saturating_add(len) > self.max_total_bytes {
            if !Self::evict_lru_one(&mut inner) {
                break;
            }
        }

        let mut handle_id = generate_csprng_hex_128();
        while inner.entries.contains_key(&handle_id) {
            handle_id = generate_csprng_hex_128();
        }
        let seq = inner.next_seq;
        inner.next_seq = inner.next_seq.saturating_add(1);
        inner.total_bytes = inner.total_bytes.saturating_add(len);
        inner.lru.insert((seq, handle_id.clone()), ());
        inner.entries.insert(
            handle_id.clone(),
            LargeValueEntry {
                conn_id: conn_id.to_string(),
                owner_id,
                data: Arc::new(data),
                mime_hint: mime_hint.clone(),
                is_binary,
                access_seq: seq,
                expires_at: now + self.ttl,
            },
        );

        LargeValueRef {
            handle_id,
            byte_length,
            mime_hint,
            is_binary,
        }
    }

    /// Inspect `result` (including any nested `result_sets` pages) and externalize cells
    /// exceeding `threshold_bytes` into this store, replacing those cell values with bounded
    /// previews and populating `large_values`.
    pub fn externalize_query_result(
        &self,
        conn_id: &str,
        owner_id: Option<i64>,
        result: &mut QueryResult,
        threshold_bytes: usize,
    ) {
        self.externalize_table_cells(
            conn_id,
            owner_id,
            &result.columns,
            &mut result.rows,
            &result.binary_cells,
            &mut result.large_values,
            threshold_bytes,
        );
        if let Some(ref mut pages) = result.result_sets {
            for page in pages.iter_mut() {
                self.externalize_table_cells(
                    conn_id,
                    owner_id,
                    &page.columns,
                    &mut page.rows,
                    &page.binary_cells,
                    &mut page.large_values,
                    threshold_bytes,
                );
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn externalize_table_cells(
        &self,
        conn_id: &str,
        owner_id: Option<i64>,
        columns: &[crate::db::result::ColumnInfo],
        rows: &mut [Vec<Value>],
        binary_cells: &[[usize; 2]],
        large_values: &mut Vec<LargeValueCell>,
        threshold_bytes: usize,
    ) {
        let binary_coords: HashSet<(usize, usize)> = binary_cells
            .iter()
            .map(|&[r, c]| (r, c))
            .collect();

        for (r, row) in rows.iter_mut().enumerate() {
            for (c, cell) in row.iter_mut().enumerate() {
                let is_bin = binary_coords.contains(&(r, c));
                let col_type = columns
                    .get(c)
                    .map(|col| col.type_name.as_str())
                    .unwrap_or("");

                if is_bin {
                    if let Some(hex_str) = cell.as_str() {
                        let raw = decode_hex_bytes(hex_str)
                            .unwrap_or_else(|| hex_str.as_bytes().to_vec());
                        if raw.len() > threshold_bytes {
                            let mime = detect_binary_mime(&raw).to_string();
                            let preview = binary_to_json(&raw[..raw.len().min(PREVIEW_BINARY_BYTES)]);
                            let value_ref = self.insert(conn_id, owner_id, raw, mime, true);
                            *cell = preview;
                            large_values.push(LargeValueCell {
                                row: r,
                                column: c,
                                value_ref,
                            });
                        }
                    }
                    continue;
                }

                match cell {
                    Value::String(s) if s.len() > threshold_bytes => {
                        let mime = detect_text_mime(s, col_type).to_string();
                        let preview = truncate_utf8_preview(s, PREVIEW_TEXT_BYTES);
                        let raw = s.as_bytes().to_vec();
                        let value_ref = self.insert(conn_id, owner_id, raw, mime, false);
                        *cell = Value::String(preview);
                        large_values.push(LargeValueCell {
                            row: r,
                            column: c,
                            value_ref,
                        });
                    }
                    Value::Object(_) | Value::Array(_) => {
                        if let Ok(serialized) = serde_json::to_string(cell) {
                            if serialized.len() > threshold_bytes {
                                let preview = truncate_utf8_preview(&serialized, PREVIEW_TEXT_BYTES);
                                let raw = serialized.into_bytes();
                                let value_ref = self.insert(
                                    conn_id,
                                    owner_id,
                                    raw,
                                    "application/json".to_string(),
                                    false,
                                );
                                *cell = Value::String(preview);
                                large_values.push(LargeValueCell {
                                    row: r,
                                    column: c,
                                    value_ref,
                                });
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    fn verify_entry_access<'a>(
        inner: &'a LargeValueInner,
        conn_id: &str,
        owner_id: Option<i64>,
        handle_id: &str,
    ) -> Result<&'a LargeValueEntry, LargeValueAccessError> {
        let Some(entry) = inner.entries.get(handle_id) else {
            return Err(LargeValueAccessError::NotFound(format!(
                "large value handle expired or not found: {handle_id}"
            )));
        };
        if entry.owner_id != owner_id {
            return Err(LargeValueAccessError::Forbidden(
                "access to another user's large value handle is denied".to_string(),
            ));
        }
        if entry.conn_id != conn_id {
            return Err(LargeValueAccessError::NotFound(format!(
                "large value handle does not belong to connection {conn_id}"
            )));
        }
        Ok(entry)
    }

    /// Read a byte range `[offset, offset + length)` safely clamped to `[0, total_bytes]`.
    pub fn read_chunk(
        &self,
        conn_id: &str,
        owner_id: Option<i64>,
        handle_id: &str,
        offset: u64,
        length: u64,
    ) -> Result<LargeValueChunk, LargeValueAccessError> {
        let now = Instant::now();
        let mut inner = self.inner.lock();
        Self::prune_expired(&mut inner, now);
        let (data, mime_hint, is_binary) = {
            let entry = Self::verify_entry_access(&inner, conn_id, owner_id, handle_id)?;
            (entry.data.clone(), entry.mime_hint.clone(), entry.is_binary)
        };
        Self::touch_entry(&mut inner, handle_id, now, self.ttl);
        drop(inner);

        let total = data.len();
        let start = usize::try_from(offset).unwrap_or(usize::MAX).min(total);
        let capped_len = usize::try_from(length)
            .unwrap_or(MAX_CHUNK_BYTES)
            .min(MAX_CHUNK_BYTES);
        let end = start.saturating_add(capped_len).min(total);
        let slice = &data[start..end];
        let data_base64 = base64::engine::general_purpose::STANDARD.encode(slice);
        let text = if is_binary {
            None
        } else {
            Some(String::from_utf8_lossy(slice).into_owned())
        };

        Ok(LargeValueChunk {
            handle_id: handle_id.to_string(),
            offset: start as u64,
            length: slice.len() as u64,
            total_bytes: total as u64,
            is_binary,
            mime_hint,
            has_more: end < total,
            data_base64,
            text,
        })
    }

    /// Return an `Arc` to the complete payload (Desktop download to explicit filesystem path).
    pub fn read_all(
        &self,
        conn_id: &str,
        owner_id: Option<i64>,
        handle_id: &str,
    ) -> Result<(Arc<Vec<u8>>, String, bool), LargeValueAccessError> {
        let now = Instant::now();
        let mut inner = self.inner.lock();
        Self::prune_expired(&mut inner, now);
        let out = {
            let entry = Self::verify_entry_access(&inner, conn_id, owner_id, handle_id)?;
            (entry.data.clone(), entry.mime_hint.clone(), entry.is_binary)
        };
        Self::touch_entry(&mut inner, handle_id, now, self.ttl);
        Ok(out)
    }

    /// Issue a one-time, TTL-bounded, owner-bound 128-bit CSPRNG Web download token.
    pub fn issue_download_token(
        &self,
        conn_id: &str,
        owner_id: Option<i64>,
        handle_id: &str,
    ) -> Result<(String, u64, String), LargeValueAccessError> {
        let now = Instant::now();
        let mut inner = self.inner.lock();
        Self::prune_expired(&mut inner, now);
        let (byte_length, mime_hint) = {
            let entry = Self::verify_entry_access(&inner, conn_id, owner_id, handle_id)?;
            (entry.data.len() as u64, entry.mime_hint.clone())
        };
        Self::touch_entry(&mut inner, handle_id, now, self.ttl);

        let mut token = generate_csprng_hex_128();
        while inner.download_tokens.contains_key(&token) {
            token = generate_csprng_hex_128();
        }
        inner.download_tokens.insert(
            token.clone(),
            DownloadTokenEntry {
                handle_id: handle_id.to_string(),
                conn_id: conn_id.to_string(),
                owner_id,
                expires_at: now + self.download_token_ttl,
            },
        );
        Ok((token, byte_length, mime_hint))
    }

    /// Validate `token` against `requester_owner_id` and consume it atomically upon authorization.
    /// An unauthorized requester receives `Forbidden` WITHOUT consuming the legitimate owner's token.
    pub fn consume_download_token(
        &self,
        token: &str,
        requester_owner_id: Option<i64>,
    ) -> Result<(Arc<Vec<u8>>, String, bool), LargeValueAccessError> {
        let now = Instant::now();
        let mut inner = self.inner.lock();
        Self::prune_expired(&mut inner, now);

        let (handle_id, conn_id) = {
            let Some(tok) = inner.download_tokens.get(token) else {
                return Err(LargeValueAccessError::NotFound(
                    "download token expired or not found".to_string(),
                ));
            };
            if tok.owner_id != requester_owner_id {
                return Err(LargeValueAccessError::Forbidden(
                    "download token belongs to another user".to_string(),
                ));
            }
            (tok.handle_id.clone(), tok.conn_id.clone())
        };

        // Authorized: consume the one-time token and fetch the underlying payload.
        inner.download_tokens.remove(token);
        let entry = Self::verify_entry_access(&inner, &conn_id, requester_owner_id, &handle_id)?;
        Ok((entry.data.clone(), entry.mime_hint.clone(), entry.is_binary))
    }

    /// Explicitly release a handle once the UI unmounts or navigates away.
    pub fn release(
        &self,
        conn_id: &str,
        owner_id: Option<i64>,
        handle_id: &str,
    ) -> Result<(), LargeValueAccessError> {
        let now = Instant::now();
        let mut inner = self.inner.lock();
        Self::prune_expired(&mut inner, now);
        Self::verify_entry_access(&inner, conn_id, owner_id, handle_id)?;
        Self::remove_entry_inner(&mut inner, handle_id);
        Ok(())
    }

    /// Deterministically purge all handles & download tokens bound to `conn_id` on disconnect.
    pub fn remove_for_connection(&self, conn_id: &str) -> usize {
        let mut inner = self.inner.lock();
        let ids: Vec<String> = inner
            .entries
            .iter()
            .filter(|(_, e)| e.conn_id == conn_id)
            .map(|(k, _)| k.clone())
            .collect();
        let count = ids.len();
        for id in ids {
            Self::remove_entry_inner(&mut inner, &id);
        }
        inner.download_tokens.retain(|_, tok| tok.conn_id != conn_id);
        count
    }

    /// Deterministically purge all handles & download tokens belonging to `owner_id` on `user_delete`.
    pub fn remove_for_owner(&self, owner_id: i64) -> usize {
        let mut inner = self.inner.lock();
        let ids: Vec<String> = inner
            .entries
            .iter()
            .filter(|(_, e)| e.owner_id == Some(owner_id))
            .map(|(k, _)| k.clone())
            .collect();
        let count = ids.len();
        for id in ids {
            Self::remove_entry_inner(&mut inner, &id);
        }
        inner
            .download_tokens
            .retain(|_, tok| tok.owner_id != Some(owner_id));
        count
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::result::ColumnInfo;
    use serde_json::json;

    #[test]
    fn lru_eviction_respects_memory_budget_and_touch_order() {
        // Budget = 250 bytes; insert 3 items of 100 bytes each.
        let store = LargeValueStore::with_limits(
            250,
            Duration::from_secs(60),
            Duration::from_secs(60),
        );
        let r1 = store.insert("c1", None, vec![1u8; 100], "application/octet-stream".into(), true);
        let r2 = store.insert("c1", None, vec![2u8; 100], "application/octet-stream".into(), true);
        assert_eq!(store.total_bytes(), 200);

        // Touch r1 via chunk read so r2 becomes the LRU entry.
        let c1 = store.read_chunk("c1", None, &r1.handle_id, 0, 16).unwrap();
        assert_eq!(c1.length, 16);

        // Inserting r3 (100 bytes) exceeds 250 bytes -> evicts r2 (LRU), keeps r1 and r3.
        let r3 = store.insert("c1", None, vec![3u8; 100], "application/octet-stream".into(), true);
        assert_eq!(store.total_bytes(), 200);
        assert!(store.read_chunk("c1", None, &r1.handle_id, 0, 16).is_ok());
        assert!(store.read_chunk("c1", None, &r3.handle_id, 0, 16).is_ok());
        assert!(matches!(
            store.read_chunk("c1", None, &r2.handle_id, 0, 16),
            Err(LargeValueAccessError::NotFound(_))
        ));
    }

    #[test]
    fn ttl_expiration_evicts_handle_and_download_token() {
        let store = LargeValueStore::with_limits(
            1024 * 1024,
            Duration::from_millis(25),
            Duration::from_millis(25),
        );
        let r = store.insert("c1", Some(7), vec![0xaa; 128], "application/octet-stream".into(), true);
        let (tok, len, _) = store.issue_download_token("c1", Some(7), &r.handle_id).unwrap();
        assert_eq!(len, 128);

        std::thread::sleep(Duration::from_millis(40));

        assert!(matches!(
            store.read_chunk("c1", Some(7), &r.handle_id, 0, 64),
            Err(LargeValueAccessError::NotFound(_))
        ));
        assert!(matches!(
            store.consume_download_token(&tok, Some(7)),
            Err(LargeValueAccessError::NotFound(_))
        ));
        assert_eq!(store.total_bytes(), 0);
    }

    #[test]
    fn disconnect_and_owner_delete_clean_up_entries_and_tokens() {
        let store = LargeValueStore::new();
        let a1 = store.insert("c-a1", Some(10), vec![1; 1024], "application/octet-stream".into(), true);
        let a2 = store.insert("c-a2", Some(10), vec![2; 2048], "application/octet-stream".into(), true);
        let b1 = store.insert("c-b1", Some(20), vec![3; 512], "application/octet-stream".into(), true);
        let (tok_a1, _, _) = store.issue_download_token("c-a1", Some(10), &a1.handle_id).unwrap();
        let (tok_a2, _, _) = store.issue_download_token("c-a2", Some(10), &a2.handle_id).unwrap();

        // Disconnecting c-a1 removes only a1 and its token.
        assert_eq!(store.remove_for_connection("c-a1"), 1);
        assert!(store.read_chunk("c-a1", Some(10), &a1.handle_id, 0, 64).is_err());
        assert!(store.consume_download_token(&tok_a1, Some(10)).is_err());
        assert!(store.read_chunk("c-a2", Some(10), &a2.handle_id, 0, 64).is_ok());

        // Deleting owner 10 removes a2 and its token, leaving owner 20 untouched.
        assert_eq!(store.remove_for_owner(10), 1);
        assert!(store.read_chunk("c-a2", Some(10), &a2.handle_id, 0, 64).is_err());
        assert!(store.consume_download_token(&tok_a2, Some(10)).is_err());
        assert!(store.read_chunk("c-b1", Some(20), &b1.handle_id, 0, 64).is_ok());
        assert_eq!(store.total_bytes(), 512);
    }

    #[test]
    fn offset_and_length_clamping_never_panics_on_overflow_or_oob() {
        let store = LargeValueStore::new();
        let r = store.insert("c1", None, b"hello world".to_vec(), "text/plain; charset=utf-8".into(), false);

        // offset + length u64::MAX overflow
        let c1 = store.read_chunk("c1", None, &r.handle_id, 6, u64::MAX).unwrap();
        assert_eq!(c1.offset, 6);
        assert_eq!(c1.length, 5);
        assert_eq!(c1.text.as_deref(), Some("world"));
        assert!(!c1.has_more);

        // offset past EOF
        let c2 = store.read_chunk("c1", None, &r.handle_id, u64::MAX, 1024).unwrap();
        assert_eq!(c2.offset, 11);
        assert_eq!(c2.length, 0);
        assert_eq!(c2.text.as_deref(), Some(""));
        assert!(!c2.has_more);

        // zero length
        let c3 = store.read_chunk("c1", None, &r.handle_id, 0, 0).unwrap();
        assert_eq!(c3.offset, 0);
        assert_eq!(c3.length, 0);
        assert!(c3.has_more);
    }

    #[test]
    fn csprng_handles_are_128bit_and_owner_isolated() {
        let store = LargeValueStore::new();
        let r1 = store.insert("c1", Some(1), vec![0xde, 0xad, 0xbe, 0xef], "application/octet-stream".into(), true);
        let r2 = store.insert("c1", Some(1), vec![0xca, 0xfe], "application/octet-stream".into(), true);
        assert_eq!(r1.handle_id.len(), 32);
        assert_ne!(r1.handle_id, r2.handle_id);
        assert!(r1.handle_id.bytes().all(|b| b.is_ascii_hexdigit()));

        // Owner 2 cannot read or release Owner 1's handle.
        assert!(matches!(
            store.read_chunk("c1", Some(2), &r1.handle_id, 0, 16),
            Err(LargeValueAccessError::Forbidden(_))
        ));
        assert!(matches!(
            store.release("c1", Some(2), &r1.handle_id),
            Err(LargeValueAccessError::Forbidden(_))
        ));

        // Download token tried by Owner 2 returns Forbidden WITHOUT consuming Owner 1's token.
        let (tok, _, _) = store.issue_download_token("c1", Some(1), &r1.handle_id).unwrap();
        assert!(matches!(
            store.consume_download_token(&tok, Some(2)),
            Err(LargeValueAccessError::Forbidden(_))
        ));
        let (bytes, _, is_bin) = store.consume_download_token(&tok, Some(1)).unwrap();
        assert!(is_bin);
        assert_eq!(&*bytes, &[0xde, 0xad, 0xbe, 0xef]);
        // Replaying consumed token yields NotFound.
        assert!(matches!(
            store.consume_download_token(&tok, Some(1)),
            Err(LargeValueAccessError::NotFound(_))
        ));
    }

    #[test]
    fn externalize_only_truncates_ui_result_preserving_raw_export_source() {
        let store = LargeValueStore::new();
        let big_text = "A".repeat(DEFAULT_LARGE_VALUE_THRESHOLD + 500);
        let big_bin: Vec<u8> = (0..(DEFAULT_LARGE_VALUE_THRESHOLD + 100))
            .map(|i| (i & 0xff) as u8)
            .collect();
        let raw_export_result = QueryResult {
            columns: vec![
                ColumnInfo { name: "id".into(), type_name: "int".into(), pk: true },
                ColumnInfo { name: "body".into(), type_name: "text".into(), pk: false },
                ColumnInfo { name: "blob".into(), type_name: "bytea".into(), pk: false },
                ColumnInfo { name: "small".into(), type_name: "text".into(), pk: false },
            ],
            rows: vec![vec![
                json!(1),
                json!(big_text.clone()),
                binary_to_json(&big_bin),
                json!("short"),
            ]],
            binary_cells: vec![[0, 2]],
            large_values: vec![],
            rows_affected: None,
            truncated: false,
            ..Default::default()
        };

        // Raw path (export/transfer/compare/MCP) keeps full payload untouched.
        assert_eq!(raw_export_result.rows[0][1].as_str().unwrap().len(), big_text.len());
        assert_eq!(raw_export_result.rows[0][2].as_str().unwrap().len(), 2 + big_bin.len() * 2);
        assert!(raw_export_result.large_values.is_empty());

        // UI RPC exit externalizes cells > 64 KiB only.
        let mut ui_result = raw_export_result.clone();
        store.externalize_query_result("conn-1", None, &mut ui_result, DEFAULT_LARGE_VALUE_THRESHOLD);
        assert_eq!(ui_result.large_values.len(), 2);
        assert_eq!(ui_result.large_values[0].column, 1);
        assert!(!ui_result.large_values[0].value_ref.is_binary);
        assert_eq!(ui_result.large_values[0].value_ref.byte_length, big_text.len() as u64);
        assert!(ui_result.rows[0][1].as_str().unwrap().len() <= PREVIEW_TEXT_BYTES + 4);

        assert_eq!(ui_result.large_values[1].column, 2);
        assert!(ui_result.large_values[1].value_ref.is_binary);
        assert_eq!(ui_result.large_values[1].value_ref.byte_length, big_bin.len() as u64);
        assert_eq!(ui_result.rows[0][2].as_str().unwrap().len(), 2 + PREVIEW_BINARY_BYTES * 2);

        // Small column untouched.
        assert_eq!(ui_result.rows[0][3], json!("short"));
    }

    #[test]
    fn utf8_multibyte_preview_truncation_never_splits_char_boundary() {
        let s = "中".repeat(300); // 900 bytes, 3 bytes per char
        let preview = truncate_utf8_preview(&s, 512);
        assert!(preview.ends_with('…'));
        assert!(preview.len() <= 515);
    }

    #[test]
    fn externalizes_large_values_inside_multi_result_sets() {
        use crate::db::result::ResultSetPage;
        let store = LargeValueStore::new();
        let big_text = "Z".repeat(DEFAULT_LARGE_VALUE_THRESHOLD + 256);
        let mut qr = QueryResult {
            columns: vec![ColumnInfo { name: "id".into(), type_name: "int".into(), pk: true }],
            rows: vec![vec![json!(1)]],
            result_sets: Some(vec![
                ResultSetPage {
                    label: Some("Set 1".into()),
                    columns: vec![ColumnInfo { name: "id".into(), type_name: "int".into(), pk: true }],
                    rows: vec![vec![json!(1)]],
                    ..Default::default()
                },
                ResultSetPage {
                    label: Some("Set 2".into()),
                    columns: vec![ColumnInfo { name: "payload".into(), type_name: "text".into(), pk: false }],
                    rows: vec![vec![json!(big_text.clone())]],
                    ..Default::default()
                },
            ]),
            ..Default::default()
        };

        store.externalize_query_result("conn-multi", Some(7), &mut qr, DEFAULT_LARGE_VALUE_THRESHOLD);
        assert!(qr.large_values.is_empty());
        let sets = qr.result_sets.as_ref().unwrap();
        assert!(sets[0].large_values.is_empty());
        assert_eq!(sets[1].large_values.len(), 1);
        let handle = &sets[1].large_values[0].value_ref.handle_id;
        let chunk = store.read_chunk("conn-multi", Some(7), handle, 0, 1024).unwrap();
        assert_eq!(chunk.total_bytes, big_text.len() as u64);
    }
}
