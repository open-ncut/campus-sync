use super::{LABEL_ANON_MIRROR, emit_label, is_external_item_suppressed, mirror_label};
use crate::config::StorageConfig;
use crate::store::plc::create_plc_identity_at;
use rusqlite::{Connection, OptionalExtension, params};
use sha2::{Digest, Sha256};

pub(super) enum ActorOutcome {
    Skip,
    Actor { did: String, is_claimed_owner: bool },
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
pub(super) fn resolve_external_actor(
    conn: &Connection,
    storage: &StorageConfig,
    platform: &str,
    author_id: Option<u64>,
    is_anonymous: bool,
    root_post_id: &str,
    display_name: &str,
    resolved_avatar: Option<&str>,
    event_created_at: &str,
    now: &str,
) -> ActorOutcome {
    type ExtRow = (String, Option<String>, String, String, Option<String>);

    if is_anonymous || author_id.is_none() {
        let scope_key = format!("{platform}:{root_post_id}:{display_name}");
        if let Ok(Some(did)) = conn
            .query_row(
                "SELECT did FROM anonymous_mirror_actors WHERE scope_key = ?1",
                params![scope_key],
                |r| r.get::<_, String>(0),
            )
            .optional()
        {
            return ActorOutcome::Actor {
                did,
                is_claimed_owner: false,
            };
        }

        let digest = Sha256::digest(scope_key.as_bytes());
        let short = hex::encode(&digest[..6]);
        let handle = format!("anon-{short}.{platform}.{}", storage.domain);
        let Ok(plc) = create_plc_identity_at(conn, storage, &handle, now) else {
            return ActorOutcome::Skip;
        };

        let bio = match platform {
            "dlxy" => "来自哆啦校圈的匿名内容镜像",
            "xym" => "来自校园喵「校园社区」的匿名内容镜像",
            _ => "旧平台匿名内容镜像",
        };
        if conn
            .execute(
                "INSERT INTO users (
                    did, handle, display_name, avatar_url, description,
                    is_external, account_type, lifecycle_state,
                    signing_key_enc, rotation_key_enc, created_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, 1, 'anonymous_mirror', 'shadow', ?6, ?7, ?8)",
                params![
                    plc.did,
                    handle,
                    display_name,
                    resolved_avatar,
                    bio,
                    plc.signing_key_enc,
                    plc.rotation_key_enc,
                    now,
                ],
            )
            .is_err()
        {
            return ActorOutcome::Skip;
        }
        let _ = conn.execute(
            "INSERT OR IGNORE INTO anonymous_mirror_actors (scope_key, did, created_at)
             VALUES (?1, ?2, ?3)",
            params![scope_key, plc.did, now],
        );
        emit_label(conn, storage, &plc.did, None, LABEL_ANON_MIRROR, now);
        return ActorOutcome::Actor {
            did: plc.did,
            is_claimed_owner: false,
        };
    }

    let Some(uid_num) = author_id else {
        return ActorOutcome::Skip;
    };
    let uid = uid_num.to_string();
    let user_suppress_key = format!("{platform}:user:{uid}");
    if is_external_item_suppressed(conn, &user_suppress_key) {
        return ActorOutcome::Skip;
    }

