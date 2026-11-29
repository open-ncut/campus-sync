use crate::config::{AppConfig, SourceConfig, StorageConfig};
use crate::driver::{UnifiedComment, UnifiedPost};
use crate::media::{LocalizedMedia, MediaFailure};
use crate::store::archive::{ExportedComment, ExportedPost};
use crate::store::cid::cid_from_bytes;
use crate::store::plc::create_plc_identity;
use anyhow::{Context, Result};
use chrono::{Duration, Utc};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

const MAX_EMBED_IMAGES: usize = 4;

const LABEL_MIRROR_DLXY: &str = "mirror-dlxy";
const LABEL_MIRROR_XYM: &str = "mirror-xym";
const LABEL_ANON_MIRROR: &str = "anon-mirror";
const LABEL_SYNCED_DLXY: &str = "synced-dlxy";
const LABEL_SYNCED_XYM: &str = "synced-xym";

const SHARED_SCHEMA_SQL: &str = r"
PRAGMA journal_mode = WAL;
PRAGMA synchronous = NORMAL;
PRAGMA foreign_keys = ON;

CREATE TABLE IF NOT EXISTS users (
    did TEXT PRIMARY KEY,
    handle TEXT NOT NULL UNIQUE,
    email TEXT UNIQUE,
    email_confirmed INTEGER NOT NULL DEFAULT 0,
    password_hash TEXT,
    display_name TEXT,
    description TEXT,
    avatar_url TEXT,
    banner_url TEXT,
    is_external INTEGER NOT NULL DEFAULT 0,
    account_type TEXT NOT NULL DEFAULT 'active',
    lifecycle_state TEXT NOT NULL DEFAULT 'active',
    merged_into_did TEXT REFERENCES users(did),
    persona_owner_did TEXT REFERENCES users(did),
    federation_opt_in INTEGER NOT NULL DEFAULT 0,
    signing_key_enc BLOB,
    rotation_key_enc BLOB,
    created_at TEXT NOT NULL,
    claimed_at TEXT
);
CREATE INDEX IF NOT EXISTS idx_users_handle ON users(handle);

CREATE TABLE IF NOT EXISTS external_identities (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    platform TEXT NOT NULL,
    external_uid TEXT NOT NULL,
    shadow_did TEXT NOT NULL UNIQUE REFERENCES users(did) ON DELETE CASCADE,
    owner_did TEXT REFERENCES users(did),
    claim_status TEXT NOT NULL DEFAULT 'unclaimed',
    sync_mode TEXT NOT NULL DEFAULT 'mirror_to_shadow',
    show_heritage_badge INTEGER NOT NULL DEFAULT 1,
    last_ext_nickname TEXT,
    last_ext_avatar TEXT,
    last_ext_profile_at TEXT,
    verified_via TEXT,
    claimed_at TEXT,
    UNIQUE(platform, external_uid)
);
CREATE INDEX IF NOT EXISTS idx_ext_id_owner ON external_identities(owner_did);

