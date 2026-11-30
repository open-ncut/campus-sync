mod backfill;

use super::media::resolve_existing_blob_path;
use super::{BlobVerifyReport, PruneReport, SourceStatusRow, SqliteStore, SyncRunRow};
use crate::config::AppConfig;
use crate::store::archive::{ExportedComment, ExportedPost};
use crate::store::cid::cid_from_bytes;
use anyhow::Result;
use chrono::{Duration, Utc};
use rusqlite::{OptionalExtension, TransactionBehavior, params};
use std::collections::HashMap;

impl SqliteStore {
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
