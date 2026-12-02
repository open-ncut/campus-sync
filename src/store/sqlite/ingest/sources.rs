use crate::config::{AppConfig, SourceConfig};
use crate::store::sqlite::{IngestStats, SqliteStore};
use anyhow::Result;
use chrono::Utc;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use std::collections::{HashMap, HashSet};

impl SqliteStore {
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
                        avatar_cid = CASE
                            WHEN excluded.avatar_cid IS NOT NULL AND excluded.avatar_cid NOT LIKE 'http%' THEN excluded.avatar_cid
                            WHEN sync_sources.avatar_cid IS NULL THEN excluded.avatar_cid
                            WHEN sync_sources.avatar_cid LIKE 'http%' THEN COALESCE(excluded.avatar_cid, sync_sources.avatar_cid)
                            ELSE sync_sources.avatar_cid
                        END,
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