CREATE TABLE IF NOT EXISTS anonymous_mirror_actors (
    scope_key TEXT PRIMARY KEY,
    did TEXT NOT NULL UNIQUE REFERENCES users(did) ON DELETE CASCADE,
    created_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS claim_challenges (
    id TEXT PRIMARY KEY,
    requester_did TEXT REFERENCES users(did),
    requester_ip_hash TEXT NOT NULL,
    platform TEXT NOT NULL,
    external_uid TEXT NOT NULL,
    action TEXT NOT NULL,
    challenge_code TEXT NOT NULL,
    target_post_id TEXT,
    status TEXT NOT NULL DEFAULT 'pending',
    expires_at TEXT NOT NULL,
    created_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_claim_challenges_target ON claim_challenges(platform, external_uid, status);

CREATE TABLE IF NOT EXISTS claim_verifications (
    challenge_id TEXT PRIMARY KEY,
    platform TEXT NOT NULL,
    external_uid TEXT NOT NULL,
    post_id TEXT NOT NULL,
    verified INTEGER NOT NULL DEFAULT 0,
    evidence_json TEXT,
    verified_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_claim_verifications_target ON claim_verifications(platform, external_uid);

CREATE TABLE IF NOT EXISTS plc_operations (
    seq INTEGER PRIMARY KEY AUTOINCREMENT,
    did TEXT NOT NULL,
    cid TEXT NOT NULL UNIQUE,
    prev_cid TEXT,
    operation_json TEXT NOT NULL,
    nullified INTEGER NOT NULL DEFAULT 0,
    created_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_plc_ops_did ON plc_operations(did, seq);

CREATE TABLE IF NOT EXISTS handle_aliases (
    old_handle TEXT PRIMARY KEY,
    did TEXT NOT NULL REFERENCES users(did) ON DELETE CASCADE,
    reserved_until TEXT,
    created_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS did_aliases (
    old_did TEXT PRIMARY KEY,
    canonical_did TEXT NOT NULL REFERENCES users(did) ON DELETE CASCADE,
    created_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS uri_redirects (
    old_uri TEXT PRIMARY KEY,
    new_uri TEXT NOT NULL,
    created_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS suppressed_external_items (
    external_id TEXT PRIMARY KEY,
    reason TEXT NOT NULL,
    actor_did TEXT,
    created_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS app_passwords (
    id TEXT PRIMARY KEY,
    user_did TEXT NOT NULL REFERENCES users(did) ON DELETE CASCADE,
    name TEXT NOT NULL,
    password_hash TEXT NOT NULL,
    privileged INTEGER NOT NULL DEFAULT 0,
    created_at TEXT NOT NULL,
    revoked_at TEXT,
    UNIQUE(user_did, name)
);

CREATE TABLE IF NOT EXISTS labels (
    seq INTEGER PRIMARY KEY AUTOINCREMENT,
    src_did TEXT NOT NULL,
    uri TEXT NOT NULL,
    cid TEXT,
    val TEXT NOT NULL,
    neg INTEGER NOT NULL DEFAULT 0,
    created_at TEXT NOT NULL,
    exp TEXT,
    sig BLOB
);
CREATE INDEX IF NOT EXISTS idx_labels_uri ON labels(uri, val);

CREATE TABLE IF NOT EXISTS verifications (
    uri TEXT PRIMARY KEY,
    issuer_did TEXT NOT NULL REFERENCES users(did) ON DELETE CASCADE,
    subject_did TEXT NOT NULL REFERENCES users(did) ON DELETE CASCADE,
    handle_snapshot TEXT NOT NULL,
    display_name_snapshot TEXT NOT NULL,
    created_at TEXT NOT NULL,
    UNIQUE(issuer_did, subject_did)
);
CREATE INDEX IF NOT EXISTS idx_verifications_subject ON verifications(subject_did);

CREATE TABLE IF NOT EXISTS posts (
    uri TEXT PRIMARY KEY,
    rkey TEXT NOT NULL,
    cid TEXT NOT NULL,
    author_did TEXT NOT NULL,
    text TEXT NOT NULL,
    images_json TEXT NOT NULL DEFAULT '[]',
    facets_json TEXT,
    embed_json TEXT,
    reply_root_uri TEXT,
    reply_root_cid TEXT,
    reply_parent_uri TEXT,
    reply_parent_cid TEXT,
    source TEXT NOT NULL DEFAULT 'local',
    school_id INTEGER,
    source_key TEXT,
    external_id TEXT UNIQUE,
    topic_id INTEGER,
    external_like_count INTEGER NOT NULL DEFAULT 0,
    created_at TEXT NOT NULL,
    FOREIGN KEY (author_did) REFERENCES users(did) ON DELETE CASCADE
);
CREATE INDEX IF NOT EXISTS idx_posts_created_at ON posts(created_at DESC);
CREATE INDEX IF NOT EXISTS idx_posts_author_did ON posts(author_did, created_at DESC);
CREATE INDEX IF NOT EXISTS idx_posts_reply_parent ON posts(reply_parent_uri, created_at ASC);
CREATE INDEX IF NOT EXISTS idx_posts_reply_root ON posts(reply_root_uri, created_at ASC);
CREATE INDEX IF NOT EXISTS idx_posts_source ON posts(source, created_at DESC);

CREATE TABLE IF NOT EXISTS likes (
    uri TEXT PRIMARY KEY,
    rkey TEXT NOT NULL,
    user_did TEXT NOT NULL,
    post_uri TEXT NOT NULL,
    created_at TEXT NOT NULL,
    UNIQUE(user_did, post_uri),
    FOREIGN KEY (user_did) REFERENCES users(did) ON DELETE CASCADE,
    FOREIGN KEY (post_uri) REFERENCES posts(uri) ON DELETE CASCADE
);
CREATE INDEX IF NOT EXISTS idx_likes_post_uri ON likes(post_uri);
CREATE INDEX IF NOT EXISTS idx_likes_user_did ON likes(user_did, created_at DESC);

CREATE TABLE IF NOT EXISTS reposts (
    uri TEXT PRIMARY KEY,
    rkey TEXT NOT NULL,
    user_did TEXT NOT NULL,
    post_uri TEXT NOT NULL,
    created_at TEXT NOT NULL,
    UNIQUE(user_did, post_uri),
    FOREIGN KEY (user_did) REFERENCES users(did) ON DELETE CASCADE,
    FOREIGN KEY (post_uri) REFERENCES posts(uri) ON DELETE CASCADE
);
CREATE INDEX IF NOT EXISTS idx_reposts_post_uri ON reposts(post_uri);
CREATE INDEX IF NOT EXISTS idx_reposts_user_did ON reposts(user_did, created_at DESC);

CREATE TABLE IF NOT EXISTS follows (
    uri TEXT PRIMARY KEY,
    rkey TEXT NOT NULL,
    follower_did TEXT NOT NULL,
    followee_did TEXT NOT NULL,
    created_at TEXT NOT NULL,
    UNIQUE(follower_did, followee_did),
    FOREIGN KEY (follower_did) REFERENCES users(did) ON DELETE CASCADE,
    FOREIGN KEY (followee_did) REFERENCES users(did) ON DELETE CASCADE
);
CREATE INDEX IF NOT EXISTS idx_follows_follower ON follows(follower_did);
CREATE INDEX IF NOT EXISTS idx_follows_followee ON follows(followee_did);

CREATE TABLE IF NOT EXISTS blobs (
    cid TEXT PRIMARY KEY,
    mime_type TEXT NOT NULL,
    size INTEGER NOT NULL,
    file_path TEXT NOT NULL,
    uploader_did TEXT NOT NULL,
    created_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS user_preferences (
    user_did TEXT PRIMARY KEY,
    preferences_json TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    FOREIGN KEY (user_did) REFERENCES users(did) ON DELETE CASCADE
);

CREATE TABLE IF NOT EXISTS notifications (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    recipient_did TEXT NOT NULL,
    author_did TEXT NOT NULL,
    reason TEXT NOT NULL,
    reason_subject TEXT,
    record_uri TEXT NOT NULL,
    record_cid TEXT NOT NULL,
    record_json TEXT NOT NULL,
    is_read INTEGER NOT NULL DEFAULT 0,
    created_at TEXT NOT NULL,
    FOREIGN KEY (recipient_did) REFERENCES users(did) ON DELETE CASCADE
);
CREATE INDEX IF NOT EXISTS idx_notifications_recipient ON notifications(recipient_did, created_at DESC);

CREATE TABLE IF NOT EXISTS sync_state (
    source TEXT PRIMARY KEY,
    last_post_id TEXT,
    posts_synced INTEGER NOT NULL DEFAULT 0,
    last_synced_at TEXT,
    last_error TEXT
);

CREATE TABLE IF NOT EXISTS revoked_tokens (
    jti TEXT PRIMARY KEY,
    exp INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS sync_sources (
    source_key TEXT PRIMARY KEY,
    driver TEXT NOT NULL,
    school_id INTEGER NOT NULL,
    school_name TEXT NOT NULL,
    display_name TEXT NOT NULL,
    description TEXT NOT NULL DEFAULT '',
    feed_rkey TEXT NOT NULL UNIQUE,
    avatar_cid TEXT,
    enabled INTEGER NOT NULL DEFAULT 1,
    pinned INTEGER NOT NULL DEFAULT 0,
    updated_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS media_cache (
    url TEXT PRIMARY KEY,
    cid TEXT NOT NULL REFERENCES blobs(cid) ON DELETE CASCADE,
    mime_type TEXT NOT NULL,
    size INTEGER NOT NULL,
    width INTEGER,
    height INTEGER,
    downloaded_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS media_failures (
    url TEXT PRIMARY KEY,
    source_key TEXT,
    error TEXT NOT NULL,
    permanent INTEGER NOT NULL DEFAULT 0,
    attempts INTEGER NOT NULL DEFAULT 1,
    first_seen_at TEXT NOT NULL,
    last_tried_at TEXT NOT NULL,
    retry_after TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_media_failures_retry ON media_failures(retry_after);
CREATE INDEX IF NOT EXISTS idx_media_failures_source ON media_failures(source_key, retry_after);

CREATE TABLE IF NOT EXISTS sync_runs (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    source_key TEXT NOT NULL,
    started_at TEXT NOT NULL,
    finished_at TEXT NOT NULL,
    posts_fetched INTEGER NOT NULL DEFAULT 0,
    posts_upserted INTEGER NOT NULL DEFAULT 0,
    comments_upserted INTEGER NOT NULL DEFAULT 0,
    media_downloaded INTEGER NOT NULL DEFAULT 0,
    media_cached INTEGER NOT NULL DEFAULT 0,
    media_failed INTEGER NOT NULL DEFAULT 0,
    media_cooldown INTEGER NOT NULL DEFAULT 0,
    bytes_downloaded INTEGER NOT NULL DEFAULT 0,
    warnings_json TEXT,
    status TEXT NOT NULL,
    error TEXT
);
CREATE INDEX IF NOT EXISTS idx_sync_runs_source ON sync_runs(source_key, id DESC);
";

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredImage {
    /// Legacy source URL. Never serialized for new rows and never used for rendering.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    url: String,
    #[serde(default)]
    alt: String,
    #[serde(default)]
    cid: Option<String>,
    #[serde(default)]
    width: Option<u32>,
    #[serde(default)]
    height: Option<u32>,
}

#[derive(Debug, Default, Clone, Serialize)]
pub struct IngestStats {
    pub posts_upserted: usize,
    pub comments_upserted: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct SourceStatusRow {
    pub source_key: String,
    pub driver: String,
    pub school_id: u64,
    pub school_name: String,
    pub feed_rkey: String,
    pub enabled: bool,
    pub pinned: bool,
    pub last_post_id: Option<String>,
    pub posts_synced: i64,
    /// Active (within cooldown) media download failures attributed to this source.
    pub media_failures: i64,
    pub last_synced_at: Option<String>,
    pub last_error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SyncRunRow {
    pub id: i64,
    pub source_key: String,
    pub started_at: String,
    pub finished_at: String,
    pub posts_fetched: i64,
    pub posts_upserted: i64,
    pub comments_upserted: i64,
    pub media_downloaded: i64,
    pub media_cached: i64,
    pub media_failed: i64,
    pub media_cooldown: i64,
    pub bytes_downloaded: i64,
    pub warnings: Vec<String>,
    pub status: String,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct MediaFailureRow {
    pub url: String,
    pub source_key: Option<String>,
    pub error: String,
    pub permanent: bool,
    pub attempts: i64,
    pub first_seen_at: String,
    pub last_tried_at: String,
    pub retry_after: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct MediaFailureCount {
    pub source_key: Option<String>,
    pub count: i64,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct MediaFailureSummary {
    pub total: i64,
    pub active: i64,
    pub by_source: Vec<MediaFailureCount>,
}

#[derive(Debug, Default, Clone, Serialize)]
pub struct MediaSummary {
    pub total_blobs: i64,
    pub cached_urls: i64,
    pub total_bytes: i64,
}

#[derive(Debug, Default, Clone, Serialize)]
pub struct BlobVerifyReport {
    pub total_checked: usize,
    pub valid: usize,
    pub missing_files: Vec<String>,
    pub hash_mismatches: Vec<String>,
}

#[derive(Debug, Default, Clone, Serialize)]
pub struct PruneReport {
    pub candidate_roots: usize,
    pub deleted_posts: usize,
    pub dry_run: bool,
}

#[derive(Debug, Default, Clone, Serialize)]
pub struct BackfillReport {
    pub dry_run: bool,
    pub urls_found: usize,
    pub urls_cached: usize,
    pub urls_downloaded: usize,
    pub urls_failed: usize,
    /// URLs skipped because they are inside an active media-failure cooldown.
    pub urls_cooldown: usize,
    pub posts_scanned: usize,
    pub posts_updated: usize,
    pub images_kept: usize,
    pub images_dropped: usize,
    pub users_scanned: usize,
    pub users_updated: usize,
    pub avatars_dropped: usize,
    pub banners_dropped: usize,
    pub external_identities_updated: usize,
    pub external_avatars_dropped: usize,
    pub failures: Vec<String>,
}

#[derive(Debug, Default, Clone, Serialize)]
pub struct MediaAuditReport {
    pub total_refs: usize,
    pub local_refs: usize,
    pub external_refs: Vec<String>,
    pub missing_blob_refs: Vec<String>,
}

#[derive(Clone)]
pub struct SqliteStore {
    conn: Arc<Mutex<Connection>>,
    storage: StorageConfig,
}

impl SqliteStore {
    pub fn open(storage: StorageConfig) -> Result<Self> {
        if let Some(parent) = storage.db_path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("failed to create db dir {}", parent.display()))?;
        }
        let conn = Connection::open(&storage.db_path)
            .with_context(|| format!("failed to open SQLite DB {}", storage.db_path.display()))?;
        Self::init_conn(conn, storage)
    }

    #[cfg(test)]
    pub fn open_in_memory(storage: StorageConfig) -> Result<Self> {
        let conn = Connection::open_in_memory()?;
        Self::init_conn(conn, storage)
    }

    fn init_conn(conn: Connection, storage: StorageConfig) -> Result<Self> {
        conn.busy_timeout(std::time::Duration::from_secs(10))?;
        conn.execute_batch(SHARED_SCHEMA_SQL)?;
        ensure_migrations(&conn)?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
            storage,
        })
    }

    #[must_use]
    pub fn storage(&self) -> &StorageConfig {
        &self.storage
    }

    fn with_conn<F, R>(&self, f: F) -> Result<R>
    where
        F: FnOnce(&mut Connection) -> Result<R>,
    {
        let mut guard = self
            .conn
            .lock()
            .map_err(|_| anyhow::anyhow!("sqlite mutex poisoned"))?;
        f(&mut guard)
    }

    /// Ensure any in-flight SQLite transaction finishes and run a passive WAL checkpoint.
    pub fn flush_checkpoint(&self) -> Result<()> {
        self.with_conn(|conn| {
            let _ = conn.execute_batch("PRAGMA wal_checkpoint(PASSIVE);");
            Ok(())
        })
    }

    /// Synchronize configured source metadata into `sync_sources` so `open-campus-server`
    /// can dynamically expose optional `ATProto` feeds without restarting.
    pub fn register_sources(
        &self,
        cfg: &AppConfig,
        logo_cids: &HashMap<String, String>,
    ) -> Result<()> {
        let now = Utc::now().to_rfc3339();
        self.with_conn(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let mut active_keys = HashSet::new();
            for (key, src) in &cfg.sources {
                active_keys.insert(key.clone());
                let avatar_cid = logo_cids.get(key).map(String::as_str);
                tx.execute(
                    "INSERT INTO sync_sources (
                        source_key, driver, school_id, school_name, display_name,
                        description, feed_rkey, avatar_cid, enabled, pinned, updated_at
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
                     ON CONFLICT(source_key) DO UPDATE SET
                        driver = excluded.driver,
                        school_id = excluded.school_id,
                        school_name = excluded.school_name,
                        display_name = excluded.display_name,
                        description = excluded.description,
                        feed_rkey = excluded.feed_rkey,
                        avatar_cid = COALESCE(excluded.avatar_cid, sync_sources.avatar_cid),
                        enabled = excluded.enabled,
                        pinned = excluded.pinned,
                        updated_at = excluded.updated_at",
                    params![
                        key,
                        src.driver.as_str(),
                        src.school_id as i64,
                        src.school_name,
                        src.display_name,
                        src.description,
                        src.feed_rkey,
                        avatar_cid,
                        i64::from(src.enabled),
                        i64::from(src.pinned),
                        now,
                    ],
                )?;
            }

            // Disable any previously registered source no longer in config.
            let existing: Vec<String> = {
                let mut stmt = tx.prepare("SELECT source_key FROM sync_sources")?;
                stmt.query_map([], |r| r.get::<_, String>(0))?
                    .filter_map(std::result::Result::ok)
                    .collect()
            };
            for old in existing {
                if !active_keys.contains(&old) {
                    tx.execute(
                        "UPDATE sync_sources SET enabled = 0, updated_at = ?1 WHERE source_key = ?2",
                        params![now, old],
                    )?;
                }
            }
            tx.commit()?;
            Ok(())
        })
    }

    pub fn lookup_media_cache(&self, urls: &[String]) -> Result<HashMap<String, LocalizedMedia>> {
        if urls.is_empty() {
            return Ok(HashMap::new());
        }
        self.with_conn(|conn| {
            let mut out = HashMap::new();
            let mut stmt = conn.prepare(
                "SELECT m.url, m.cid, m.mime_type, m.size, m.width, m.height, b.file_path
                 FROM media_cache m
                 JOIN blobs b ON b.cid = m.cid
                 WHERE m.url = ?1",
            )?;
            for url in urls {
                let trimmed = url.trim();
                if trimmed.is_empty() || out.contains_key(trimmed) {
                    continue;
                }
                if let Some(item) = stmt
                    .query_row(params![trimmed], |r| {
                        let stored_path: String = r.get(6)?;
                        let cid: String = r.get(1)?;
                        let path =
                            resolve_existing_blob_path(&stored_path, &self.storage.blob_dir, &cid);
                        Ok(LocalizedMedia {
                            url: r.get(0)?,
                            cid,
                            mime_type: r.get(2)?,
                            size: r.get::<_, i64>(3)? as usize,
                            width: r.get::<_, Option<i64>>(4)?.map(|v| v as u32),
                            height: r.get::<_, Option<i64>>(5)?.map(|v| v as u32),
                            file_path: path,
                            from_cache: true,
                        })
                    })
                    .optional()?
                {
                    out.insert(trimmed.to_owned(), item);
                }
            }
            Ok(out)
        })
    }

    /// Return the negative-cache entries for `urls` that are still inside their cooldown window.
    pub fn active_media_failures(
        &self,
        urls: &[String],
    ) -> Result<HashMap<String, MediaFailureRow>> {
        if urls.is_empty() {
            return Ok(HashMap::new());
        }
        let now = Utc::now().to_rfc3339();
        self.with_conn(|conn| {
            let mut out = HashMap::new();
            let mut stmt = conn.prepare(
                "SELECT url, source_key, error, permanent, attempts,
                        first_seen_at, last_tried_at, retry_after
                 FROM media_failures
                 WHERE url = ?1 AND retry_after > ?2",
            )?;
            for url in urls {
                let trimmed = url.trim();
                if trimmed.is_empty() || out.contains_key(trimmed) {
                    continue;
                }
                if let Some(row) = stmt
                    .query_row(params![trimmed, now], |r| {
                        Ok(MediaFailureRow {
                            url: r.get(0)?,
                            source_key: r.get(1)?,
                            error: r.get(2)?,
                            permanent: r.get::<_, i64>(3)? != 0,
                            attempts: r.get(4)?,
                            first_seen_at: r.get(5)?,
                            last_tried_at: r.get(6)?,
                            retry_after: r.get(7)?,
                        })
                    })
                    .optional()?
                {
                    out.insert(trimmed.to_owned(), row);
                }
            }
            Ok(out)
        })
    }

    /// Record failed media downloads in the negative cache, extending cooldowns and attempts.
    pub fn record_media_failures(
        &self,
        source_key: Option<&str>,
        failures: &[MediaFailure],
    ) -> Result<()> {
        if failures.is_empty() {
            return Ok(());
        }
        let now = Utc::now();
        let now_str = now.to_rfc3339();
        self.with_conn(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            for failure in failures {
                let url = failure.url.trim();
                if url.is_empty() {
                    continue;
                }
                let retry_after =
                    (now + Duration::seconds(failure.cooldown_secs.max(0))).to_rfc3339();
                tx.execute(
                    "INSERT INTO media_failures (
                        url, source_key, error, permanent, attempts,
                        first_seen_at, last_tried_at, retry_after
                     ) VALUES (?1, ?2, ?3, ?4, 1, ?5, ?5, ?6)
                     ON CONFLICT(url) DO UPDATE SET
                        source_key = COALESCE(excluded.source_key, media_failures.source_key),
                        error = excluded.error,
                        permanent = excluded.permanent,
                        attempts = media_failures.attempts + 1,
                        last_tried_at = excluded.last_tried_at,
                        retry_after = excluded.retry_after",
                    params![
                        url,
                        source_key,
                        failure.error,
                        i64::from(failure.permanent),
                        now_str,
                        retry_after,
                    ],
                )?;
            }
            tx.commit()?;
            Ok(())
        })
    }

    pub fn media_failure_summary(&self) -> Result<MediaFailureSummary> {
        let now = Utc::now().to_rfc3339();
        self.with_conn(|conn| {
            let total = conn.query_row("SELECT COUNT(*) FROM media_failures", [], |r| r.get(0))?;
            let active = conn.query_row(
                "SELECT COUNT(*) FROM media_failures WHERE retry_after > ?1",
                params![now],
                |r| r.get(0),
            )?;
            let mut stmt = conn.prepare(
                "SELECT source_key, COUNT(*)
                 FROM media_failures
                 WHERE retry_after > ?1
                 GROUP BY source_key
                 ORDER BY COUNT(*) DESC, source_key",
            )?;
            let by_source = stmt
                .query_map(params![now], |r| {
                    Ok(MediaFailureCount {
                        source_key: r.get(0)?,
                        count: r.get(1)?,
                    })
                })?
                .filter_map(std::result::Result::ok)
                .collect();
            Ok(MediaFailureSummary {
                total,
                active,
                by_source,
            })
        })
    }

    /// List negative-cache entries, optionally including expired ones and filtering by source.
    pub fn list_media_failures(
        &self,
        include_expired: bool,
        source_key: Option<&str>,
        limit: usize,
    ) -> Result<Vec<MediaFailureRow>> {
        let now = Utc::now().to_rfc3339();
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT url, source_key, error, permanent, attempts,
                        first_seen_at, last_tried_at, retry_after
                 FROM media_failures
                 WHERE (?1 = 1 OR retry_after > ?2)
                   AND (?3 IS NULL OR source_key = ?3)
                 ORDER BY retry_after DESC, url
                 LIMIT ?4",
            )?;
            let rows = stmt
                .query_map(
                    params![
                        i64::from(include_expired),
                        now,
                        source_key,
                        limit.max(1) as i64,
                    ],
                    |r| {
                        Ok(MediaFailureRow {
                            url: r.get(0)?,
                            source_key: r.get(1)?,
                            error: r.get(2)?,
                            permanent: r.get::<_, i64>(3)? != 0,
                            attempts: r.get(4)?,
                            first_seen_at: r.get(5)?,
                            last_tried_at: r.get(6)?,
                            retry_after: r.get(7)?,
                        })
                    },
                )?
                .filter_map(std::result::Result::ok)
                .collect();
            Ok(rows)
        })
    }

    /// Clear negative-cache entries (all sources, or a single source). Returns rows removed.
    pub fn clear_media_failures(&self, source_key: Option<&str>) -> Result<usize> {
        self.with_conn(|conn| {
            let removed = conn.execute(
                "DELETE FROM media_failures WHERE (?1 IS NULL OR source_key = ?1)",
                params![source_key],
            )?;
            Ok(removed)
        })
    }

    pub fn persist_localized_media(&self, items: &HashMap<String, LocalizedMedia>) -> Result<()> {
        if items.is_empty() {
            return Ok(());
        }
        let new_items: Vec<&LocalizedMedia> = items.values().filter(|m| !m.from_cache).collect();
        let now = Utc::now().to_rfc3339();
        let uploader = format!("did:web:{}", self.storage.domain);
        self.with_conn(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            // Any URL that resolves to a local blob leaves the negative cache, even if the
            // blob itself was a cache hit.
            for m in items.values() {
                tx.execute(
                    "DELETE FROM media_failures WHERE url = ?1",
                    params![m.url.trim()],
                )?;
            }
            for m in new_items {
                let path_str = m.file_path.to_string_lossy().to_string();
                tx.execute(
                    "INSERT OR IGNORE INTO blobs (cid, mime_type, size, file_path, uploader_did, created_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    params![m.cid, m.mime_type, m.size as i64, path_str, uploader, now],
                )?;
                tx.execute(
                    "INSERT INTO media_cache (url, cid, mime_type, size, width, height, downloaded_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                     ON CONFLICT(url) DO UPDATE SET
                        cid = excluded.cid,
                        mime_type = excluded.mime_type,
                        size = excluded.size,
                        width = COALESCE(excluded.width, media_cache.width),
                        height = COALESCE(excluded.height, media_cache.height),
                        downloaded_at = excluded.downloaded_at",
                    params![
                        m.url,
                        m.cid,
                        m.mime_type,
                        m.size as i64,
                        m.width.map(i64::from),
                        m.height.map(i64::from),
                        now,
                    ],
                )?;
            }
            tx.commit()?;
            Ok(())
        })
    }

    pub fn get_last_post_id(&self, source_key: &str) -> Result<Option<String>> {
        self.with_conn(|conn| {
            Ok(conn
                .query_row(
                    "SELECT last_post_id FROM sync_state WHERE source = ?1",
                    params![source_key],
                    |r| r.get::<_, Option<String>>(0),
                )
                .optional()?
                .flatten())
        })
    }

    #[allow(clippy::too_many_lines)]
    pub fn ingest_posts(
        &self,
        source_key: &str,
        source_cfg: &SourceConfig,
        posts: &[UnifiedPost],
        media_map: &HashMap<String, LocalizedMedia>,
    ) -> Result<IngestStats> {
        let platform = source_cfg.driver.as_str();
        let school_id = source_cfg.school_id as i64;
        let storage = self.storage.clone();

        self.with_conn(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let mut stats = IngestStats::default();

            for post in posts {
                let ext_id = format!("{platform}:post:{}", post.id);
                if is_external_item_suppressed(&tx, &ext_id) {
                    continue;
                }
                let created_at = post.created_at.to_rfc3339();
                let resolved_avatar =
                    resolve_avatar_url(post.author_avatar.as_deref(), media_map);

                let (author_did, author_is_claimed) = match resolve_external_actor(
                    &tx,
                    &storage,
                    platform,
                    post.author_id,
                    post.is_anonymous,
                    &post.id,
                    &post.author,
                    resolved_avatar.as_deref(),
                    &created_at,
                ) {
                    ActorOutcome::Skip => continue,
                    ActorOutcome::Actor {
                        did,
                        is_claimed_owner,
                    } => (did, is_claimed_owner),
                };

                let rkey = format!("{platform}{}", post.id);
                let candidate_post_uri = format!("at://{author_did}/app.bsky.feed.post/{rkey}");
                let text = format_post_text(post);
                let candidate_post_cid =
                    cid_from_bytes(format!("{candidate_post_uri}:{text}").as_bytes());
                let images = build_stored_images(&post.images, media_map);
                let images_json = serde_json::to_string(&images).unwrap_or_else(|_| "[]".into());

                let (post_uri, post_cid) = match tx.query_row(
                    "INSERT INTO posts (
                        uri, rkey, cid, author_did, text, images_json,
                        source, school_id, source_key, external_id, topic_id, external_like_count, created_at
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
                     ON CONFLICT(external_id) DO UPDATE SET
                        text = excluded.text,
                        images_json = excluded.images_json,
                        school_id = COALESCE(excluded.school_id, posts.school_id),
                        source_key = COALESCE(excluded.source_key, posts.source_key),
                        external_like_count = excluded.external_like_count
                     RETURNING uri, cid",
                    params![
                        candidate_post_uri,
                        rkey,
                        candidate_post_cid,
                        author_did,
                        text,
                        images_json,
                        platform,
                        school_id,
                        source_key,
                        ext_id,
                        post.topic_id.map(|v| v as i64),
                        post.like_count as i64,
                        created_at,
                    ],
                    |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
                ) {
                    Ok(canonical) => {
                        stats.posts_upserted += 1;
                        if author_is_claimed
                            && let Some(lbl) = synced_post_label(platform)
                        {
                            emit_label(&tx, &storage, &canonical.0, Some(&canonical.1), lbl);
                        }
                        canonical
                    }
                    Err(e) => {
                        tracing::warn!("Failed to upsert {source_key} post {}: {e}", post.id);
                        continue;
                    }
                };

                let mut comment_refs: HashMap<String, (String, String)> = HashMap::new();
                for comment in &post.comments {
                    if is_challenge_comment(&comment.content) {
                        record_challenge_verification(&tx, platform, comment)?;
                        continue;
                    }
                    let c_ext_id = format!("{platform}:comment:{}", comment.id);
                    if is_external_item_suppressed(&tx, &c_ext_id) {
                        continue;
                    }
                    let c_created_at = comment.created_at.to_rfc3339();
                    let c_avatar =
                        resolve_avatar_url(comment.author_avatar.as_deref(), media_map);
                    let (c_author_did, c_author_is_claimed) = match resolve_external_actor(
                        &tx,
                        &storage,
                        platform,
                        comment.author_id,
                        comment.is_anonymous,
                        &post.id,
                        &comment.author,
                        c_avatar.as_deref(),
                        &c_created_at,
                    ) {
                        ActorOutcome::Skip => continue,
                        ActorOutcome::Actor {
                            did,
                            is_claimed_owner,
                        } => (did, is_claimed_owner),
                    };

                    let c_rkey = format!("{platform}c{}", comment.id);
                    let c_uri = format!("at://{c_author_did}/app.bsky.feed.post/{c_rkey}");
                    let c_text = if let Some(reply_to) = &comment.reply_to {
                        if comment.content.trim().is_empty() {
                            format!("回复 @{reply_to}")
                        } else {
                            format!("回复 @{reply_to}: {}", comment.content)
                        }
                    } else {
                        comment.content.clone()
                    };
                    let c_cid = cid_from_bytes(format!("{c_uri}:{c_text}").as_bytes());
                    let c_images = build_stored_images(&comment.images, media_map);
                    let c_images_json =
                        serde_json::to_string(&c_images).unwrap_or_else(|_| "[]".into());

                    let (parent_uri, parent_cid) = if let Some(parent_id) = &comment.parent_id {
                        if let Some(found) = comment_refs.get(parent_id) {
                            found.clone()
                        } else {
                            let parent_ext_id = format!("{platform}:comment:{parent_id}");
                            tx.query_row(
                                "SELECT uri, cid FROM posts WHERE external_id = ?1",
                                params![parent_ext_id],
                                |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
                            )
                            .optional()?
                            .unwrap_or_else(|| (post_uri.clone(), post_cid.clone()))
                        }
                    } else {
                        (post_uri.clone(), post_cid.clone())
                    };

                    if let Ok(canonical_c) = tx.query_row(
                        "INSERT INTO posts (
                            uri, rkey, cid, author_did, text, images_json,
                            reply_root_uri, reply_root_cid, reply_parent_uri, reply_parent_cid,
                            source, school_id, source_key, external_id, external_like_count, created_at
                         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)
                         ON CONFLICT(external_id) DO UPDATE SET
                            text = excluded.text,
                            images_json = excluded.images_json,
                            school_id = COALESCE(excluded.school_id, posts.school_id),
                            source_key = COALESCE(excluded.source_key, posts.source_key),
                            reply_parent_uri = excluded.reply_parent_uri,
                            reply_parent_cid = excluded.reply_parent_cid,
                            external_like_count = excluded.external_like_count
                         RETURNING uri, cid",
                        params![
                            c_uri,
                            c_rkey,
                            c_cid,
                            c_author_did,
                            c_text,
                            c_images_json,
                            post_uri,
                            post_cid,
                            parent_uri,
                            parent_cid,
                            platform,
                            school_id,
                            source_key,
                            c_ext_id,
                            comment.like_count as i64,
                            c_created_at,
                        ],
                        |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
                    ) {
                        stats.comments_upserted += 1;
                        if c_author_is_claimed
                            && let Some(lbl) = synced_post_label(platform)
                        {
                            emit_label(&tx, &storage, &canonical_c.0, Some(&canonical_c.1), lbl);
                        }
                        comment_refs.insert(comment.id.clone(), canonical_c);
                    }
                }
            }

            tx.commit()?;
            Ok(stats)
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub fn record_sync_success(
        &self,
        source_key: &str,
        source_cfg: &SourceConfig,
        newest_id: Option<&str>,
        started_at: &str,
        posts_fetched: usize,
        ingest: &IngestStats,
        media_downloaded: usize,
        media_cached: usize,
        media_failed: usize,
        media_cooldown: usize,
        warnings: &[String],
        bytes_downloaded: u64,
    ) -> Result<()> {
        let finished_at = Utc::now().to_rfc3339();
        let platform = source_cfg.driver.as_str();
        let school_id = source_cfg.school_id as i64;
        let mirror_legacy =
            source_cfg.pinned && matches!(source_cfg.feed_rkey.as_str(), "campus-wall" | "xym");

        self.with_conn(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let total_posts: i64 = tx.query_row(
                "SELECT COUNT(*) FROM posts
                 WHERE reply_parent_uri IS NULL
                   AND (source_key = ?1 OR (source_key IS NULL AND source = ?2 AND school_id = ?3))",
                params![source_key, platform, school_id],
                |r| r.get(0),
            )?;

            upsert_sync_state_ok(&tx, source_key, newest_id, total_posts, &finished_at)?;
            if mirror_legacy {
                upsert_sync_state_ok(&tx, platform, newest_id, total_posts, &finished_at)?;
            }

            let warnings_json = serde_json::to_string(warnings).ok();
            tx.execute(
                "INSERT INTO sync_runs (
                    source_key, started_at, finished_at, posts_fetched, posts_upserted,
                    comments_upserted, media_downloaded, media_cached, media_failed,
                    media_cooldown, bytes_downloaded, warnings_json, status, error
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, 'ok', NULL)",
                params![
                    source_key,
                    started_at,
                    finished_at,
                    posts_fetched as i64,
                    ingest.posts_upserted as i64,
                    ingest.comments_upserted as i64,
                    media_downloaded as i64,
                    media_cached as i64,
                    media_failed as i64,
                    media_cooldown as i64,
                    bytes_downloaded as i64,
                    warnings_json,
                ],
            )?;

            tx.commit()?;
            Ok(())
        })
    }

    pub fn record_sync_error(
        &self,
        source_key: &str,
        source_cfg: &SourceConfig,
        started_at: &str,
        err_msg: &str,
    ) -> Result<()> {
        let finished_at = Utc::now().to_rfc3339();
        let platform = source_cfg.driver.as_str();
        let mirror_legacy =
            source_cfg.pinned && matches!(source_cfg.feed_rkey.as_str(), "campus-wall" | "xym");

        self.with_conn(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            upsert_sync_state_err(&tx, source_key, &finished_at, err_msg)?;
            if mirror_legacy {
                upsert_sync_state_err(&tx, platform, &finished_at, err_msg)?;
            }
            tx.execute(
                "INSERT INTO sync_runs (
                    source_key, started_at, finished_at, status, error
                 ) VALUES (?1, ?2, ?3, 'error', ?4)",
                params![source_key, started_at, finished_at, err_msg],
            )?;
            tx.commit()?;
            Ok(())
        })
    }

    pub fn list_status(&self, cfg: &AppConfig) -> Result<Vec<SourceStatusRow>> {
        type StateTuple = (Option<String>, i64, Option<String>, Option<String>);
        self.with_conn(|conn| {
            let now = Utc::now().to_rfc3339();
            let mut failure_counts: HashMap<String, i64> = HashMap::new();
            {
                let mut stmt = conn.prepare(
                    "SELECT source_key, COUNT(*)
                     FROM media_failures
                     WHERE retry_after > ?1 AND source_key IS NOT NULL
                     GROUP BY source_key",
                )?;
                for row in stmt
                    .query_map(params![now], |r| {
                        Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
                    })?
                    .flatten()
                {
                    failure_counts.insert(row.0, row.1);
                }
            }
            let mut rows = Vec::with_capacity(cfg.sources.len());
            for (key, src) in &cfg.sources {
                let state: Option<StateTuple> = conn
                    .query_row(
                        "SELECT last_post_id, posts_synced, last_synced_at, last_error
                         FROM sync_state WHERE source = ?1",
                        params![key],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                    )
                    .optional()?;
                let (last_post_id, posts_synced, last_synced_at, last_error) = state
                    .unwrap_or_else(|| {
                        let count: i64 = conn
                            .query_row(
                                "SELECT COUNT(*) FROM posts
                                 WHERE reply_parent_uri IS NULL
                                   AND (source_key = ?1 OR (source = ?2 AND school_id = ?3))",
                                params![key, src.driver.as_str(), src.school_id as i64],
                                |r| r.get(0),
                            )
                            .unwrap_or(0);
                        (None, count, None, None)
                    });
                rows.push(SourceStatusRow {
                    source_key: key.clone(),
                    driver: src.driver.as_str().to_owned(),
                    school_id: src.school_id,
                    school_name: src.school_name.clone(),
                    feed_rkey: src.feed_rkey.clone(),
                    enabled: src.enabled,
                    pinned: src.pinned,
                    last_post_id,
                    posts_synced,
                    media_failures: failure_counts.get(key).copied().unwrap_or(0),
                    last_synced_at,
                    last_error,
                });
            }
            Ok(rows)
        })
    }

    pub fn media_summary(&self) -> Result<MediaSummary> {
        self.with_conn(|conn| {
            let (total_blobs, total_bytes): (i64, i64) = conn.query_row(
                "SELECT COUNT(*), COALESCE(SUM(size), 0) FROM blobs",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            let cached_urls: i64 =
                conn.query_row("SELECT COUNT(*) FROM media_cache", [], |r| r.get(0))?;
            Ok(MediaSummary {
                total_blobs,
                cached_urls,
                total_bytes,
            })
        })
    }

    pub fn recent_runs(&self, limit: usize) -> Result<Vec<SyncRunRow>> {
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, source_key, started_at, finished_at, posts_fetched, posts_upserted,
                        comments_upserted, media_downloaded, media_cached, media_failed,
                        media_cooldown, bytes_downloaded, warnings_json, status, error
                 FROM sync_runs
                 ORDER BY id DESC
                 LIMIT ?1",
            )?;
            let rows = stmt
                .query_map(params![limit.max(1) as i64], |r| {
                    let warnings_json: Option<String> = r.get(12)?;
                    let warnings = warnings_json
                        .and_then(|s| serde_json::from_str::<Vec<String>>(&s).ok())
                        .unwrap_or_default();
                    Ok(SyncRunRow {
                        id: r.get(0)?,
                        source_key: r.get(1)?,
                        started_at: r.get(2)?,
                        finished_at: r.get(3)?,
                        posts_fetched: r.get(4)?,
                        posts_upserted: r.get(5)?,
                        comments_upserted: r.get(6)?,
                        media_downloaded: r.get(7)?,
                        media_cached: r.get(8)?,
                        media_failed: r.get(9)?,
                        media_cooldown: r.get(10)?,
                        bytes_downloaded: r.get(11)?,
                        warnings,
                        status: r.get(13)?,
                        error: r.get(14)?,
                    })
                })?
                .filter_map(std::result::Result::ok)
                .collect();
            Ok(rows)
        })
    }

    pub fn verify_blobs(&self) -> Result<BlobVerifyReport> {
        let rows: Vec<(String, String)> = self.with_conn(|conn| {
            let mut stmt = conn.prepare("SELECT cid, file_path FROM blobs")?;
            let list = stmt
                .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
                .filter_map(std::result::Result::ok)
                .collect();
            Ok(list)
        })?;

        let mut report = BlobVerifyReport {
            total_checked: rows.len(),
            ..BlobVerifyReport::default()
        };
        for (cid, stored_path) in rows {
            let path = resolve_existing_blob_path(&stored_path, &self.storage.blob_dir, &cid);
            if !path.exists() {
                report.missing_files.push(cid);
                continue;
            }
            match std::fs::read(&path) {
                Ok(bytes) => {
                    if cid_from_bytes(&bytes) == cid {
                        report.valid += 1;
                    } else {
                        report.hash_mismatches.push(cid);
                    }
                }
                Err(_) => report.missing_files.push(cid),
            }
        }
        Ok(report)
    }

    /// Delete old unpinned external posts without local engagement (likes/reposts/local replies).
    pub fn prune_old_posts(
        &self,
        older_than_days: i64,
        include_pinned: bool,
        dry_run: bool,
    ) -> Result<PruneReport> {
        let cutoff = (Utc::now() - Duration::days(older_than_days.max(1))).to_rfc3339();
        self.with_conn(|conn| {
            let sql = if include_pinned {
                "SELECT p.uri FROM posts p
                 WHERE p.source != 'local'
                   AND p.reply_parent_uri IS NULL
                   AND p.created_at < ?1
                   AND NOT EXISTS (SELECT 1 FROM likes l WHERE l.post_uri = p.uri)
                   AND NOT EXISTS (SELECT 1 FROM reposts r WHERE r.post_uri = p.uri)
                   AND NOT EXISTS (SELECT 1 FROM posts c WHERE c.reply_root_uri = p.uri AND c.source = 'local')"
            } else {
                "SELECT p.uri FROM posts p
                 LEFT JOIN sync_sources s ON s.source_key = p.source_key
                 WHERE p.source != 'local'
                   AND p.reply_parent_uri IS NULL
                   AND COALESCE(s.pinned, 0) = 0
                   AND p.created_at < ?1
                   AND NOT EXISTS (SELECT 1 FROM likes l WHERE l.post_uri = p.uri)
                   AND NOT EXISTS (SELECT 1 FROM reposts r WHERE r.post_uri = p.uri)
                   AND NOT EXISTS (SELECT 1 FROM posts c WHERE c.reply_root_uri = p.uri AND c.source = 'local')"
            };
            let candidates: Vec<String> = {
                let mut stmt = conn.prepare(sql)?;
                stmt.query_map(params![cutoff], |r| r.get::<_, String>(0))?
                    .filter_map(std::result::Result::ok)
                    .collect()
            };
            if dry_run || candidates.is_empty() {
                return Ok(PruneReport {
                    candidate_roots: candidates.len(),
                    deleted_posts: 0,
                    dry_run,
                });
            }
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let mut deleted = 0usize;
            for uri in &candidates {
                deleted += tx.execute(
                    "DELETE FROM posts WHERE reply_root_uri = ?1",
                    params![uri],
                )?;
                deleted += tx.execute("DELETE FROM posts WHERE uri = ?1", params![uri])?;
            }
            tx.commit()?;
            Ok(PruneReport {
                candidate_roots: candidates.len(),
                deleted_posts: deleted,
                dry_run,
            })
        })
    }

    /// Collect every legacy external media URL that still needs localization.
    /// Already-local CID references are ignored.
    pub fn legacy_media_urls(&self) -> Result<Vec<String>> {
        self.with_conn(|conn| {
            let mut urls = BTreeSet::new();

            let mut post_stmt = conn.prepare(
                "SELECT uri, images_json FROM posts WHERE images_json NOT IN ('[]', '')",
            )?;
            let posts = post_stmt
                .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
                .filter_map(std::result::Result::ok);
            for (uri, images_json) in posts {
                let images: Vec<StoredImage> = serde_json::from_str(&images_json).unwrap_or_default();
                for image in images {
                    if image
                        .cid
                        .as_deref()
                        .is_some_and(|cid| blob_exists(conn, cid))
                    {
                        continue;
                    }
                    if let Some(url) = external_media_url(&image.url, &self.storage) {
                        urls.insert(url);
                    } else if image.cid.is_none() {
                        tracing::warn!("Post {uri} has a media entry with no external URL and no local CID");
                    }
                }
            }

            let mut user_stmt =
                conn.prepare("SELECT did, avatar_url, banner_url FROM users")?;
            let users = user_stmt
                .query_map([], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, Option<String>>(1)?,
                        r.get::<_, Option<String>>(2)?,
                    ))
                })?
                .filter_map(std::result::Result::ok);
            for (did, avatar, banner) in users {
                for (kind, raw) in [("avatar", avatar), ("banner", banner)] {
                    let Some(raw) = raw else { continue };
                    if local_blob_cid(&raw, &self.storage)
                        .is_some_and(|cid| blob_exists(conn, &cid))
                    {
                        continue;
                    }
                    if let Some(url) = external_media_url(&raw, &self.storage) {
                        urls.insert(url);
                    } else {
                        tracing::warn!("User {did} has a non-local {kind} reference that cannot be backfilled");
                    }
                }
            }

            let mut ext_stmt = conn.prepare(
                "SELECT platform, external_uid, last_ext_avatar FROM external_identities",
            )?;
            let ext_rows = ext_stmt
                .query_map([], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, Option<String>>(2)?,
                    ))
                })?
                .filter_map(std::result::Result::ok);
            for (platform, uid, avatar) in ext_rows {
                let Some(raw) = avatar else { continue };
                if local_blob_cid(&raw, &self.storage).is_some_and(|cid| blob_exists(conn, &cid)) {
                    continue;
                }
                if let Some(url) = external_media_url(&raw, &self.storage) {
                    urls.insert(url);
                } else {
                    tracing::warn!(
                        "External identity {platform}:{uid} has a non-local avatar that cannot be backfilled"
                    );
                }
            }

            Ok(urls.into_iter().collect())
        })
    }

    /// Rewrite all stored media references to local blob URLs/CIDs. Anything that
    /// cannot be resolved from `media_map` or an existing local blob is dropped.
    #[allow(clippy::too_many_lines)]
    pub fn apply_media_backfill(
        &self,
        media_map: &HashMap<String, LocalizedMedia>,
    ) -> Result<BackfillReport> {
        let storage = self.storage.clone();
        self.with_conn(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let mut report = BackfillReport::default();

            {
                let mut stmt = tx.prepare(
                    "SELECT uri, images_json FROM posts WHERE images_json NOT IN ('[]', '')",
                )?;
                let rows = stmt
                    .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
                    .filter_map(std::result::Result::ok)
                    .collect::<Vec<_>>();
                drop(stmt);

                for (uri, images_json) in rows {
                    report.posts_scanned += 1;
                    let images: Vec<StoredImage> =
                        serde_json::from_str(&images_json).unwrap_or_default();
                    let mut kept = Vec::with_capacity(images.len());
                    for image in images {
                        let localized = resolve_post_image(&tx, &image, media_map, &storage);
                        match localized {
                            Some(image) => kept.push(image),
                            None => report.images_dropped += 1,
                        }
                    }
                    report.images_kept += kept.len();
                    let next_json =
                        serde_json::to_string(&kept).unwrap_or_else(|_| "[]".to_owned());
                    if next_json != images_json {
                        tx.execute(
                            "UPDATE posts SET images_json = ?1 WHERE uri = ?2",
                            params![next_json, uri],
                        )?;
                        report.posts_updated += 1;
                    }
                }
            }

            {
                let mut stmt = tx.prepare("SELECT did, avatar_url, banner_url FROM users")?;
                let rows = stmt
                    .query_map([], |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, Option<String>>(1)?,
                            r.get::<_, Option<String>>(2)?,
                        ))
                    })?
                    .filter_map(std::result::Result::ok)
                    .collect::<Vec<_>>();
                drop(stmt);

                for (did, avatar, banner) in rows {
                    report.users_scanned += 1;
                    let next_avatar =
                        resolve_profile_media(&tx, avatar.as_deref(), media_map, &storage);
                    let next_banner =
                        resolve_profile_media(&tx, banner.as_deref(), media_map, &storage);
                    if avatar.is_some() && next_avatar.is_none() {
                        report.avatars_dropped += 1;
                    }
                    if banner.is_some() && next_banner.is_none() {
                        report.banners_dropped += 1;
                    }
                    if avatar != next_avatar || banner != next_banner {
                        tx.execute(
                            "UPDATE users SET avatar_url = ?1, banner_url = ?2 WHERE did = ?3",
                            params![next_avatar, next_banner, did],
                        )?;
                        report.users_updated += 1;
                    }
                }
            }

            {
                let mut stmt = tx.prepare(
                    "SELECT platform, external_uid, last_ext_avatar FROM external_identities",
                )?;
                let rows = stmt
                    .query_map([], |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, Option<String>>(2)?,
                        ))
                    })?
                    .filter_map(std::result::Result::ok)
                    .collect::<Vec<_>>();
                drop(stmt);

                for (platform, uid, avatar) in rows {
                    let next = resolve_profile_media(&tx, avatar.as_deref(), media_map, &storage);
                    if avatar.is_some() && next.is_none() {
                        report.external_avatars_dropped += 1;
                    }
                    if avatar != next {
                        tx.execute(
                            "UPDATE external_identities SET last_ext_avatar = ?1
                             WHERE platform = ?2 AND external_uid = ?3",
                            params![next, platform, uid],
                        )?;
                        report.external_identities_updated += 1;
                    }
                }
            }

            tx.commit()?;
            Ok(report)
        })
    }

    /// Fail-closed audit: any external media URL or missing blob reference is a violation.
    pub fn audit_media(&self) -> Result<MediaAuditReport> {
        let storage = self.storage.clone();
        self.with_conn(|conn| {
            let mut report = MediaAuditReport::default();
            let record = |report: &mut MediaAuditReport, label: String, raw: Option<&str>| {
                let Some(raw) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
                    return;
                };
                report.total_refs += 1;
                if let Some(cid) = local_blob_cid(raw, &storage) {
                    if blob_exists(conn, &cid) {
                        report.local_refs += 1;
                    } else {
                        report.missing_blob_refs.push(format!("{label}: {cid}"));
                    }
                } else if external_media_url(raw, &storage).is_some() {
                    report.external_refs.push(format!("{label}: {raw}"));
                } else {
                    report.missing_blob_refs.push(format!("{label}: {raw}"));
                }
            };

            let mut stmt = conn.prepare(
                "SELECT uri, images_json FROM posts WHERE images_json NOT IN ('[]', '')",
            )?;
            let rows = stmt
                .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
                .filter_map(std::result::Result::ok)
                .collect::<Vec<_>>();
            drop(stmt);
            for (uri, images_json) in rows {
                let images: Vec<StoredImage> =
                    serde_json::from_str(&images_json).unwrap_or_default();
                for (index, image) in images.iter().enumerate() {
                    if let Some(cid) = image.cid.as_deref() {
                        record(&mut report, format!("post {uri} image {index}"), Some(cid));
                    } else {
                        record(
                            &mut report,
                            format!("post {uri} image {index}"),
                            Some(&image.url),
                        );
                    }
                }
            }

            let mut stmt = conn.prepare("SELECT did, avatar_url, banner_url FROM users")?;
            let rows = stmt
                .query_map([], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, Option<String>>(1)?,
                        r.get::<_, Option<String>>(2)?,
                    ))
                })?
                .filter_map(std::result::Result::ok)
                .collect::<Vec<_>>();
            drop(stmt);
            for (did, avatar, banner) in rows {
                record(&mut report, format!("user {did} avatar"), avatar.as_deref());
                record(&mut report, format!("user {did} banner"), banner.as_deref());
            }

            let mut stmt = conn.prepare(
                "SELECT platform, external_uid, last_ext_avatar FROM external_identities",
            )?;
            let rows = stmt
                .query_map([], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, Option<String>>(2)?,
                    ))
                })?
                .filter_map(std::result::Result::ok)
                .collect::<Vec<_>>();
            drop(stmt);
            for (platform, uid, avatar) in rows {
                record(
                    &mut report,
                    format!("external identity {platform}:{uid} avatar"),
                    avatar.as_deref(),
                );
            }

            let mut stmt = conn.prepare("SELECT source_key, avatar_cid FROM sync_sources")?;
            let rows = stmt
                .query_map([], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?))
                })?
                .filter_map(std::result::Result::ok)
                .collect::<Vec<_>>();
            drop(stmt);
            for (key, avatar_cid) in rows {
                let normalized = avatar_cid.as_deref().map(|cid| format!("cid:{cid}"));
                record(
                    &mut report,
                    format!("sync source {key} avatar"),
                    normalized.as_deref(),
                );
            }

            Ok(report)
        })
    }

    pub fn collect_export_posts(&self, source_key: Option<&str>) -> Result<Vec<ExportedPost>> {
        self.with_conn(|conn| {
            let mut root_stmt = conn.prepare(
                "SELECT p.uri, p.cid, p.source, p.source_key, p.school_id, p.external_id,
                        p.author_did, u.handle, u.display_name, p.text, p.images_json,
                        p.external_like_count, p.created_at
                 FROM posts p
                 JOIN users u ON u.did = p.author_did
                 WHERE p.reply_parent_uri IS NULL
                   AND (?1 IS NULL OR p.source_key = ?1)
                 ORDER BY p.created_at DESC",
            )?;
            let mut comment_stmt = conn.prepare(
                "SELECT p.uri, p.cid, p.external_id, p.author_did, u.handle, u.display_name,
                        p.reply_parent_uri, p.text, p.images_json, p.external_like_count, p.created_at
                 FROM posts p
                 JOIN users u ON u.did = p.author_did
                 WHERE p.reply_root_uri = ?1
                 ORDER BY p.created_at ASC",
            )?;

            let roots: Vec<ExportedPost> = root_stmt
                .query_map(params![source_key], |r| {
                    let images_raw: String = r.get(10)?;
                    let images = serde_json::from_str(&images_raw).unwrap_or_else(|_| serde_json::json!([]));
                    Ok(ExportedPost {
                        uri: r.get(0)?,
                        cid: r.get(1)?,
                        source: r.get(2)?,
                        source_key: r.get(3)?,
                        school_id: r.get(4)?,
                        external_id: r.get(5)?,
                        author_did: r.get(6)?,
                        author_handle: r.get(7)?,
                        author_display_name: r.get(8)?,
                        text: r.get(9)?,
                        images,
                        external_like_count: r.get(11)?,
                        created_at: r.get(12)?,
                        comments: Vec::new(),
                    })
                })?
                .filter_map(std::result::Result::ok)
                .collect();

            let mut out = Vec::with_capacity(roots.len());
            for mut post in roots {
                let comments: Vec<ExportedComment> = comment_stmt
                    .query_map(params![post.uri], |r| {
                        let images_raw: String = r.get(8)?;
                        let images =
                            serde_json::from_str(&images_raw).unwrap_or_else(|_| serde_json::json!([]));
                        Ok(ExportedComment {
                            uri: r.get(0)?,
                            cid: r.get(1)?,
                            external_id: r.get(2)?,
                            author_did: r.get(3)?,
                            author_handle: r.get(4)?,
                            author_display_name: r.get(5)?,
                            reply_parent_uri: r.get(6)?,
                            text: r.get(7)?,
                            images,
                            external_like_count: r.get(9)?,
                            created_at: r.get(10)?,
                        })
                    })?
                    .filter_map(std::result::Result::ok)
                    .collect();
                post.comments = comments;
                out.push(post);
            }
            Ok(out)
        })
    }
}

