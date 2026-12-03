mod ingest;
mod maintenance;
mod media;
mod ops;
mod post_text;
pub mod replay;
mod schema;
#[cfg(test)]
mod tests;
mod timeline;
mod types;

pub use ingest::PendingChallengeTarget;
pub(crate) use media::fallback_media_url;
pub use ops::{DigestPost, DigestReport, HealthReport, SourceHealth};
pub use timeline::{EventRules, MatchEvidence, TimelineReport};
pub use types::*;

use self::schema::{SHARED_SCHEMA_SQL, ensure_migrations};
use crate::config::StorageConfig;
use anyhow::{Context, Result};
use rusqlite::{Connection, OpenFlags};
use std::sync::{Arc, Mutex};

#[derive(Clone)]
pub struct SqliteStore {
    conn: Arc<Mutex<Connection>>,
    storage: StorageConfig,
}

impl SqliteStore {
    pub fn open(storage: StorageConfig) -> Result<Self> {
        if let Some(parent) = storage.db_path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("failed to create db dir {}", parent.display()))?;
        }
        let conn = Connection::open(&storage.db_path)
            .with_context(|| format!("failed to open SQLite DB {}", storage.db_path.display()))?;
        Self::init_conn(conn, storage)
    }

    pub fn open_read_only(storage: StorageConfig) -> Result<Self> {
        let conn = Connection::open_with_flags(&storage.db_path, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .with_context(|| format!("failed to open SQLite DB {}", storage.db_path.display()))?;
        conn.busy_timeout(std::time::Duration::from_secs(10))?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
            storage,
        })
    }

    pub(super) fn open_in_memory(storage: StorageConfig) -> Result<Self> {
        let conn = Connection::open_in_memory()?;
        Self::init_conn(conn, storage)
    }

    fn init_conn(conn: Connection, storage: StorageConfig) -> Result<Self> {
        conn.busy_timeout(std::time::Duration::from_secs(10))?;
        conn.execute_batch(SHARED_SCHEMA_SQL)?;
        ensure_migrations(&conn)?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
            storage,
        })
    }

    #[must_use]
    pub fn storage(&self) -> &StorageConfig {
        &self.storage
    }

    fn with_conn<F, R>(&self, f: F) -> Result<R>
    where
        F: FnOnce(&mut Connection) -> Result<R>,
    {
        let mut guard = self
            .conn
            .lock()
            .map_err(|_| anyhow::anyhow!("sqlite mutex poisoned"))?;
        f(&mut guard)
    }

    /// Ensure any in-flight SQLite transaction finishes and run a passive WAL checkpoint.
    pub fn flush_checkpoint(&self) -> Result<()> {
        self.with_conn(|conn| {
            let _ = conn.execute_batch("PRAGMA wal_checkpoint(PASSIVE);");
            Ok(())
        })
    }
}
