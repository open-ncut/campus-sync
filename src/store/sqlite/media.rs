use super::SqliteStore;
use super::types::{
    MediaFailureCount, MediaFailureRow, MediaFailureSummary, MediaSummary, StoredImage,
};
use crate::config::StorageConfig;
use crate::media::{LocalizedMedia, MediaFailure};
use anyhow::Result;
use chrono::{Duration, Utc};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

const MAX_EMBED_IMAGES: usize = 4;

impl SqliteStore {
    pub fn lookup_media_cache(&self, urls: &[String]) -> Result<HashMap<String, LocalizedMedia>> {
        if urls.is_empty() {
            return Ok(HashMap::new());
        }
        self.with_conn(|conn| {
            let mut out = HashMap::new();
            let mut stmt = conn.prepare(
                "SELECT m.url, m.cid, m.mime_type, m.size, m.width, m.height, b.file_path
                 FROM media_cache m
                 JOIN blobs b ON b.cid = m.cid
                 WHERE m.url = ?1",
            )?;
            for url in urls {
                let trimmed = url.trim();
                if trimmed.is_empty() || out.contains_key(trimmed) {
                    continue;
                }
                if let Some(item) = stmt
                    .query_row(params![trimmed], |r| {
                        let stored_path: String = r.get(6)?;
                        let cid: String = r.get(1)?;
                        let path =
                            resolve_existing_blob_path(&stored_path, &self.storage.blob_dir, &cid);
                        Ok(LocalizedMedia {
                            url: r.get(0)?,
                            cid,
                            mime_type: r.get(2)?,
                            size: r.get::<_, i64>(3)? as usize,
                            width: r.get::<_, Option<i64>>(4)?.map(|v| v as u32),
                            height: r.get::<_, Option<i64>>(5)?.map(|v| v as u32),
                            file_path: path,
                            from_cache: true,
                        })
                    })
                    .optional()?
                {
                    out.insert(trimmed.to_owned(), item);
                }
            }
            Ok(out)
        })
    }

    /// Return the negative-cache entries for `urls` that are still inside their cooldown window.
    pub fn active_media_failures(
        &self,
        urls: &[String],
    ) -> Result<HashMap<String, MediaFailureRow>> {
        if urls.is_empty() {
            return Ok(HashMap::new());
        }
        let now = Utc::now().to_rfc3339();
        self.with_conn(|conn| {
            let mut out = HashMap::new();
            let mut stmt = conn.prepare(
                "SELECT url, source_key, error, permanent, attempts,
                        first_seen_at, last_tried_at, retry_after
                 FROM media_failures
                 WHERE url = ?1 AND retry_after > ?2",
            )?;
            for url in urls {
                let trimmed = url.trim();
                if trimmed.is_empty() || out.contains_key(trimmed) {
                    continue;
                }
                if let Some(row) = stmt
                    .query_row(params![trimmed, now], |r| {
                        Ok(MediaFailureRow {
                            url: r.get(0)?,
                            source_key: r.get(1)?,
                            error: r.get(2)?,
                            permanent: r.get::<_, i64>(3)? != 0,
                            attempts: r.get(4)?,
                            first_seen_at: r.get(5)?,
                            last_tried_at: r.get(6)?,
                            retry_after: r.get(7)?,
                        })
                    })
                    .optional()?
                {
                    out.insert(trimmed.to_owned(), row);
                }
            }
            Ok(out)
        })
    }