fn ensure_migrations(conn: &Connection) -> Result<()> {
    let mut post_cols = HashSet::new();
    let mut stmt = conn.prepare("PRAGMA table_info(posts)")?;
    for name in stmt.query_map([], |r| r.get::<_, String>(1))?.flatten() {
        post_cols.insert(name);
    }
    if !post_cols.contains("school_id") {
        conn.execute("ALTER TABLE posts ADD COLUMN school_id INTEGER", [])?;
    }
    if !post_cols.contains("source_key") {
        conn.execute("ALTER TABLE posts ADD COLUMN source_key TEXT", [])?;
    }
    conn.execute(
        "CREATE INDEX IF NOT EXISTS idx_posts_source_school ON posts(source, school_id, created_at DESC)",
        [],
    )?;
    conn.execute(
        "CREATE INDEX IF NOT EXISTS idx_posts_source_key ON posts(source_key, created_at DESC)",
        [],
    )?;

    let mut run_cols = HashSet::new();
    let mut stmt = conn.prepare("PRAGMA table_info(sync_runs)")?;
    for name in stmt.query_map([], |r| r.get::<_, String>(1))?.flatten() {
        run_cols.insert(name);
    }
    if !run_cols.contains("media_failed") {
        conn.execute(
            "ALTER TABLE sync_runs ADD COLUMN media_failed INTEGER NOT NULL DEFAULT 0",
            [],
        )?;
    }
    if !run_cols.contains("media_cooldown") {
        conn.execute(
            "ALTER TABLE sync_runs ADD COLUMN media_cooldown INTEGER NOT NULL DEFAULT 0",
            [],
        )?;
    }
    if !run_cols.contains("warnings_json") {
        conn.execute("ALTER TABLE sync_runs ADD COLUMN warnings_json TEXT", [])?;
    }
    Ok(())
}

