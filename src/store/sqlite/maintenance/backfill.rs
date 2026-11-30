use crate::media::LocalizedMedia;
use crate::store::sqlite::media::{
    blob_exists, external_media_url, local_blob_cid, resolve_post_image, resolve_profile_media,
};
use crate::store::sqlite::types::StoredImage;
use crate::store::sqlite::{BackfillReport, MediaAuditReport, SqliteStore};
use anyhow::Result;
use rusqlite::{TransactionBehavior, params};
use std::collections::{BTreeSet, HashMap};

impl SqliteStore {
    /// Collect every legacy external media URL that still needs localization.
    /// Already-local CID references are ignored.
    pub fn legacy_media_urls(&self) -> Result<Vec<String>> {
        self.with_conn(|conn| {
            let mut urls = BTreeSet::new();

            let mut post_stmt = conn.prepare(
                "SELECT uri, images_json FROM posts WHERE images_json NOT IN ('[]', '')",
            )?;
            let posts = post_stmt
                .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
                .filter_map(std::result::Result::ok);
            for (uri, images_json) in posts {
                let images: Vec<StoredImage> = serde_json::from_str(&images_json).unwrap_or_default();
                for image in images {
                    if image
                        .cid
                        .as_deref()
                        .is_some_and(|cid| blob_exists(conn, cid))
                    {
                        continue;
                    }
                    if let Some(url) = external_media_url(&image.url, &self.storage) {
                        urls.insert(url);
                    } else if image.cid.is_none() {
                        tracing::warn!("Post {uri} has a media entry with no external URL and no local CID");
                    }
                }
            }

            let mut user_stmt =
                conn.prepare("SELECT did, avatar_url, banner_url FROM users")?;
            let users = user_stmt
                .query_map([], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, Option<String>>(1)?,
                        r.get::<_, Option<String>>(2)?,
                    ))
                })?
                .filter_map(std::result::Result::ok);
            for (did, avatar, banner) in users {
                for (kind, raw) in [("avatar", avatar), ("banner", banner)] {
                    let Some(raw) = raw else { continue };
                    if local_blob_cid(&raw, &self.storage)
                        .is_some_and(|cid| blob_exists(conn, &cid))
                    {
                        continue;
                    }
                    if let Some(url) = external_media_url(&raw, &self.storage) {
                        urls.insert(url);
                    } else {
                        tracing::warn!("User {did} has a non-local {kind} reference that cannot be backfilled");
                    }
                }
            }

