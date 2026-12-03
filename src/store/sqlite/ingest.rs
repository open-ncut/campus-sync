mod identity;
mod sources;

use self::identity::{ActorOutcome, resolve_external_actor};
use super::media::{build_stored_images, resolve_avatar_url};
use super::post_text::{CommentText, format_post_text};
use super::schema::backfill_post_text;
use super::{IngestStats, SqliteStore};
use crate::config::{DriverKind, SourceConfig, StorageConfig};
use crate::driver::{UnifiedComment, UnifiedPost};
use crate::media::LocalizedMedia;
use crate::store::cid::cid_from_bytes;
use anyhow::Result;
use chrono::{DateTime, Duration, Utc};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use std::collections::HashMap;

const LABEL_MIRROR_DLXY: &str = "mirror-dlxy";
const LABEL_MIRROR_XYM: &str = "mirror-xym";
const LABEL_ANON_MIRROR: &str = "anon-mirror";
const LABEL_SYNCED_DLXY: &str = "synced-dlxy";
const LABEL_SYNCED_XYM: &str = "synced-xym";

impl SqliteStore {
    pub fn ingest_posts(
        &self,
        source_key: &str,
        source_cfg: &SourceConfig,
        posts: &[UnifiedPost],
        media_map: &HashMap<String, LocalizedMedia>,
    ) -> Result<IngestStats> {
        self.ingest_posts_with_clock(
            source_key,
            source_cfg.driver,
            source_cfg.school_id,
            posts,
            media_map,
            Utc::now,
        )
    }

