use anyhow::Result;
use rusqlite::Connection;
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
