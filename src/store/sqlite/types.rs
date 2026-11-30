use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct StoredImage {
    /// Legacy source URL. Never serialized for new rows and never used for rendering.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub(super) url: String,
    #[serde(default)]
    pub(super) alt: String,
    #[serde(default)]
    pub(super) cid: Option<String>,
    #[serde(default)]
    pub(super) width: Option<u32>,
    #[serde(default)]
    pub(super) height: Option<u32>,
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
