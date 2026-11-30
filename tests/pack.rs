use campus_sync::config::StorageConfig;
use campus_sync::pack::{PackSelection, create_pack, verify_pack};
use campus_sync::store::{SqliteStore, cid::cid_from_bytes};
use rusqlite::{Connection, params};
use serde_json::json;
use std::fs;
use std::io::Read;
use std::path::Path;

const AUTHOR: &str = "did:test:author";
const OLD_AUTHOR: &str = "did:test:old";
const NOW: &str = "2026-11-30T10:00:00Z";
const SHARED_IMAGE: &[u8] = b"test shared image payload";
const SECOND_IMAGE: &[u8] = b"test second image payload";

#[test]
fn full_and_incremental_packs_share_content_addressed_images() {
    let dir = tempfile::tempdir().unwrap();
    let (store, db) = create_store(dir.path());
    let shared = add_image(&store, &db, SHARED_IMAGE);
    add_post(&db, AUTHOR, "first", "ncut-xym", Some(&shared));
    let second = add_post(&db, AUTHOR, "second", "ncut-xym", None);
    let legacy_images = json!([
        { "url": format!("/blobs/{shared}") },
        { "url": "https://fixture.test/external.png" }
    ]);
    db.execute(
        "UPDATE posts SET images_json = ?1 WHERE uri = ?2",
        params![legacy_images.to_string(), second],
    )
    .unwrap();

    let full = dir.path().join("full.tar");
    let create = |path: &Path, base: Option<&Path>| {
        create_pack(&store, path, PackSelection::default(), base).unwrap()
    };
    let summary = create(&full, None);
    assert_eq!(
        (
            summary.posts,
            summary.attachments,
            summary.included_attachments
        ),
        (2, 1, 1)
    );
    let archive = entries(&full);
    assert_eq!(
        archive[2],
        (format!("images/{shared}.png"), SHARED_IMAGE.to_vec())
    );
    assert_eq!(archive.len(), 3);
    let markdown = str::from_utf8(&archive[1].1).unwrap();
    assert_eq!(markdown.matches(&format!("images/{shared}.png")).count(), 2);

    let duplicate = dir.path().join("duplicate.tar");
    assert_eq!(
        create(&duplicate, None).manifest_sha256,
        summary.manifest_sha256
    );
    assert_eq!(fs::read(duplicate).unwrap(), fs::read(&full).unwrap());

    let new = add_image(&store, &db, SECOND_IMAGE);
    add_post(&db, AUTHOR, "third", "ncut-xym", Some(&new));
    let increment = dir.path().join("increment.tar");
    let delta = create(&increment, Some(&full));
    assert_eq!(
        (delta.posts, delta.attachments, delta.included_attachments),
        (3, 2, 1)
    );
    assert_eq!(
        delta.base_manifest_sha256.as_deref(),
        Some(summary.manifest_sha256.as_str())
    );
    let increment_entries = entries(&increment);
    assert_eq!(increment_entries.len(), 3);
    assert_eq!(
        increment_entries[2],
        (format!("images/{new}.png"), SECOND_IMAGE.to_vec())
    );
    assert_eq!(
        verify_pack(&increment, Some(&full))
            .unwrap()
            .manifest_sha256,
        delta.manifest_sha256
    );
    assert!(verify_pack(&increment, None).is_err());

    let next = dir.path().join("next.tar");
    assert_eq!(create(&next, Some(&increment)).included_attachments, 0);
    assert!(verify_pack(&next, Some(&increment)).is_ok());
    assert!(verify_pack(&next, Some(&full)).is_err());
    assert!(create_pack(&store, &full, PackSelection::default(), Some(&full)).is_err());
    assert_eq!(
        verify_pack(&full, None).unwrap().manifest_sha256,
        summary.manifest_sha256
    );
}

#[test]
fn pack_verification_detects_corrupt_attachment_or_markdown_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let (store, db) = create_store(dir.path());
    let cid = add_image(&store, &db, SHARED_IMAGE);
    add_post(&db, AUTHOR, "test-post", "ncut-xym", Some(&cid));
    let pack = dir.path().join("full.tar");
    create_pack(&store, &pack, PackSelection::default(), None).unwrap();

    let bytes = fs::read(&pack).unwrap();
    let corrupt = dir.path().join("corrupt.tar");
    for (target, message) in [
        (SHARED_IMAGE, "CID mismatch"),
        ("测试正文 test-post".as_bytes(), "Markdown digest mismatch"),
    ] {
        let mut modified = bytes.clone();
        let index = modified
            .windows(target.len())
            .position(|slice| slice == target)
            .unwrap();
        modified[index] ^= 1;
        fs::write(&corrupt, modified).unwrap();
        let error = verify_pack(&corrupt, None).unwrap_err();
        assert!(format!("{error:#}").contains(message));
    }

    let blob_path = store.storage().blob_dir.join(&cid);
    let mut wrong = SHARED_IMAGE.to_vec();
    wrong[0] ^= 1;
    fs::write(blob_path, wrong).unwrap();
    let failed = dir.path().join("failed.tar");
    assert!(create_pack(&store, &failed, PackSelection::default(), None).is_err());
    assert!(!failed.exists());
}

