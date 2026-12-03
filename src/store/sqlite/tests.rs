use super::ingest::record_challenge_verification;
use super::types::StoredImage;
use super::{IngestStats, PendingChallengeTarget, SqliteStore};
use crate::config::{AppConfig, DriverKind, StorageConfig};
use crate::driver::{UnifiedComment, UnifiedPost};
use crate::media::{LocalizedMedia, MediaFailure};
use crate::store::cid::cid_from_bytes;
use chrono::{Duration, Utc};
use rusqlite::{Connection, params};
use std::collections::HashMap;

#[test]
fn ingests_multi_school_posts_with_localized_blobs_and_exports_jsonl() {
    let dir = tempfile::tempdir().unwrap();
    let storage = StorageConfig {
        db_path: dir.path().join("test.db"),
        blob_dir: dir.path().join("blobs"),
        public_url: "http://localhost:3000".to_owned(),
        domain: "campus.local".to_owned(),
        jwt_secret: None,
        key_secret: None,
    };
    let store = SqliteStore::open(storage.clone()).unwrap();
    let cfg = AppConfig::default();
    store.register_sources(&cfg, &HashMap::new()).unwrap();

    let blob_bytes = b"\x89PNG\r\n\x1a\nfake-png-payload";
    let cid = cid_from_bytes(blob_bytes);
    std::fs::create_dir_all(&storage.blob_dir).unwrap();
    let blob_file = storage.blob_dir.join(&cid);
    std::fs::write(&blob_file, blob_bytes).unwrap();

    let mut media_map = HashMap::new();
    media_map.insert(
        "https://img.xiaoyuancat.com/photo.png".to_owned(),
        LocalizedMedia {
            url: "https://img.xiaoyuancat.com/photo.png".to_owned(),
            cid: cid.clone(),
            mime_type: "image/png".to_owned(),
            size: blob_bytes.len(),
            file_path: blob_file,
            width: Some(800),
            height: Some(600),
            from_cache: false,
        },
    );
    store.persist_localized_media(&media_map).unwrap();

    let post = UnifiedPost {
        id: "12345".to_owned(),
        driver: DriverKind::Xym,
        school_id: 15,
        author: "北邮同学".to_owned(),
        author_id: Some(777),
        author_avatar: None,
        is_anonymous: false,
        title: None,
        topic_id: Some(9),
        content: "沙河校区食堂测评".to_owned(),
        tags: vec!["美食".to_owned()],
        images: vec!["https://img.xiaoyuancat.com/photo.png".to_owned()],
        created_at: Utc::now() - Duration::days(30),
        is_pinned: false,
        like_count: 5,
        comments: vec![UnifiedComment {
            id: "54321".to_owned(),
            post_id: "12345".to_owned(),
            parent_id: None,
            reply_to: None,
            author: "回复同学".to_owned(),
            author_id: Some(778),
            author_avatar: None,
            is_anonymous: false,
            content: "教工餐厅不错".to_owned(),
            like_count: 1,
            images: vec![],
            created_at: Utc::now() - Duration::days(30),
        }],
    };

    let bupt_cfg = &cfg.sources["bupt-xym"];
    let stats = store
        .ingest_posts("bupt-xym", bupt_cfg, &[post], &media_map)
        .unwrap();
    assert_eq!(stats.posts_upserted, 1);
    assert_eq!(stats.comments_upserted, 1);

    let verify = store.verify_blobs().unwrap();
    assert_eq!(verify.total_checked, 1);
    assert_eq!(verify.valid, 1);
    assert_eq!(verify.missing_files, [] as [String; 0]);

    let export_path = dir.path().join("export.jsonl");
    let count =
        crate::store::archive::export_to_jsonl(&store, Some("bupt-xym"), &export_path).unwrap();
    assert_eq!(count, 1);
    let content = std::fs::read_to_string(&export_path).unwrap();
    assert!(content.contains(&cid));
    assert!(content.contains("教工餐厅不错"));

    // Prune dry-run finds 1 old unpinned post; real prune deletes root + comment.
    let dry = store.prune_old_posts(7, false, true).unwrap();
    assert_eq!(dry.candidate_roots, 1);
    assert_eq!(dry.deleted_posts, 0);

    let pruned = store.prune_old_posts(7, false, false).unwrap();
    assert_eq!(pruned.deleted_posts, 2);
}

