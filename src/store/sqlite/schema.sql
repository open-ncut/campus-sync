
PRAGMA journal_mode = WAL;
PRAGMA synchronous = NORMAL;
PRAGMA foreign_keys = ON;
-- REPLACE must fire DELETE triggers on databases indexed by open-campus.
PRAGMA recursive_triggers = ON;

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

-- Keep the strong reference when a bookmarked post is deleted.
CREATE TABLE IF NOT EXISTS bookmarks (
    user_did TEXT NOT NULL REFERENCES users(did) ON DELETE CASCADE,
    post_uri TEXT NOT NULL,
    post_cid TEXT NOT NULL,
    created_at TEXT NOT NULL,
    PRIMARY KEY (user_did, post_uri)
);
CREATE INDEX IF NOT EXISTS idx_bookmarks_user_created ON bookmarks(user_did, created_at DESC, post_uri DESC);
CREATE INDEX IF NOT EXISTS idx_bookmarks_post_uri ON bookmarks(post_uri);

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

CREATE TABLE IF NOT EXISTS sync_migrations (
    name TEXT PRIMARY KEY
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