fn resolve_existing_blob_path(stored_path: &str, blob_dir: &Path, cid: &str) -> PathBuf {
    let p = PathBuf::from(stored_path);
    if p.exists() {
        return p;
    }
    blob_dir.join(cid)
}

fn upsert_sync_state_ok(
    conn: &Connection,
    source: &str,
    newest_id: Option<&str>,
    total_posts: i64,
    now: &str,
) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO sync_state (source, last_post_id, posts_synced, last_synced_at, last_error)
         VALUES (?1, ?2, ?3, ?4, NULL)
         ON CONFLICT(source) DO UPDATE SET
           last_post_id = COALESCE(excluded.last_post_id, sync_state.last_post_id),
           posts_synced = excluded.posts_synced,
           last_synced_at = excluded.last_synced_at,
           last_error = NULL",
        params![source, newest_id, total_posts, now],
    )?;
    Ok(())
}

fn upsert_sync_state_err(
    conn: &Connection,
    source: &str,
    now: &str,
    err_msg: &str,
) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO sync_state (source, last_post_id, posts_synced, last_synced_at, last_error)
         VALUES (?1, NULL, 0, ?2, ?3)
         ON CONFLICT(source) DO UPDATE SET
           last_synced_at = excluded.last_synced_at,
           last_error = excluded.last_error",
        params![source, now, err_msg],
    )?;
    Ok(())
}

