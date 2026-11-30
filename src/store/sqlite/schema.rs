use super::SqliteStore;
use super::post_text::{CommentText, legacy_post_text};
use anyhow::Result;
use rusqlite::{Connection, Transaction, TransactionBehavior, params};
use serde_json::Value;
use std::borrow::Cow;
use std::collections::HashSet;

pub(super) const SHARED_SCHEMA_SQL: &str = include_str!("schema.sql");

pub(super) fn ensure_migrations(conn: &Connection) -> Result<()> {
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

impl SqliteStore {
    /// Repair stored tags and reply bodies on imported posts once per schema version.
    pub fn repair_imported_post_text(&self) -> Result<usize> {
        self.with_conn(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let updated = backfill_post_text(&tx)?;
            tx.commit()?;
            Ok(updated)
        })
    }
}

pub(super) fn backfill_post_text(tx: &Transaction<'_>) -> rusqlite::Result<usize> {
    if tx.execute(
        "INSERT OR IGNORE INTO sync_migrations(name) VALUES ('mirrored_post_text_v3')",
        [],
    )? == 0
    {
        return Ok(0);
    }

    let mut select = tx.prepare(
        "SELECT rowid, text, facets_json, topic_id IS NOT NULL,
                external_id GLOB source || ':comment:*' AS is_comment
         FROM posts NOT INDEXED
         WHERE rowid >= ?1 AND source IN ('dlxy', 'xym')
           AND (is_comment OR external_id GLOB source || ':post:*')
           AND (instr(text, '#') > 0 OR instr(text, '＃') > 0
                OR (is_comment AND (instr(text, '回复') > 0 OR instr(text, '回覆') > 0)))
         ORDER BY rowid LIMIT 256",
    )?;
    let mut update = tx.prepare("UPDATE posts SET text = ?1, facets_json = ?2 WHERE rowid = ?3")?;
    let mut next_rowid = i64::MIN;
    let mut updated = 0;
    loop {
        let batch = select
            .query_map([next_rowid], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, bool>(3)?,
                    row.get::<_, bool>(4)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;

        for (rowid, original, old_facets, has_topic, is_comment) in &batch {
            if old_facets
                .as_deref()
                .is_some_and(|raw| !only_tag_facets(raw))
            {
                continue;
            }
            let (text, facets) = if *is_comment {
                let rendered = CommentText::from_legacy(original);
                (Cow::Borrowed(rendered.text), rendered.facets_json)
            } else {
                legacy_post_text(original, *has_topic)
            };
            if text != *original || facets != *old_facets {
                updated += update.execute(params![text, facets, rowid])?;
            }
        }

        let Some(next) = batch.last().and_then(|row| row.0.checked_add(1)) else {
            break;
        };
        next_rowid = next;
    }
    Ok(updated)
}

fn only_tag_facets(raw: &str) -> bool {
    serde_json::from_str::<Vec<Value>>(raw).is_ok_and(|facets| {
        facets.iter().all(|facet| {
            facet["features"].as_array().is_some_and(|features| {
                !features.is_empty()
                    && features
                        .iter()
                        .all(|feature| feature["$type"] == "app.bsky.richtext.facet#tag")
            })
        })
    })
}