fn test_storage(dir: &tempfile::TempDir) -> StorageConfig {
    StorageConfig {
        db_path: dir.path().join("test.db"),
        blob_dir: dir.path().join("blobs"),
        public_url: "http://localhost:3000".to_owned(),
        domain: "campus.local".to_owned(),
        jwt_secret: None,
        key_secret: None,
    }
}

#[test]
fn strict_ingest_drops_media_without_local_blob() {
    let dir = tempfile::tempdir().unwrap();
    let storage = test_storage(&dir);
    let store = SqliteStore::open(storage).unwrap();
    let cfg = AppConfig::default();
    store.register_sources(&cfg, &HashMap::new()).unwrap();

    let post = UnifiedPost {
        id: "1".to_owned(),
        driver: DriverKind::Xym,
        school_id: 3,
        author: "外校同学".to_owned(),
        author_id: Some(101),
        author_avatar: Some("https://img.example/avatar.jpg".to_owned()),
        is_anonymous: false,
        title: None,
        topic_id: None,
        content: "没有本地化的图片".to_owned(),
        tags: vec![],
        images: vec!["https://img.example/photo.jpg".to_owned()],
        created_at: Utc::now(),
        is_pinned: false,
        like_count: 0,
        comments: vec![],
    };

    store
        .ingest_posts(
            "ncut-xym",
            &cfg.sources["ncut-xym"],
            &[post],
            &HashMap::new(),
        )
        .unwrap();

    let (images_json, avatar): (String, Option<String>) = store
        .with_conn(|conn| {
            conn.query_row(
                "SELECT p.images_json, u.avatar_url
                     FROM posts p JOIN users u ON u.did = p.author_did
                     WHERE p.external_id = 'xym:post:1'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .map_err(Into::into)
        })
        .unwrap();
    assert_eq!(images_json, "[]");
    assert!(avatar.is_none());
}

#[test]
fn media_failure_cache_tracks_cooldowns_and_clears_on_success() {
    let dir = tempfile::tempdir().unwrap();
    let storage = test_storage(&dir);
    let store = SqliteStore::open(storage.clone()).unwrap();

    let failures = vec![
        MediaFailure {
            url: "https://dead.example/a.jpg".to_owned(),
            error: "404 Not Found".to_owned(),
            permanent: true,
            cooldown_secs: 86_400,
        },
        MediaFailure {
            url: "https://flaky.example/b.jpg".to_owned(),
            error: "timed out".to_owned(),
            permanent: false,
            cooldown_secs: 3_600,
        },
    ];
    store
        .record_media_failures(Some("ncut-xym"), &failures)
        .unwrap();
    // A second failure bumps the attempt counter instead of duplicating the row.
    store
        .record_media_failures(Some("ncut-xym"), &failures[..1])
        .unwrap();

    let active = store
        .active_media_failures(&[
            "https://dead.example/a.jpg".to_owned(),
            "https://missing.example/c.jpg".to_owned(),
        ])
        .unwrap();
    assert_eq!(active.len(), 1);
    assert_eq!(active["https://dead.example/a.jpg"].attempts, 2);

    let summary = store.media_failure_summary().unwrap();
    assert_eq!((summary.total, summary.active), (2, 2));
    assert_eq!(summary.by_source.len(), 1);
    assert_eq!(summary.by_source[0].count, 2);

    let bytes = b"\x89PNG\r\n\x1a\nmedia-failure-test";
    let cid = cid_from_bytes(bytes);
    std::fs::create_dir_all(&storage.blob_dir).unwrap();
    let file_path = storage.blob_dir.join(&cid);
    std::fs::write(&file_path, bytes).unwrap();
    let url = "https://dead.example/a.jpg".to_owned();
    let mut media_map = HashMap::new();
    media_map.insert(
        url.clone(),
        LocalizedMedia {
            url: url.clone(),
            cid,
            mime_type: "image/png".to_owned(),
            size: bytes.len(),
            file_path,
            width: None,
            height: None,
            from_cache: false,
        },
    );
    store.persist_localized_media(&media_map).unwrap();
    assert!(
        store.active_media_failures(&[url]).unwrap().is_empty(),
        "successful localization must clear the negative-cache entry"
    );

    let removed = store.clear_media_failures(Some("ncut-xym")).unwrap();
    assert_eq!(removed, 1);
    assert!(
        store
            .list_media_failures(true, None, 10)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn migrates_legacy_sync_runs_observability_columns() {
    let dir = tempfile::tempdir().unwrap();
    let storage = test_storage(&dir);
    {
        let conn = Connection::open(&storage.db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE sync_runs (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    source_key TEXT NOT NULL,
                    started_at TEXT NOT NULL,
                    finished_at TEXT NOT NULL,
                    posts_fetched INTEGER NOT NULL DEFAULT 0,
                    posts_upserted INTEGER NOT NULL DEFAULT 0,
                    comments_upserted INTEGER NOT NULL DEFAULT 0,
                    media_downloaded INTEGER NOT NULL DEFAULT 0,
                    media_cached INTEGER NOT NULL DEFAULT 0,
                    bytes_downloaded INTEGER NOT NULL DEFAULT 0,
                    status TEXT NOT NULL,
                    error TEXT
                );",
        )
        .unwrap();
    }

    let store = SqliteStore::open(storage).unwrap();
    let cfg = AppConfig::default();
    store
        .record_sync_success(
            "ncut-xym",
            &cfg.sources["ncut-xym"],
            None,
            "2026-01-01T00:00:00+00:00",
            3,
            &IngestStats::default(),
            1,
            2,
            1,
            4,
            &["skipped invalid post id=9".to_owned()],
            123,
        )
        .unwrap();
    let runs = store.recent_runs(1).unwrap();
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].media_failed, 1);
    assert_eq!(runs[0].media_cooldown, 4);
    assert_eq!(runs[0].bytes_downloaded, 123);
    assert_eq!(runs[0].warnings, vec!["skipped invalid post id=9"]);
}

#[test]
#[allow(clippy::too_many_lines)]
fn backfill_rewrites_cached_media_and_drops_unknown_external_refs() {
    let dir = tempfile::tempdir().unwrap();
    let storage = test_storage(&dir);
    let store = SqliteStore::open(storage.clone()).unwrap();

    let bytes = b"\x89PNG\r\n\x1a\nbackfill-test";
    let cid = cid_from_bytes(bytes);
    std::fs::create_dir_all(&storage.blob_dir).unwrap();
    let file_path = storage.blob_dir.join(&cid);
    std::fs::write(&file_path, bytes).unwrap();

    let cached_url = "https://img.example/cached.jpg";
    let unknown_url = "https://img.example/unknown.jpg";
    let mut localized = HashMap::new();
    localized.insert(
        cached_url.to_owned(),
        LocalizedMedia {
            url: cached_url.to_owned(),
            cid: cid.clone(),
            mime_type: "image/png".to_owned(),
            size: bytes.len(),
            file_path,
            width: Some(10),
            height: Some(20),
            from_cache: false,
        },
    );
    store.persist_localized_media(&localized).unwrap();
    let media_map = store.lookup_media_cache(&[cached_url.to_owned()]).unwrap();

    let images = vec![
        StoredImage {
            url: cached_url.to_owned(),
            alt: "缓存图".to_owned(),
            cid: None,
            width: None,
            height: None,
        },
        StoredImage {
            url: unknown_url.to_owned(),
            alt: "无法下载".to_owned(),
            cid: None,
            width: None,
            height: None,
        },
    ];
    let proxy_avatar = format!(
        "http://localhost:3000/proxy/image?url={}&sig=deadbeef",
        urlencoding::encode(cached_url)
    );

    store
            .with_conn(|conn| {
                conn.execute(
                    "INSERT INTO users (did, handle, created_at) VALUES ('did:test:a', 'a.test', '2026-01-01T00:00:00Z')",
                    [],
                )?;
                conn.execute(
                    "INSERT INTO users (did, handle, created_at) VALUES ('did:test:b', 'b.test', '2026-01-01T00:00:00Z')",
                    [],
                )?;
                conn.execute(
                    "INSERT INTO posts (uri, rkey, cid, author_did, text, images_json, source, external_id, created_at)
                     VALUES ('at://did:test:a/app.bsky.feed.post/1', '1', 'bafkreitest', 'did:test:a', 'legacy',
                             ?1, 'xym', 'xym:post:1', '2026-01-01T00:00:00Z')",
                    params![serde_json::to_string(&images).unwrap()],
                )?;
                conn.execute(
                    "UPDATE users SET avatar_url = ?1, banner_url = ?2 WHERE did = 'did:test:a'",
                    params![proxy_avatar, unknown_url],
                )?;
                conn.execute(
                    "INSERT INTO external_identities (
                        platform, external_uid, shadow_did, last_ext_avatar, last_ext_profile_at
                     ) VALUES ('xym', '42', 'did:test:b', ?1, '2026-01-01T00:00:00Z')",
                    params![unknown_url],
                )?;
                Ok(())
            })
            .unwrap();

    let before = store.audit_media().unwrap();
    assert_ne!(before.external_refs, [] as [String; 0]);

    let report = store.apply_media_backfill(&media_map).unwrap();
    assert_eq!(report.images_dropped, 1);
    assert_eq!(report.avatars_dropped, 0);
    assert_eq!(report.banners_dropped, 1);

    store
            .with_conn(|conn| {
                let images_json: String = conn.query_row(
                    "SELECT images_json FROM posts WHERE external_id = 'xym:post:1'",
                    [],
                    |r| r.get(0),
                )?;
                let images: Vec<StoredImage> = serde_json::from_str(&images_json)?;
                assert_eq!(images.len(), 1);
                assert_eq!(images[0].cid.as_deref(), Some(cid.as_str()));
                assert_eq!(images[0].url, "");
                assert!(!images_json.contains("http"));

                let avatar: Option<String> = conn.query_row(
                    "SELECT avatar_url FROM users WHERE did = 'did:test:a'",
                    [],
                    |r| r.get(0),
                )?;
                let banner: Option<String> = conn.query_row(
                    "SELECT banner_url FROM users WHERE did = 'did:test:a'",
                    [],
                    |r| r.get(0),
                )?;
                let ext_avatar: Option<String> = conn.query_row(
                    "SELECT last_ext_avatar FROM external_identities WHERE platform = 'xym' AND external_uid = '42'",
                    [],
                    |r| r.get(0),
                )?;
                assert_eq!(avatar, Some(format!("cid:{cid}")));
                assert!(banner.is_none());
                assert!(ext_avatar.is_none());
                Ok(())
            })
            .unwrap();

    let after = store.audit_media().unwrap();
    assert!(after.external_refs.is_empty(), "{:?}", after.external_refs);
    assert!(
        after.missing_blob_refs.is_empty(),
        "{:?}",
        after.missing_blob_refs
    );
}

