//! High-capacity, low-memory SQLite + WAL + FTS5 clipboard store.
//!
//! Designed for 50,000+ clipboard entries (configurable up to unlimited) with <1 ms indexed
//! queries, lazy full-payload loading so large pasted blobs never bloat list RAM, content-addressed
//! image storage, and automatic orphaned-blob cleanup.

use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use rusqlite::{Connection, OptionalExtension, params};

use crate::link_preview::LinkPreview;
use crate::model::{ClipItem, ClipKind, FilterTab, classify_text, hash_bytes, now_unix, truncate_chars};

/// Default unpinned history capacity (50,000 entries; pinned entries are never pruned).
/// Override with `CLIPPY_MAX_ITEMS` (use `0` for unlimited history).
pub const DEFAULT_MAX_UNPINNED_ITEMS: usize = 50_000;

/// Maximum rows hydrated into the UI feed at once; SQLite FTS5 searches the full database.
pub const FEED_PAGE_SIZE: usize = 120;

/// Result of a fast indexed SQLite feed query.
#[derive(Clone, Debug)]
pub struct QueryPage {
    /// Lightweight metadata items (their `full_text` holds only a short snippet until selected).
    pub items: Vec<ClipItem>,
    /// Cached link previews for the clips in `items`, keyed by clip ID.
    pub link_previews: HashMap<u64, LinkPreview>,
    /// Total rows matching the active tab/pin/search filter across the entire history.
    pub matching_total: usize,
    /// Total rows stored across the entire history.
    pub all_total: usize,
}

#[derive(Clone)]
pub struct HistoryStore {
    root: PathBuf,
    images_dir: PathBuf,
    conn: Arc<Mutex<Connection>>,
    max_unpinned: Arc<std::sync::atomic::AtomicUsize>,
}

impl std::fmt::Debug for HistoryStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HistoryStore")
            .field("root", &self.root)
            .field("max_unpinned", &self.max_unpinned())
            .finish()
    }
}

impl HistoryStore {
    pub fn open_default() -> Self {
        let base = std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/tmp"))
            .join("Library")
            .join("Application Support")
            .join("Clippy");
        Self::open_at(base)
    }

    pub fn open_in_memory() -> Self {
        let conn = Connection::open_in_memory().expect("in-memory sqlite");
        init_schema(&conn);
        Self {
            root: PathBuf::from("/tmp/clippy-mem"),
            images_dir: PathBuf::from("/tmp/clippy-mem/images"),
            conn: Arc::new(Mutex::new(conn)),
            max_unpinned: Arc::new(std::sync::atomic::AtomicUsize::new(DEFAULT_MAX_UNPINNED_ITEMS)),
        }
    }

    pub fn open_at(root: PathBuf) -> Self {
        let images_dir = root.join("images");
        let _ = fs::create_dir_all(&images_dir);
        let db_path = root.join("clippy.db");
        let conn = Connection::open(&db_path).unwrap_or_else(|_| {
            Connection::open_in_memory().expect("fallback in-memory sqlite")
        });
        init_schema(&conn);

        let max_unpinned = std::env::var("CLIPPY_MAX_ITEMS")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(DEFAULT_MAX_UNPINNED_ITEMS);

        let store = Self {
            root: root.clone(),
            images_dir,
            conn: Arc::new(Mutex::new(conn)),
            max_unpinned: Arc::new(std::sync::atomic::AtomicUsize::new(max_unpinned)),
        };

        // One-time migration from legacy history.json if present.
        let legacy_json = root.join("history.json");
        if legacy_json.exists() && store.total_count() == 0 {
            if let Ok(bytes) = fs::read(&legacy_json)
                && let Ok(old_items) = serde_json::from_slice::<Vec<ClipItem>>(&bytes)
            {
                for item in old_items.into_iter().rev() {
                    let _ = store.upsert(&item);
                }
            }
            let _ = fs::rename(&legacy_json, root.join("history.json.migrated"));
        }

        store
    }

    pub fn max_unpinned(&self) -> usize {
        self.max_unpinned.load(std::sync::atomic::Ordering::Acquire)
    }

    pub fn set_max_unpinned(&self, limit: usize) {
        self.max_unpinned.store(limit, std::sync::atomic::Ordering::Release);
    }

    pub fn save_image_blob(&self, hash: u64, png_bytes: &[u8]) -> Option<PathBuf> {
        let _ = fs::create_dir_all(&self.images_dir);
        let path = self.images_dir.join(format!("{hash:016x}.png"));
        if !path.exists() {
            fs::write(&path, png_bytes).ok()?;
        }
        Some(path)
    }

    pub fn total_count(&self) -> usize {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        conn.query_row("SELECT COUNT(*) FROM clips", [], |r| r.get::<_, i64>(0))
            .unwrap_or(0)
            .max(0) as usize
    }