    /// Record failed media downloads in the negative cache, extending cooldowns and attempts.
    pub fn record_media_failures(
        &self,
        source_key: Option<&str>,
        failures: &[MediaFailure],
    ) -> Result<()> {
        if failures.is_empty() {
            return Ok(());
        }
        let now = Utc::now();
        let now_str = now.to_rfc3339();
        self.with_conn(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            for failure in failures {
                let url = failure.url.trim();
                if url.is_empty() {
                    continue;
                }
                let retry_after =
                    (now + Duration::seconds(failure.cooldown_secs.max(0))).to_rfc3339();
                tx.execute(
                    "INSERT INTO media_failures (
                        url, source_key, error, permanent, attempts,
                        first_seen_at, last_tried_at, retry_after
                     ) VALUES (?1, ?2, ?3, ?4, 1, ?5, ?5, ?6)
                     ON CONFLICT(url) DO UPDATE SET
                        source_key = COALESCE(excluded.source_key, media_failures.source_key),
                        error = excluded.error,
                        permanent = excluded.permanent,
                        attempts = media_failures.attempts + 1,
                        last_tried_at = excluded.last_tried_at,
                        retry_after = excluded.retry_after",
                    params![
                        url,
                        source_key,
                        failure.error,
                        i64::from(failure.permanent),
                        now_str,
                        retry_after,
                    ],
                )?;
            }
            tx.commit()?;
            Ok(())
        })
    }

    pub fn media_failure_summary(&self) -> Result<MediaFailureSummary> {
        let now = Utc::now().to_rfc3339();
        self.with_conn(|conn| {
            let total = conn.query_row("SELECT COUNT(*) FROM media_failures", [], |r| r.get(0))?;
            let active = conn.query_row(
                "SELECT COUNT(*) FROM media_failures WHERE retry_after > ?1",
                params![now],
                |r| r.get(0),
            )?;
            let mut stmt = conn.prepare(
                "SELECT source_key, COUNT(*)
                 FROM media_failures
                 WHERE retry_after > ?1
                 GROUP BY source_key
                 ORDER BY COUNT(*) DESC, source_key",
            )?;
            let by_source = stmt
                .query_map(params![now], |r| {
                    Ok(MediaFailureCount {
                        source_key: r.get(0)?,
                        count: r.get(1)?,
                    })
                })?
                .filter_map(std::result::Result::ok)
                .collect();
            Ok(MediaFailureSummary {
                total,
                active,
                by_source,
            })
        })
    }

    /// List negative-cache entries, optionally including expired ones and filtering by source.
    pub fn list_media_failures(
        &self,
        include_expired: bool,
        source_key: Option<&str>,
        limit: usize,
    ) -> Result<Vec<MediaFailureRow>> {
        let now = Utc::now().to_rfc3339();
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT url, source_key, error, permanent, attempts,
                        first_seen_at, last_tried_at, retry_after
                 FROM media_failures
                 WHERE (?1 = 1 OR retry_after > ?2)
                   AND (?3 IS NULL OR source_key = ?3)
                 ORDER BY retry_after DESC, url
                 LIMIT ?4",
            )?;
            let rows = stmt
                .query_map(
                    params![
                        i64::from(include_expired),
                        now,
                        source_key,
                        limit.max(1) as i64,
                    ],
                    |r| {
                        Ok(MediaFailureRow {
                            url: r.get(0)?,
                            source_key: r.get(1)?,
                            error: r.get(2)?,
                            permanent: r.get::<_, i64>(3)? != 0,
                            attempts: r.get(4)?,
                            first_seen_at: r.get(5)?,
                            last_tried_at: r.get(6)?,
                            retry_after: r.get(7)?,
                        })
                    },
                )?
                .filter_map(std::result::Result::ok)
                .collect();
            Ok(rows)
        })
    }

    /// Clear negative-cache entries (all sources, or a single source). Returns rows removed.
    pub fn clear_media_failures(&self, source_key: Option<&str>) -> Result<usize> {
        self.with_conn(|conn| {
            let removed = conn.execute(
                "DELETE FROM media_failures WHERE (?1 IS NULL OR source_key = ?1)",
                params![source_key],
            )?;
            Ok(removed)
        })
    }

    pub fn persist_localized_media(&self, items: &HashMap<String, LocalizedMedia>) -> Result<()> {
        if items.is_empty() {
            return Ok(());
        }
        let new_items: Vec<&LocalizedMedia> = items.values().filter(|m| !m.from_cache).collect();
        let now = Utc::now().to_rfc3339();
        let uploader = format!("did:web:{}", self.storage.domain);
        self.with_conn(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            // Any URL that resolves to a local blob leaves the negative cache, even if the
            // blob itself was a cache hit.
            for m in items.values() {
                tx.execute(
                    "DELETE FROM media_failures WHERE url = ?1",
                    params![m.url.trim()],
                )?;
            }
            for m in new_items {
                let path_str = m.file_path.to_string_lossy().to_string();
                tx.execute(
                    "INSERT OR IGNORE INTO blobs (cid, mime_type, size, file_path, uploader_did, created_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    params![m.cid, m.mime_type, m.size as i64, path_str, uploader, now],
                )?;
                tx.execute(
                    "INSERT INTO media_cache (url, cid, mime_type, size, width, height, downloaded_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                     ON CONFLICT(url) DO UPDATE SET
                        cid = excluded.cid,
                        mime_type = excluded.mime_type,
                        size = excluded.size,
                        width = COALESCE(excluded.width, media_cache.width),
                        height = COALESCE(excluded.height, media_cache.height),
                        downloaded_at = excluded.downloaded_at",
                    params![
                        m.url,
                        m.cid,
                        m.mime_type,
                        m.size as i64,
                        m.width.map(i64::from),
                        m.height.map(i64::from),
                        now,
                    ],
                )?;
            }
            tx.commit()?;
            Ok(())
        })
    }

    pub fn media_summary(&self) -> Result<MediaSummary> {
        self.with_conn(|conn| {
            let (total_blobs, total_bytes): (i64, i64) = conn.query_row(
                "SELECT COUNT(*), COALESCE(SUM(size), 0) FROM blobs",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            let cached_urls: i64 =
                conn.query_row("SELECT COUNT(*) FROM media_cache", [], |r| r.get(0))?;
            Ok(MediaSummary {
                total_blobs,
                cached_urls,
                total_bytes,
            })
        })
    }
}

