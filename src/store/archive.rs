use crate::store::sqlite::SqliteStore;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::io::Write;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExportedPost {
    pub uri: String,
    pub cid: String,
    pub source: String,
    pub source_key: Option<String>,
    pub school_id: Option<i64>,
    pub external_id: Option<String>,
    pub author_did: String,
    pub author_handle: String,
    pub author_display_name: Option<String>,
    pub text: String,
    pub images: serde_json::Value,
    pub external_like_count: i64,
    pub created_at: String,
    pub comments: Vec<ExportedComment>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExportedComment {
    pub uri: String,
    pub cid: String,
    pub external_id: Option<String>,
    pub author_did: String,
    pub author_handle: String,
    pub author_display_name: Option<String>,
    pub reply_parent_uri: Option<String>,
    pub text: String,
    pub images: serde_json::Value,
    pub external_like_count: i64,
    pub created_at: String,
}

pub(crate) struct ExportedBlob {
    pub mime_type: String,
    pub size: u64,
    pub path: PathBuf,
}

pub(crate) fn image_cids(images: &serde_json::Value) -> impl Iterator<Item = &str> {
    images
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|image| image.get("cid")?.as_str())
}

/// Export persisted root posts (with their reply trees) to a JSONL file.
pub fn export_to_jsonl(
    store: &SqliteStore,
    source_key: Option<&str>,
    output_path: &Path,
) -> Result<usize> {
    if let Some(parent) = output_path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("failed creating export directory {}", parent.display()))?;
    }
    let posts = store.collect_export_posts(source_key)?;
    let tmp = output_path.with_extension("jsonl.tmp");
    let mut file = std::fs::File::create(&tmp)
        .with_context(|| format!("failed creating temp export file {}", tmp.display()))?;
    for post in &posts {
        let line = serde_json::to_string(post).context("failed serializing exported post")?;
        writeln!(file, "{line}").context("failed writing jsonl line")?;
    }
    file.flush().context("failed flushing jsonl file")?;
    drop(file);
    std::fs::rename(&tmp, output_path)
        .with_context(|| format!("failed renaming export file {}", output_path.display()))?;
    Ok(posts.len())
}