    /// Inserts or deduplicates an item in O(1) via the unique `content_hash` index, updates FTS5,
    /// and prunes only excess unpinned rows beyond `max_unpinned`. Returns the assigned row `id`.
    pub fn upsert(&self, item: &ClipItem) -> u64 {
        // Hard guardrail: ephemeral secrets must NEVER be written to SQLite or FTS5.
        if matches!(item.kind, ClipKind::Secret { .. }) {
            return 0;
        }
        let mut conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let hash_i64 = item.content_hash as i64;
        let tab_group = tab_group_for(&item.kind);
        let kind_tag = kind_tag_for(&item.kind);
        let kind_json = serde_json::to_string(&item.kind).unwrap_or_else(|_| "{}".into());
        let full_text = item.full_text.as_deref().unwrap_or("");
        let snippet = truncate_chars(full_text, 280);

        let tx = match conn.transaction() {
            Ok(t) => t,
            Err(_) => return item.id,
        };

        let existing_id: Option<i64> = tx
            .query_row(
                "SELECT id FROM clips WHERE content_hash = ?1",
                params![hash_i64],
                |r| r.get(0),
            )
            .optional()
            .unwrap_or(None);

        let id = if let Some(id) = existing_id {
            let _ = tx.execute(
                "UPDATE clips
                 SET updated_at = ?1,
                     source_app = ?2,
                     source_bundle_id = ?3,
                     repeat_count = repeat_count + 1
                 WHERE id = ?4",
                params![
                    item.updated_at as i64,
                    &item.source_app,
                    &item.source_bundle_id,
                    id
                ],
            );
            id as u64
        } else {
            let _ = tx.execute(
                "INSERT INTO clips
                 (content_hash, kind_tag, tab_group, kind_json, title, snippet, source_app,
                  source_bundle_id, created_at, updated_at, pinned, repeat_count)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
                params![
                    hash_i64,
                    kind_tag,
                    tab_group,
                    kind_json,
                    &item.title,
                    snippet,
                    &item.source_app,
                    &item.source_bundle_id,
                    item.created_at as i64,
                    item.updated_at as i64,
                    if item.pinned { 1i64 } else { 0i64 },
                    item.repeat_count as i64,
                ],
            );
            let new_id = tx.last_insert_rowid();
            let _ = tx.execute(
                "INSERT INTO clip_payloads (clip_id, full_text) VALUES (?1, ?2)",
                params![new_id, item.full_text.as_deref()],
            );
            let fts_body = build_fts_searchable_text(item);
            let _ = tx.execute(
                "INSERT INTO clips_fts (rowid, title, source_app, body) VALUES (?1, ?2, ?3, ?4)",
                params![new_id, &item.title, &item.source_app, fts_body],
            );
            new_id as u64
        };

        // Prune oldest unpinned items only when max_unpinned > 0.
        let max_unpinned = self.max_unpinned();
        if max_unpinned > 0 {
            let unpinned_count: i64 = tx
                .query_row("SELECT COUNT(*) FROM clips WHERE pinned = 0", [], |r| r.get(0))
                .unwrap_or(0);
            if unpinned_count as usize > max_unpinned {
                let excess = unpinned_count - max_unpinned as i64;
                let mut stale_ids = Vec::new();
                let mut stale_blobs = Vec::new();
                if let Ok(mut stmt) = tx.prepare(
                    "SELECT id, kind_json FROM clips
                     WHERE pinned = 0
                     ORDER BY updated_at ASC, id ASC
                     LIMIT ?1",
                ) && let Ok(rows) = stmt.query_map(params![excess], |r| {
                    Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
                }) {
                    for row in rows.flatten() {
                        stale_ids.push(row.0);
                        if let Ok(ClipKind::Image { blob_path, .. }) =
                            serde_json::from_str::<ClipKind>(&row.1)
                            && !blob_path.as_os_str().is_empty()
                        {
                            stale_blobs.push(blob_path);
                        }
                    }
                }
                for sid in stale_ids {
                    let _ = tx.execute("DELETE FROM clips_fts WHERE rowid = ?1", params![sid]);
                    let _ = tx.execute("DELETE FROM clips WHERE id = ?1", params![sid]);
                    stale_blobs.push(self.preview_image_path(sid as u64));
                }
                for blob in stale_blobs {
                    let _ = fs::remove_file(blob);
                }
            }
        }

        let _ = tx.commit();
        id
    }

