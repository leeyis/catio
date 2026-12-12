//! Sandboxed SQL file library backed by `cap-std::fs::Dir` and zero-crate bounded polling watcher.
//!
//! Security invariants:
//! - Every path operation runs through `cap_std::fs::Dir` after strict relative-path normalization.
//! - Rejects `..`, absolute paths, drive prefixes, backslashes, NUL bytes, and symlinks (both
//!   escaping symlinks and any symlink entry inside the library).
//! - Web mode locks the root to `<data_dir>/users/<actor.id>/sql_library` and rejects any external
//!   `dir` argument on `db_sql_lib_watch_dir` (and every other SQL library command).
//! - File change events (`db://sql-file-changed`) are pushed exclusively via `Arc<dyn EventSink>`
//!   (`OwnedWsEventSink` on Web, `TauriSink` on Desktop) and watchers are deterministically dropped
//!   on stop / disconnect / user delete.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use cap_std::fs::Dir;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::db::DbError;
use crate::events::EventSink;

/// Maximum single SQL library file size (2 MiB).
pub const MAX_SQL_FILE_BYTES: usize = 2 * 1024 * 1024;
/// Maximum file size whose full body is eagerly returned in `list_library` (512 KiB).
const INLINE_CONTENT_LIMIT: usize = 512 * 1024;
/// Upper bound on files walked per scan/poll tick to prevent unbounded traversal.
const MAX_SCAN_FILES: usize = 2_000;
/// Maximum folder nesting depth inside the library root.
const MAX_PATH_DEPTH: usize = 16;
/// Internal non-secret binding index file kept inside the cap-std root.
const META_INDEX_FILE: &str = ".catio-sql-library.json";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SqlLibraryFile {
    pub path: String,
    pub name: String,
    pub folder: String,
    pub snippet: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    pub size_bytes: u64,
    pub updated_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connection_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connection_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SqlLibraryFolder {
    pub path: String,
    pub name: String,
    pub file_count: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SqlLibraryListing {
    pub root: String,
    pub files: Vec<SqlLibraryFile>,
    pub folders: Vec<SqlLibraryFolder>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SqlLibrarySaveFileRequest {
    #[serde(default)]
    pub dir: Option<String>,
    pub path: String,
    pub content: String,
    #[serde(default)]
    pub connection_id: Option<String>,
    #[serde(default)]
    pub connection_name: Option<String>,
    #[serde(default)]
    pub schema: Option<String>,
    #[serde(default)]
    pub expected_updated_at: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SqlLibrarySearchHit {
    pub path: String,
    pub name: String,
    pub folder: String,
    pub line: usize,
    pub snippet: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connection_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SqlLibraryWatchStatus {
    pub watching: bool,
    pub dir: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SqlFileMetaEntry {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    connection_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    connection_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    schema: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SqlMetaIndex {
    #[serde(default)]
    files: HashMap<String, SqlFileMetaEntry>,
}

fn unix_ms_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn meta_modified_ms(meta: &cap_std::fs::Metadata) -> u64 {
    meta.modified()
        .ok()
        .and_then(|t| t.into_std().duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Strictly validate and normalize a relative path inside the SQL library sandbox.
/// Blocks empty paths, absolute paths, drive letters (`C:`), backslashes, NUL bytes,
/// `.` / `..` segments, reserved metadata files, and excessive depth.
pub fn normalize_relative_path(raw: &str, enforce_sql_ext: bool) -> Result<String, DbError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(DbError::Io("SQL library path must not be empty".into()));
    }
    if trimmed.len() > 256 {
        return Err(DbError::Io("SQL library path is too long".into()));
    }
    if trimmed.contains('\0') || trimmed.contains('\\') {
        return Err(DbError::Unsupported(
            "Invalid characters in SQL library path".into(),
        ));
    }
    if trimmed.starts_with('/') || trimmed.starts_with('~') {
        return Err(DbError::Unsupported(
            "Absolute paths are not permitted in SQL library".into(),
        ));
    }
    // Block Windows drive-letter prefixes such as `C:foo` or `C:/foo`.
    let bytes = trimmed.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return Err(DbError::Unsupported(
            "Drive-prefixed paths are not permitted in SQL library".into(),
        ));
    }

    let mut parts: Vec<String> = Vec::new();
    for seg in trimmed.split('/') {
        if seg.is_empty() {
            continue;
        }
        if seg == "." || seg == ".." {
            return Err(DbError::Unsupported(
                "Path traversal segments are not permitted in SQL library".into(),
            ));
        }
        if seg == META_INDEX_FILE || seg.starts_with('.') {
            return Err(DbError::Unsupported(
                "Hidden or reserved names are not permitted in SQL library".into(),
            ));
        }
        if seg.chars().any(|c| c.is_control() || matches!(c, '<' | '>' | ':' | '"' | '|' | '?' | '*'))
        {
            return Err(DbError::Unsupported(
                "Path segment contains forbidden characters".into(),
            ));
        }
        parts.push(seg.to_string());
    }

    if parts.is_empty() {
        return Err(DbError::Io("SQL library path must not be empty".into()));
    }
    if parts.len() > MAX_PATH_DEPTH {
        return Err(DbError::Unsupported(
            "SQL library folder depth limit exceeded".into(),
        ));
    }

    if enforce_sql_ext {
        if let Some(last) = parts.last_mut() {
            if !last.to_ascii_lowercase().ends_with(".sql") {
                last.push_str(".sql");
            }
        }
    }

    Ok(parts.join("/"))
}

fn open_sandbox_root(root: &Path, create_if_missing: bool) -> Result<Dir, DbError> {
    if let Ok(meta) = std::fs::symlink_metadata(root) {
        if meta.file_type().is_symlink() {
            return Err(DbError::Unsupported(
                "SQL library root must not be a symlink".into(),
            ));
        }
        if !meta.is_dir() {
            return Err(DbError::Io("SQL library root is not a directory".into()));
        }
    } else if create_if_missing {
        std::fs::create_dir_all(root).map_err(|e| DbError::Io(e.to_string()))?;
    } else {
        return Err(DbError::NotFound(
            "SQL library directory does not exist".into(),
        ));
    }
    Dir::open_ambient_dir(root, cap_std::ambient_authority())
        .map_err(|e| DbError::Io(format!("failed to open SQL library sandbox: {e}")))
}

/// Verify no prefix component (nor the target itself) is a symlink inside `dir`.
fn assert_no_symlink_components(dir: &Dir, rel_path: &str) -> Result<(), DbError> {
    let mut prefix = String::new();
    for seg in rel_path.split('/') {
        if !prefix.is_empty() {
            prefix.push('/');
        }
        prefix.push_str(seg);
        if let Ok(meta) = dir.symlink_metadata(&prefix) {
            if meta.file_type().is_symlink() {
                return Err(DbError::Unsupported(
                    "Symlinks are not permitted inside SQL library".into(),
                ));
            }
        }
    }
    Ok(())
}

fn load_meta_index(dir: &Dir) -> SqlMetaIndex {
    if let Ok(meta) = dir.symlink_metadata(META_INDEX_FILE) {
        if meta.file_type().is_symlink() || !meta.is_file() {
            return SqlMetaIndex::default();
        }
    } else {
        return SqlMetaIndex::default();
    }
    dir.read_to_string(META_INDEX_FILE)
        .ok()
        .and_then(|s| serde_json::from_str::<SqlMetaIndex>(&s).ok())
        .unwrap_or_default()
}

fn save_meta_index(dir: &Dir, index: &SqlMetaIndex) -> Result<(), DbError> {
    if let Ok(meta) = dir.symlink_metadata(META_INDEX_FILE) {
        if meta.file_type().is_symlink() {
            return Err(DbError::Unsupported(
                "Metadata index cannot be a symlink".into(),
            ));
        }
    }
    let json = serde_json::to_string_pretty(index)
        .map_err(|e| DbError::Io(format!("failed to serialize SQL library metadata: {e}")))?;
    dir.write(META_INDEX_FILE, json)
        .map_err(|e| DbError::Io(format!("failed to write SQL library metadata: {e}")))
}

fn build_snippet(content: &str) -> String {
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with("--") {
            continue;
        }
        return trimmed.chars().take(120).collect();
    }
    content
        .lines()
        .next()
        .map(|l| l.trim().chars().take(120).collect())
        .unwrap_or_default()
}

fn split_folder_and_name(rel_path: &str) -> (String, String) {
    match rel_path.rsplit_once('/') {
        Some((folder, name)) => (folder.to_string(), name.to_string()),
        None => (String::new(), rel_path.to_string()),
    }
}

fn walk_sql_entries(
    dir: &Dir,
    prefix: &str,
    depth: usize,
    folders: &mut BTreeSet<String>,
    files: &mut Vec<(String, u64, u64)>,
) -> Result<(), DbError> {
    if depth > MAX_PATH_DEPTH || files.len() >= MAX_SCAN_FILES {
        return Ok(());
    }
    let entries = if prefix.is_empty() {
        dir.entries()
    } else {
        dir.read_dir(prefix)
    }
    .map_err(|e| DbError::Io(e.to_string()))?;

    for entry_res in entries {
        if files.len() >= MAX_SCAN_FILES {
            break;
        }
        let Ok(entry) = entry_res else { continue };
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if name.starts_with('.') || name == META_INDEX_FILE {
            continue;
        }
        let rel = if prefix.is_empty() {
            name.clone()
        } else {
            format!("{prefix}/{name}")
        };
        let Ok(meta) = dir.symlink_metadata(&rel) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            // Defense in depth: never traverse, list, or read symlinks.
            continue;
        }
        if meta.is_dir() {
            folders.insert(rel.clone());
            walk_sql_entries(dir, &rel, depth + 1, folders, files)?;
        } else if meta.is_file() && name.to_ascii_lowercase().ends_with(".sql") {
            files.push((rel, meta.len(), meta_modified_ms(&meta)));
        }
    }
    Ok(())
}

/// List all sandboxed `.sql` files and folders inside `root`.
pub fn list_library(root: &Path) -> Result<SqlLibraryListing, DbError> {
    list_library_with_label(root, None)
}

/// List all sandboxed `.sql` files and folders inside `root`, replacing the returned `root`
/// display string with `display_root` when provided (used in Web mode to hide host paths).
pub fn list_library_with_label(
    root: &Path,
    display_root: Option<&str>,
) -> Result<SqlLibraryListing, DbError> {
    let dir = open_sandbox_root(root, true)?;
    let meta_index = load_meta_index(&dir);

    let mut folder_paths = BTreeSet::new();
    let mut raw_files = Vec::new();
    walk_sql_entries(&dir, "", 0, &mut folder_paths, &mut raw_files)?;
    raw_files.sort_by(|a, b| a.0.cmp(&b.0));

    let mut folder_counts: BTreeMap<String, usize> = BTreeMap::new();
    for f in &folder_paths {
        folder_counts.insert(f.clone(), 0);
    }

    let mut files = Vec::with_capacity(raw_files.len());
    for (rel, size_bytes, updated_at) in raw_files {
        let (folder, name) = split_folder_and_name(&rel);
        if !folder.is_empty() {
            *folder_counts.entry(folder.clone()).or_insert(0) += 1;
        }
        let content = if (size_bytes as usize) <= INLINE_CONTENT_LIMIT {
            dir.read_to_string(&rel).ok()
        } else {
            None
        };
        let snippet = content.as_deref().map(build_snippet).unwrap_or_default();
        let meta_entry = meta_index.files.get(&rel);
        files.push(SqlLibraryFile {
            path: rel,
            name,
            folder,
            snippet,
            content,
            size_bytes,
            updated_at,
            connection_id: meta_entry.and_then(|m| m.connection_id.clone()),
            connection_name: meta_entry.and_then(|m| m.connection_name.clone()),
            schema: meta_entry.and_then(|m| m.schema.clone()),
        });
    }

    let folders = folder_counts
        .into_iter()
        .map(|(path, file_count)| {
            let (_, name) = split_folder_and_name(&path);
            SqlLibraryFolder {
                path,
                name,
                file_count,
            }
        })
        .collect();

    Ok(SqlLibraryListing {
        root: display_root
            .map(str::to_string)
            .unwrap_or_else(|| root.to_string_lossy().into_owned()),
        files,
        folders,
    })
}

/// Create or update a sandboxed `.sql` file inside `root`.
pub fn save_file(root: &Path, req: &SqlLibrarySaveFileRequest) -> Result<SqlLibraryFile, DbError> {
    if req.content.len() > MAX_SQL_FILE_BYTES {
        return Err(DbError::Unsupported(format!(
            "SQL library file exceeds {} byte limit",
            MAX_SQL_FILE_BYTES
        )));
    }
    let rel = normalize_relative_path(&req.path, true)?;
    let dir = open_sandbox_root(root, true)?;
    assert_no_symlink_components(&dir, &rel)?;

    // Optional optimistic conflict check when editing an already-saved file.
    if let Some(expected_ts) = req.expected_updated_at {
        if let Ok(meta) = dir.symlink_metadata(&rel) {
            let current_ts = meta_modified_ms(&meta);
            if current_ts != expected_ts && current_ts > 0 {
                return Err(DbError::ConcurrencyConflict {
                    row_index: 0,
                    detail: format!(
                        "SQL file `{rel}` was modified externally (expected {expected_ts}, found {current_ts})"
                    ),
                });
            }
        }
    }

    let (folder, name) = split_folder_and_name(&rel);
    if !folder.is_empty() {
        assert_no_symlink_components(&dir, &folder)?;
        dir.create_dir_all(&folder)
            .map_err(|e| DbError::Io(format!("failed to create folder `{folder}`: {e}")))?;
        // Re-check after creation in case of race.
        assert_no_symlink_components(&dir, &rel)?;
    }

    dir.write(&rel, req.content.as_bytes())
        .map_err(|e| DbError::Io(format!("failed to write SQL file `{rel}`: {e}")))?;

    let meta = dir
        .symlink_metadata(&rel)
        .map_err(|e| DbError::Io(e.to_string()))?;
    let updated_at = meta_modified_ms(&meta).max(unix_ms_now());
    let size_bytes = meta.len();

    let mut meta_index = load_meta_index(&dir);
    let existing_meta = meta_index.files.get(&rel).cloned().unwrap_or_default();
    let next_meta = SqlFileMetaEntry {
        connection_id: req.connection_id.clone().or(existing_meta.connection_id),
        connection_name: req.connection_name.clone().or(existing_meta.connection_name),
        schema: req.schema.clone().or(existing_meta.schema),
    };
    if next_meta.connection_id.is_some()
        || next_meta.connection_name.is_some()
        || next_meta.schema.is_some()
    {
        meta_index.files.insert(rel.clone(), next_meta.clone());
        let _ = save_meta_index(&dir, &meta_index);
    }

    Ok(SqlLibraryFile {
        path: rel,
        name,
        folder,
        snippet: build_snippet(&req.content),
        content: if req.content.len() <= INLINE_CONTENT_LIMIT {
            Some(req.content.clone())
        } else {
            None
        },
        size_bytes,
        updated_at,
        connection_id: next_meta.connection_id,
        connection_name: next_meta.connection_name,
        schema: next_meta.schema,
    })
}

/// Delete a sandboxed `.sql` file inside `root`.
pub fn delete_file(root: &Path, rel_path: &str) -> Result<bool, DbError> {
    let rel = normalize_relative_path(rel_path, false)?;
    let dir = open_sandbox_root(root, false)?;
    assert_no_symlink_components(&dir, &rel)?;

    let meta = match dir.symlink_metadata(&rel) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(DbError::Io(e.to_string())),
    };
    if meta.file_type().is_symlink() {
        return Err(DbError::Unsupported(
            "Refusing to delete symlink inside SQL library".into(),
        ));
    }
    if !meta.is_file() {
        return Err(DbError::Unsupported(
            "Target path is not a regular SQL file".into(),
        ));
    }

    dir.remove_file(&rel)
        .map_err(|e| DbError::Io(format!("failed to delete SQL file `{rel}`: {e}")))?;

    let mut meta_index = load_meta_index(&dir);
    if meta_index.files.remove(&rel).is_some() {
        let _ = save_meta_index(&dir, &meta_index);
    }
    Ok(true)
}

/// Create a sandboxed folder inside `root`.
pub fn save_folder(root: &Path, rel_path: &str) -> Result<SqlLibraryFolder, DbError> {
    let rel = normalize_relative_path(rel_path, false)?;
    let dir = open_sandbox_root(root, true)?;
    assert_no_symlink_components(&dir, &rel)?;

    dir.create_dir_all(&rel)
        .map_err(|e| DbError::Io(format!("failed to create SQL folder `{rel}`: {e}")))?;
    assert_no_symlink_components(&dir, &rel)?;

    let (_, name) = split_folder_and_name(&rel);
    Ok(SqlLibraryFolder {
        path: rel,
        name,
        file_count: 0,
    })
}

/// Full-text search across `.sql` file names, folders, and contents inside `root`.
pub fn search_content(
    root: &Path,
    keyword: &str,
    max_results: usize,
) -> Result<Vec<SqlLibrarySearchHit>, DbError> {
    let needle = keyword.trim().to_lowercase();
    if needle.is_empty() {
        return Ok(Vec::new());
    }
    if needle.len() > 512 {
        return Err(DbError::QueryFailed("Search keyword is too long".into()));
    }
    let cap = max_results.clamp(1, 500);
    let dir = open_sandbox_root(root, true)?;
    let meta_index = load_meta_index(&dir);

    let mut folders = BTreeSet::new();
    let mut raw_files = Vec::new();
    walk_sql_entries(&dir, "", 0, &mut folders, &mut raw_files)?;
    raw_files.sort_by(|a, b| a.0.cmp(&b.0));

    let mut hits = Vec::new();
    for (rel, size_bytes, _) in raw_files {
        if hits.len() >= cap {
            break;
        }
        if (size_bytes as usize) > MAX_SQL_FILE_BYTES {
            continue;
        }
        let (folder, name) = split_folder_and_name(&rel);
        let meta_entry = meta_index.files.get(&rel);
        let Ok(content) = dir.read_to_string(&rel) else {
            continue;
        };

        let mut matched_content = false;
        for (idx, line) in content.lines().enumerate() {
            if line.to_lowercase().contains(&needle) {
                matched_content = true;
                hits.push(SqlLibrarySearchHit {
                    path: rel.clone(),
                    name: name.clone(),
                    folder: folder.clone(),
                    line: idx + 1,
                    snippet: line.trim().chars().take(160).collect(),
                    connection_name: meta_entry.and_then(|m| m.connection_name.clone()),
                    schema: meta_entry.and_then(|m| m.schema.clone()),
                });
                break;
            }
        }
        if !matched_content
            && (rel.to_lowercase().contains(&needle)
                || meta_entry
                    .and_then(|m| m.connection_name.as_deref())
                    .is_some_and(|c| c.to_lowercase().contains(&needle))
                || meta_entry
                    .and_then(|m| m.schema.as_deref())
                    .is_some_and(|s| s.to_lowercase().contains(&needle)))
        {
            hits.push(SqlLibrarySearchHit {
                path: rel,
                name,
                folder,
                line: 1,
                snippet: build_snippet(&content),
                connection_name: meta_entry.and_then(|m| m.connection_name.clone()),
                schema: meta_entry.and_then(|m| m.schema.clone()),
            });
        }
    }
    Ok(hits)
}

type FileSnapshot = HashMap<String, (u64, u64)>;

fn snapshot_sql_files(root: &Path) -> Option<FileSnapshot> {
    let dir = open_sandbox_root(root, false).ok()?;
    let mut folders = BTreeSet::new();
    let mut files = Vec::new();
    walk_sql_entries(&dir, "", 0, &mut folders, &mut files).ok()?;
    Some(
        files
            .into_iter()
            .map(|(rel, len, mtime)| (rel, (len, mtime)))
            .collect(),
    )
}

struct ActiveWatcher {
    handle: tokio::task::JoinHandle<()>,
    sink: Arc<dyn EventSink>,
    root_label: String,
    snapshot: Arc<parking_lot::Mutex<FileSnapshot>>,
}

impl Drop for ActiveWatcher {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

/// Zero-crate bounded polling registry for `db_sql_lib_watch_dir`.
/// Each watcher is scoped (by user id on Web, or `"desktop"` on Desktop) and emits
/// `db://sql-file-changed` strictly through `Arc<dyn EventSink>` (`OwnedWsEventSink` / `TauriSink`).
#[derive(Default)]
pub struct SqlLibraryWatcherRegistry {
    watchers: parking_lot::Mutex<HashMap<String, ActiveWatcher>>,
}

impl SqlLibraryWatcherRegistry {
    pub fn watch(
        &self,
        scope_key: String,
        root: PathBuf,
        sink: Arc<dyn EventSink>,
        interval: Duration,
    ) -> Result<SqlLibraryWatchStatus, DbError> {
        self.watch_with_label(scope_key, root, None, sink, interval)
    }

    pub fn watch_with_label(
        &self,
        scope_key: String,
        root: PathBuf,
        display_label: Option<String>,
        sink: Arc<dyn EventSink>,
        interval: Duration,
    ) -> Result<SqlLibraryWatchStatus, DbError> {
        // Validate root immediately via cap-std sandbox.
        let _dir = open_sandbox_root(&root, true)?;
        let initial = snapshot_sql_files(&root).unwrap_or_default();
        let snapshot = Arc::new(parking_lot::Mutex::new(initial));
        let root_label = display_label.unwrap_or_else(|| root.to_string_lossy().into_owned());

        let poll_root = root.clone();
        let poll_sink = sink.clone();
        let poll_snap = snapshot.clone();
        let poll_label = root_label.clone();
        let poll_interval = interval.max(Duration::from_millis(25));

        let handle = tokio::spawn(async move {
            let mut ticker = tokio::time::interval(poll_interval);
            // Skip immediate first tick so we wait one interval before diffing.
            ticker.tick().await;
            loop {
                ticker.tick().await;
                let Some(next) = snapshot_sql_files(&poll_root) else {
                    continue;
                };
                let mut changes: Vec<(String, &'static str, u64)> = Vec::new();
                {
                    let mut prev = poll_snap.lock();
                    for (path, &(len, mtime)) in &next {
                        match prev.get(path) {
                            None => changes.push((path.clone(), "created", mtime.max(unix_ms_now()))),
                            Some(&(old_len, old_mtime)) if old_len != len || old_mtime != mtime => {
                                changes.push((path.clone(), "modified", mtime.max(unix_ms_now())))
                            }
                            _ => {}
                        }
                    }
                    for path in prev.keys() {
                        if !next.contains_key(path) {
                            changes.push((path.clone(), "deleted", unix_ms_now()));
                        }
                    }
                    *prev = next;
                }
                for (path, kind, updated_at) in changes {
                    poll_sink.emit(
                        "db://sql-file-changed",
                        json!({
                            "dir": poll_label,
                            "path": path,
                            "kind": kind,
                            "updatedAt": updated_at,
                        }),
                    );
                }
            }
        });

        // Replacing an existing entry drops the previous ActiveWatcher, aborting its JoinHandle.
        self.watchers.lock().insert(
            scope_key,
            ActiveWatcher {
                handle,
                sink,
                root_label: root_label.clone(),
                snapshot,
            },
        );

        Ok(SqlLibraryWatchStatus {
            watching: true,
            dir: root_label,
        })
    }

    /// Notify an active watcher immediately after an RPC write/delete and update its snapshot so
    /// the next poll tick does not emit a duplicate event.
    pub fn notify_if_watching(&self, scope_key: &str, root: &Path, path: &str, kind: &str) {
        let guard = self.watchers.lock();
        let Some(active) = guard.get(scope_key) else {
            return;
        };
        if let Some(next) = snapshot_sql_files(root) {
            *active.snapshot.lock() = next;
        }
        active.sink.emit(
            "db://sql-file-changed",
            json!({
                "dir": active.root_label,
                "path": path,
                "kind": kind,
                "updatedAt": unix_ms_now(),
            }),
        );
    }

    pub fn stop(&self, scope_key: &str) -> bool {
        self.watchers.lock().remove(scope_key).is_some()
    }

    pub fn active_count(&self) -> usize {
        self.watchers.lock().len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    struct CaptureSink(parking_lot::Mutex<Vec<(String, Value)>>);
    impl EventSink for CaptureSink {
        fn emit(&self, topic: &str, payload: Value) {
            self.0.lock().push((topic.to_string(), payload));
        }
    }

    #[test]
    fn blocks_dotdot_and_absolute_path_traversal() {
        let dir = tempfile::tempdir().unwrap();
        for bad in [
            "../etc/passwd",
            "a/../../etc/passwd",
            "/etc/passwd",
            "C:\\Windows\\win.ini",
            "a\\..\\b.sql",
            "C:secret.sql",
            ".catio-sql-library.json",
        ] {
            let err = save_file(
                dir.path(),
                &SqlLibrarySaveFileRequest {
                    dir: None,
                    path: bad.into(),
                    content: "SELECT 1;".into(),
                    connection_id: None,
                    connection_name: None,
                    schema: None,
                    expected_updated_at: None,
                },
            );
            assert!(err.is_err(), "must reject traversal path: {bad}");
            assert!(delete_file(dir.path(), bad).is_err(), "delete must reject: {bad}");
            assert!(save_folder(dir.path(), bad).is_err(), "folder must reject: {bad}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn blocks_symlink_escape_for_read_write_delete_and_list() {
        use std::os::unix::fs::symlink;
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let secret = outside.path().join("secret.sql");
        std::fs::write(&secret, "SELECT 'OUTSIDE_SECRET';").unwrap();
        symlink(&secret, root.path().join("escape.sql")).unwrap();
        symlink(outside.path(), root.path().join("escape_dir")).unwrap();

        let listing = list_library(root.path()).unwrap();
        assert!(listing.files.iter().all(|f| !f.path.contains("escape")));
        assert!(search_content(root.path(), "OUTSIDE_SECRET", 20)
            .unwrap()
            .is_empty());

        let write_err = save_file(
            root.path(),
            &SqlLibrarySaveFileRequest {
                dir: None,
                path: "escape.sql".into(),
                content: "SELECT 1".into(),
                connection_id: None,
                connection_name: None,
                schema: None,
                expected_updated_at: None,
            },
        );
        assert!(write_err.is_err(), "writing through symlink must be rejected");
        assert!(
            delete_file(root.path(), "escape.sql").is_err(),
            "deleting symlink must be rejected"
        );
        let nested = save_file(
            root.path(),
            &SqlLibrarySaveFileRequest {
                dir: None,
                path: "escape_dir/pwn.sql".into(),
                content: "SELECT 1".into(),
                connection_id: None,
                connection_name: None,
                schema: None,
                expected_updated_at: None,
            },
        );
        assert!(
            nested.is_err(),
            "writing through symlinked directory must be rejected"
        );
    }

    #[test]
    fn crud_folder_and_fulltext_search_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let folder = save_folder(dir.path(), "daily/audit").unwrap();
        assert_eq!(folder.path, "daily/audit");

        let saved = save_file(
            dir.path(),
            &SqlLibrarySaveFileRequest {
                dir: None,
                path: "daily/audit/orders_check.sql".into(),
                content: "SELECT id, amount\nFROM public.orders\nWHERE status = 'VIP_REVIEW';"
                    .into(),
                connection_id: Some("db-1".into()),
                connection_name: Some("prod-orders-pg".into()),
                schema: Some("public".into()),
                expected_updated_at: None,
            },
        )
        .unwrap();
        assert_eq!(saved.path, "daily/audit/orders_check.sql");
        assert_eq!(saved.connection_name.as_deref(), Some("prod-orders-pg"));
        assert_eq!(saved.schema.as_deref(), Some("public"));

        let listed = list_library(dir.path()).unwrap();
        assert_eq!(listed.files.len(), 1);
        assert_eq!(listed.files[0].path, "daily/audit/orders_check.sql");
        assert!(listed.folders.iter().any(|f| f.path == "daily/audit"));

        let hits = search_content(dir.path(), "vip_review", 20).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].path, "daily/audit/orders_check.sql");
        assert_eq!(hits[0].line, 3);

        // Optimistic conflict check detects stale expected_updated_at.
        let conflict = save_file(
            dir.path(),
            &SqlLibrarySaveFileRequest {
                dir: None,
                path: "daily/audit/orders_check.sql".into(),
                content: "SELECT 2;".into(),
                connection_id: None,
                connection_name: None,
                schema: None,
                expected_updated_at: Some(1),
            },
        );
        assert!(matches!(conflict, Err(DbError::ConcurrencyConflict { .. })));

        assert!(delete_file(dir.path(), "daily/audit/orders_check.sql").unwrap());
        assert!(list_library(dir.path()).unwrap().files.is_empty());
    }

    #[tokio::test]
    async fn watcher_emits_changes_and_stops_cleanly_on_unregister() {
        let dir = tempfile::tempdir().unwrap();
        let sink = Arc::new(CaptureSink(parking_lot::Mutex::new(Vec::new())));
        let reg = SqlLibraryWatcherRegistry::default();
        let status = reg
            .watch(
                "scope-1".into(),
                dir.path().to_path_buf(),
                sink.clone(),
                Duration::from_millis(40),
            )
            .unwrap();
        assert!(status.watching);
        assert_eq!(reg.active_count(), 1);

        save_file(
            dir.path(),
            &SqlLibrarySaveFileRequest {
                dir: None,
                path: "watch_me.sql".into(),
                content: "SELECT 1;".into(),
                connection_id: None,
                connection_name: None,
                schema: None,
                expected_updated_at: None,
            },
        )
        .unwrap();

        tokio::time::sleep(Duration::from_millis(180)).await;
        {
            let events = sink.0.lock();
            assert!(
                events
                    .iter()
                    .any(|(topic, p)| topic == "db://sql-file-changed" && p["path"] == "watch_me.sql"),
                "expected db://sql-file-changed event, got: {:?}",
                *events
            );
        }

        assert!(reg.stop("scope-1"));
        assert_eq!(reg.active_count(), 0);
        let count_after_stop = sink.0.lock().len();
        save_file(
            dir.path(),
            &SqlLibrarySaveFileRequest {
                dir: None,
                path: "after_stop.sql".into(),
                content: "SELECT 2;".into(),
                connection_id: None,
                connection_name: None,
                schema: None,
                expected_updated_at: None,
            },
        )
        .unwrap();
        tokio::time::sleep(Duration::from_millis(120)).await;
        assert_eq!(
            sink.0.lock().len(),
            count_after_stop,
            "stopped watcher must not emit further events"
        );
    }
}