    let existing: Option<ExtRow> = conn
        .query_row(
            "SELECT shadow_did, owner_did, claim_status, sync_mode, last_ext_profile_at
             FROM external_identities
             WHERE platform = ?1 AND external_uid = ?2",
            params![platform, uid],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .optional()
        .ok()
        .flatten();

    if let Some((shadow_did, owner_did, claim_status, sync_mode, last_profile_at)) = existing {
        if sync_mode == "paused" || sync_mode == "opt_out" || claim_status == "opted_out" {
            return ActorOutcome::Skip;
        }
        let is_newer = last_profile_at
            .as_deref()
            .is_none_or(|prev| event_created_at >= prev);

        if claim_status == "claimed" {
            let target_did = owner_did.unwrap_or(shadow_did);
            if is_newer {
                let _ = conn.execute(
                    "UPDATE external_identities
                     SET last_ext_nickname = ?1,
                         last_ext_avatar = ?2,
                         last_ext_profile_at = ?3
                     WHERE platform = ?4 AND external_uid = ?5",
                    params![
                        display_name,
                        resolved_avatar,
                        event_created_at,
                        platform,
                        uid
                    ],
                );
            }
            return ActorOutcome::Actor {
                did: target_did,
                is_claimed_owner: true,
            };
        }

        if is_newer {
            let _ = conn.execute(
                "UPDATE users
                 SET display_name = ?1,
                     avatar_url = CASE
                         WHEN ?2 IS NOT NULL AND (?2 LIKE 'cid:%' OR ?2 LIKE '%/blobs/%') THEN ?2
                         WHEN ?2 IS NOT NULL AND (
                             avatar_url IS NULL
                             OR (avatar_url NOT LIKE 'cid:%' AND avatar_url NOT LIKE '%/blobs/%')
                         ) THEN ?2
                         WHEN ?2 IS NULL AND avatar_url LIKE '%/proxy/image?%' THEN NULL
                         WHEN ?2 IS NULL AND avatar_url LIKE 'http%' AND avatar_url NOT LIKE '%/blobs/%' THEN NULL
                         ELSE avatar_url
                     END
                 WHERE did = ?3 AND lifecycle_state = 'shadow'",
                params![display_name, resolved_avatar, shadow_did],
            );
            let _ = conn.execute(
                "UPDATE external_identities
                 SET last_ext_nickname = ?1,
                     last_ext_avatar = ?2,
                     last_ext_profile_at = ?3
                 WHERE platform = ?4 AND external_uid = ?5",
                params![
                    display_name,
                    resolved_avatar,
                    event_created_at,
                    platform,
                    uid
                ],
            );
        } else if let Some(av) = resolved_avatar {
            // Backfill a local avatar when the shadow has none, upgrade any external/fallback
            // URL to a localized blob, or fill a missing avatar with a whitelisted fallback.
            let _ = conn.execute(
                "UPDATE users
                 SET avatar_url = CASE
                     WHEN avatar_url IS NULL THEN ?1
                     WHEN (?1 LIKE 'cid:%' OR ?1 LIKE '%/blobs/%')
                          AND avatar_url NOT LIKE 'cid:%'
                          AND avatar_url NOT LIKE '%/blobs/%' THEN ?1
                     ELSE avatar_url
                 END
                 WHERE did = ?2 AND lifecycle_state = 'shadow'",
                params![av, shadow_did],
            );
        }

        return ActorOutcome::Actor {
            did: shadow_did,
            is_claimed_owner: false,
        };
    }

    let handle = format!("u{uid}.{platform}.{}", storage.domain);
    let Ok(plc) = create_plc_identity_at(conn, storage, &handle, now) else {
        return ActorOutcome::Skip;
    };
    let bio = match platform {
        "dlxy" => "来自哆啦校圈的自动同步镜像账号 · 原账号本人可认领迁移或一键下架",
        "xym" => "来自校园喵「校园社区」的自动同步镜像账号 · 原账号本人可认领迁移或一键下架",
        _ => "来自旧平台的自动同步镜像账号",
    };

    if conn
        .execute(
            "INSERT INTO users (
                did, handle, display_name, avatar_url, description,
                is_external, account_type, lifecycle_state,
                signing_key_enc, rotation_key_enc, created_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, 1, 'shadow', 'shadow', ?6, ?7, ?8)",
            params![
                plc.did,
                handle,
                display_name,
                resolved_avatar,
                bio,
                plc.signing_key_enc,
                plc.rotation_key_enc,
                now,
            ],
        )
        .is_err()
    {
        return ActorOutcome::Skip;
    }

    let _ = conn.execute(
        "INSERT OR IGNORE INTO external_identities (
            platform, external_uid, shadow_did, last_ext_nickname, last_ext_avatar, last_ext_profile_at
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            platform,
            uid,
            plc.did,
            display_name,
            resolved_avatar,
            event_created_at,
        ],
    );
    emit_label(conn, storage, &plc.did, None, mirror_label(platform), now);

    ActorOutcome::Actor {
        did: plc.did,
        is_claimed_owner: false,
    }
}