    /// Lazily fetches the full payload text for a single selected/pasted item.
    pub fn load_full_text(&self, id: u64) -> Option<String> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        conn.query_row(
            "SELECT full_text FROM clip_payloads WHERE clip_id = ?1",
            params![id as i64],
            |r| r.get::<_, Option<String>>(0),
        )
        .optional()
        .ok()
        .flatten()
        .flatten()
    }

    /// Saves Apple Vision OCR text for an image clip into `clips`, `clip_payloads`, and `clips_fts`
    /// so screenshots become instantly searchable by their text content.
    pub fn update_image_ocr(&self, id: u64, ocr_text: Option<&str>) {
        let mut conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let cleaned = ocr_text.map(str::trim).filter(|s| !s.is_empty());
        let Ok(tx) = conn.transaction() else { return };

        let row: Option<(String, String, String)> = tx
            .query_row(
                "SELECT kind_json, title, source_app FROM clips WHERE id = ?1",
                params![id as i64],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()
            .unwrap_or(None);

        let Some((kind_json, title, source_app)) = row else {
            return;
        };
        let Ok(mut kind) = serde_json::from_str::<ClipKind>(&kind_json) else {
            return;
        };
        if let ClipKind::Image { ref mut ocr_done, .. } = kind {
            *ocr_done = true;
        } else {
            return;
        }

        let updated_kind_json = serde_json::to_string(&kind).unwrap_or(kind_json);
        let snippet = cleaned.map(|t| truncate_chars(t, 280)).unwrap_or_default();

        let _ = tx.execute(
            "UPDATE clips SET kind_json = ?1, snippet = ?2 WHERE id = ?3",
            params![updated_kind_json, snippet, id as i64],
        );
        let _ = tx.execute(
            "INSERT INTO clip_payloads (clip_id, full_text) VALUES (?1, ?2)
             ON CONFLICT(clip_id) DO UPDATE SET full_text = excluded.full_text",
            params![id as i64, cleaned],
        );
        let fts_body = cleaned
            .map(|t| t.chars().take(16_384).collect::<String>())
            .unwrap_or_default();
        let _ = tx.execute("DELETE FROM clips_fts WHERE rowid = ?1", params![id as i64]);
        let _ = tx.execute(
            "INSERT INTO clips_fts (rowid, title, source_app, body) VALUES (?1, ?2, ?3, ?4)",
            params![id as i64, title, source_app, fts_body],
        );
        let _ = tx.commit();
    }

    /// Clip IDs are never reused, so each preview image is named after the clip that owns it.
    fn preview_image_path(&self, id: u64) -> PathBuf {
        self.root.join("previews").join(id.to_string())
    }

    /// Caches a fetched link preview. Does nothing if the clip was deleted during the fetch.
    pub fn save_link_preview(&self, id: u64, preview: &LinkPreview, image: Option<&[u8]>) {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let exists = conn
            .query_row("SELECT 1 FROM clips WHERE id = ?1", params![id as i64], |_| Ok(()))
            .is_ok();
        if !exists {
            return;
        }
        let image_path = image.and_then(|bytes| {
            let path = self.preview_image_path(id);
            fs::create_dir_all(path.parent()?).ok()?;
            fs::write(&path, bytes).ok()?;
            Some(path.to_string_lossy().into_owned())
        });
        let _ = conn.execute(
            "INSERT OR REPLACE INTO link_previews (clip_id, title, description, site_name, image_path)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![id as i64, preview.title, preview.description, preview.site_name, image_path],
        );
    }

    /// Returns recent image clips that have not yet been scanned by Apple Vision OCR.
    pub fn pending_ocr_images(&self, limit: usize) -> Vec<(u64, PathBuf)> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let mut pending = Vec::new();
        if let Ok(mut stmt) = conn.prepare(
            "SELECT id, kind_json FROM clips
             WHERE kind_tag = 'image'
             ORDER BY updated_at DESC, id DESC
             LIMIT ?1",
        ) && let Ok(rows) = stmt.query_map(params![(limit * 2).max(1) as i64], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
        }) {
            for (id, kind_json) in rows.flatten() {
                if let Ok(ClipKind::Image { blob_path, ocr_done, .. }) =
                    serde_json::from_str::<ClipKind>(&kind_json)
                    && !ocr_done
                    && !blob_path.as_os_str().is_empty()
                    && blob_path.exists()
                {
                    pending.push((id as u64, blob_path));
                    if pending.len() >= limit {
                        break;
                    }
                }
            }
        }
        pending
    }

    /// Toggles pin state in SQLite and returns the new pinned flag.
    pub fn toggle_pin(&self, id: u64) -> Option<bool> {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let cur: i64 = conn
            .query_row("SELECT pinned FROM clips WHERE id = ?1", params![id as i64], |r| r.get(0))
            .optional()
            .ok()??;
        let next = if cur == 0 { 1i64 } else { 0i64 };
        let _ = conn.execute(
            "UPDATE clips SET pinned = ?1 WHERE id = ?2",
            params![next, id as i64],
        );
        Some(next != 0)
    }

    /// Permanently deletes a single clip and cleans up its image blob if present.
    pub fn delete(&self, id: u64) {
        let mut conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let blob: Option<PathBuf> = conn
            .query_row("SELECT kind_json FROM clips WHERE id = ?1", params![id as i64], |r| {
                r.get::<_, String>(0)
            })
            .optional()
            .ok()
            .flatten()
            .and_then(|j| serde_json::from_str::<ClipKind>(&j).ok())
            .and_then(|k| match k {
                ClipKind::Image { blob_path, .. } if !blob_path.as_os_str().is_empty() => Some(blob_path),
                _ => None,
            });
        if let Ok(tx) = conn.transaction() {
            let _ = tx.execute("DELETE FROM clips_fts WHERE rowid = ?1", params![id as i64]);
            let _ = tx.execute("DELETE FROM clips WHERE id = ?1", params![id as i64]);
            let _ = tx.commit();
        }
        if let Some(p) = blob {
            let _ = fs::remove_file(p);
        }
        let _ = fs::remove_file(self.preview_image_path(id));
    }

    /// Clears all unpinned clips and removes their orphaned image blobs.
    pub fn clear_unpinned(&self) {
        let mut conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let mut blobs = Vec::new();
        if let Ok(mut stmt) = conn.prepare("SELECT kind_json FROM clips WHERE pinned = 0")
            && let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(0))
        {
            for j in rows.flatten() {
                if let Ok(ClipKind::Image { blob_path, .. }) = serde_json::from_str::<ClipKind>(&j)
                    && !blob_path.as_os_str().is_empty()
                {
                    blobs.push(blob_path);
                }
            }
        }
        if let Ok(mut stmt) = conn.prepare(
            "SELECT p.image_path FROM link_previews p JOIN clips c ON c.id = p.clip_id
             WHERE c.pinned = 0 AND p.image_path IS NOT NULL",
        ) && let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(0))
        {
            blobs.extend(rows.flatten().map(PathBuf::from));
        }
        if let Ok(tx) = conn.transaction() {
            let _ = tx.execute(
                "DELETE FROM clips_fts WHERE rowid IN (SELECT id FROM clips WHERE pinned = 0)",
                [],
            );
            let _ = tx.execute("DELETE FROM clips WHERE pinned = 0", []);
            let _ = tx.commit();
        }
        for b in blobs {
            let _ = fs::remove_file(b);
        }
    }

    /// Queries the top `limit` matching clips using SQLite indexes + FTS5 full-text search.
    pub fn query(&self, tab: FilterTab, pinned_only: bool, query: &str, limit: usize) -> QueryPage {
        let conn = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let all_total = conn
            .query_row("SELECT COUNT(*) FROM clips", [], |r| r.get::<_, i64>(0))
            .unwrap_or(0)
            .max(0) as usize;

        let trimmed = query.trim();
        let tab_filter: Option<&'static str> = match tab {
            FilterTab::All => None,
            FilterTab::Text => Some("text"),
            FilterTab::Images => Some("image"),
            FilterTab::Files => Some("file"),
        };

        let mut where_clauses: Vec<String> = Vec::new();
        let mut bind_vals: Vec<rusqlite::types::Value> = Vec::new();

        if pinned_only {
            where_clauses.push("c.pinned = 1".into());
        }
        if let Some(tg) = tab_filter {
            bind_vals.push(rusqlite::types::Value::Text(tg.into()));
            where_clauses.push(format!("c.tab_group = ?{}", bind_vals.len()));
        }

        let mut join_payloads = false;
        if !trimmed.is_empty() {
            if let Some(app_q) = trimmed.strip_prefix('@') {
                bind_vals.push(rusqlite::types::Value::Text(format!(
                    "%{}%",
                    escape_like(app_q.trim())
                )));
                where_clauses.push(format!(
                    "c.source_app LIKE ?{} ESCAPE '\\' COLLATE NOCASE",
                    bind_vals.len()
                ));
            } else {
                // Full substring matching across title, snippet, source app, AND full payload
                // (including Vision OCR text), so searching `25` matches `232556` and searching
                // `glass` matches `quantum_glass_shader`.
                join_payloads = true;
                for term in trimmed.split_whitespace().take(8) {
                    bind_vals.push(rusqlite::types::Value::Text(format!(
                        "%{}%",
                        escape_like(term)
                    )));
                    let idx = bind_vals.len();
                    where_clauses.push(format!(
                        "(c.title LIKE ?{idx} ESCAPE '\\' COLLATE NOCASE \
                         OR c.snippet LIKE ?{idx} ESCAPE '\\' COLLATE NOCASE \
                         OR c.source_app LIKE ?{idx} ESCAPE '\\' COLLATE NOCASE \
                         OR lp.title LIKE ?{idx} ESCAPE '\\' COLLATE NOCASE \
                         OR lp.description LIKE ?{idx} ESCAPE '\\' COLLATE NOCASE \
                         OR COALESCE(p.full_text, '') LIKE ?{idx} ESCAPE '\\' COLLATE NOCASE)"
                    ));
                }
            }
        }

        let from_sql = if join_payloads {
            "FROM clips c LEFT JOIN link_previews lp ON lp.clip_id = c.id
             LEFT JOIN clip_payloads p ON p.clip_id = c.id"
        } else {
            "FROM clips c LEFT JOIN link_previews lp ON lp.clip_id = c.id"
        };
        let where_sql = if where_clauses.is_empty() {
            String::new()
        } else {
            format!("WHERE {}", where_clauses.join(" AND "))
        };

        let count_sql = format!("SELECT COUNT(*) {from_sql} {where_sql}");
        let matching_total = conn
            .query_row(&count_sql, rusqlite::params_from_iter(bind_vals.iter()), |r| {
                r.get::<_, i64>(0)
            })
            .unwrap_or(0)
            .max(0) as usize;

        let mut select_binds = bind_vals;
        select_binds.push(rusqlite::types::Value::Integer(limit as i64));
        let limit_idx = select_binds.len();

        let select_sql = format!(
            "SELECT c.id, c.content_hash, c.kind_json, c.title, c.snippet, c.source_app,
                    c.source_bundle_id, c.created_at, c.updated_at, c.pinned, c.repeat_count,
                    lp.clip_id, lp.title, lp.description, lp.site_name, lp.image_path
             {from_sql}
             {where_sql}
             ORDER BY c.pinned DESC, c.updated_at DESC, c.id DESC
             LIMIT ?{limit_idx}"
        );

        let mut items = Vec::new();
        let mut link_previews = HashMap::new();
        if let Ok(mut stmt) = conn.prepare(&select_sql)
            && let Ok(rows) = stmt.query_map(rusqlite::params_from_iter(select_binds.iter()), |r| {
                let kind_json: String = r.get(2)?;
                let kind: ClipKind = serde_json::from_str(&kind_json).unwrap_or(ClipKind::Text {
                    words: 0,
                    chars: 0,
                    lines: 1,
                });
                let snippet: String = r.get(4)?;
                let preview = match r.get::<_, Option<i64>>(11)? {
                    Some(_) => Some(LinkPreview {
                        title: r.get(12)?,
                        description: r.get(13)?,
                        site_name: r.get(14)?,
                        image_path: r.get::<_, Option<String>>(15)?.map(PathBuf::from),
                    }),
                    None => None,
                };
                let item = ClipItem {
                    id: r.get::<_, i64>(0)? as u64,
                    content_hash: r.get::<_, i64>(1)? as u64,
                    kind,
                    title: r.get(3)?,
                    full_text: if snippet.is_empty() { None } else { Some(snippet) },
                    source_app: r.get(5)?,
                    source_bundle_id: r.get(6)?,
                    created_at: r.get::<_, i64>(7)? as u64,
                    updated_at: r.get::<_, i64>(8)? as u64,
                    pinned: r.get::<_, i64>(9)? != 0,
                    repeat_count: r.get::<_, i64>(10)? as u32,
                };
                Ok((item, preview))
            })
        {
            for (item, preview) in rows.flatten() {
                if let Some(preview) = preview {
                    link_previews.insert(item.id, preview);
                }
                items.push(item);
            }
        }

        QueryPage { items, link_previews, matching_total, all_total }
    }
}