#[test]
fn challenge_comment_records_verification_proof() {
    let dir = tempfile::tempdir().unwrap();
    let storage = test_storage(&dir);
    let store = SqliteStore::open(storage).unwrap();
    let now = Utc::now();
    let code = "OC-ABCDE";
    let comment = UnifiedComment {
        id: "9001".to_owned(),
        post_id: "100".to_owned(),
        parent_id: None,
        reply_to: None,
        author: "验证同学".to_owned(),
        author_id: Some(42),
        author_avatar: None,
        is_anonymous: false,
        content: format!("验证一下 {code}"),
        like_count: 0,
        images: vec![],
        created_at: now,
    };

    store
        .with_conn(|conn| {
            conn.execute(
                "INSERT INTO claim_challenges (
                        id, requester_ip_hash, platform, external_uid, action,
                        challenge_code, target_post_id, status, expires_at, created_at
                     ) VALUES ('ch-1', 'ip', 'xym', '42', 'claim_upgrade',
                               ?1, '100', 'pending', ?2, ?3)",
                params![
                    code,
                    (now + Duration::minutes(10)).to_rfc3339(),
                    now.to_rfc3339()
                ],
            )?;
            record_challenge_verification(conn, "xym", &comment, &now.to_rfc3339())?;
            Ok(())
        })
        .unwrap();

    let verified: i64 = store
        .with_conn(|conn| {
            conn.query_row(
                "SELECT verified FROM claim_verifications WHERE challenge_id = 'ch-1'",
                [],
                |r| r.get(0),
            )
            .map_err(Into::into)
        })
        .unwrap();
    assert_eq!(verified, 1);
}

