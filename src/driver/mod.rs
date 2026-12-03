pub mod dlxy;
pub mod xym;

use crate::config::{DriverKind, SourceConfig};
use anyhow::Result;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::time::Duration;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UnifiedComment {
    pub id: String,
    pub post_id: String,
    pub parent_id: Option<String>,
    pub reply_to: Option<String>,
    pub author: String,
    pub author_id: Option<u64>,
    pub author_avatar: Option<String>,
    pub is_anonymous: bool,
    pub content: String,
    pub like_count: u64,
    pub images: Vec<String>,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UnifiedPost {
    pub id: String,
    pub driver: DriverKind,
    pub school_id: u64,
    pub author: String,
    pub author_id: Option<u64>,
    pub author_avatar: Option<String>,
    pub is_anonymous: bool,
    pub title: Option<String>,
    pub topic_id: Option<u64>,
    pub content: String,
    pub tags: Vec<String>,
    pub images: Vec<String>,
    pub created_at: DateTime<Utc>,
    pub is_pinned: bool,
    pub like_count: u64,
    pub comments: Vec<UnifiedComment>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SchoolInfo {
    pub driver: DriverKind,
    pub id: u64,
    pub name: String,
    pub logo_url: Option<String>,
}

#[derive(Debug, Clone)]
pub struct FetchOptions {
    pub pages: usize,
    pub with_comments: bool,
    pub all_comment_pages: bool,
    pub delay: Duration,
    pub since_id: Option<u64>,
    /// Previously synced `post_id -> fresh_key` pairs for skipping unchanged comment re-fetches.
    pub known_post_fresh_keys: HashMap<u64, i64>,
}

#[derive(Debug, Clone)]
pub struct FetchBatch {
    pub posts: Vec<UnifiedPost>,
    pub warnings: Vec<String>,
    /// `post_id -> fresh_key` pairs whose comments were completely fetched in this batch.
    pub synced_post_fresh_keys: HashMap<u64, i64>,
}

/// Pluggable read-only campus source driver (rclone-style backend abstraction).
pub trait SourceDriver: Send + Sync {
    fn kind(&self) -> DriverKind;
    fn fetch_batch(&self, source: &SourceConfig, opts: &FetchOptions) -> Result<FetchBatch>;
    fn fetch_post_comments(
        &self,
        source: &SourceConfig,
        post_id: u64,
        delay: Duration,
    ) -> Result<Vec<UnifiedComment>>;
    fn list_schools(&self) -> Result<Vec<SchoolInfo>>;
}

#[must_use]
pub fn driver_for(kind: DriverKind) -> Box<dyn SourceDriver> {
    match kind {
        DriverKind::Dlxy => Box::new(dlxy::DlxyDriver),
        DriverKind::Xym => Box::new(xym::XymDriver),
    }
}
