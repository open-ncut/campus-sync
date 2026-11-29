use crate::config::{AppConfig, SourceConfig, StorageConfig};
use crate::driver::UnifiedPost;
use crate::media::LocalizedMedia;
use crate::store::archive::{ExportedComment, ExportedPost};
use crate::store::cid::cid_from_bytes;
use crate::store::plc::create_plc_identity;
use anyhow::{Context, Result};
use chrono::{Duration, Utc};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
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
    bytes_downloaded INTEGER NOT NULL DEFAULT 0,
    status TEXT NOT NULL,
    error TEXT
);
CREATE INDEX IF NOT EXISTS idx_sync_runs_source ON sync_runs(source_key, id DESC);
";

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredImage {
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
    pub bytes_downloaded: i64,
    pub status: String,
    pub error: Option<String>,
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

    pub fn persist_localized_media(&self, items: &HashMap<String, LocalizedMedia>) -> Result<()> {
        let new_items: Vec<&LocalizedMedia> = items.values().filter(|m| !m.from_cache).collect();
        if new_items.is_empty() {
            return Ok(());
        }
        let now = Utc::now().to_rfc3339();
        let uploader = format!("did:web:{}", self.storage.domain);
        self.with_conn(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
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
                    resolve_avatar_url(post.author_avatar.as_deref(), media_map, &storage);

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
                        continue;
                    }
                    let c_ext_id = format!("{platform}:comment:{}", comment.id);
                    if is_external_item_suppressed(&tx, &c_ext_id) {
                        continue;
                    }
                    let c_created_at = comment.created_at.to_rfc3339();
                    let c_avatar =
                        resolve_avatar_url(comment.author_avatar.as_deref(), media_map, &storage);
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

            tx.execute(
                "INSERT INTO sync_runs (
                    source_key, started_at, finished_at, posts_fetched, posts_upserted,
                    comments_upserted, media_downloaded, media_cached, bytes_downloaded, status, error
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 'ok', NULL)",
                params![
                    source_key,
                    started_at,
                    finished_at,
                    posts_fetched as i64,
                    ingest.posts_upserted as i64,
                    ingest.comments_upserted as i64,
                    media_downloaded as i64,
                    media_cached as i64,
                    bytes_downloaded as i64,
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
                        comments_upserted, media_downloaded, media_cached, bytes_downloaded,
                        status, error
                 FROM sync_runs
                 ORDER BY id DESC
                 LIMIT ?1",
            )?;
            let rows = stmt
                .query_map(params![limit.max(1) as i64], |r| {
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
                        bytes_downloaded: r.get(9)?,
                        status: r.get(10)?,
                        error: r.get(11)?,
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
        .map(|url| {
            let trimmed = url.trim();
            if let Some(local) = media_map.get(trimmed) {
                StoredImage {
                    url: trimmed.to_owned(),
                    alt: String::new(),
                    cid: Some(local.cid.clone()),
                    width: local.width,
                    height: local.height,
                }
            } else {
                StoredImage {
                    url: trimmed.to_owned(),
                    alt: String::new(),
                    cid: None,
                    width: None,
                    height: None,
                }
            }
        })
        .collect()
}

fn resolve_avatar_url(
    raw: Option<&str>,
    media_map: &HashMap<String, LocalizedMedia>,
    storage: &StorageConfig,
) -> Option<String> {
    let url = raw.map(str::trim).filter(|s| !s.is_empty())?;
    if let Some(local) = media_map.get(url) {
        Some(storage.blob_url(&local.cid))
    } else {
        Some(storage.proxy_image_url(url))
    }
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
            "dlxy" => "来自哆啦校园「校圈」的匿名内容镜像",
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
                         last_ext_avatar = COALESCE(?2, last_ext_avatar),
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
                     avatar_url = COALESCE(?2, avatar_url)
                 WHERE did = ?3 AND lifecycle_state = 'shadow'",
                params![display_name, resolved_avatar, shadow_did],
            );
            let _ = conn.execute(
                "UPDATE external_identities
                 SET last_ext_nickname = ?1,
                     last_ext_avatar = COALESCE(?2, last_ext_avatar),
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
            // Backfill avatar if shadow has none, or upgrade legacy proxy URL to localized blob URL.
            let _ = conn.execute(
                "UPDATE users
                 SET avatar_url = CASE
                     WHEN avatar_url IS NULL THEN ?1
                     WHEN avatar_url LIKE '%/proxy/image?%' AND ?1 LIKE '%/blobs/%' THEN ?1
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
        "dlxy" => "来自哆啦校园「校圈」的自动同步镜像账号 · 原账号本人可认领迁移或一键下架",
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
}
