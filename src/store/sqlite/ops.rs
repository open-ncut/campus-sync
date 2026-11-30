use super::SqliteStore;
use anyhow::{Result, ensure};
use rusqlite::params;
use serde::Serialize;

#[derive(Debug, Serialize)]
pub struct HealthReport {
    pub healthy: bool,
    pub sources: Vec<SourceHealth>,
}

#[derive(Debug, Serialize)]
pub struct SourceHealth {
    pub source_key: String,
    pub last_synced_at: Option<String>,
    pub age_seconds: Option<i64>,
    pub consecutive_failures: usize,
    pub last_error: Option<String>,
    pub reasons: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct DigestReport {
    pub hours: i64,
    pub source_key: Option<String>,
    pub total_posts: usize,
    pub total_comments: usize,
    pub posts: Vec<DigestPost>,
}

#[derive(Debug, Serialize)]
pub struct DigestPost {
    pub uri: String,
    pub text: String,
    pub source_key: Option<String>,
    pub created_at: String,
    pub score: i64,
}

// The coarse date lets SQLite seek the timestamp index across legacy timezone offsets.
pub(super) const DIGEST_TIME: &str =
    "p.created_at >= coalesce(date(julianday(?1) - ?2 / 24.0 - 1), '')
     AND julianday(p.created_at) BETWEEN julianday(?1) - ?2 / 24.0 AND julianday(?1)";
pub(super) const DIGEST_SOURCE: &str =
    "(?3 IS NULL OR p.source_key = ?3 OR (p.source_key IS NULL AND EXISTS (
         SELECT 1 FROM sync_sources s WHERE s.source_key = ?3
           AND s.driver = p.source AND s.school_id = p.school_id)))";

const SOURCE_HEALTH: &str =
    "SELECT s.source_key, st.last_synced_at, unixepoch('now') - unixepoch(st.last_synced_at),
            st.last_error,
            (SELECT count(*) FROM sync_runs r WHERE r.source_key = s.source_key
             AND r.id > coalesce((SELECT id FROM sync_runs WHERE source_key = s.source_key
                                  AND status = 'ok' ORDER BY id DESC LIMIT 1), 0))
     FROM sync_sources s LEFT JOIN sync_state st ON st.source = s.source_key
     WHERE s.enabled = 1 ORDER BY s.source_key";

impl SqliteStore {
    pub fn health_report(
        &self,
        max_stale_minutes: i64,
        max_consecutive_failures: usize,
    ) -> Result<HealthReport> {
        ensure!(
            max_stale_minutes > 0 && max_consecutive_failures > 0,
            "health thresholds must be positive"
        );
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(SOURCE_HEALTH)?;
            let sources = stmt
                .query_map([], |row| {
                    let age_seconds: Option<i64> = row.get(2)?;
                    let consecutive_failures: usize = row.get(4)?;
                    let mut reasons = Vec::new();
                    match age_seconds {
                        None => reasons.push("Missing sync timestamp".to_owned()),
                        Some(age) if age > max_stale_minutes.saturating_mul(60) => {
                            reasons.push(format!("Last sync was {age} seconds ago"));
                        }
                        _ => {}
                    }
                    if consecutive_failures >= max_consecutive_failures {
                        reasons.push(format!("{consecutive_failures} consecutive failures"));
                    }
                    Ok(SourceHealth {
                        source_key: row.get(0)?,
                        last_synced_at: row.get(1)?,
                        age_seconds,
                        consecutive_failures,
                        last_error: row.get(3)?,
                        reasons,
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(HealthReport {
                healthy: sources.iter().all(|source| source.reasons.is_empty()),
                sources,
            })
        })
    }

    pub fn collect_digest_posts(
        &self,
        hours: i64,
        limit: usize,
        source_key: Option<&str>,
    ) -> Result<DigestReport> {
        ensure!(
            hours > 0 && limit > 0,
            "digest hours and limit must be positive"
        );
        let limit = i64::try_from(limit)?;
        // Anchor both queries to the same instant as well as the same WAL snapshot.
        let end = chrono::Utc::now().to_rfc3339();
        self.with_conn(|conn| {
            let tx = conn.transaction()?;
            let (total_posts, total_comments) = tx.query_row(
                &format!(
                    "SELECT count(*) FILTER (WHERE p.reply_parent_uri IS NULL),
                        count(*) FILTER (WHERE p.reply_parent_uri IS NOT NULL)
                 FROM posts p WHERE {DIGEST_TIME} AND {DIGEST_SOURCE}"
                ),
                params![end, hours, source_key],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            let posts = tx
                .prepare(&format!(
                    "SELECT p.uri, p.text, p.source_key, p.created_at,
                        p.external_like_count + (SELECT count(*) FROM likes WHERE post_uri = p.uri)
                        + 2 * (SELECT count(*) FROM reposts WHERE post_uri = p.uri)
                        + 2 * (SELECT count(*) FROM posts WHERE reply_parent_uri = p.uri) AS score
                 FROM posts p WHERE p.reply_parent_uri IS NULL AND {DIGEST_TIME} AND {DIGEST_SOURCE}
                 ORDER BY score DESC, p.created_at DESC, p.uri DESC LIMIT ?4"
                ))?
                .query_map(params![end, hours, source_key, limit], |row| {
                    Ok(DigestPost {
                        uri: row.get(0)?,
                        text: row.get(1)?,
                        source_key: row.get(2)?,
                        created_at: row.get(3)?,
                        score: row.get(4)?,
                    })
                })?
                .collect::<rusqlite::Result<_>>()?;
            tx.commit()?;
            Ok(DigestReport {
                hours,
                source_key: source_key.map(str::to_owned),
                total_posts,
                total_comments,
                posts,
            })
        })
    }
}