#[test]
fn pending_challenge_targets_deduplicate_and_stop_after_verification() {
    let dir = tempfile::tempdir().unwrap();
    let store = SqliteStore::open_in_memory(test_storage(&dir)).unwrap();
    let now = Utc::now();
    let future = (now + Duration::minutes(10)).to_rfc3339();
    let past = (now - Duration::minutes(1)).to_rfc3339();
    let created = now.to_rfc3339();

    store
        .with_conn(|conn| {
            // Two pending challenges targeting the same xym post, one expired, one without target_post_id, one dlxy.
            conn.execute(
                "INSERT INTO claim_challenges (
                    id, requester_ip_hash, platform, external_uid, action,
                    challenge_code, target_post_id, status, expires_at, created_at
                 ) VALUES
                    ('ch-xym-1', 'ip', 'xym', '83480', 'claim_merge', 'OC-7469RH', '384229', 'pending', ?1, ?2),
                    ('ch-xym-2', 'ip', 'xym', '83481', 'claim_merge', 'OC-9999AA', '384229', 'pending', ?1, ?2),
                    ('ch-xym-exp', 'ip', 'xym', '83482', 'claim_merge', 'OC-1111BB', '384230', 'pending', ?3, ?2),
                    ('ch-xym-null', 'ip', 'xym', '83483', 'claim_merge', 'OC-2222CC', NULL, 'pending', ?1, ?2),
                    ('ch-dlxy-1', 'ip', 'dlxy', '55555', 'claim_upgrade', 'OC-3333DD', '5845607', 'pending', ?1, ?2)",
                params![future, created, past],
            )?;
            Ok(())
        })
        .unwrap();

    let targets = store.list_pending_challenge_targets().unwrap();
    assert_eq!(
        targets,
        vec![
            PendingChallengeTarget {
                platform: "dlxy".to_owned(),
                target_post_id: "5845607".to_owned(),
                source_key: None,
            },
            PendingChallengeTarget {
                platform: "xym".to_owned(),
                target_post_id: "384229".to_owned(),
                source_key: None,
            },
        ]
    );

    let comment = UnifiedComment {
        id: "1078870".to_owned(),
        post_id: "384229".to_owned(),
        parent_id: None,
        reply_to: None,
        author: "喵星人".to_owned(),
        author_id: Some(83480),
        author_avatar: None,
        is_anonymous: false,
        content: "OC-7469RH".to_owned(),
        like_count: 0,
        images: vec![],
        created_at: now + Duration::seconds(10),
    };
    let count = store.record_challenge_comments("xym", &[comment]).unwrap();
    assert_eq!(count, 1);

    // ch-xym-2 is still unverified on 384229, so 384229 remains in targets.
    let targets = store.list_pending_challenge_targets().unwrap();
    assert_eq!(targets.len(), 2);

    // Once ch-xym-2 is also verified, 384229 is no longer polled.
    let comment2 = UnifiedComment {
        id: "1078871".to_owned(),
        post_id: "384229".to_owned(),
        parent_id: None,
        reply_to: None,
        author: "喵星人2".to_owned(),
        author_id: Some(83481),
        author_avatar: None,
        is_anonymous: false,
        content: "OC-9999AA".to_owned(),
        like_count: 0,
        images: vec![],
        created_at: now + Duration::seconds(15),
    };
    assert_eq!(
        store.record_challenge_comments("xym", &[comment2]).unwrap(),
        1
    );

    let targets = store.list_pending_challenge_targets().unwrap();
    assert_eq!(
        targets,
        vec![PendingChallengeTarget {
            platform: "dlxy".to_owned(),
            target_post_id: "5845607".to_owned(),
            source_key: None,
        }]
    );
}

