use crate::config::{DriverKind, SourceConfig};
use crate::driver::{
    FetchBatch, FetchOptions, SchoolInfo, SourceDriver, UnifiedComment, UnifiedPost,
};
use anyhow::{Context, Result};
use dlxy_reader::{SyncConfig, XiaoquanClient};
use std::collections::HashMap;
use std::num::NonZeroUsize;
use std::time::Duration;

pub struct DlxyDriver;

fn map_comment(c: dlxy_reader::Comment) -> UnifiedComment {
    UnifiedComment {
        id: c.id,
        post_id: c.post_id,
        parent_id: c.parent_id,
        reply_to: c.reply_to,
        author: c.author,
        author_id: c.author_id,
        author_avatar: c.author_avatar,
        is_anonymous: c.is_anonymous,
        content: c.content,
        like_count: c.like_count,
        images: c.images,
        created_at: c.created_at,
    }
}

impl SourceDriver for DlxyDriver {
    fn kind(&self) -> DriverKind {
        DriverKind::Dlxy
    }

    fn fetch_batch(&self, source: &SourceConfig, opts: &FetchOptions) -> Result<FetchBatch> {
        let sync_cfg = SyncConfig {
            school_id: source.school_id,
            pages: NonZeroUsize::new(opts.pages.max(1)).unwrap_or(NonZeroUsize::MIN),
            with_comments: opts.with_comments,
            all_comment_pages: opts.all_comment_pages,
            known_post_fresh_keys: opts.known_post_fresh_keys.clone(),
            skip_invalid: true,
            delay: opts.delay,
            token: source.token.clone(),
            ..SyncConfig::default()
        };

        let client = XiaoquanClient::new(sync_cfg).context("failed to build dlxy client")?;
        let page = client
            .fetch_timeline(None, opts.since_id)
            .with_context(|| {
                format!(
                    "dlxy fetch_timeline failed for school_id={}",
                    source.school_id
                )
            })?;

        let mut synced_post_fresh_keys = HashMap::new();
        if opts.with_comments && opts.all_comment_pages {
            for p in &page.posts {
                if p.fresh_key <= 0 {
                    continue;
                }
                let Ok(post_id) = p.id.parse::<u64>() else {
                    continue;
                };
                let marker = format!("post id={post_id}");
                if page.warnings.iter().any(|w| w.contains(&marker)) {
                    continue;
                }
                synced_post_fresh_keys.insert(post_id, p.fresh_key);
            }
        }

        let posts = page
            .posts
            .into_iter()
            .map(|p| UnifiedPost {
                id: p.id,
                driver: DriverKind::Dlxy,
                school_id: source.school_id,
                author: p.author,
                author_id: p.author_id,
                author_avatar: p.author_avatar,
                is_anonymous: p.is_anonymous,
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
            synced_post_fresh_keys,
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
            token: source.token.clone(),
            ..SyncConfig::default()
        };
        let client = XiaoquanClient::new(sync_cfg).context("failed to build dlxy client")?;
        let fk = client
            .fetch_post_freshkey(post_id)
            .with_context(|| format!("dlxy fetch_post_freshkey failed for post_id={post_id}"))?;
        let comments = client
            .fetch_post_comments(post_id, fk.fresh_key)
            .with_context(|| format!("dlxy fetch_post_comments failed for post_id={post_id}"))?;
        Ok(comments.into_iter().map(map_comment).collect())
    }

    fn list_schools(&self) -> Result<Vec<SchoolInfo>> {
        // dlxy-reader does not currently expose an upstream school-listing API;
        // return the verified NCUT entry.
        Ok(vec![SchoolInfo {
            driver: DriverKind::Dlxy,
            id: dlxy_reader::DEFAULT_SCHOOL_ID,
            name: "北方工业大学".to_owned(),
            logo_url: None,
        }])
    }
}