            let mut ext_stmt = conn.prepare(
                "SELECT platform, external_uid, last_ext_avatar FROM external_identities",
            )?;
            let ext_rows = ext_stmt
                .query_map([], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, Option<String>>(2)?,
                    ))
                })?
                .filter_map(std::result::Result::ok);
            for (platform, uid, avatar) in ext_rows {
                let Some(raw) = avatar else { continue };
                if local_blob_cid(&raw, &self.storage).is_some_and(|cid| blob_exists(conn, &cid)) {
                    continue;
                }
                if let Some(url) = external_media_url(&raw, &self.storage) {
                    urls.insert(url);
                } else {
                    tracing::warn!(
                        "External identity {platform}:{uid} has a non-local avatar that cannot be backfilled"
                    );
                }
            }

            Ok(urls.into_iter().collect())
        })
    }

    /// Rewrite all stored media references to local blob URLs/CIDs. Anything that
    /// cannot be resolved from `media_map` or an existing local blob is dropped.
    #[allow(clippy::too_many_lines)]
    pub fn apply_media_backfill(
        &self,
        media_map: &HashMap<String, LocalizedMedia>,
    ) -> Result<BackfillReport> {
        let storage = self.storage.clone();
        self.with_conn(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let mut report = BackfillReport::default();

            {
                let mut stmt = tx.prepare(
                    "SELECT uri, images_json FROM posts WHERE images_json NOT IN ('[]', '')",
                )?;
                let rows = stmt
                    .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
                    .filter_map(std::result::Result::ok)
                    .collect::<Vec<_>>();
                drop(stmt);

                for (uri, images_json) in rows {
                    report.posts_scanned += 1;
                    let images: Vec<StoredImage> =
                        serde_json::from_str(&images_json).unwrap_or_default();
                    let mut kept = Vec::with_capacity(images.len());
                    for image in images {
                        let localized = resolve_post_image(&tx, &image, media_map, &storage);
                        match localized {
                            Some(image) => kept.push(image),
                            None => report.images_dropped += 1,
                        }
                    }
                    report.images_kept += kept.len();
                    let next_json =
                        serde_json::to_string(&kept).unwrap_or_else(|_| "[]".to_owned());
                    if next_json != images_json {
                        tx.execute(
                            "UPDATE posts SET images_json = ?1 WHERE uri = ?2",
                            params![next_json, uri],
                        )?;
                        report.posts_updated += 1;
                    }
                }
            }

            {
                let mut stmt = tx.prepare("SELECT did, avatar_url, banner_url FROM users")?;
                let rows = stmt
                    .query_map([], |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, Option<String>>(1)?,
                            r.get::<_, Option<String>>(2)?,
                        ))
                    })?
                    .filter_map(std::result::Result::ok)
                    .collect::<Vec<_>>();
                drop(stmt);

                for (did, avatar, banner) in rows {
                    report.users_scanned += 1;
                    let next_avatar =
                        resolve_profile_media(&tx, avatar.as_deref(), media_map, &storage);
                    let next_banner =
                        resolve_profile_media(&tx, banner.as_deref(), media_map, &storage);
                    if avatar.is_some() && next_avatar.is_none() {
                        report.avatars_dropped += 1;
                    }
                    if banner.is_some() && next_banner.is_none() {
                        report.banners_dropped += 1;
                    }
                    if avatar != next_avatar || banner != next_banner {
                        tx.execute(
                            "UPDATE users SET avatar_url = ?1, banner_url = ?2 WHERE did = ?3",
                            params![next_avatar, next_banner, did],
                        )?;
                        report.users_updated += 1;
                    }
                }
            }

            {
                let mut stmt = tx.prepare(
                    "SELECT platform, external_uid, last_ext_avatar FROM external_identities",
                )?;
                let rows = stmt
                    .query_map([], |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, Option<String>>(2)?,
                        ))
                    })?
                    .filter_map(std::result::Result::ok)
                    .collect::<Vec<_>>();
                drop(stmt);

                for (platform, uid, avatar) in rows {
                    let next = resolve_profile_media(&tx, avatar.as_deref(), media_map, &storage);
                    if avatar.is_some() && next.is_none() {
                        report.external_avatars_dropped += 1;
                    }
                    if avatar != next {
                        tx.execute(
                            "UPDATE external_identities SET last_ext_avatar = ?1
                             WHERE platform = ?2 AND external_uid = ?3",
                            params![next, platform, uid],
                        )?;
                        report.external_identities_updated += 1;
                    }
                }
            }

            tx.commit()?;
            Ok(report)
        })
    }

    /// Fail-closed audit: any external media URL or missing blob reference is a violation.
    pub fn audit_media(&self) -> Result<MediaAuditReport> {
        let storage = self.storage.clone();
        self.with_conn(|conn| {
            let mut report = MediaAuditReport::default();
            let record = |report: &mut MediaAuditReport, label: String, raw: Option<&str>| {
                let Some(raw) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
                    return;
                };
                report.total_refs += 1;
                if let Some(cid) = local_blob_cid(raw, &storage) {
                    if blob_exists(conn, &cid) {
                        report.local_refs += 1;
                    } else {
                        report.missing_blob_refs.push(format!("{label}: {cid}"));
                    }
                } else if external_media_url(raw, &storage).is_some() {
                    report.external_refs.push(format!("{label}: {raw}"));
                } else {
                    report.missing_blob_refs.push(format!("{label}: {raw}"));
                }
            };

            let mut stmt = conn.prepare(
                "SELECT uri, images_json FROM posts WHERE images_json NOT IN ('[]', '')",
            )?;
            let rows = stmt
                .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
                .filter_map(std::result::Result::ok)
                .collect::<Vec<_>>();
            drop(stmt);
            for (uri, images_json) in rows {
                let images: Vec<StoredImage> =
                    serde_json::from_str(&images_json).unwrap_or_default();
                for (index, image) in images.iter().enumerate() {
                    if let Some(cid) = image.cid.as_deref() {
                        record(&mut report, format!("post {uri} image {index}"), Some(cid));
                    } else {
                        record(
                            &mut report,
                            format!("post {uri} image {index}"),
                            Some(&image.url),
                        );
                    }
                }
            }

            let mut stmt = conn.prepare("SELECT did, avatar_url, banner_url FROM users")?;
            let rows = stmt
                .query_map([], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, Option<String>>(1)?,
                        r.get::<_, Option<String>>(2)?,
                    ))
                })?
                .filter_map(std::result::Result::ok)
                .collect::<Vec<_>>();
            drop(stmt);
            for (did, avatar, banner) in rows {
                record(&mut report, format!("user {did} avatar"), avatar.as_deref());
                record(&mut report, format!("user {did} banner"), banner.as_deref());
            }

            let mut stmt = conn.prepare(
                "SELECT platform, external_uid, last_ext_avatar FROM external_identities",
            )?;
            let rows = stmt
                .query_map([], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, Option<String>>(2)?,
                    ))
                })?
                .filter_map(std::result::Result::ok)
                .collect::<Vec<_>>();
            drop(stmt);
            for (platform, uid, avatar) in rows {
                record(
                    &mut report,
                    format!("external identity {platform}:{uid} avatar"),
                    avatar.as_deref(),
                );
            }

            let mut stmt = conn.prepare("SELECT source_key, avatar_cid FROM sync_sources")?;
            let rows = stmt
                .query_map([], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?))
                })?
                .filter_map(std::result::Result::ok)
                .collect::<Vec<_>>();
            drop(stmt);
            for (key, avatar_cid) in rows {
                let normalized = avatar_cid.as_deref().map(|cid| format!("cid:{cid}"));
                record(
                    &mut report,
                    format!("sync source {key} avatar"),
                    normalized.as_deref(),
                );
            }

            Ok(report)
        })
    }
}