fn build_stored_images(
    urls: &[String],
    media_map: &HashMap<String, LocalizedMedia>,
) -> Vec<StoredImage> {
    urls.iter()
        .take(MAX_EMBED_IMAGES)
        .filter_map(|url| {
            let local = media_map.get(url.trim())?;
            Some(StoredImage {
                url: String::new(),
                alt: String::new(),
                cid: Some(local.cid.clone()),
                width: local.width,
                height: local.height,
            })
        })
        .collect()
}

fn resolve_avatar_url(
    raw: Option<&str>,
    media_map: &HashMap<String, LocalizedMedia>,
) -> Option<String> {
    let url = raw.map(str::trim).filter(|s| !s.is_empty())?;
    let local = media_map.get(url)?;
    Some(format!("cid:{}", local.cid))
}

fn blob_exists(conn: &Connection, cid: &str) -> bool {
    conn.query_row("SELECT 1 FROM blobs WHERE cid = ?1", params![cid], |r| {
        r.get::<_, i64>(0)
    })
    .optional()
    .ok()
    .flatten()
    .is_some()
}

fn proxy_url_param(raw: &str) -> Option<String> {
    let (_, query) = raw.split_once('?')?;
    for pair in query.split('&') {
        let Some((key, value)) = pair.split_once('=') else {
            continue;
        };
        if key == "url" {
            return urlencoding::decode(value)
                .ok()
                .map(std::borrow::Cow::into_owned)
                .filter(|s| !s.trim().is_empty());
        }
    }
    None
}