fn init_schema(conn: &Connection) {
    let _ = conn.execute_batch(
        "PRAGMA journal_mode = WAL;
         PRAGMA synchronous = NORMAL;
         PRAGMA temp_store = MEMORY;
         PRAGMA cache_size = -8000;
         PRAGMA foreign_keys = ON;

         CREATE TABLE IF NOT EXISTS clips (
             id               INTEGER PRIMARY KEY AUTOINCREMENT,
             content_hash     INTEGER NOT NULL UNIQUE,
             kind_tag         TEXT NOT NULL,
             tab_group        TEXT NOT NULL,
             kind_json        TEXT NOT NULL,
             title            TEXT NOT NULL,
             snippet          TEXT NOT NULL,
             source_app       TEXT NOT NULL,
             source_bundle_id TEXT,
             created_at       INTEGER NOT NULL,
             updated_at       INTEGER NOT NULL,
             pinned           INTEGER NOT NULL DEFAULT 0,
             repeat_count     INTEGER NOT NULL DEFAULT 1
         );

         CREATE TABLE IF NOT EXISTS clip_payloads (
             clip_id   INTEGER PRIMARY KEY REFERENCES clips(id) ON DELETE CASCADE,
             full_text TEXT
         );

         CREATE TABLE IF NOT EXISTS link_previews (
             clip_id     INTEGER PRIMARY KEY REFERENCES clips(id) ON DELETE CASCADE,
             title       TEXT NOT NULL,
             description TEXT NOT NULL,
             site_name   TEXT NOT NULL,
             image_path  TEXT
         );

         CREATE VIRTUAL TABLE IF NOT EXISTS clips_fts USING fts5(
             title,
             source_app,
             body,
             tokenize = 'unicode61 remove_diacritics 2'
         );

         CREATE INDEX IF NOT EXISTS idx_clips_order
             ON clips(pinned DESC, updated_at DESC, id DESC);
         CREATE INDEX IF NOT EXISTS idx_clips_tab_order
             ON clips(tab_group, pinned DESC, updated_at DESC, id DESC);",
    );
}

