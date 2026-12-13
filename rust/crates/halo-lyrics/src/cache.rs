//! Two-tier bounded lyrics cache: zero-clone in-memory LRU + persistent SQLite storage.
//!
//! Avoids storing raw playback/listening history logs: entries are keyed purely by canonical
//! recording identity (`title|artist|duration_bucket` or `isrc:<code>`) with LRU bounding and TTL.

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, OptionalExtension, params};

use crate::matching::{
    TrackQuery, fold_diacritics_lower, is_better_document, normalize_title_for_match,
    parse_valid_isrc,
};
use crate::model::{LyricsDocument, SyncQuality};

pub const CACHE_SCHEMA_VERSION: i64 = 1;
pub const MAX_MEMORY_ENTRIES: usize = 64;
pub const MAX_MEMORY_NEGATIVE_ENTRIES: usize = 128;
pub const MAX_PERSISTENT_ENTRIES: usize = 2_000;
/// 30-day TTL for positive cached documents (online refresh eligible after expiry).
pub const POSITIVE_CACHE_TTL_MS: i64 = 30 * 24 * 60 * 60 * 1_000;
/// Short 5-minute TTL for all-provider-miss negative cache entries.
pub const NEGATIVE_CACHE_TTL_MS: i64 = 5 * 60 * 1_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CacheLookupOutcome {
    HitMemory,
    HitDisk,
    NegativeHit,
    Miss,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CacheLookup {
    pub outcome: CacheLookupOutcome,
    pub document: Option<Arc<LyricsDocument>>,
}

#[derive(Default)]
struct MemoryCache {
    positive: HashMap<String, (Arc<LyricsDocument>, i64)>,
    positive_order: VecDeque<String>,
    negative: HashMap<String, i64>,
    negative_order: VecDeque<String>,
}

impl MemoryCache {
    fn get_positive(
        &mut self,
        key: &str,
        now_ms: i64,
        offline_allow_expired: bool,
    ) -> Option<Arc<LyricsDocument>> {
        let (doc, expires_at) = self.positive.get(key)?.clone();
        if !offline_allow_expired && now_ms > expires_at {
            self.positive.remove(key);
            self.positive_order.retain(|k| k != key);
            return None;
        }
        self.positive_order.retain(|k| k != key);
        self.positive_order.push_back(key.to_owned());
        Some(doc)
    }

    fn insert_positive(&mut self, key: String, doc: Arc<LyricsDocument>, expires_at: i64) {
        self.negative.remove(&key);
        self.negative_order.retain(|k| k != &key);
        self.positive_order.retain(|k| k != &key);
        self.positive.insert(key.clone(), (doc, expires_at));
        self.positive_order.push_back(key);
        while self.positive_order.len() > MAX_MEMORY_ENTRIES {
            if let Some(oldest) = self.positive_order.pop_front() {
                self.positive.remove(&oldest);
            }
        }
    }

    fn is_negative_hit(&mut self, key: &str, now_ms: i64) -> bool {
        let Some(&exp) = self.negative.get(key) else {
            return false;
        };
        if now_ms > exp {
            self.negative.remove(key);
            self.negative_order.retain(|k| k != key);
            return false;
        }
        true
    }

    fn insert_negative(&mut self, key: String, expires_at: i64) {
        self.negative_order.retain(|k| k != &key);
        self.negative.insert(key.clone(), expires_at);
        self.negative_order.push_back(key);
        while self.negative_order.len() > MAX_MEMORY_NEGATIVE_ENTRIES {
            if let Some(oldest) = self.negative_order.pop_front() {
                self.negative.remove(&oldest);
            }
        }
    }
}

pub struct LyricsCache {
    mem: Mutex<MemoryCache>,
    db: Mutex<Option<Connection>>,
    db_path: Option<PathBuf>,
}

impl LyricsCache {
    /// Creates an in-memory-only cache (no disk persistence).
    pub fn memory_only() -> Self {
        Self {
            mem: Mutex::new(MemoryCache::default()),
            db: Mutex::new(None),
            db_path: None,
        }
    }

    /// Creates or opens a persistent SQLite-backed cache at `db_path`, falling back cleanly
    /// or recreating corrupt database files without panicking.
    pub fn open(db_path: PathBuf) -> Self {
        let conn = open_or_recover_sqlite(&db_path).ok();
        Self {
            mem: Mutex::new(MemoryCache::default()),
            db: Mutex::new(conn),
            db_path: Some(db_path),
        }
    }

    /// Resolves `%LOCALAPPDATA%\HaloDesktop\lyrics_cache.db` when available.
    pub fn default_persistent_path() -> Option<PathBuf> {
        let base = std::env::var_os("LOCALAPPDATA")
            .or_else(|| std::env::var_os("XDG_CACHE_HOME"))
            .map(PathBuf::from)?;
        Some(base.join("HaloDesktop").join("lyrics_cache.db"))
    }

    pub fn db_path(&self) -> Option<&Path> {
        self.db_path.as_deref()
    }

    pub fn build_cache_key(query: &TrackQuery) -> String {
        if let Some(isrc) = query.normalized_isrc() {
            return format!("isrc:{isrc}");
        }
        let norm_title = normalize_title_for_match(&query.title);
        let norm_artist = fold_diacritics_lower(&query.artist);
        let dur_bucket = query
            .duration_ms
            .filter(|&d| d > 0)
            .map(|d| (d + 1_000) / 2_000)
            .unwrap_or(0);
        format!("meta:{norm_artist}|{norm_title}|b{dur_bucket}")
    }

    pub fn get(&self, query: &TrackQuery, offline_mode: bool) -> CacheLookup {
        let key = Self::build_cache_key(query);
        let now_ms = unix_now_ms();

        {
            let mut mem = self.mem.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(doc) = mem.get_positive(&key, now_ms, offline_mode) {
                return CacheLookup {
                    outcome: CacheLookupOutcome::HitMemory,
                    document: Some(doc),
                };
            }
            if !offline_mode && mem.is_negative_hit(&key, now_ms) {
                return CacheLookup {
                    outcome: CacheLookupOutcome::NegativeHit,
                    document: None,
                };
            }
        }

        if let Some(disk_res) = self.read_disk(&key, now_ms, offline_mode) {
            return disk_res;
        }

        CacheLookup {
            outcome: CacheLookupOutcome::Miss,
            document: None,
        }
    }

    /// Stores a validated lyrics document in memory and persistent SQLite if strictly better than cached.
    pub fn put(&self, query: &TrackQuery, doc: Arc<LyricsDocument>) {
        if doc.is_empty() {
            return;
        }
        let key = Self::build_cache_key(query);
        let now_ms = unix_now_ms();
        let expires_at = now_ms.saturating_add(POSITIVE_CACHE_TTL_MS);

        {
            let mut mem = self.mem.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(existing) = mem.get_positive(&key, now_ms, false)
                && !is_better_document(&doc, &existing)
            {
                return;
            }
            mem.insert_positive(key.clone(), doc.clone(), expires_at);
        }

        let isrc = query.normalized_isrc();
        let _ = self.write_disk(
            &key,
            isrc.as_deref().and_then(parse_valid_isrc),
            &doc,
            now_ms,
            expires_at,
        );
    }

    pub fn put_negative(&self, query: &TrackQuery, reason: &str) {
        let key = Self::build_cache_key(query);
        let now_ms = unix_now_ms();
        let expires_at = now_ms.saturating_add(NEGATIVE_CACHE_TTL_MS);

        {
            let mut mem = self.mem.lock().unwrap_or_else(|e| e.into_inner());
            mem.insert_negative(key.clone(), expires_at);
        }

        if let Ok(guard) = self.db.lock()
            && let Some(conn) = guard.as_ref()
        {
            let _ = conn.execute(
                "INSERT INTO negative_cache (cache_key, expires_at_unix_ms, reason)
                 VALUES (?1, ?2, ?3)
                 ON CONFLICT(cache_key) DO UPDATE SET
                   expires_at_unix_ms = excluded.expires_at_unix_ms,
                   reason = excluded.reason",
                params![key, expires_at, reason],
            );
        }
    }

    pub fn invalidate(&self, query: &TrackQuery) {
        let key = Self::build_cache_key(query);
        {
            let mut mem = self.mem.lock().unwrap_or_else(|e| e.into_inner());
            mem.positive.remove(&key);
            mem.positive_order.retain(|k| k != &key);
            mem.negative.remove(&key);
            mem.negative_order.retain(|k| k != &key);
        }
        if let Ok(guard) = self.db.lock()
            && let Some(conn) = guard.as_ref()
        {
            let _ = conn.execute(
                "DELETE FROM lyrics_cache WHERE cache_key = ?1",
                params![key],
            );
            let _ = conn.execute(
                "DELETE FROM negative_cache WHERE cache_key = ?1",
                params![key],
            );
        }
    }

    pub fn clear_all(&self) {
        {
            let mut mem = self.mem.lock().unwrap_or_else(|e| e.into_inner());
            *mem = MemoryCache::default();
        }
        if let Ok(guard) = self.db.lock()
            && let Some(conn) = guard.as_ref()
        {
            let _ = conn.execute("DELETE FROM lyrics_cache", []);
            let _ = conn.execute("DELETE FROM negative_cache", []);
        }
    }

    fn read_disk(&self, key: &str, now_ms: i64, offline_mode: bool) -> Option<CacheLookup> {
        let guard = self.db.lock().ok()?;
        let conn = guard.as_ref()?;

        let row: Option<(String, i64, i64)> = conn
            .query_row(
                "SELECT payload_json, expires_at_unix_ms, schema_version
                 FROM lyrics_cache WHERE cache_key = ?1",
                params![key],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()
            .ok()
            .flatten();

        if let Some((payload_json, expires_at, schema_ver)) = row {
            if schema_ver != CACHE_SCHEMA_VERSION {
                let _ = conn.execute(
                    "DELETE FROM lyrics_cache WHERE cache_key = ?1",
                    params![key],
                );
            } else if (offline_mode || now_ms <= expires_at)
                && let Ok(doc) = serde_json::from_str::<LyricsDocument>(&payload_json)
                && !doc.is_empty()
            {
                let _ = conn.execute(
                    "UPDATE lyrics_cache SET last_accessed_unix_ms = ?1 WHERE cache_key = ?2",
                    params![now_ms, key],
                );
                let arc = Arc::new(doc);
                let mut mem = self.mem.lock().unwrap_or_else(|e| e.into_inner());
                mem.insert_positive(key.to_owned(), arc.clone(), expires_at);
                return Some(CacheLookup {
                    outcome: CacheLookupOutcome::HitDisk,
                    document: Some(arc),
                });
            } else {
                let _ = conn.execute(
                    "DELETE FROM lyrics_cache WHERE cache_key = ?1",
                    params![key],
                );
            }
        }

        if !offline_mode {
            let neg_exp: Option<i64> = conn
                .query_row(
                    "SELECT expires_at_unix_ms FROM negative_cache WHERE cache_key = ?1",
                    params![key],
                    |r| r.get(0),
                )
                .optional()
                .ok()
                .flatten();
            if let Some(exp) = neg_exp {
                if now_ms <= exp {
                    let mut mem = self.mem.lock().unwrap_or_else(|e| e.into_inner());
                    mem.insert_negative(key.to_owned(), exp);
                    return Some(CacheLookup {
                        outcome: CacheLookupOutcome::NegativeHit,
                        document: None,
                    });
                }
                let _ = conn.execute(
                    "DELETE FROM negative_cache WHERE cache_key = ?1",
                    params![key],
                );
            }
        }

        None
    }

    fn write_disk(
        &self,
        key: &str,
        isrc: Option<String>,
        doc: &LyricsDocument,
        now_ms: i64,
        expires_at: i64,
    ) -> rusqlite::Result<()> {
        let payload_json = match serde_json::to_string(doc) {
            Ok(j) => j,
            Err(_) => return Ok(()),
        };
        let Ok(guard) = self.db.lock() else {
            return Ok(());
        };
        let Some(conn) = guard.as_ref() else {
            return Ok(());
        };

        let quality_num = match doc.sync_quality {
            SyncQuality::None => 0i64,
            SyncQuality::Unsynchronized => 1,
            SyncQuality::Line => 2,
            SyncQuality::Word => 3,
            SyncQuality::Syllable => 4,
        };
        let format_str =
            serde_json::to_string(&doc.format).unwrap_or_else(|_| "\"unknown\"".into());
        let prov_str =
            serde_json::to_string(&doc.timing_provenance).unwrap_or_else(|_| "\"untimed\"".into());

        conn.execute(
            "INSERT INTO lyrics_cache (
                cache_key, isrc, provider_id, format_name, sync_quality,
                timing_provenance, match_confidence, retrieved_at_unix_ms,
                expires_at_unix_ms, last_accessed_unix_ms, schema_version, payload_json
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
             ON CONFLICT(cache_key) DO UPDATE SET
                isrc = excluded.isrc,
                provider_id = excluded.provider_id,
                format_name = excluded.format_name,
                sync_quality = excluded.sync_quality,
                timing_provenance = excluded.timing_provenance,
                match_confidence = excluded.match_confidence,
                retrieved_at_unix_ms = excluded.retrieved_at_unix_ms,
                expires_at_unix_ms = excluded.expires_at_unix_ms,
                last_accessed_unix_ms = excluded.last_accessed_unix_ms,
                schema_version = excluded.schema_version,
                payload_json = excluded.payload_json",
            params![
                key,
                isrc,
                doc.provider_id,
                format_str,
                quality_num,
                prov_str,
                doc.match_confidence as f64,
                now_ms,
                expires_at,
                now_ms,
                CACHE_SCHEMA_VERSION,
                payload_json,
            ],
        )?;

        conn.execute(
            "DELETE FROM negative_cache WHERE cache_key = ?1",
            params![key],
        )?;

        // Enforce persistent storage entry bound via LRU eviction.
        let count: i64 = conn.query_row("SELECT COUNT(*) FROM lyrics_cache", [], |r| r.get(0))?;
        if count as usize > MAX_PERSISTENT_ENTRIES {
            let excess = (count as usize - MAX_PERSISTENT_ENTRIES) as i64;
            conn.execute(
                "DELETE FROM lyrics_cache WHERE cache_key IN (
                    SELECT cache_key FROM lyrics_cache ORDER BY last_accessed_unix_ms ASC LIMIT ?1
                 )",
                params![excess],
            )?;
        }
        Ok(())
    }
}

fn open_or_recover_sqlite(path: &Path) -> rusqlite::Result<Connection> {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    match init_connection(path) {
        Ok(conn) => Ok(conn),
        Err(_) => {
            // Quarantine or remove corrupt database file and recreate cleanly.
            let _ = std::fs::remove_file(path);
            let _ = std::fs::remove_file(path.with_extension("db-wal"));
            let _ = std::fs::remove_file(path.with_extension("db-shm"));
            init_connection(path)
        }
    }
}

fn init_connection(path: &Path) -> rusqlite::Result<Connection> {
    let conn = Connection::open(path)?;
    conn.pragma_update(None, "journal_mode", "WAL")?;
    conn.pragma_update(None, "synchronous", "NORMAL")?;
    conn.busy_timeout(std::time::Duration::from_millis(250))?;

    let ver: i64 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
    if ver != 0 && ver != CACHE_SCHEMA_VERSION {
        conn.execute_batch(
            "DROP TABLE IF EXISTS lyrics_cache; DROP TABLE IF EXISTS negative_cache;",
        )?;
    }

    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS lyrics_cache (
            cache_key TEXT PRIMARY KEY,
            isrc TEXT,
            provider_id TEXT NOT NULL,
            format_name TEXT NOT NULL,
            sync_quality INTEGER NOT NULL,
            timing_provenance TEXT NOT NULL,
            match_confidence REAL NOT NULL,
            retrieved_at_unix_ms INTEGER NOT NULL,
            expires_at_unix_ms INTEGER NOT NULL,
            last_accessed_unix_ms INTEGER NOT NULL,
            schema_version INTEGER NOT NULL,
            payload_json TEXT NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_lyrics_lru ON lyrics_cache(last_accessed_unix_ms);
        CREATE TABLE IF NOT EXISTS negative_cache (
            cache_key TEXT PRIMARY KEY,
            expires_at_unix_ms INTEGER NOT NULL,
            reason TEXT NOT NULL
        );",
    )?;
    conn.pragma_update(None, "user_version", CACHE_SCHEMA_VERSION)?;
    Ok(conn)
}

fn unix_now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{LyricLine, LyricsFormat, TimingProvenance, VocalAgent};

    fn dummy_doc(provider: &str, q: SyncQuality) -> Arc<LyricsDocument> {
        Arc::new(LyricsDocument {
            provider_id: provider.to_owned(),
            format: LyricsFormat::Lrc,
            sync_quality: q,
            timing_provenance: TimingProvenance::GenuineProvider,
            match_confidence: 0.95,
            matched_title: Some("Song".to_owned()),
            matched_artist: Some("Artist".to_owned()),
            matched_duration_ms: Some(180_000),
            instrumental: false,
            lines: vec![LyricLine {
                start_ms: 1_000,
                end_ms: Some(4_000),
                text: "Hello".to_owned(),
                transliteration: None,
                translation: None,
                agent: VocalAgent::Main,
                is_background: false,
                tokens: Vec::new(),
                tokens_provenance: TimingProvenance::GenuineProvider,
            }],
            instrumental_intervals: Vec::new(),
            attribution: None,
        })
    }

    #[test]
    fn persistent_roundtrip_negative_cache_and_corrupt_recovery() {
        let temp_dir = std::env::temp_dir().join(format!(
            "halo_cache_test_{}_{}",
            std::process::id(),
            unix_now_ms()
        ));
        let db_path = temp_dir.join("cache.db");
        let query = TrackQuery::from_metadata("Song", "Artist", None, Some(180_000));

        {
            let cache = LyricsCache::open(db_path.clone());
            assert_eq!(cache.get(&query, false).outcome, CacheLookupOutcome::Miss);

            cache.put_negative(&query, "not found");
            assert_eq!(
                cache.get(&query, false).outcome,
                CacheLookupOutcome::NegativeHit
            );

            cache.put(&query, dummy_doc("lastwave", SyncQuality::Word));
            assert_eq!(
                cache.get(&query, false).outcome,
                CacheLookupOutcome::HitMemory
            );
        }

        // Reopen fresh instance -> reads from persistent SQLite.
        {
            let cache2 = LyricsCache::open(db_path.clone());
            let hit = cache2.get(&query, false);
            assert_eq!(hit.outcome, CacheLookupOutcome::HitDisk);
            assert_eq!(hit.document.unwrap().provider_id, "lastwave");
        }

        // Inject corrupt JSON payload -> cache must recover cleanly with Miss without crashing.
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute(
                "UPDATE lyrics_cache SET payload_json = '{corrupt' WHERE cache_key = ?1",
                params![LyricsCache::build_cache_key(&query)],
            )
            .unwrap();
        }
        {
            let cache3 = LyricsCache::open(db_path.clone());
            assert_eq!(cache3.get(&query, false).outcome, CacheLookupOutcome::Miss);
        }

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn offline_recovery_from_corrupt_sqlite_file() {
        let temp_dir = std::env::temp_dir().join(format!(
            "halo_cache_corrupt_{}_{}",
            std::process::id(),
            unix_now_ms()
        ));
        std::fs::create_dir_all(&temp_dir).unwrap();
        let db_path = temp_dir.join("corrupt.db");
        std::fs::write(&db_path, b"not a valid sqlite database bytes").unwrap();

        let cache = LyricsCache::open(db_path.clone());
        let query = TrackQuery::from_metadata("Halo", "Prezioso", None, Some(150_000));
        cache.put(&query, dummy_doc("lrclib", SyncQuality::Line));
        assert_eq!(
            cache.get(&query, true).outcome,
            CacheLookupOutcome::HitMemory
        );

        let _ = std::fs::remove_dir_all(&temp_dir);
    }
}