fn external_media_url(raw: &str, storage: &StorageConfig) -> Option<String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    if local_blob_cid(raw, storage).is_some() {
        return None;
    }
    if let Some(inner) = proxy_url_param(raw) {
        return Some(inner);
    }
    if let Some(rest) = raw.strip_prefix("//") {
        return Some(format!("https://{rest}"));
    }
    if raw.starts_with("http://") || raw.starts_with("https://") {
        return Some(raw.to_owned());
    }
    None
}

fn local_blob_cid(raw: &str, storage: &StorageConfig) -> Option<String> {
    let raw = raw.trim();
    let raw = raw.split(['?', '#']).next().unwrap_or(raw);
    if raw.len() == 59 && raw.starts_with("bafkrei") {
        return Some(raw.to_owned());
    }
    if let Some(cid) = raw.strip_prefix("cid:") {
        return (!cid.is_empty()).then(|| cid.to_owned());
    }
    if let Some(cid) = raw.strip_prefix("/blobs/") {
        return (!cid.is_empty()).then(|| cid.to_owned());
    }
    let prefix = format!("{}/blobs/", storage.public_url.trim_end_matches('/'));
    raw.strip_prefix(&prefix)
        .filter(|cid| !cid.is_empty())
        .map(ToOwned::to_owned)
}

fn resolve_post_image(
    conn: &Connection,
    image: &StoredImage,
    media_map: &HashMap<String, LocalizedMedia>,
    storage: &StorageConfig,
) -> Option<StoredImage> {
    if let Some(cid) = image.cid.as_deref()
        && blob_exists(conn, cid)
    {
        return Some(StoredImage {
            url: String::new(),
            alt: image.alt.clone(),
            cid: Some(cid.to_owned()),
            width: image.width,
            height: image.height,
        });
    }

    let cid = local_blob_cid(&image.url, storage)
        .filter(|cid| blob_exists(conn, cid))
        .or_else(|| {
            let url = external_media_url(&image.url, storage)?;
            let local = media_map.get(&url)?;
            blob_exists(conn, &local.cid).then(|| local.cid.clone())
        })?;

    let localized =
        external_media_url(&image.url, storage).and_then(|url| media_map.get(&url).cloned());
    Some(StoredImage {
        url: String::new(),
        alt: image.alt.clone(),
        cid: Some(cid),
        width: image.width.or(localized.as_ref().and_then(|m| m.width)),
        height: image.height.or(localized.as_ref().and_then(|m| m.height)),
    })
}

fn resolve_profile_media(
    conn: &Connection,
    raw: Option<&str>,
    media_map: &HashMap<String, LocalizedMedia>,
    storage: &StorageConfig,
) -> Option<String> {
    let raw = raw.map(str::trim).filter(|s| !s.is_empty())?;
    if let Some(cid) = local_blob_cid(raw, storage) {
        return blob_exists(conn, &cid).then(|| format!("cid:{cid}"));
    }
    let url = external_media_url(raw, storage)?;
    let local = media_map.get(&url)?;
    blob_exists(conn, &local.cid).then(|| format!("cid:{}", local.cid))
}

fn format_post_text(post: &UnifiedPost) -> String {
    let mut parts = Vec::new();
    if let Some(title) = &post.title {
        let t = title.trim();
        if !t.is_empty() && !post.content.trim().starts_with(t) {
            parts.push(format!("【{t}】"));
        }
    }
    let body = post.content.trim();
    if !body.is_empty() {
        parts.push(body.to_owned());
    }
    if !post.tags.is_empty() {
        let tags: String = post
            .tags
            .iter()
            .filter(|t| !t.trim().is_empty())
            .map(|t| format!("#{}", t.trim()))
            .collect::<Vec<_>>()
            .join(" ");
        if !tags.is_empty() {
            parts.push(tags);
        }
    }
    parts.join("\n")
}

fn is_challenge_comment(text: &str) -> bool {
    let bytes = text.as_bytes();
    if bytes.len() < 8 {
        return false;
    }
    for i in 0..=bytes.len().saturating_sub(8) {
        if bytes[i] == b'O' && bytes[i + 1] == b'C' && bytes[i + 2] == b'-' {
            let boundary_before = i == 0 || !bytes[i - 1].is_ascii_alphanumeric();
            if !boundary_before {
                continue;
            }
            let code_len = bytes[i + 3..]
                .iter()
                .take_while(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
                .count();
            if (5..=12).contains(&code_len) {
                let after = i + 3 + code_len;
                let boundary_after = after == bytes.len() || !bytes[after].is_ascii_alphanumeric();
                if boundary_after {
                    return true;
                }
            }
        }
    }
    false
}

/// Campus-sync is the only component allowed to read upstream comments. When a
/// pending migration challenge comment is seen, record proof locally so the
/// closed open-campus server can apply the claim without any network access.
fn record_challenge_verification(
    conn: &Connection,
    platform: &str,
    comment: &UnifiedComment,
) -> Result<()> {
    if comment.is_anonymous {
        return Ok(());
    }
    let Some(uid) = comment.author_id else {
        return Ok(());
    };
    let uid = uid.to_string();
    let now = Utc::now().to_rfc3339();
    let mut stmt = conn.prepare(
        "SELECT id, challenge_code, created_at FROM claim_challenges
         WHERE platform = ?1 AND external_uid = ?2 AND status = 'pending'
           AND expires_at > ?3
           AND (target_post_id IS NULL OR target_post_id = ?4)",
    )?;
    let rows: Vec<(String, String, String)> = stmt
        .query_map(params![platform, uid, now, comment.post_id], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })?
        .filter_map(std::result::Result::ok)
        .collect();
    drop(stmt);

    for (challenge_id, challenge_code, challenge_created_at) in rows {
        if !comment.content.contains(&challenge_code) {
            continue;
        }
        let Ok(challenge_created) = chrono::DateTime::parse_from_rfc3339(&challenge_created_at)
        else {
            continue;
        };
        if comment.created_at < challenge_created.with_timezone(&Utc) - Duration::seconds(60) {
            continue;
        }
        let evidence = serde_json::json!({
            "commentId": comment.id,
            "postId": comment.post_id,
            "authorId": uid,
            "createdAt": comment.created_at.to_rfc3339(),
        });
        conn.execute(
            "INSERT INTO claim_verifications (
                challenge_id, platform, external_uid, post_id, verified, evidence_json, verified_at
             ) VALUES (?1, ?2, ?3, ?4, 1, ?5, ?6)
             ON CONFLICT(challenge_id) DO UPDATE SET
                verified = 1,
                evidence_json = excluded.evidence_json,
                verified_at = excluded.verified_at",
            params![
                challenge_id,
                platform,
                uid,
                comment.post_id,
                evidence.to_string(),
                now,
            ],
        )?;
    }
    Ok(())
}

fn is_external_item_suppressed(conn: &Connection, external_id: &str) -> bool {
    conn.query_row(
        "SELECT 1 FROM suppressed_external_items WHERE external_id = ?1",
        params![external_id],
        |r| r.get::<_, i64>(0),
    )
    .optional()
    .ok()
    .flatten()
    .is_some()
}

fn mirror_label(platform: &str) -> &'static str {
    match platform {
        "dlxy" => LABEL_MIRROR_DLXY,
        "xym" => LABEL_MIRROR_XYM,
        _ => LABEL_ANON_MIRROR,
    }
}

fn synced_post_label(platform: &str) -> Option<&'static str> {
    match platform {
        "dlxy" => Some(LABEL_SYNCED_DLXY),
        "xym" => Some(LABEL_SYNCED_XYM),
        _ => None,
    }
}

