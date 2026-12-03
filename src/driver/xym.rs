use crate::config::{DriverKind, SourceConfig};
use crate::driver::{
    FetchBatch, FetchOptions, SchoolInfo, SourceDriver, UnifiedComment, UnifiedPost,
};
use anyhow::{Context, Result};
use std::num::NonZeroUsize;
use std::time::Duration;
use xym_reader::{SyncConfig, XymClient};

pub struct XymDriver;

fn map_comment(c: xym_reader::Comment) -> UnifiedComment {
    UnifiedComment {
        id: c.id,
        post_id: c.post_id,
        parent_id: c.parent_id,
        reply_to: c.reply_to,
        author: c.author,
        author_id: c.author_id,
        author_avatar: c.author_avatar,
        is_anonymous: c.author_id.is_none(),
        content: c.content,
        like_count: c.like_count,
        images: c.images,
        created_at: c.created_at,
    }
}

impl SourceDriver for XymDriver {
    fn kind(&self) -> DriverKind {
        DriverKind::Xym
    }

    fn fetch_batch(&self, source: &SourceConfig, opts: &FetchOptions) -> Result<FetchBatch> {
        let sync_cfg = SyncConfig {
            school_id: source.school_id,
            pages: NonZeroUsize::new(opts.pages.max(1)).unwrap_or(NonZeroUsize::MIN),
            with_comments: opts.with_comments,
            all_comment_pages: opts.all_comment_pages,
            skip_invalid: true,
            delay: opts.delay,
            ..SyncConfig::default()
        };

        let client = XymClient::new(sync_cfg).context("failed to build xym client")?;
        let page = client
            .fetch_timeline(None, opts.since_id)
            .with_context(|| {
                format!(
                    "xym fetch_timeline failed for school_id={}",
                    source.school_id
                )
            })?;

        let posts = page
            .posts
            .into_iter()
            .map(|p| UnifiedPost {
                id: p.id,
                driver: DriverKind::Xym,
                school_id: if p.school_id > 0 {
                    p.school_id
                } else {
                    source.school_id
                },
                author: p.author,
                author_id: p.author_id,
                author_avatar: p.author_avatar,
                is_anonymous: p.author_id.is_none(),
                title: p.title,
                topic_id: p.topic_id,
                content: p.content,
                tags: p.tags,
                images: p.images,
                created_at: p.created_at,
                is_pinned: p.is_pinned,
                like_count: p.like_count,
                comments: p.comments.into_iter().map(map_comment).collect(),
            })
            .collect();

        Ok(FetchBatch {
            posts,
            warnings: page.warnings,
            synced_post_fresh_keys: std::collections::HashMap::new(),
        })
    }

    fn fetch_post_comments(
        &self,
        source: &SourceConfig,
        post_id: u64,
        delay: Duration,
    ) -> Result<Vec<UnifiedComment>> {
        let sync_cfg = SyncConfig {
            school_id: source.school_id,
            with_comments: true,
            all_comment_pages: true,
            skip_invalid: true,
            delay,
            ..SyncConfig::default()
        };
        let client = XymClient::new(sync_cfg).context("failed to build xym client")?;
        let comments = client
            .fetch_post_comments(post_id)
            .with_context(|| format!("xym fetch_post_comments failed for post_id={post_id}"))?;
        Ok(comments.into_iter().map(map_comment).collect())
    }

    fn list_schools(&self) -> Result<Vec<SchoolInfo>> {
        let client = XymClient::new(SyncConfig::default()).context("failed to build xym client")?;
        let schools = client
            .fetch_schools()
            .context("failed to fetch school list from Campus Cat")?;
        Ok(schools
            .into_iter()
            .map(|s| SchoolInfo {
                driver: DriverKind::Xym,
                id: s.id,
                name: s.name,
                logo_url: s.logo,
            })
            .collect())
    }
}
