//! Replay normalized source batches against an isolated SQLite database.

use super::{IngestStats, SqliteStore};
use crate::config::{DriverKind, StorageConfig};
use crate::driver::UnifiedPost;
use crate::media::LocalizedMedia;
use crate::store::cid::is_raw_cid;
use anyhow::{Context, Result, ensure};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::io::BufRead;
use std::path::PathBuf;

const FORMAT_VERSION: u32 = 1;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Header {
    version: u32,
    now: DateTime<Utc>,
    sources: HashMap<String, Source>,
    #[serde(default)]
    media: BTreeMap<String, Image>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Source {
    driver: DriverKind,
    school_id: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Batch {
    source: String,
    posts: Vec<UnifiedPost>,
    #[serde(default)]
    media: BTreeMap<String, Image>,
}

#[derive(Clone, Deserialize, PartialEq, Eq, Serialize)]
struct Image {
    cid: String,
    width: Option<u32>,
    height: Option<u32>,
}

#[derive(Serialize)]
pub struct ReplayReport {
    version: u32,
    now: DateTime<Utc>,
    batches: Vec<BatchReport>,
}

#[derive(Serialize)]
struct BatchReport {
    source: String,
    #[serde(flatten)]
    stats: IngestStats,
    changes: Vec<Record>,
}

#[derive(Clone, PartialEq, Eq, Serialize)]
struct Record {
    external_id: String,
    source_key: String,
    school_id: i64,
    text: String,
    external_like_count: i64,
    created_at: String,
    parent_external_id: Option<String>,
    root_external_id: Option<String>,
    author: Author,
    images: Vec<Image>,
}

#[derive(Clone, PartialEq, Eq, Serialize)]
struct Author {
    #[serde(flatten)]
    identity: Identity,
    display_name: String,
    avatar_cid: Option<String>,
    created_at: String,
}

#[derive(Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Identity {
    External { platform: String, uid: String },
    Anonymous { scope: String },
}

/// Replay the versioned JSONL fixture and return the stored records changed by each batch.
pub fn run(reader: impl BufRead) -> Result<ReplayReport> {
    let mut lines = reader.lines();
    let first = lines.next().context("replay fixture is empty")??;
    let header: Header = serde_json::from_str(&first).context("replay line 1")?;
    ensure!(
        header.version == FORMAT_VERSION,
        "replay line 1: unsupported fixture version {} (expected {FORMAT_VERSION})",
        header.version
    );
    let store = SqliteStore::open_in_memory(StorageConfig::default())?;
    let mut media = HashMap::new();
    add_media(&mut media, header.media).context("replay line 1")?;

    let mut previous = BTreeMap::new();
    let mut batches = Vec::new();
    for (index, line) in lines.enumerate() {
        let replay_line = || -> Result<BatchReport> {
            let batch: Batch = serde_json::from_str(&line?)?;
            let source = header
                .sources
                .get(&batch.source)
                .with_context(|| format!("unknown source {:?}", batch.source))?;
            for post in &batch.posts {
                ensure!(
                    post.driver == source.driver && post.school_id == source.school_id,
                    "post {:?} does not match source {:?}",
                    post.id,
                    batch.source
                );
            }
            add_media(&mut media, batch.media)?;
            let stats = store.ingest_posts_with_clock(
                &batch.source,
                source.driver,
                source.school_id,
                &batch.posts,
                &media,
                || header.now,
            )?;
            let current = read_records(&store)?;
            let changes = current
                .values()
                .filter(|record| previous.get(&record.external_id) != Some(*record))
                .cloned()
                .collect();
            previous = current;
            Ok(BatchReport {
                source: batch.source,
                stats,
                changes,
            })
        };
        batches.push(replay_line().with_context(|| format!("replay line {}", index + 2))?);
    }

    Ok(ReplayReport {
        version: header.version,
        now: header.now,
        batches,
    })
}

fn add_media(
    media: &mut HashMap<String, LocalizedMedia>,
    mappings: BTreeMap<String, Image>,
) -> Result<()> {
    for (url, image) in mappings {
        ensure!(
            !url.is_empty() && url.trim() == url && is_raw_cid(&image.cid),
            "invalid media mapping for {url:?}"
        );
        // Ingest only needs a content identity and dimensions. No blob bytes are read.
        media.insert(
            url.clone(),
            LocalizedMedia {
                url,
                cid: image.cid,
                mime_type: String::new(),
                size: 0,
                file_path: PathBuf::new(),
                width: image.width,
                height: image.height,
                from_cache: true,
            },
        );
    }
    Ok(())
}

fn read_records(store: &SqliteStore) -> Result<BTreeMap<String, Record>> {
    store.with_conn(|conn| {
        let mut stmt = conn.prepare(
            "SELECT p.external_id, p.source_key, p.school_id, p.text, p.external_like_count, p.created_at,
                    parent.external_id AS parent_external_id,
                    root.external_id AS root_external_id, p.images_json,
                    u.display_name, u.avatar_url, u.created_at AS author_created_at,
                    e.platform, e.external_uid, a.scope_key
             FROM posts p
             JOIN users u ON u.did = p.author_did
             LEFT JOIN posts parent ON parent.uri = p.reply_parent_uri
             LEFT JOIN posts root ON root.uri = p.reply_root_uri
             LEFT JOIN external_identities e ON e.shadow_did = u.did
             LEFT JOIN anonymous_mirror_actors a ON a.did = u.did",
        )?;
        let mut records = BTreeMap::new();
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let external_id: String = row.get("external_id")?;
            let identity = match row.get("scope_key")? {
                Some(scope) => Identity::Anonymous { scope },
                None => Identity::External {
                    platform: row.get("platform")?,
                    uid: row.get("external_uid")?,
                },
            };
            let record = Record {
                external_id: external_id.clone(),
                source_key: row.get("source_key")?,
                school_id: row.get("school_id")?,
                text: row.get("text")?,
                external_like_count: row.get("external_like_count")?,
                created_at: row.get("created_at")?,
                parent_external_id: row.get("parent_external_id")?,
                root_external_id: row.get("root_external_id")?,
                images: serde_json::from_str(row.get_ref("images_json")?.as_str()?)?,
                author: Author {
                    identity,
                    display_name: row.get("display_name")?,
                    avatar_cid: row
                        .get::<_, Option<String>>("avatar_url")?
                        .and_then(|url| url.strip_prefix("cid:").map(str::to_owned)),
                    created_at: row.get("author_created_at")?,
                },
            };
            records.insert(external_id, record);
        }
        Ok(records)
    })
}
