use campus_sync::config::{AppConfig, DriverKind, StorageConfig};
use campus_sync::driver::{UnifiedComment, UnifiedPost};
use campus_sync::engine::{SyncEngine, SyncRunOptions};
use campus_sync::store::SqliteStore;
use campus_sync::store::cid::cid_from_bytes;
use chrono::Utc;
use rusqlite::Connection;
use serde_json::Value;
use std::collections::HashMap;
use std::fs;
use std::path::Path;

fn mirrored_post() -> UnifiedPost {
    UnifiedPost {
        id: "42".into(),
        driver: DriverKind::Xym,
        school_id: 3,
        author: "同学".into(),
        author_id: Some(100),
        author_avatar: None,
        is_anonymous: false,
        title: None,
        topic_id: None,
        content: "北校区食堂".into(),
        tags: vec![],
        images: vec![],
        created_at: Utc::now(),
        is_pinned: false,
        like_count: 0,
        comments: vec![],
    }
}

fn fts_hits(conn: &Connection, term: &str) -> i64 {
    conn.query_row(
        "SELECT count(*) FROM posts_fts WHERE posts_fts MATCH ?1",
        [term],
        |r| r.get(0),
    )
    .unwrap()
}

fn install_server_fts(conn: &Connection) {
    let migration =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../open-campus/server/src/db/posts_fts.sql");
    conn.execute_batch(&std::fs::read_to_string(migration).expect(
        "open-campus must be checked out alongside campus-sync for the schema contract test",
    ))
    .unwrap();
}

fn install_server_schema(conn: &Connection) {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../open-campus/server/src/db");
    for migration in [
        "schema.sql",
        "v2_bookmarks.sql",
        "posts_fts.sql",
        "v3_moderation.sql",
        "local_social.sql",
        "graph.sql",
        "chat.sql",
        "account_and_drafts.sql",
        "push.sql",
        "moderation_inbox.sql",
        "video.sql",
    ] {
        let path = root.join(migration);
        let sql = fs::read_to_string(&path).unwrap_or_else(|error| {
            panic!(
                "cannot read {} ({error}); open-campus must be checked out alongside campus-sync",
                path.display()
            )
        });
        conn.execute_batch(&sql)
            .unwrap_or_else(|error| panic!("server migration {migration} failed: {error}"));
    }
}

#[test]
fn cid_contract_matches_open_campus_server() {
    let vectors = [
        (
            b"".as_slice(),
            "bafkreihdwdcefgh4dqkjv67uzcmw7ojee6xedzdetojuzjevtenxquvyku",
        ),
        (
            b"hello".as_slice(),
            "bafkreibm6jg3ux5qumhcn2b3flc3tyu6dmlb4xa7u5bf44yegnrjhc4yeq",
        ),
        (
            b"open-campus".as_slice(),
            "bafkreicj2kkqqwmvta3hkqlbwqxhjqql2yhwhzlksdg2ygnej77po7ur7q",
        ),
        (
            b"at://did:web:campus.local/app.bsky.feed.post/abc".as_slice(),
            "bafkreigbzyxtl6zjiu2xzzdyft74ngefalvjpksljof4khy4tkpdcybrva",
        ),
    ];
    for (input, expected) in vectors {
        assert_eq!(cid_from_bytes(input), expected);
    }
}

