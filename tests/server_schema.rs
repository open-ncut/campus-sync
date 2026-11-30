use campus_sync::config::{AppConfig, DriverKind, StorageConfig};
use campus_sync::driver::UnifiedPost;
use campus_sync::store::SqliteStore;
use chrono::Utc;
use rusqlite::Connection;
use std::collections::HashMap;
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

    let migration =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../open-campus/server/src/db/posts_fts.sql");
    server
        .execute_batch(&std::fs::read_to_string(migration).expect(
            "open-campus must be checked out alongside campus-sync for the schema contract test",
        ))
        .unwrap();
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