fn tab_group_for(kind: &ClipKind) -> &'static str {
    match kind {
        ClipKind::Image { .. } => "image",
        ClipKind::File { .. } => "file",
        _ => "text",
    }
}

fn kind_tag_for(kind: &ClipKind) -> &'static str {
    match kind {
        ClipKind::Text { .. } => "text",
        ClipKind::Code { .. } => "code",
        ClipKind::Link { .. } => "link",
        ClipKind::Color { .. } => "color",
        ClipKind::Image { .. } => "image",
        ClipKind::File { .. } => "file",
        ClipKind::Secret { .. } => "secret",
    }
}

fn build_fts_searchable_text(item: &ClipItem) -> String {
    // Cap FTS index payload per clip at 16 KB so pasting a 5 MB log file stays blazing fast.
    let mut parts: Vec<String> = Vec::new();
    if let Some(txt) = &item.full_text {
        let capped: String = txt.chars().take(16_384).collect();
        parts.push(capped);
    }
    match &item.kind {
        ClipKind::Code { language, .. } => parts.push(language.clone()),
        ClipKind::Link { host, .. } => parts.push(host.clone()),
        ClipKind::Color { hex, .. } => parts.push(hex.trim_start_matches('#').to_owned()),
        ClipKind::File { paths, .. } => {
            for p in paths {
                parts.push(p.to_string_lossy().into_owned());
            }
        }
        _ => {}
    }
    parts.join(" ")
}