fn emit_label(conn: &Connection, storage: &StorageConfig, uri: &str, cid: Option<&str>, val: &str) {
    let src = storage.labeler_did();
    let already_active: bool = conn
        .query_row(
            "SELECT neg FROM labels WHERE src_did = ?1 AND uri = ?2 AND val = ?3 ORDER BY seq DESC LIMIT 1",
            params![src, uri, val],
            |r| r.get::<_, i64>(0),
        )
        .is_ok_and(|neg| neg == 0);
    if already_active {
        return;
    }
    let now = Utc::now().to_rfc3339();
    let _ = conn.execute(
        "INSERT INTO labels (src_did, uri, cid, val, neg, created_at)
         VALUES (?1, ?2, ?3, ?4, 0, ?5)",
        params![src, uri, cid, val, now],
    );
}

enum ActorOutcome {
    Skip,
    Actor { did: String, is_claimed_owner: bool },
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn resolve_external_actor(
    conn: &Connection,
    storage: &StorageConfig,
    platform: &str,
    author_id: Option<u64>,
    is_anonymous: bool,
    root_post_id: &str,
    display_name: &str,
    resolved_avatar: Option<&str>,
    event_created_at: &str,
) -> ActorOutcome {
    type ExtRow = (String, Option<String>, String, String, Option<String>);
    let now = Utc::now().to_rfc3339();

    if is_anonymous || author_id.is_none() {
        let scope_key = format!("{platform}:{root_post_id}:{display_name}");
        if let Ok(Some(did)) = conn
            .query_row(
                "SELECT did FROM anonymous_mirror_actors WHERE scope_key = ?1",
                params![scope_key],
                |r| r.get::<_, String>(0),
            )
            .optional()
        {
            return ActorOutcome::Actor {
                did,
                is_claimed_owner: false,
            };
        }

        let digest = Sha256::digest(scope_key.as_bytes());
        let short = hex::encode(&digest[..6]);
        let handle = format!("anon-{short}.{platform}.{}", storage.domain);
        let Ok(plc) = create_plc_identity(conn, storage, &handle) else {
            return ActorOutcome::Skip;
        };

        let bio = match platform {
            "dlxy" => "来自哆啦校圈的匿名内容镜像",
            "xym" => "来自校园喵「校园社区」的匿名内容镜像",
            _ => "旧平台匿名内容镜像",
        };
        if conn
            .execute(
                "INSERT INTO users (
                    did, handle, display_name, avatar_url, description,
                    is_external, account_type, lifecycle_state,
                    signing_key_enc, rotation_key_enc, created_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, 1, 'anonymous_mirror', 'shadow', ?6, ?7, ?8)",
                params![
                    plc.did,
                    handle,
                    display_name,
                    resolved_avatar,
                    bio,
                    plc.signing_key_enc,
                    plc.rotation_key_enc,
                    now,
                ],
            )
            .is_err()
        {
            return ActorOutcome::Skip;
        }
        let _ = conn.execute(
            "INSERT OR IGNORE INTO anonymous_mirror_actors (scope_key, did, created_at)
             VALUES (?1, ?2, ?3)",
            params![scope_key, plc.did, now],
        );
        emit_label(conn, storage, &plc.did, None, LABEL_ANON_MIRROR);
        return ActorOutcome::Actor {
            did: plc.did,
            is_claimed_owner: false,
        };
    }

    let Some(uid_num) = author_id else {
        return ActorOutcome::Skip;
    };
    let uid = uid_num.to_string();
    let user_suppress_key = format!("{platform}:user:{uid}");
    if is_external_item_suppressed(conn, &user_suppress_key) {
        return ActorOutcome::Skip;
    }

    let existing: Option<ExtRow> = conn
        .query_row(
            "SELECT shadow_did, owner_did, claim_status, sync_mode, last_ext_profile_at
             FROM external_identities
             WHERE platform = ?1 AND external_uid = ?2",
            params![platform, uid],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .optional()
        .ok()
        .flatten();

    if let Some((shadow_did, owner_did, claim_status, sync_mode, last_profile_at)) = existing {
        if sync_mode == "paused" || sync_mode == "opt_out" || claim_status == "opted_out" {
            return ActorOutcome::Skip;
        }
        let is_newer = last_profile_at
            .as_deref()
            .is_none_or(|prev| event_created_at >= prev);

        if claim_status == "claimed" {
            let target_did = owner_did.unwrap_or(shadow_did);
            if is_newer {
                let _ = conn.execute(
                    "UPDATE external_identities
                     SET last_ext_nickname = ?1,
                         last_ext_avatar = ?2,
                         last_ext_profile_at = ?3
                     WHERE platform = ?4 AND external_uid = ?5",
                    params![
                        display_name,
                        resolved_avatar,
                        event_created_at,
                        platform,
                        uid
                    ],
                );
            }
            return ActorOutcome::Actor {
                did: target_did,
                is_claimed_owner: true,
            };
        }

        if is_newer {
            let _ = conn.execute(
                "UPDATE users
                 SET display_name = ?1,
                     avatar_url = CASE
                         WHEN ?2 IS NOT NULL THEN ?2
                         WHEN avatar_url LIKE '%/proxy/image?%' THEN NULL
                         WHEN avatar_url LIKE 'http%' AND avatar_url NOT LIKE '%/blobs/%' THEN NULL
                         ELSE avatar_url
                     END
                 WHERE did = ?3 AND lifecycle_state = 'shadow'",
                params![display_name, resolved_avatar, shadow_did],
            );
            let _ = conn.execute(
                "UPDATE external_identities
                 SET last_ext_nickname = ?1,
                     last_ext_avatar = ?2,
                     last_ext_profile_at = ?3
                 WHERE platform = ?4 AND external_uid = ?5",
                params![
                    display_name,
                    resolved_avatar,
                    event_created_at,
                    platform,
                    uid
                ],
            );
        } else if let Some(av) = resolved_avatar {
            // Backfill a local avatar when the shadow has none, or replace any legacy
            // external/proxy URL with the localized blob URL.
            let _ = conn.execute(
                "UPDATE users
                 SET avatar_url = CASE
                     WHEN avatar_url IS NULL THEN ?1
                     WHEN avatar_url NOT LIKE '%/blobs/%' THEN ?1
                     ELSE avatar_url
                 END
                 WHERE did = ?2 AND lifecycle_state = 'shadow'",
                params![av, shadow_did],
            );
        }

        return ActorOutcome::Actor {
            did: shadow_did,
            is_claimed_owner: false,
        };
    }

    let handle = format!("u{uid}.{platform}.{}", storage.domain);
    let Ok(plc) = create_plc_identity(conn, storage, &handle) else {
        return ActorOutcome::Skip;
    };
    let bio = match platform {
        "dlxy" => "来自哆啦校圈的自动同步镜像账号 · 原账号本人可认领迁移或一键下架",
        "xym" => "来自校园喵「校园社区」的自动同步镜像账号 · 原账号本人可认领迁移或一键下架",
        _ => "来自旧平台的自动同步镜像账号",
    };

    if conn
        .execute(
            "INSERT INTO users (
                did, handle, display_name, avatar_url, description,
                is_external, account_type, lifecycle_state,
                signing_key_enc, rotation_key_enc, created_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, 1, 'shadow', 'shadow', ?6, ?7, ?8)",
            params![
                plc.did,
                handle,
                display_name,
                resolved_avatar,
                bio,
                plc.signing_key_enc,
                plc.rotation_key_enc,
                now,
            ],
        )
        .is_err()
    {
        return ActorOutcome::Skip;
    }