#[test]
fn health_report_uses_enabled_sources_and_the_current_failure_streak() {
    let dir = tempfile::tempdir().unwrap();
    let store = SqliteStore::open_in_memory(test_storage(&dir)).unwrap();
    let cfg = AppConfig::default();
    store.register_sources(&cfg, &HashMap::new()).unwrap();
    let now = Utc::now();
    let stale = (now - Duration::minutes(20)).to_rfc3339();
    let now = now.to_rfc3339();
    store.with_conn(|conn| {
        conn.execute("INSERT INTO sync_state(source, last_synced_at) VALUES ('ncut-xym', ?1), ('ncut-dlxy', ?2)", params![now, stale])?;
        for status in ["error", "ok", "error", "error"] {
            conn.execute("INSERT INTO sync_runs(source_key, started_at, finished_at, status)
                VALUES ('ncut-xym', ?1, ?1, ?2)", params![now, status])?;
        }
        Ok(())
    }).unwrap();

    let report = store.health_report(15, 3).unwrap();
    assert!(!report.healthy);
    assert_eq!(report.sources.len(), 2);
    let stale = &report.sources[0];
    assert_eq!(stale.source_key, "ncut-dlxy");
    assert!(stale.age_seconds.unwrap() >= 1200);
    assert_eq!(stale.reasons.len(), 1);
    let fresh = &report.sources[1];
    assert_eq!(fresh.consecutive_failures, 2);
    assert_eq!(fresh.reasons, [] as [String; 0]);
    let stricter = store.health_report(30, 2).unwrap();
    assert!(!stricter.healthy);
    assert_eq!(stricter.sources[0].reasons, [] as [String; 0]);
    assert_eq!(stricter.sources[1].reasons, ["2 consecutive failures"]);
    assert!(store.health_report(30, 3).unwrap().healthy);
    store
        .with_conn(|conn| {
            conn.execute("DELETE FROM sync_state WHERE source = 'ncut-xym'", [])?;
            Ok(())
        })
        .unwrap();
    assert!(
        store.health_report(30, 3).unwrap().sources[1]
            .age_seconds
            .is_none()
    );
}

#[test]
fn digest_counts_the_window_and_ranks_root_posts_within_the_source() {
    let dir = tempfile::tempdir().unwrap();
    let store = SqliteStore::open_in_memory(test_storage(&dir)).unwrap();
    let prose =
        "// TODO: https://ncut.edu.cn/notice?a=1&b=2\n图片 ![photo](https://untrusted.test/asset)";
    store.with_conn(|conn| {
        conn.execute("INSERT INTO users(did, handle, created_at) VALUES ('did:a', 'a', 'today')", [])?;
        for (key, source, hours, parent, likes) in [
            ("first", "one", 2, None, 0), ("second", "one", 1, None, 4),
            ("comment", "one", 1, Some("first"), 10), ("other", "two", 1, None, 30),
            ("old", "one", 25, None, 40), ("old-comment", "one", 25, Some("old"), 0),
            ("future", "two", -2, None, 99),
        ] {
            conn.execute("INSERT INTO posts(uri, rkey, cid, text, source_key, created_at, reply_parent_uri,
                external_like_count, author_did, images_json)
                VALUES (?1, ?1, 'cid', ?1, ?2, ?3, ?4, ?5, 'did:a', '[{\"url\":\"https://untrusted.test/photo.jpg\"}]')",
                params![key, source, (Utc::now() - Duration::hours(hours)).to_rfc3339(), parent, likes])?;
        }
        conn.execute("UPDATE posts SET text = ?1 WHERE uri = 'first'", [prose])?;
        conn.execute("INSERT INTO reposts VALUES ('repost', 'r', 'did:a', 'first', 'today')", [])?;
        conn.execute("INSERT INTO likes VALUES ('like', 'l', 'did:a', 'first', 'today')", [])?;
        Ok(())
    }).unwrap();
    let all = store.collect_digest_posts(24, 1, None).unwrap();
    assert_eq!((all.total_posts, all.total_comments), (3, 1));
    assert_eq!(all.posts.len(), 1);
    assert_eq!(all.posts[0].uri, "other");
    let one = store.collect_digest_posts(24, 10, Some("one")).unwrap();
    assert_eq!((one.total_posts, one.total_comments), (2, 1));
    assert_eq!(
        one.posts
            .iter()
            .map(|p| (&*p.uri, p.score))
            .collect::<Vec<_>>(),
        [("first", 5), ("second", 4)]
    );
    assert_eq!(one.posts[0].text, prose);
    assert!(
        !serde_json::to_string(&one)
            .unwrap()
            .contains("https://untrusted.test/photo.jpg")
    );
}