    #[allow(clippy::too_many_lines)]
    pub(super) fn ingest_posts_with_clock(
        &self,
        source_key: &str,
        driver: DriverKind,
        school_id: u64,
        posts: &[UnifiedPost],
        media_map: &HashMap<String, LocalizedMedia>,
        clock: impl Fn() -> DateTime<Utc>,
    ) -> Result<IngestStats> {
        let platform = driver.as_str();
        let school_id = school_id as i64;
        let storage = self.storage.clone();

        self.with_conn(|conn| {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            backfill_post_text(&tx)?;
            let now = clock().to_rfc3339();
            let now = now.as_str();
            let mut stats = IngestStats::default();

            for post in posts {
                let ext_id = format!("{platform}:post:{}", post.id);
                if is_external_item_suppressed(&tx, &ext_id) {
                    continue;
                }
                let created_at = post.created_at.to_rfc3339();
                let resolved_avatar =
                    resolve_avatar_url(post.author_avatar.as_deref(), media_map);

                let (author_did, author_is_claimed) = match resolve_external_actor(
                    &tx,
                    &storage,
                    platform,
                    post.author_id,
                    post.is_anonymous,
                    &post.id,
                    &post.author,
                    resolved_avatar.as_deref(),
                    &created_at,
                    now,
                ) {
                    ActorOutcome::Skip => continue,
                    ActorOutcome::Actor {
                        did,
                        is_claimed_owner,
                    } => (did, is_claimed_owner),
                };

                let rkey = format!("{platform}{}", post.id);
                let candidate_post_uri = format!("at://{author_did}/app.bsky.feed.post/{rkey}");
                let (text, facets_json) = format_post_text(post);
                let candidate_post_cid =
                    cid_from_bytes(format!("{candidate_post_uri}:{text}").as_bytes());
                let images = build_stored_images(&post.images, media_map);
                let images_json = serde_json::to_string(&images).unwrap_or_else(|_| "[]".into());

                let (post_uri, post_cid) = match tx.query_row(
                    "INSERT INTO posts (
                        uri, rkey, cid, author_did, text, images_json, facets_json,
                        source, school_id, source_key, external_id, topic_id, external_like_count, created_at
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)
                     ON CONFLICT(external_id) DO UPDATE SET
                        text = excluded.text,
                        images_json = excluded.images_json,
                        facets_json = excluded.facets_json,
                        topic_id = excluded.topic_id,
                        school_id = COALESCE(excluded.school_id, posts.school_id),
                        source_key = COALESCE(excluded.source_key, posts.source_key),
                        external_like_count = excluded.external_like_count
                     RETURNING uri, cid",
                    params![
                        candidate_post_uri,
                        rkey,
                        candidate_post_cid,
                        author_did,
                        text,
                        images_json,
                        facets_json,
                        platform,
                        school_id,
                        source_key,
                        ext_id,
                        post.topic_id.map(|v| v as i64),
                        post.like_count as i64,
                        created_at,
                    ],
                    |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
                ) {
                    Ok(canonical) => {
                        stats.posts_upserted += 1;
                        if author_is_claimed
                            && let Some(lbl) = synced_post_label(platform)
                        {
                            emit_label(&tx, &storage, &canonical.0, Some(&canonical.1), lbl, now);
                        }
                        canonical
                    }
                    Err(e) => {
                        tracing::warn!("Failed to upsert {source_key} post {}: {e}", post.id);
                        continue;
                    }
                };

                let mut comment_refs: HashMap<String, (String, String)> = HashMap::new();
                for comment in &post.comments {
                    if is_challenge_comment(&comment.content) {
                        record_challenge_verification(
                            &tx,
                            platform,
                            comment,
                            &clock().to_rfc3339(),
                        )?;
                        continue;
                    }
                    let c_ext_id = format!("{platform}:comment:{}", comment.id);
                    if is_external_item_suppressed(&tx, &c_ext_id) {
                        continue;
                    }
                    let c_created_at = comment.created_at.to_rfc3339();
                    let c_avatar =
                        resolve_avatar_url(comment.author_avatar.as_deref(), media_map);
                    let (c_author_did, c_author_is_claimed) = match resolve_external_actor(
                        &tx,
                        &storage,
                        platform,
                        comment.author_id,
                        comment.is_anonymous,
                        &post.id,
                        &comment.author,
                        c_avatar.as_deref(),
                        &c_created_at,
                        now,
                    ) {
                        ActorOutcome::Skip => continue,
                        ActorOutcome::Actor {
                            did,
                            is_claimed_owner,
                        } => (did, is_claimed_owner),
                    };

                    let c_rkey = format!("{platform}c{}", comment.id);
                    let c_uri = format!("at://{c_author_did}/app.bsky.feed.post/{c_rkey}");
                    let CommentText {
                        text: c_text,
                        facets_json,
                    } = CommentText::from_source(&comment.content, comment.reply_to.as_deref());
                    let c_cid = cid_from_bytes(format!("{c_uri}:{c_text}").as_bytes());
                    let c_images = build_stored_images(&comment.images, media_map);
                    let c_images_json =
                        serde_json::to_string(&c_images).unwrap_or_else(|_| "[]".into());

                    let (parent_uri, parent_cid) = if let Some(parent_id) = &comment.parent_id {
                        if let Some(found) = comment_refs.get(parent_id) {
                            found.clone()
                        } else {
                            let parent_ext_id = format!("{platform}:comment:{parent_id}");
                            tx.query_row(
                                "SELECT uri, cid FROM posts WHERE external_id = ?1",
                                params![parent_ext_id],
                                |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
                            )
                            .optional()?
                            .unwrap_or_else(|| (post_uri.clone(), post_cid.clone()))
                        }
                    } else {
                        (post_uri.clone(), post_cid.clone())
                    };

                    if let Ok(canonical_c) = tx.query_row(
                        "INSERT INTO posts (
                            uri, rkey, cid, author_did, text, images_json, facets_json,
                            reply_root_uri, reply_root_cid, reply_parent_uri, reply_parent_cid,
                            source, school_id, source_key, external_id, external_like_count, created_at
                         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17)
                         ON CONFLICT(external_id) DO UPDATE SET
                            text = excluded.text,
                            images_json = excluded.images_json,
                            facets_json = excluded.facets_json,
                            school_id = COALESCE(excluded.school_id, posts.school_id),
                            source_key = COALESCE(excluded.source_key, posts.source_key),
                            reply_parent_uri = excluded.reply_parent_uri,
                            reply_parent_cid = excluded.reply_parent_cid,
                            external_like_count = excluded.external_like_count
                         RETURNING uri, cid",
                        params![
                            c_uri,
                            c_rkey,
                            c_cid,
                            c_author_did,
                            c_text,
                            c_images_json,
                            facets_json,
                            post_uri,
                            post_cid,
                            parent_uri,
                            parent_cid,
                            platform,
                            school_id,
                            source_key,
                            c_ext_id,
                            comment.like_count as i64,
                            c_created_at,
                        ],
                        |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
                    ) {
                        stats.comments_upserted += 1;
                        if c_author_is_claimed
                            && let Some(lbl) = synced_post_label(platform)
                        {
                            emit_label(&tx, &storage, &canonical_c.0, Some(&canonical_c.1), lbl, now);
                        }
                        comment_refs.insert(comment.id.clone(), canonical_c);
                    }
                }
            }

            tx.commit()?;
            Ok(stats)
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingChallengeTarget {
    pub platform: String,
    pub target_post_id: String,
    pub source_key: Option<String>,
}

impl SqliteStore {
    /// Return distinct `(platform, target_post_id)` pairs that currently have an
    /// unexpired, unverified `pending` claim challenge.
    pub fn list_pending_challenge_targets(&self) -> Result<Vec<PendingChallengeTarget>> {
        let now = Utc::now().to_rfc3339();
        self.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT DISTINCT c.platform, TRIM(c.target_post_id), p.source_key
                 FROM claim_challenges c
                 LEFT JOIN posts p
                   ON p.external_id = c.platform || ':post:' || TRIM(c.target_post_id)
                  AND p.reply_parent_uri IS NULL
                 WHERE c.status = 'pending'
                   AND c.expires_at > ?1
                   AND c.target_post_id IS NOT NULL
                   AND TRIM(c.target_post_id) != ''
                   AND NOT EXISTS (
                       SELECT 1 FROM claim_verifications v
                       WHERE v.challenge_id = c.id AND v.verified = 1
                   )
                 ORDER BY c.platform, TRIM(c.target_post_id)",
            )?;
            let rows = stmt
                .query_map(params![now], |r| {
                    Ok(PendingChallengeTarget {
                        platform: r.get(0)?,
                        target_post_id: r.get(1)?,
                        source_key: r.get(2)?,
                    })
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            Ok(rows)
        })
    }

    /// Inspect directly fetched comments for a target post and record proof for
    /// any matching pending claim challenges without ingesting the comments into
    /// the public timeline.
    pub fn record_challenge_comments(
        &self,
        platform: &str,
        comments: &[UnifiedComment],
    ) -> Result<usize> {
        let now = Utc::now().to_rfc3339();
        self.with_conn(|conn| {
            let tx = conn.transaction()?;
            let mut verified = 0usize;
            for comment in comments {
                if is_challenge_comment(&comment.content) {
                    verified += record_challenge_verification(&tx, platform, comment, &now)?;
                }
            }
            tx.commit()?;
            Ok(verified)
        })
    }
}

fn is_challenge_comment(text: &str) -> bool {
    let bytes = text.as_bytes();
    if bytes.len() < 8 {
        return false;
    }
    for i in 0..=bytes.len().saturating_sub(8) {
        if bytes[i] == b'O' && bytes[i + 1] == b'C' && bytes[i + 2] == b'-' {
            let boundary_before = i == 0 || !bytes[i - 1].is_ascii_alphanumeric();
            if !boundary_before {
                continue;
            }
            let code_len = bytes[i + 3..]
                .iter()
                .take_while(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
                .count();
            if (5..=12).contains(&code_len) {
                let after = i + 3 + code_len;
                let boundary_after = after == bytes.len() || !bytes[after].is_ascii_alphanumeric();
                if boundary_after {
                    return true;
                }
            }
        }
    }
    false
}

/// Campus-sync is the only component allowed to read upstream comments. When a
/// pending migration challenge comment is seen, record proof locally so the
/// closed open-campus server can apply the claim without any network access.
pub(super) fn record_challenge_verification(
    conn: &Connection,
    platform: &str,
    comment: &UnifiedComment,
    now: &str,
) -> Result<usize> {
    if comment.is_anonymous {
        return Ok(0);
    }
    let Some(uid) = comment.author_id else {
        return Ok(0);
    };
    let uid = uid.to_string();
    let mut stmt = conn.prepare(
        "SELECT id, challenge_code, created_at FROM claim_challenges
         WHERE platform = ?1 AND external_uid = ?2 AND status = 'pending'
           AND expires_at > ?3
           AND (target_post_id IS NULL OR target_post_id = ?4)",
    )?;
    let rows: Vec<(String, String, String)> = stmt
        .query_map(params![platform, uid, now, comment.post_id], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })?
        .filter_map(std::result::Result::ok)
        .collect();
    drop(stmt);

    let mut verified = 0usize;
    for (challenge_id, challenge_code, challenge_created_at) in rows {
        if !comment.content.contains(&challenge_code) {
            continue;
        }
        let Ok(challenge_created) = chrono::DateTime::parse_from_rfc3339(&challenge_created_at)
        else {
            continue;
        };
        if comment.created_at < challenge_created.with_timezone(&Utc) - Duration::seconds(60) {
            continue;
        }
        let evidence = serde_json::json!({
            "commentId": comment.id,
            "postId": comment.post_id,
            "authorId": uid,
            "createdAt": comment.created_at.to_rfc3339(),
        });
        verified += conn.execute(
            "INSERT INTO claim_verifications (
                challenge_id, platform, external_uid, post_id, verified, evidence_json, verified_at
             ) VALUES (?1, ?2, ?3, ?4, 1, ?5, ?6)
             ON CONFLICT(challenge_id) DO UPDATE SET
                verified = 1,
                evidence_json = excluded.evidence_json,
                verified_at = excluded.verified_at",
            params![
                challenge_id,
                platform,
                uid,
                comment.post_id,
                evidence.to_string(),
                now,
            ],
        )?;
    }
    Ok(verified)
}