pub(super) fn resolve_existing_blob_path(stored_path: &str, blob_dir: &Path, cid: &str) -> PathBuf {
    let p = PathBuf::from(stored_path);
    if p.exists() {
        return p;
    }
    blob_dir.join(cid)
}

const ALLOWED_FALLBACK_MEDIA_HOSTS: &[&str] = &["img.xiaoyuancat.com"];

/// Return a strictly whitelisted external image URL when local blob download fails.
///
/// Only `https://img.xiaoyuancat.com/<path>` URLs without userinfo, explicit port,
/// query string, fragment, or path traversal are permitted.
pub(crate) fn fallback_media_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.contains(['?', '#']) || trimmed.chars().any(char::is_control) {
        return None;
    }
    let rest = trimmed.strip_prefix("https://")?;
    let (authority, path_rest) = rest.split_once('/')?;
    if authority.is_empty()
        || authority.contains(['@', ':'])
        || !ALLOWED_FALLBACK_MEDIA_HOSTS
            .iter()
            .any(|allowed| authority.eq_ignore_ascii_case(allowed))
    {
        return None;
    }
    if path_rest.is_empty()
        || path_rest.chars().any(char::is_whitespace)
        || path_rest
            .split('/')
            .any(|seg| seg.is_empty() || seg == "." || seg == "..")
    {
        return None;
    }
    Some(format!(
        "https://{}/{}",
        authority.to_ascii_lowercase(),
        path_rest
    ))
}

pub(super) fn build_stored_images(
    urls: &[String],
    media_map: &HashMap<String, LocalizedMedia>,
) -> Vec<StoredImage> {
    urls.iter()
        .take(MAX_EMBED_IMAGES)
        .filter_map(|url| {
            let trimmed = url.trim();
            if let Some(local) = media_map.get(trimmed) {
                return Some(StoredImage {
                    url: String::new(),
                    alt: String::new(),
                    cid: Some(local.cid.clone()),
                    width: local.width,
                    height: local.height,
                });
            }
            let fallback = fallback_media_url(trimmed)?;
            Some(StoredImage {
                url: fallback,
                alt: String::new(),
                cid: None,
                width: None,
                height: None,
            })
        })
        .collect()
}