#[test]
fn sync_can_open_a_server_created_schema() {
    let dir = tempfile::tempdir().unwrap();
    let storage = StorageConfig {
        db_path: dir.path().join("shared.db"),
        blob_dir: dir.path().join("blobs"),
        ..StorageConfig::default()
    };
    {
        let server = Connection::open(&storage.db_path).unwrap();
        install_server_schema(&server);
    }

    let store = SqliteStore::open(storage.clone()).unwrap();
    let config = AppConfig::default();
    let post = mirrored_post();
    let stats = store
        .ingest_posts(
            "ncut-xym",
            &config.sources["ncut-xym"],
            &[post],
            &HashMap::new(),
        )
        .unwrap();
    assert_eq!(stats.posts_upserted, 1);

    let server = Connection::open(&storage.db_path).unwrap();
    let text: String = server
        .query_row(
            "SELECT text FROM posts WHERE external_id = 'xym:post:42'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(text, "北校区食堂");
}

fn assert_tag_facets(text: &str, facets_json: &str, expected: &[(&str, &str)]) {
    let facets: Vec<Value> = serde_json::from_str(facets_json).unwrap();
    let actual: Vec<_> = facets
        .iter()
        .map(|facet| {
            let start = facet["index"]["byteStart"].as_u64().unwrap() as usize;
            let end = facet["index"]["byteEnd"].as_u64().unwrap() as usize;
            let feature = &facet["features"][0];
            assert_eq!(feature["$type"], "app.bsky.richtext.facet#tag");
            (&text[start..end], feature["tag"].as_str().unwrap())
        })
        .collect();
    assert_eq!(actual, expected);
}

#[test]
fn sync_upserts_preserve_the_server_search_index_and_bookmarks() {
    let dir = tempfile::tempdir().unwrap();
    let storage = StorageConfig {
        db_path: dir.path().join("shared.db"),
        blob_dir: dir.path().join("blobs"),
        public_url: "http://localhost".into(),
        domain: "campus.local".into(),
        jwt_secret: None,
        key_secret: None,
    };
    let store = SqliteStore::open(storage.clone()).unwrap();
    let server = Connection::open(&storage.db_path).unwrap();
    server.pragma_update(None, "foreign_keys", true).unwrap();
    let cfg = AppConfig::default();
    let mut post = mirrored_post();
    let ingest = |post| {
        let stats = store
            .ingest_posts(
                "ncut-xym",
                &cfg.sources["ncut-xym"],
                &[post],
                &HashMap::new(),
            )
            .unwrap();
        assert_eq!(stats.posts_upserted, 1);
    };
    ingest(post.clone());
    // Exercise the strong reference and index definitions installed by sync alone.
    server
        .execute_batch(
            "INSERT INTO bookmarks(user_did, post_uri, post_cid, created_at)
             SELECT author_did, uri, cid, created_at FROM posts",
        )
        .unwrap();
    let index_count: usize = server
        .query_row(
            "SELECT count(*) FROM pragma_index_list('bookmarks')
             WHERE name IN ('idx_bookmarks_user_created', 'idx_bookmarks_post_uri')",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(index_count, 2);

    install_server_fts(&server);
    assert_eq!(fts_hits(&server, "北校区"), 1);

    post.content = "南校区书店".into();
    ingest(post);
    assert_eq!(fts_hits(&server, "北校区"), 0);
    assert_eq!(fts_hits(&server, "南校区"), 1);
    server.execute("DELETE FROM posts", []).unwrap();
    server
        .execute(
            "INSERT INTO posts_fts(posts_fts, rank) VALUES('integrity-check', 1)",
            [],
        )
        .unwrap();
    assert_eq!(fts_hits(&server, "南校区"), 0);
    let saved: usize = server
        .query_row("SELECT count(*) FROM bookmarks", [], |r| r.get(0))
        .unwrap();
    assert_eq!(saved, 1);
}

#[tokio::test]
async fn sync_backfills_mirrored_root_tags_without_fetching_posts() {
    let dir = tempfile::tempdir().unwrap();
    let config = AppConfig {
        storage: StorageConfig {
            db_path: dir.path().join("shared.db"),
            blob_dir: dir.path().join("blobs"),
            ..StorageConfig::default()
        },
        ..AppConfig::default()
    };
    let engine = SyncEngine::new(config.clone()).unwrap();
    let server = Connection::open(&config.storage.db_path).unwrap();
    let mut post = mirrored_post();
    post.content = "🦊看#失物招领#吧 https://example.org/#fragment".into();
    post.topic_id = Some(7);
    post.tags = vec!["live house演出".into(), "自行车🚲".into(), "＃期末".into()];
    let ingest = |post| {
        engine
            .store()
            .ingest_posts(
                "ncut-xym",
                &config.sources["ncut-xym"],
                &[post],
                &HashMap::new(),
            )
            .unwrap();
    };
    let read = |source| -> (String, String, Option<String>) {
        server
            .query_row(
                "SELECT cid, text, facets_json FROM posts WHERE source = ?1",
                [source],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap()
    };

    ingest(post.clone());
    let initial = read("xym");
    assert_tag_facets(
        &initial.1,
        initial.2.as_deref().unwrap(),
        &[
            ("#失物招领#", "失物招领"),
            ("#live house演出", "live house演出"),
            ("#自行车🚲", "自行车🚲"),
            ("#期末", "期末"),
        ],
    );
    server.execute_batch(
        "DELETE FROM sync_migrations;
         INSERT INTO sync_migrations(name) VALUES ('mirrored_post_text_v2');
         UPDATE posts SET text = replace(text, '#期末', '#＃期末'), facets_json = NULL;
         INSERT INTO posts (uri, rkey, cid, author_did, text, source, topic_id, created_at)
         SELECT uri || '-local', rkey || '-local', cid, author_did, text, 'local', topic_id, created_at
         FROM posts WHERE source = 'xym';",
    ).unwrap();
    let local = read("local");

    let mut opts = SyncRunOptions {
        dry_run: true,
        download_media: false,
        ..SyncRunOptions::default()
    };
    engine.sync_many(vec![], &opts).await.unwrap();
    assert!(read("xym").2.is_none());
    opts.dry_run = false;
    for _ in 0..2 {
        engine.sync_many(vec![], &opts).await.unwrap();
        assert_eq!(read("xym"), initial);
        assert_eq!(read("local"), local);
    }

    post.content = "正文改了".into();
    post.tags.clear();
    ingest(post);
    assert_eq!(read("xym"), (initial.0, "正文改了".into(), None));
}

#[test]
fn mirrored_comment_text_and_facets_are_repaired_and_updated_together() {
    type Row = (String, String, String, String, Option<String>);

    let dir = tempfile::tempdir().unwrap();
    let storage = StorageConfig {
        db_path: dir.path().join("shared.db"),
        blob_dir: dir.path().join("blobs"),
        ..StorageConfig::default()
    };
    let store = SqliteStore::open(storage.clone()).unwrap();
    let server = Connection::open(&storage.db_path).unwrap();
    let config = AppConfig::default();
    let mut post = mirrored_post();
    let mut comment = UnifiedComment {
        id: "43".into(),
        post_id: post.id.clone(),
        parent_id: None,
        reply_to: Some("同学".into()),
        author: "评论人".into(),
        author_id: Some(101),
        author_avatar: None,
        is_anonymous: false,
        content: "回复@同学：＃失物招领＃".into(),
        like_count: 0,
        images: vec![],
        created_at: post.created_at,
    };

    let ingest = |store: &SqliteStore, post| {
        let stats = store
            .ingest_posts(
                "ncut-xym",
                &config.sources["ncut-xym"],
                &[post],
                &HashMap::new(),
            )
            .unwrap();
        assert_eq!(stats.comments_upserted, 1);
    };
    let read = || -> Row {
        server
            .query_row(
                "SELECT uri, cid, reply_parent_uri, text, facets_json FROM posts
             WHERE external_id = 'xym:comment:43'",
                [],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                    ))
                },
            )
            .unwrap()
    };

    post.comments = vec![comment.clone()];
    ingest(&store, post.clone());
    let initial = read();
    assert_eq!(initial.3, "＃失物招领＃");
    let facets = initial.4.as_deref().unwrap();
    assert_tag_facets(&initial.3, facets, &[("＃失物招领＃", "失物招领")]);

    // Simulate a shared database written by the previous sync binary.
    server
        .execute_batch(
            "DELETE FROM sync_migrations;
         UPDATE posts SET text = '回复 @同学: 回复@同学：＃失物招领＃', facets_json = NULL
         WHERE external_id = 'xym:comment:43';",
        )
        .unwrap();
    install_server_fts(&server);
    let original_prefix = r#""回复@同学""#;
    assert_eq!(fts_hits(&server, original_prefix), 1);
    drop(store);
    let store = SqliteStore::open(storage.clone()).unwrap();
    assert!(read().4.is_none());
    store
        .ingest_posts(
            "ncut-xym",
            &config.sources["ncut-xym"],
            &[],
            &HashMap::new(),
        )
        .unwrap();
    assert_eq!(read(), initial);
    assert_eq!(fts_hits(&server, original_prefix), 0);
    assert_eq!(fts_hits(&server, "失物招领"), 1);

    comment.content = "正文改了".into();
    post.comments = vec![comment];
    ingest(&store, post.clone());
    ingest(&store, post);
    let current = read();
    assert_eq!(
        (&current.0, &current.1, &current.2),
        (&initial.0, &initial.1, &initial.2)
    );
    assert_eq!(current.3, "正文改了");
    assert!(current.4.is_none());
    assert_eq!(fts_hits(&server, "失物招领"), 0);
    drop(store);
    let _reopened = SqliteStore::open(storage).unwrap();
    assert_eq!(read(), current);
}