fn is_external_item_suppressed(conn: &Connection, external_id: &str) -> bool {
    conn.query_row(
        "SELECT 1 FROM suppressed_external_items WHERE external_id = ?1",
        params![external_id],
        |r| r.get::<_, i64>(0),
    )
    .optional()
    .ok()
    .flatten()
    .is_some()
}

fn mirror_label(platform: &str) -> &'static str {
    match platform {
        "dlxy" => LABEL_MIRROR_DLXY,
        "xym" => LABEL_MIRROR_XYM,
        _ => LABEL_ANON_MIRROR,
    }
}

fn synced_post_label(platform: &str) -> Option<&'static str> {
    match platform {
        "dlxy" => Some(LABEL_SYNCED_DLXY),
        "xym" => Some(LABEL_SYNCED_XYM),
        _ => None,
    }
}

fn emit_label(
    conn: &Connection,
    storage: &StorageConfig,
    uri: &str,
    cid: Option<&str>,
    val: &str,
    now: &str,
) {
    let src = storage.labeler_did();
    let already_active: bool = conn
        .query_row(
            "SELECT neg FROM labels WHERE src_did = ?1 AND uri = ?2 AND val = ?3 ORDER BY seq DESC LIMIT 1",
            params![src, uri, val],
            |r| r.get::<_, i64>(0),
        )
        .is_ok_and(|neg| neg == 0);
    if already_active {
        return;
    }
    let _ = conn.execute(
        "INSERT INTO labels (src_did, uri, cid, val, neg, created_at)
         VALUES (?1, ?2, ?3, ?4, 0, ?5)",
        params![src, uri, cid, val, now],
    );
}