pub(super) fn resolve_avatar_url(
    raw: Option<&str>,
    media_map: &HashMap<String, LocalizedMedia>,
) -> Option<String> {
    let url = raw.map(str::trim).filter(|s| !s.is_empty())?;
    if let Some(local) = media_map.get(url) {
        return Some(format!("cid:{}", local.cid));
    }
    fallback_media_url(url)
}

pub(super) fn blob_exists(conn: &Connection, cid: &str) -> bool {
    conn.query_row("SELECT 1 FROM blobs WHERE cid = ?1", params![cid], |r| {
        r.get::<_, i64>(0)
    })
    .optional()
    .ok()
    .flatten()
    .is_some()
}

fn proxy_url_param(raw: &str) -> Option<String> {
    let (_, query) = raw.split_once('?')?;
    for pair in query.split('&') {
        let Some((key, value)) = pair.split_once('=') else {
            continue;
        };
        if key == "url" {
            return urlencoding::decode(value)
                .ok()
                .map(std::borrow::Cow::into_owned)
                .filter(|s| !s.trim().is_empty());
        }
    }
    None
}

pub(super) fn external_media_url(raw: &str, storage: &StorageConfig) -> Option<String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    if local_blob_cid(raw, storage).is_some() {
        return None;
    }
    if let Some(inner) = proxy_url_param(raw) {
        return Some(inner);
    }
    if let Some(rest) = raw.strip_prefix("//") {
        return Some(format!("https://{rest}"));
    }
    if raw.starts_with("http://") || raw.starts_with("https://") {
        return Some(raw.to_owned());
    }
    None
}

pub(super) fn local_blob_cid(raw: &str, storage: &StorageConfig) -> Option<String> {
    let raw = raw.trim();
    let raw = raw.split(['?', '#']).next().unwrap_or(raw);
    if raw.len() == 59 && raw.starts_with("bafkrei") {
        return Some(raw.to_owned());
    }
    if let Some(cid) = raw.strip_prefix("cid:") {
        return (!cid.is_empty()).then(|| cid.to_owned());
    }
    if let Some(cid) = raw.strip_prefix("/blobs/") {
        return (!cid.is_empty()).then(|| cid.to_owned());
    }
    let prefix = format!("{}/blobs/", storage.public_url.trim_end_matches('/'));
    raw.strip_prefix(&prefix)
        .filter(|cid| !cid.is_empty())
        .map(ToOwned::to_owned)
}

pub(super) fn resolve_post_image(
    conn: &Connection,
    image: &StoredImage,
    media_map: &HashMap<String, LocalizedMedia>,
    storage: &StorageConfig,
) -> Option<StoredImage> {
    if let Some(cid) = image.cid.as_deref()
        && blob_exists(conn, cid)
    {
        return Some(StoredImage {
            url: String::new(),
            alt: image.alt.clone(),
            cid: Some(cid.to_owned()),
            width: image.width,
            height: image.height,
        });
    }

    let cid = local_blob_cid(&image.url, storage)
        .filter(|cid| blob_exists(conn, cid))
        .or_else(|| {
            let url = external_media_url(&image.url, storage)?;
            let local = media_map.get(&url)?;
            blob_exists(conn, &local.cid).then(|| local.cid.clone())
        })?;

    let localized =
        external_media_url(&image.url, storage).and_then(|url| media_map.get(&url).cloned());
    Some(StoredImage {
        url: String::new(),
        alt: image.alt.clone(),
        cid: Some(cid),
        width: image.width.or(localized.as_ref().and_then(|m| m.width)),
        height: image.height.or(localized.as_ref().and_then(|m| m.height)),
    })
}

pub(super) fn resolve_profile_media(
    conn: &Connection,
    raw: Option<&str>,
    media_map: &HashMap<String, LocalizedMedia>,
    storage: &StorageConfig,
) -> Option<String> {
    let raw = raw.map(str::trim).filter(|s| !s.is_empty())?;
    if let Some(cid) = local_blob_cid(raw, storage) {
        return blob_exists(conn, &cid).then(|| format!("cid:{cid}"));
    }
    let url = external_media_url(raw, storage)?;
    let local = media_map.get(&url)?;
    blob_exists(conn, &local.cid).then(|| format!("cid:{}", local.cid))
}
