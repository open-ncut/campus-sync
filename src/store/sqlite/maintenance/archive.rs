use super::super::SqliteStore;
use super::super::media::local_blob_cid;
use super::resolve_existing_blob_path;
use crate::config::StorageConfig;
use crate::store::archive::{ExportedBlob, ExportedComment, ExportedPost, image_cids};
use crate::store::cid::is_raw_cid;
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OptionalExtension, Row, params};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::iter;

impl SqliteStore {
    pub fn collect_export_posts(&self, source: Option<&str>) -> Result<Vec<ExportedPost>> {
        self.with_conn(|conn| {
            let tx = conn.transaction()?;
            let posts = collect_posts(&tx, source, false, None)?;
            tx.commit()?;
            Ok(posts)
        })
    }

    pub(crate) fn collect_pack_posts(
        &self,
        source: Option<&str>,
        requested: &[String],
    ) -> Result<(Vec<ExportedPost>, BTreeMap<String, ExportedBlob>)> {
        self.with_conn(|conn| {
            let tx = conn.transaction()?;
            let selected = resolve_post_uris(&tx, requested)?;
            let filter = (!selected.is_empty())
                .then(|| serde_json::to_string(&selected))
                .transpose()?;
            let mut posts = collect_posts(&tx, source, true, filter.as_deref())?;
            if !selected.is_empty() {
                let found = posts
                    .iter()
                    .map(|post| post.uri.as_str())
                    .collect::<BTreeSet<_>>();
                if let Some(missing) = selected.iter().find(|uri| !found.contains(uri.as_str())) {
                    anyhow::bail!(
                        "public synchronized root post not found in the selection: {missing}"
                    );
                }
            }

            for post in &mut posts {
                normalize_local_images(&mut post.images, &self.storage);
                for comment in &mut post.comments {
                    normalize_local_images(&mut comment.images, &self.storage);
                }
            }
            let cids = posts
                .iter()
                .flat_map(|post| {
                    iter::once(&post.images).chain(post.comments.iter().map(|reply| &reply.images))
                })
                .flat_map(image_cids)
                .collect::<BTreeSet<_>>();
            let mut blobs = BTreeMap::new();
            {
                let mut query =
                    tx.prepare("SELECT mime_type, size, file_path FROM blobs WHERE cid = ?1")?;
                for cid in cids {
                    ensure!(is_raw_cid(cid), "invalid attachment CID {cid:?}");
                    let blob = query
                        .query_row([cid], |row| {
                            let path: String = row.get(2)?;
                            Ok(ExportedBlob {
                                mime_type: row.get(0)?,
                                size: row.get(1)?,
                                path: resolve_existing_blob_path(
                                    &path,
                                    &self.storage.blob_dir,
                                    cid,
                                ),
                            })
                        })
                        .optional()?
                        .with_context(|| format!("attachment metadata missing for {cid}"))?;
                    blobs.insert(cid.to_owned(), blob);
                }
            }
            tx.commit()?;
            Ok((posts, blobs))
        })
    }
}

fn normalize_local_images(images: &mut Value, storage: &StorageConfig) {
    for image in images.as_array_mut().into_iter().flatten() {
        if image.get("cid").and_then(Value::as_str).is_none()
            && let Some(cid) = image
                .get("url")
                .and_then(Value::as_str)
                .and_then(|url| local_blob_cid(url, storage))
        {
            image["cid"] = cid.into();
        }
    }
}

fn resolve_post_uris(conn: &Connection, requested: &[String]) -> Result<BTreeSet<String>> {
    let mut query = conn
        .prepare("SELECT COALESCE((SELECT new_uri FROM uri_redirects WHERE old_uri = ?1), ?1)")?;
    requested
        .iter()
        .map(|uri| Ok(query.query_row([uri], |row| row.get(0))?))
        .collect()
}

fn collect_posts(
    conn: &Connection,
    source: Option<&str>,
    mirrored_only: bool,
    selected_json: Option<&str>,
) -> Result<Vec<ExportedPost>> {
    let mut roots = conn.prepare(
        "SELECT p.uri, p.cid, p.source, p.source_key, p.school_id, p.external_id,
                p.author_did, u.handle, u.display_name, p.text, p.images_json,
                p.external_like_count, p.created_at
         FROM posts p
         JOIN users u ON u.did = p.author_did
         WHERE p.reply_parent_uri IS NULL
           AND (?1 IS NULL OR p.source_key = ?1)
           AND (NOT ?2 OR (p.source != 'local' AND u.lifecycle_state IN ('active', 'shadow')))
           AND (?3 IS NULL OR p.uri IN (SELECT value FROM json_each(?3)))
         ORDER BY p.created_at DESC, p.uri",
    )?;
    let mut comments = conn.prepare(
        "SELECT p.uri, p.cid, p.external_id, p.author_did, u.handle, u.display_name,
                p.reply_parent_uri, p.text, p.images_json, p.external_like_count, p.created_at
         FROM posts p
         JOIN users u ON u.did = p.author_did
         WHERE p.reply_root_uri = ?1
           AND (NOT ?2 OR (p.source != 'local' AND u.lifecycle_state IN ('active', 'shadow')))
         ORDER BY p.created_at ASC, p.uri",
    )?;

    let mut posts = roots
        .query_map(params![source, mirrored_only, selected_json], read_post)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for post in &mut posts {
        post.comments = comments
            .query_map(params![post.uri, mirrored_only], read_comment)?
            .collect::<rusqlite::Result<_>>()?;
    }
    Ok(posts)
}

fn read_post(row: &Row<'_>) -> rusqlite::Result<ExportedPost> {
    Ok(ExportedPost {
        uri: row.get(0)?,
        cid: row.get(1)?,
        source: row.get(2)?,
        source_key: row.get(3)?,
        school_id: row.get(4)?,
        external_id: row.get(5)?,
        author_did: row.get(6)?,
        author_handle: row.get(7)?,
        author_display_name: row.get(8)?,
        text: row.get(9)?,
        images: read_images(row, 10)?,
        external_like_count: row.get(11)?,
        created_at: row.get(12)?,
        comments: Vec::new(),
    })
}

fn read_comment(row: &Row<'_>) -> rusqlite::Result<ExportedComment> {
    Ok(ExportedComment {
        uri: row.get(0)?,
        cid: row.get(1)?,
        external_id: row.get(2)?,
        author_did: row.get(3)?,
        author_handle: row.get(4)?,
        author_display_name: row.get(5)?,
        reply_parent_uri: row.get(6)?,
        text: row.get(7)?,
        images: read_images(row, 8)?,
        external_like_count: row.get(9)?,
        created_at: row.get(10)?,
    })
}

fn read_images(row: &Row<'_>, index: usize) -> rusqlite::Result<serde_json::Value> {
    let raw: String = row.get(index)?;
    Ok(serde_json::from_str(&raw).unwrap_or_else(|_| serde_json::json!([])))
}