#[test]
fn whitelisted_xym_fallback_persists_only_when_unlocalized_and_upgrades_to_cid() {
    let dir = tempfile::tempdir().unwrap();
    let storage = test_storage(&dir);
    let store = SqliteStore::open(storage.clone()).unwrap();
    let cfg = AppConfig::default();
    store.register_sources(&cfg, &HashMap::new()).unwrap();

    let xym_img = "https://img.xiaoyuancat.com/image/abc.jpg";
    let xym_avatar = "https://img.xiaoyuancat.com/image/avatar.jpg";
    let post = UnifiedPost {
        id: "77701".to_owned(),
        driver: DriverKind::Xym,
        school_id: 3,
        author: "校园喵同学".to_owned(),
        author_id: Some(901),
        author_avatar: Some(xym_avatar.to_owned()),
        is_anonymous: false,
        title: None,
        topic_id: None,
        content: "图床回退测试".to_owned(),
        tags: vec![],
        images: vec![
            xym_img.to_owned(),
            "https://file.dolacc.com/blocked.jpg".to_owned(),
            "http://img.xiaoyuancat.com/image/insecure.jpg".to_owned(),
            "https://img.xiaoyuancat.com/image/query.jpg?sign=1".to_owned(),
        ],
        created_at: Utc::now() - Duration::minutes(10),
        is_pinned: false,
        like_count: 0,
        comments: vec![],
    };

    let ncut_xym = &cfg.sources["ncut-xym"];
    store
        .ingest_posts(
            "ncut-xym",
            ncut_xym,
            std::slice::from_ref(&post),
            &HashMap::new(),
        )
        .unwrap();

    let (images_json, avatar_url): (String, Option<String>) = store
        .with_conn(|conn| {
            let images_json: String = conn.query_row(
                "SELECT images_json FROM posts WHERE external_id = 'xym:post:77701'",
                [],
                |r| r.get(0),
            )?;
            let avatar_url: Option<String> = conn.query_row(
                "SELECT u.avatar_url FROM users u
                 JOIN posts p ON p.author_did = u.did
                 WHERE p.external_id = 'xym:post:77701'",
                [],
                |r| r.get(0),
            )?;
            Ok((images_json, avatar_url))
        })
        .unwrap();

    let stored: Vec<StoredImage> = serde_json::from_str(&images_json).unwrap();
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0].cid, None);
    assert_eq!(stored[0].url, xym_img);
    assert_eq!(avatar_url.as_deref(), Some(xym_avatar));

    // Once localized media becomes available, re-ingesting upgrades both image and avatar to CID.
    let img_cid = cid_from_bytes(b"localized-xym-img");
    let av_cid = cid_from_bytes(b"localized-xym-avatar");
    std::fs::create_dir_all(&storage.blob_dir).unwrap();
    let img_path = storage.blob_dir.join(&img_cid);
    let av_path = storage.blob_dir.join(&av_cid);
    std::fs::write(&img_path, b"localized-xym-img").unwrap();
    std::fs::write(&av_path, b"localized-xym-avatar").unwrap();
    let mut media_map = HashMap::new();
    media_map.insert(
        xym_img.to_owned(),
        LocalizedMedia {
            url: xym_img.to_owned(),
            cid: img_cid.clone(),
            mime_type: "image/jpeg".to_owned(),
            size: 17,
            file_path: img_path,
            width: Some(640),
            height: Some(480),
            from_cache: false,
        },
    );
    media_map.insert(
        xym_avatar.to_owned(),
        LocalizedMedia {
            url: xym_avatar.to_owned(),
            cid: av_cid.clone(),
            mime_type: "image/jpeg".to_owned(),
            size: 20,
            file_path: av_path,
            width: Some(128),
            height: Some(128),
            from_cache: false,
        },
    );
    store.persist_localized_media(&media_map).unwrap();
    store
        .ingest_posts(
            "ncut-xym",
            ncut_xym,
            std::slice::from_ref(&post),
            &media_map,
        )
        .unwrap();

    let (upgraded_images, upgraded_avatar): (String, Option<String>) = store
        .with_conn(|conn| {
            let images_json: String = conn.query_row(
                "SELECT images_json FROM posts WHERE external_id = 'xym:post:77701'",
                [],
                |r| r.get(0),
            )?;
            let avatar_url: Option<String> = conn.query_row(
                "SELECT u.avatar_url FROM users u
                 JOIN posts p ON p.author_did = u.did
                 WHERE p.external_id = 'xym:post:77701'",
                [],
                |r| r.get(0),
            )?;
            Ok((images_json, avatar_url))
        })
        .unwrap();

    let upgraded: Vec<StoredImage> = serde_json::from_str(&upgraded_images).unwrap();
    assert_eq!(upgraded.len(), 1);
    assert_eq!(upgraded[0].cid.as_deref(), Some(img_cid.as_str()));
    assert_eq!(upgraded[0].url, "");
    assert_eq!(
        upgraded_avatar.as_deref(),
        Some(format!("cid:{av_cid}").as_str())
    );

    // A later sync where localization fails must NOT downgrade an already-localized avatar CID.
    let mut newer_post = post.clone();
    newer_post.id = "77702".to_owned();
    newer_post.created_at = Utc::now();
    store
        .ingest_posts("ncut-xym", ncut_xym, &[newer_post], &HashMap::new())
        .unwrap();
    let kept_avatar: Option<String> = store
        .with_conn(|conn| {
            conn.query_row(
                "SELECT u.avatar_url FROM users u
                 JOIN posts p ON p.author_did = u.did
                 WHERE p.external_id = 'xym:post:77702'",
                [],
                |r| r.get(0),
            )
            .map_err(Into::into)
        })
        .unwrap();
    assert_eq!(
        kept_avatar.as_deref(),
        Some(format!("cid:{av_cid}").as_str())
    );
}