#[test]
fn explicit_selection_resolves_redirects_and_exports_only_public_mirrored_threads() {
    let dir = tempfile::tempdir().unwrap();
    let (store, db) = create_store(dir.path());
    let root = add_post(&db, AUTHOR, "root", "ncut-xym", None);
    let other = add_post(&db, AUTHOR, "other-school", "bupt-xym", None);
    add_post(&db, OLD_AUTHOR, "opted-out", "ncut-xym", None);
    let reply = add_post(&db, AUTHOR, "public-reply", "ncut-xym", None);
    let local = add_post(&db, AUTHOR, "local-reply", "local", None);
    db.execute(
        "UPDATE posts SET reply_root_uri = ?1, reply_parent_uri = ?1 WHERE uri IN (?2, ?3)",
        params![root, reply, local],
    )
    .unwrap();
    let old_uri = format!("at://{OLD_AUTHOR}/app.bsky.feed.post/root");
    db.execute(
        "INSERT INTO uri_redirects (old_uri, new_uri, created_at) VALUES (?1, ?2, ?3)",
        params![old_uri, root, NOW],
    )
    .unwrap();

    let unfiltered = dir.path().join("default.tar");
    assert_eq!(
        create_pack(&store, &unfiltered, PackSelection::default(), None)
            .unwrap()
            .posts,
        2
    );

    let pack = dir.path().join("selected.tar");
    let posts = [old_uri, root.clone()];
    let selected = PackSelection {
        source: Some("ncut-xym"),
        posts: &posts,
    };
    assert_eq!(create_pack(&store, &pack, selected, None).unwrap().posts, 1);
    let archive = entries(&pack);
    let manifest: serde_json::Value = serde_json::from_slice(&archive[0].1).unwrap();
    assert!(manifest["posts"].get(&root).is_some());
    let markdown = str::from_utf8(&archive[1].1).unwrap();
    assert!(markdown.contains("测试正文 public-reply"));
    assert!(!markdown.contains("测试正文 local-reply"));
    assert!(!markdown.contains("测试正文 opted-out"));
    assert!(!markdown.contains("测试正文 other-school"));

    let posts = [other];
    let wrong_source = PackSelection {
        source: Some("ncut-xym"),
        posts: &posts,
    };
    assert!(create_pack(&store, &dir.path().join("excluded.tar"), wrong_source, None).is_err());
}

fn create_store(path: &Path) -> (SqliteStore, Connection) {
    let storage = StorageConfig {
        db_path: path.join("campus.db"),
        blob_dir: path.join("blobs"),
        ..StorageConfig::default()
    };
    fs::create_dir(&storage.blob_dir).unwrap();
    let store = SqliteStore::open(storage.clone()).unwrap();
    let db = Connection::open(storage.db_path).unwrap();
    db.execute(
        "INSERT INTO users (did, handle, lifecycle_state, created_at) VALUES
            (?1, 'example.test', 'shadow', ?3),
            (?2, 'old.example.test', 'opted_out', ?3)",
        params![AUTHOR, OLD_AUTHOR, NOW],
    )
    .unwrap();
    (store, db)
}

fn add_image(store: &SqliteStore, db: &Connection, payload: &[u8]) -> String {
    let cid = cid_from_bytes(payload);
    let path = store.storage().blob_dir.join(&cid);
    fs::write(&path, payload).unwrap();
    db.execute(
        "INSERT INTO blobs (cid, mime_type, size, file_path, uploader_did, created_at)
         VALUES (?1, 'image/png', ?2, ?3, ?4, ?5)",
        params![cid, payload.len(), path.to_str(), AUTHOR, NOW],
    )
    .unwrap();
    cid
}

fn add_post(
    db: &Connection,
    author: &str,
    key: &str,
    source_key: &str,
    image: Option<&str>,
) -> String {
    let uri = format!("at://{author}/app.bsky.feed.post/{key}");
    let images = image.map_or_else(|| json!([]), |cid| json!([{ "cid": cid }]));
    let source = if source_key == "local" {
        "local"
    } else {
        "xym"
    };
    db.execute(
        "INSERT INTO posts (uri, rkey, cid, author_did, text, images_json, source, source_key, created_at)
         VALUES (?1, ?2, 'record-cid', ?3, ?4, ?5, ?6, ?7, ?8)",
        params![uri, key, author, format!("测试正文 {key}"), images.to_string(), source, source_key, NOW],
    )
    .unwrap();
    uri
}

fn entries(path: &Path) -> Vec<(String, Vec<u8>)> {
    let mut archive = tar::Archive::new(fs::File::open(path).unwrap());
    archive
        .entries()
        .unwrap()
        .map(|entry| {
            let mut entry = entry.unwrap();
            let path = entry.path().unwrap().to_str().unwrap().to_owned();
            let mut bytes = Vec::new();
            entry.read_to_end(&mut bytes).unwrap();
            (path, bytes)
        })
        .collect()
}