    let _ = conn.execute(
        "INSERT OR IGNORE INTO external_identities (
            platform, external_uid, shadow_did, last_ext_nickname, last_ext_avatar, last_ext_profile_at
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            platform,
            uid,
            plc.did,
            display_name,
            resolved_avatar,
            event_created_at,
        ],
    );
    emit_label(conn, storage, &plc.did, None, mirror_label(platform));

    ActorOutcome::Actor {
        did: plc.did,
        is_claimed_owner: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::DriverKind;
    use crate::driver::UnifiedComment;

    #[test]
    fn ingests_multi_school_posts_with_localized_blobs_and_exports_jsonl() {
        let dir = tempfile::tempdir().unwrap();
        let storage = StorageConfig {
            db_path: dir.path().join("test.db"),
            blob_dir: dir.path().join("blobs"),
            public_url: "http://localhost:3000".to_owned(),
            domain: "campus.local".to_owned(),
            jwt_secret: None,
            key_secret: None,
        };
        let store = SqliteStore::open(storage.clone()).unwrap();
        let cfg = AppConfig::default();
        store.register_sources(&cfg, &HashMap::new()).unwrap();

        let blob_bytes = b"\x89PNG\r\n\x1a\nfake-png-payload";
        let cid = cid_from_bytes(blob_bytes);
        std::fs::create_dir_all(&storage.blob_dir).unwrap();
        let blob_file = storage.blob_dir.join(&cid);
        std::fs::write(&blob_file, blob_bytes).unwrap();

        let mut media_map = HashMap::new();
        media_map.insert(
            "https://img.xiaoyuancat.com/photo.png".to_owned(),
            LocalizedMedia {
                url: "https://img.xiaoyuancat.com/photo.png".to_owned(),
                cid: cid.clone(),
                mime_type: "image/png".to_owned(),
                size: blob_bytes.len(),
                file_path: blob_file,
                width: Some(800),
                height: Some(600),
                from_cache: false,
            },
        );
        store.persist_localized_media(&media_map).unwrap();

        let post = UnifiedPost {
            id: "12345".to_owned(),
            driver: DriverKind::Xym,
            school_id: 15,
            author: "北邮同学".to_owned(),
            author_id: Some(777),
            author_avatar: None,
            is_anonymous: false,
            title: None,
            topic_id: Some(9),
            content: "沙河校区食堂测评".to_owned(),
            tags: vec!["美食".to_owned()],
            images: vec!["https://img.xiaoyuancat.com/photo.png".to_owned()],
            created_at: Utc::now() - Duration::days(30),
            is_pinned: false,
            like_count: 5,
            comments: vec![UnifiedComment {
                id: "54321".to_owned(),
                post_id: "12345".to_owned(),
                parent_id: None,
                reply_to: None,
                author: "回复同学".to_owned(),
                author_id: Some(778),
                author_avatar: None,
                is_anonymous: false,
                content: "教工餐厅不错".to_owned(),
                like_count: 1,
                images: vec![],
                created_at: Utc::now() - Duration::days(30),
            }],
        };

        let bupt_cfg = &cfg.sources["bupt-xym"];
        let stats = store
            .ingest_posts("bupt-xym", bupt_cfg, &[post], &media_map)
            .unwrap();
        assert_eq!(stats.posts_upserted, 1);
        assert_eq!(stats.comments_upserted, 1);

        let verify = store.verify_blobs().unwrap();
        assert_eq!(verify.total_checked, 1);
        assert_eq!(verify.valid, 1);
        assert!(verify.missing_files.is_empty());

        let export_path = dir.path().join("export.jsonl");
        let count =
            crate::store::archive::export_to_jsonl(&store, Some("bupt-xym"), &export_path).unwrap();
        assert_eq!(count, 1);
        let content = std::fs::read_to_string(&export_path).unwrap();
        assert!(content.contains(&cid));
        assert!(content.contains("教工餐厅不错"));

        // Prune dry-run finds 1 old unpinned post; real prune deletes root + comment.
        let dry = store.prune_old_posts(7, false, true).unwrap();
        assert_eq!(dry.candidate_roots, 1);
        assert_eq!(dry.deleted_posts, 0);

        let pruned = store.prune_old_posts(7, false, false).unwrap();
        assert_eq!(pruned.deleted_posts, 2);
    }

    fn test_storage(dir: &tempfile::TempDir) -> StorageConfig {
        StorageConfig {
            db_path: dir.path().join("test.db"),
            blob_dir: dir.path().join("blobs"),
            public_url: "http://localhost:3000".to_owned(),
            domain: "campus.local".to_owned(),
            jwt_secret: None,
            key_secret: None,
        }
    }

    #[test]
    fn strict_ingest_drops_media_without_local_blob() {
        let dir = tempfile::tempdir().unwrap();
        let storage = test_storage(&dir);
        let store = SqliteStore::open(storage).unwrap();
        let cfg = AppConfig::default();
        store.register_sources(&cfg, &HashMap::new()).unwrap();

        let post = UnifiedPost {
            id: "1".to_owned(),
            driver: DriverKind::Xym,
            school_id: 3,
            author: "外校同学".to_owned(),
            author_id: Some(101),
            author_avatar: Some("https://img.example/avatar.jpg".to_owned()),
            is_anonymous: false,
            title: None,
            topic_id: None,
            content: "没有本地化的图片".to_owned(),
            tags: vec![],
            images: vec!["https://img.example/photo.jpg".to_owned()],
            created_at: Utc::now(),
            is_pinned: false,
            like_count: 0,
            comments: vec![],
        };

        store
            .ingest_posts(
                "ncut-xym",
                &cfg.sources["ncut-xym"],
                &[post],
                &HashMap::new(),
            )
            .unwrap();

        let (images_json, avatar): (String, Option<String>) = store
            .with_conn(|conn| {
                conn.query_row(
                    "SELECT p.images_json, u.avatar_url
                     FROM posts p JOIN users u ON u.did = p.author_did
                     WHERE p.external_id = 'xym:post:1'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .map_err(Into::into)
            })
            .unwrap();
        assert_eq!(images_json, "[]");
        assert!(avatar.is_none());
    }

    #[test]
    fn media_failure_cache_tracks_cooldowns_and_clears_on_success() {
        let dir = tempfile::tempdir().unwrap();
        let storage = test_storage(&dir);
        let store = SqliteStore::open(storage.clone()).unwrap();

        let failures = vec![
            MediaFailure {
                url: "https://dead.example/a.jpg".to_owned(),
                error: "404 Not Found".to_owned(),
                permanent: true,
                cooldown_secs: 86_400,
            },
            MediaFailure {
                url: "https://flaky.example/b.jpg".to_owned(),
                error: "timed out".to_owned(),
                permanent: false,
                cooldown_secs: 3_600,
            },
        ];
        store
            .record_media_failures(Some("ncut-xym"), &failures)
            .unwrap();
        // A second failure bumps the attempt counter instead of duplicating the row.
        store
            .record_media_failures(Some("ncut-xym"), &failures[..1])
            .unwrap();

        let active = store
            .active_media_failures(&[
                "https://dead.example/a.jpg".to_owned(),
                "https://missing.example/c.jpg".to_owned(),
            ])
            .unwrap();
        assert_eq!(active.len(), 1);
        assert_eq!(active["https://dead.example/a.jpg"].attempts, 2);

        let summary = store.media_failure_summary().unwrap();
        assert_eq!((summary.total, summary.active), (2, 2));
        assert_eq!(summary.by_source.len(), 1);
        assert_eq!(summary.by_source[0].count, 2);

        let bytes = b"\x89PNG\r\n\x1a\nmedia-failure-test";
        let cid = cid_from_bytes(bytes);
        std::fs::create_dir_all(&storage.blob_dir).unwrap();
        let file_path = storage.blob_dir.join(&cid);
        std::fs::write(&file_path, bytes).unwrap();
        let url = "https://dead.example/a.jpg".to_owned();
        let mut media_map = HashMap::new();
        media_map.insert(
            url.clone(),
            LocalizedMedia {
                url: url.clone(),
                cid,
                mime_type: "image/png".to_owned(),
                size: bytes.len(),
                file_path,
                width: None,
                height: None,
                from_cache: false,
            },
        );
        store.persist_localized_media(&media_map).unwrap();
        assert!(
            store.active_media_failures(&[url]).unwrap().is_empty(),
            "successful localization must clear the negative-cache entry"
        );

        let removed = store.clear_media_failures(Some("ncut-xym")).unwrap();
        assert_eq!(removed, 1);
        assert!(
            store
                .list_media_failures(true, None, 10)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn migrates_legacy_sync_runs_observability_columns() {
        let dir = tempfile::tempdir().unwrap();
        let storage = test_storage(&dir);
        {
            let conn = Connection::open(&storage.db_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE sync_runs (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    source_key TEXT NOT NULL,
                    started_at TEXT NOT NULL,
                    finished_at TEXT NOT NULL,
                    posts_fetched INTEGER NOT NULL DEFAULT 0,
                    posts_upserted INTEGER NOT NULL DEFAULT 0,
                    comments_upserted INTEGER NOT NULL DEFAULT 0,
                    media_downloaded INTEGER NOT NULL DEFAULT 0,
                    media_cached INTEGER NOT NULL DEFAULT 0,
                    bytes_downloaded INTEGER NOT NULL DEFAULT 0,
                    status TEXT NOT NULL,
                    error TEXT
                );",
            )
            .unwrap();
        }

        let store = SqliteStore::open(storage).unwrap();
        let cfg = AppConfig::default();
        store
            .record_sync_success(
                "ncut-xym",
                &cfg.sources["ncut-xym"],
                None,
                "2026-01-01T00:00:00+00:00",
                3,
                &IngestStats::default(),
                1,
                2,
                1,
                4,
                &["skipped invalid post id=9".to_owned()],
                123,
            )
            .unwrap();
        let runs = store.recent_runs(1).unwrap();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].media_failed, 1);
        assert_eq!(runs[0].media_cooldown, 4);
        assert_eq!(runs[0].bytes_downloaded, 123);
        assert_eq!(runs[0].warnings, vec!["skipped invalid post id=9"]);
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn backfill_rewrites_cached_media_and_drops_unknown_external_refs() {
        let dir = tempfile::tempdir().unwrap();
        let storage = test_storage(&dir);
        let store = SqliteStore::open(storage.clone()).unwrap();

        let bytes = b"\x89PNG\r\n\x1a\nbackfill-test";
        let cid = cid_from_bytes(bytes);
        std::fs::create_dir_all(&storage.blob_dir).unwrap();
        let file_path = storage.blob_dir.join(&cid);
        std::fs::write(&file_path, bytes).unwrap();

        let cached_url = "https://img.example/cached.jpg";
        let unknown_url = "https://img.example/unknown.jpg";
        let mut localized = HashMap::new();
        localized.insert(
            cached_url.to_owned(),
            LocalizedMedia {
                url: cached_url.to_owned(),
                cid: cid.clone(),
                mime_type: "image/png".to_owned(),
                size: bytes.len(),
                file_path,
                width: Some(10),
                height: Some(20),
                from_cache: false,
            },
        );
        store.persist_localized_media(&localized).unwrap();
        let media_map = store.lookup_media_cache(&[cached_url.to_owned()]).unwrap();

        let images = vec![
            StoredImage {
                url: cached_url.to_owned(),
                alt: "缓存图".to_owned(),
                cid: None,
                width: None,
                height: None,
            },
            StoredImage {
                url: unknown_url.to_owned(),
                alt: "无法下载".to_owned(),
                cid: None,
                width: None,
                height: None,
            },
        ];
        let proxy_avatar = format!(
            "http://localhost:3000/proxy/image?url={}&sig=deadbeef",
            urlencoding::encode(cached_url)
        );

        store
            .with_conn(|conn| {
                conn.execute(
                    "INSERT INTO users (did, handle, created_at) VALUES ('did:test:a', 'a.test', '2026-01-01T00:00:00Z')",
                    [],
                )?;
                conn.execute(
                    "INSERT INTO users (did, handle, created_at) VALUES ('did:test:b', 'b.test', '2026-01-01T00:00:00Z')",
                    [],
                )?;
                conn.execute(
                    "INSERT INTO posts (uri, rkey, cid, author_did, text, images_json, source, external_id, created_at)
                     VALUES ('at://did:test:a/app.bsky.feed.post/1', '1', 'bafkreitest', 'did:test:a', 'legacy',
                             ?1, 'xym', 'xym:post:1', '2026-01-01T00:00:00Z')",
                    params![serde_json::to_string(&images).unwrap()],
                )?;
                conn.execute(
                    "UPDATE users SET avatar_url = ?1, banner_url = ?2 WHERE did = 'did:test:a'",
                    params![proxy_avatar, unknown_url],
                )?;
                conn.execute(
                    "INSERT INTO external_identities (
                        platform, external_uid, shadow_did, last_ext_avatar, last_ext_profile_at
                     ) VALUES ('xym', '42', 'did:test:b', ?1, '2026-01-01T00:00:00Z')",
                    params![unknown_url],
                )?;
                Ok(())
            })
            .unwrap();

        let before = store.audit_media().unwrap();
        assert!(!before.external_refs.is_empty());

        let report = store.apply_media_backfill(&media_map).unwrap();
        assert_eq!(report.images_dropped, 1);
        assert_eq!(report.avatars_dropped, 0);
        assert_eq!(report.banners_dropped, 1);

        store
            .with_conn(|conn| {
                let images_json: String = conn.query_row(
                    "SELECT images_json FROM posts WHERE external_id = 'xym:post:1'",
                    [],
                    |r| r.get(0),
                )?;
                let images: Vec<StoredImage> = serde_json::from_str(&images_json)?;
                assert_eq!(images.len(), 1);
                assert_eq!(images[0].cid.as_deref(), Some(cid.as_str()));
                assert!(images[0].url.is_empty());
                assert!(!images_json.contains("http"));

                let avatar: Option<String> = conn.query_row(
                    "SELECT avatar_url FROM users WHERE did = 'did:test:a'",
                    [],
                    |r| r.get(0),
                )?;
                let banner: Option<String> = conn.query_row(
                    "SELECT banner_url FROM users WHERE did = 'did:test:a'",
                    [],
                    |r| r.get(0),
                )?;
                let ext_avatar: Option<String> = conn.query_row(
                    "SELECT last_ext_avatar FROM external_identities WHERE platform = 'xym' AND external_uid = '42'",
                    [],
                    |r| r.get(0),
                )?;
                assert_eq!(avatar, Some(format!("cid:{cid}")));
                assert!(banner.is_none());
                assert!(ext_avatar.is_none());
                Ok(())
            })
            .unwrap();

        let after = store.audit_media().unwrap();
        assert!(after.external_refs.is_empty(), "{:?}", after.external_refs);
        assert!(
            after.missing_blob_refs.is_empty(),
            "{:?}",
            after.missing_blob_refs
        );
    }

    #[test]
    fn challenge_comment_records_verification_proof() {
        let dir = tempfile::tempdir().unwrap();
        let storage = test_storage(&dir);
        let store = SqliteStore::open(storage).unwrap();
        let now = Utc::now();
        let code = "OC-ABCDE";
        let comment = UnifiedComment {
            id: "9001".to_owned(),
            post_id: "100".to_owned(),
            parent_id: None,
            reply_to: None,
            author: "验证同学".to_owned(),
            author_id: Some(42),
            author_avatar: None,
            is_anonymous: false,
            content: format!("验证一下 {code}"),
            like_count: 0,
            images: vec![],
            created_at: now,
        };

        store
            .with_conn(|conn| {
                conn.execute(
                    "INSERT INTO claim_challenges (
                        id, requester_ip_hash, platform, external_uid, action,
                        challenge_code, target_post_id, status, expires_at, created_at
                     ) VALUES ('ch-1', 'ip', 'xym', '42', 'claim_upgrade',
                               ?1, '100', 'pending', ?2, ?3)",
                    params![
                        code,
                        (now + Duration::minutes(10)).to_rfc3339(),
                        now.to_rfc3339()
                    ],
                )?;
                record_challenge_verification(conn, "xym", &comment)?;
                Ok(())
            })
            .unwrap();

        let verified: i64 = store
            .with_conn(|conn| {
                conn.query_row(
                    "SELECT verified FROM claim_verifications WHERE challenge_id = 'ch-1'",
                    [],
                    |r| r.get(0),
                )
                .map_err(Into::into)
            })
            .unwrap();
        assert_eq!(verified, 1);
    }
}