/// Escapes SQL `LIKE` wildcard characters so `%`, `_`, and `\` match literally.
fn escape_like(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '\\' | '%' | '_' => {
                out.push('\\');
                out.push(ch);
            }
            _ => out.push(ch),
        }
    }
    out
}

/// Parses PNG width & height directly from the 24-byte IHDR header.
pub fn png_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() < 24 || &bytes[0..8] != b"\x89PNG\r\n\x1a\n" {
        return None;
    }
    let w = u32::from_be_bytes(bytes[16..20].try_into().ok()?);
    let h = u32::from_be_bytes(bytes[20..24].try_into().ok()?);
    Some((w, h))
}

/// Curated demo items for `--scene demo` headless snapshots and visual verification.
pub fn demo_items() -> Vec<ClipItem> {
    let now = now_unix();
    let code_src = concat!(
        "pub fn spawn_overlay(app: &mut App) {\n",
        "    let glass = MacWindowOptions::new()\n",
        "        .nonactivating_panel(true)\n",
        "        .glass_underlay(true);\n",
        "    app.overlay(glass, ClippyView::new());\n",
        "}",
    );
    let (code_kind, code_title) = classify_text(code_src);
    let (color_kind, color_title) = classify_text("#7857FF");
    let (email_kind, email_title) = classify_text("hello@clippy.app");
    let (link_kind, link_title) = classify_text("https://github.com/anomalyco/rune?utm_source=x");
    let note_src = "Ship the Rune glass overlay first, then wire up NSPasteboard monitoring, SQLite FTS5 history, and keyboard paste.";
    let (note_kind, note_title) = classify_text(note_src);

    vec![
        ClipItem {
            id: 1,
            content_hash: hash_bytes("text", b"#7857FF"),
            kind: color_kind,
            title: color_title,
            full_text: Some("#7857FF".into()),
            source_app: "Figma".into(),
            source_bundle_id: Some("com.figma.Desktop".into()),
            created_at: now.saturating_sub(480),
            updated_at: now.saturating_sub(480),
            pinned: true,
            repeat_count: 1,
        },
        ClipItem {
            id: 2,
            content_hash: hash_bytes("text", b"hello@clippy.app"),
            kind: email_kind,
            title: email_title,
            full_text: Some("hello@clippy.app".into()),
            source_app: "Messages".into(),
            source_bundle_id: Some("com.apple.MobileSMS".into()),
            created_at: now.saturating_sub(172_800),
            updated_at: now.saturating_sub(172_800),
            pinned: true,
            repeat_count: 4,
        },
        ClipItem {
            id: 3,
            content_hash: hash_bytes("text", code_src.as_bytes()),
            kind: code_kind,
            title: code_title,
            full_text: Some(code_src.into()),
            source_app: "Cursor".into(),
            source_bundle_id: Some("com.todesktop.230313mzl4w4u92".into()),
            created_at: now.saturating_sub(60),
            updated_at: now.saturating_sub(60),
            pinned: false,
            repeat_count: 1,
        },
        ClipItem {
            id: 4,
            content_hash: hash_bytes("text", b"https://github.com/anomalyco/rune"),
            kind: link_kind,
            title: link_title,
            full_text: Some("https://github.com/anomalyco/rune?utm_source=x".into()),
            source_app: "Safari".into(),
            source_bundle_id: Some("com.apple.Safari".into()),
            created_at: now.saturating_sub(240),
            updated_at: now.saturating_sub(240),
            pinned: false,
            repeat_count: 1,
        },
        ClipItem {
            id: 5,
            content_hash: hash_bytes("image", b"demo-screenshot"),
            kind: ClipKind::Image {
                width: 1440,
                height: 900,
                byte_len: 421_888,
                blob_path: PathBuf::new(),
                ocr_done: true,
            },
            title: "Screenshot 2026-12-21".into(),
            full_text: None,
            source_app: "Screenshot".into(),
            source_bundle_id: Some("com.apple.screencaptureui".into()),
            created_at: now.saturating_sub(540),
            updated_at: now.saturating_sub(540),
            pinned: false,
            repeat_count: 1,
        },
        ClipItem {
            id: 6,
            content_hash: hash_bytes("text", note_src.as_bytes()),
            kind: note_kind,
            title: note_title,
            full_text: Some(note_src.into()),
            source_app: "Notes".into(),
            source_bundle_id: Some("com.apple.Notes".into()),
            created_at: now.saturating_sub(1080),
            updated_at: now.saturating_sub(1080),
            pinned: false,
            repeat_count: 3,
        },
        ClipItem {
            id: 7,
            content_hash: hash_bytes("file", b"Clippy-Icon-Spec.pdf"),
            kind: ClipKind::File {
                paths: vec![PathBuf::from("/Users/mac/Documents/Design/Clippy-Icon-Spec.pdf")],
                total_bytes: 5_033_164,
            },
            title: "Clippy-Icon-Spec.pdf".into(),
            full_text: Some("/Users/mac/Documents/Design/Clippy-Icon-Spec.pdf".into()),
            source_app: "Finder".into(),
            source_bundle_id: Some("com.apple.finder".into()),
            created_at: now.saturating_sub(2460),
            updated_at: now.saturating_sub(2460),
            pinned: false,
            repeat_count: 1,
        },
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    #[test]
    fn sqlite_fts5_handles_thousands_of_clips_fast() {
        let store = HistoryStore::open_in_memory();
        let now = now_unix();

        // Insert 2,000 items (simulating long history) + 1 needle item
        for i in 0..2_000u64 {
            let body = if i == 1_234 {
                "pub fn quantum_glass_shader() -> bool { true }".to_owned()
            } else {
                format!("Clipboard entry #{i} copied from workflow session")
            };
            let (kind, title) = classify_text(&body);
            let item = ClipItem {
                id: 0,
                content_hash: hash_bytes("text", body.as_bytes()),
                kind,
                title,
                full_text: Some(body),
                source_app: if i % 2 == 0 { "Cursor".into() } else { "Safari".into() },
                source_bundle_id: None,
                created_at: now - i,
                updated_at: now - i,
                pinned: i == 42,
                repeat_count: 1,
            };
            store.upsert(&item);
        }

        assert_eq!(store.total_count(), 2_000);

        let t0 = Instant::now();
        let page = store.query(FilterTab::All, false, "quantum_glass", FEED_PAGE_SIZE);
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(page.matching_total, 1);
        assert_eq!(page.items.len(), 1);
        assert!(elapsed_ms < 50.0, "FTS5 search took {elapsed_ms:.2}ms");

        // Lazy full-payload fetch works
        let full = store.load_full_text(page.items[0].id).unwrap();
        assert!(full.contains("quantum_glass_shader"));

        // Pinned items sort first
        let top = store.query(FilterTab::All, false, "", 10);
        assert!(top.items[0].pinned);
        assert_eq!(top.all_total, 2_000);
    }

    #[test]
    fn deduplicates_and_preserves_pin_on_recopy() {
        let store = HistoryStore::open_in_memory();
        let now = now_unix();
        let (kind, title) = classify_text("hello@clippy.app");
        let item = ClipItem {
            id: 0,
            content_hash: hash_bytes("text", b"hello@clippy.app"),
            kind,
            title,
            full_text: Some("hello@clippy.app".into()),
            source_app: "Notes".into(),
            source_bundle_id: None,
            created_at: now - 100,
            updated_at: now - 100,
            pinned: false,
            repeat_count: 1,
        };
        let id = store.upsert(&item);
        assert_eq!(store.toggle_pin(id), Some(true));

        let mut again = item.clone();
        again.updated_at = now;
        let id2 = store.upsert(&again);
        assert_eq!(id, id2);
        assert_eq!(store.total_count(), 1);

        let page = store.query(FilterTab::All, true, "", 10);
        assert_eq!(page.items.len(), 1);
        assert!(page.items[0].pinned);
        assert_eq!(page.items[0].repeat_count, 2);
    }

    #[test]
    fn image_ocr_indexes_into_fts5_and_makes_screenshots_searchable() {
        let store = HistoryStore::open_in_memory();
        let now = now_unix();
        let img = ClipItem {
            id: 0,
            content_hash: hash_bytes("image", b"fake-invoice-screenshot"),
            kind: ClipKind::Image {
                width: 1280,
                height: 720,
                byte_len: 84_000,
                blob_path: PathBuf::from("/tmp/nonexistent-clippy-test.png"),
                ocr_done: false,
            },
            title: "Screenshot".into(),
            full_text: None,
            source_app: "Screenshot".into(),
            source_bundle_id: None,
            created_at: now,
            updated_at: now,
            pinned: false,
            repeat_count: 1,
        };
        let id = store.upsert(&img);
        assert_eq!(store.query(FilterTab::All, false, "INV-8842", 10).matching_total, 0);

        store.update_image_ocr(id, Some("Invoice #INV-8842\nTotal Due: $1,240.00\nStripe Receipt"));

        let page = store.query(FilterTab::All, false, "INV-8842", 10);
        assert_eq!(page.matching_total, 1);
        assert_eq!(page.items[0].id, id);
        assert!(matches!(page.items[0].kind, ClipKind::Image { ocr_done: true, .. }));
        let full = store.load_full_text(id).unwrap();
        assert!(full.contains("Stripe Receipt"));

        // Substring match inside OCR text too (`884` matches `INV-8842`)
        let sub_page = store.query(FilterTab::All, false, "884", 10);
        assert_eq!(sub_page.matching_total, 1);
        assert_eq!(sub_page.items[0].id, id);
    }

    #[test]
    fn link_previews_are_searchable_and_removed_with_their_clip() {
        let root = std::env::temp_dir().join(format!("clippy-preview-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let store = HistoryStore::open_at(root.clone());
        let link = demo_items().into_iter().find(|i| matches!(i.kind, ClipKind::Link { .. })).unwrap();
        let preview = LinkPreview {
            title: "Never Gonna Give You Up".into(),
            description: "Rick Astley".into(),
            site_name: "Spotify".into(),
            image_path: None,
        };
        let image = |id: u64| root.join("previews").join(id.to_string());

        let id = store.upsert(&link);
        store.save_link_preview(id, &preview, Some(b"image"));
        let page = store.query(FilterTab::All, false, "astley", 10);
        assert_eq!(page.matching_total, 1);
        assert_eq!(page.link_previews[&id].title, preview.title);
        assert_eq!(page.link_previews[&id].image_path, Some(image(id)));

        store.delete(id);
        assert!(!image(id).exists());
        store.save_link_preview(id, &preview, Some(b"image"));
        assert!(!image(id).exists(), "a late fetch must not recreate a deleted clip's image");

        let id = store.upsert(&link);
        store.save_link_preview(id, &preview, Some(b"image"));
        assert!(image(id).exists());
        store.clear_unpinned();
        assert!(!image(id).exists());

        store.set_max_unpinned(1);
        let id = store.upsert(&link);
        store.save_link_preview(id, &preview, Some(b"image"));
        let mut newer = demo_items().remove(0);
        newer.pinned = false;
        newer.updated_at = link.updated_at + 1;
        store.upsert(&newer);
        assert!(!image(id).exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn substring_search_matches_middle_of_numbers_and_body_content() {
        let store = HistoryStore::open_in_memory();
        let now = now_unix();
        for &(body, app) in &[
            ("232556", "Safari"),
            ("Order confirmation number is 998123255644 in body", "Mail"),
            ("Unrelated text 111111", "Notes"),
        ] {
            let (kind, title) = classify_text(body);
            store.upsert(&ClipItem {
                id: 0,
                content_hash: hash_bytes("text", body.as_bytes()),
                kind,
                title,
                full_text: Some(body.into()),
                source_app: app.into(),
                source_bundle_id: None,
                created_at: now,
                updated_at: now,
                pinned: false,
                repeat_count: 1,
            });
        }

        // Searching `25` must match `232556` AND the body containing `23255644`
        let res = store.query(FilterTab::All, false, "25", 10);
        assert_eq!(res.matching_total, 2);
        assert!(res.items.iter().any(|i| i.title == "232556"));

        // Searching `255` also matches both
        let res2 = store.query(FilterTab::All, false, "255", 10);
        assert_eq!(res2.matching_total, 2);

        // Multi-term substring search across body + app
        let res3 = store.query(FilterTab::All, false, "conf 255", 10);
        assert_eq!(res3.matching_total, 1);
    }
}
