use campus_sync::config::StorageConfig;
use campus_sync::store::SqliteStore;
use campus_sync::store::cid::cid_from_bytes;
use chrono::{DateTime, Duration, Utc};
use rusqlite::{Connection, params};
use serde_json::{Value, json};
use std::path::Path;
use std::process::Command;

const ACTOR: &str = "did:test:mirror";
const POST_PREFIX: &str = "at://did:test:mirror/app.bsky.feed.post";
const CLOSURE: &str = "北门周三开始封闭请同学们绕行";
const BUS_UPDATE: &str = "校车从东门绕行\n```\n![绕行图](route.png)";

#[test]
fn event_digest_combines_sources_without_mistaking_reposts_for_updates() {
    let dir = tempfile::tempdir().unwrap();
    let conn = create_db(dir.path());
    let cid = seed_posts(&conn);

    let rules = dir.path().join("events.toml");
    std::fs::write(
        &rules,
        format!(
            "[[events]]\nid = \"north-gate\"\ntitle = \"北门临时管制\"\n\
             posts = [\"{POST_PREFIX}/close\", \"{POST_PREFIX}/bus\", \"{POST_PREFIX}/open\"]\n"
        ),
    )
    .unwrap();
    let result = |format| {
        digest(
            dir.path(),
            &[
                "--events",
                "--event-rules",
                rules.to_str().unwrap(),
                "--format",
                format,
            ],
        )
    };
    let report: Value = serde_json::from_str(&result("json")).unwrap();
    let events = report["events"].as_array().unwrap();
    assert_eq!(events.len(), 4);
    let event = &events[2];
    assert_eq!(event["id"], "north-gate");
    assert_eq!(event["confirmed"], true);
    let updates = event["updates"].as_array().unwrap();
    assert_eq!(updates.len(), 3);
    assert_eq!(updates[0]["text"], CLOSURE);
    assert_eq!(
        updates[0]["sources"][0]["uri"],
        format!("{POST_PREFIX}/close")
    );
    assert_eq!(
        updates[0]["sources"][1]["uri"],
        format!("{POST_PREFIX}/copy")
    );
    assert_eq!(updates[1]["text"], BUS_UPDATE);
    assert_eq!(updates[2]["text"], "北门现已开放");

    let suggestions = report["suggestions"].as_array().unwrap();
    assert_eq!(suggestions.len(), 2);
    assert_eq!(
        suggestions[0]["evidence"],
        json!({"kind": "shared_image", "cid": cid})
    );
    assert_eq!(
        suggestions[0]["event_ids"],
        json!([events[1]["id"], "north-gate"])
    );
    assert_eq!(suggestions[1]["evidence"]["kind"], "shared_text");
    assert_eq!(
        suggestions[1]["event_ids"],
        json!([events[3]["id"], "north-gate"])
    );
    let legacy_uri = "legacy/![原帖](copy.png)";
    conn.execute(
        "UPDATE posts SET uri = ?1 WHERE rkey = 'copy'",
        [legacy_uri],
    )
    .unwrap();
    conn.execute("UPDATE posts SET text = '' WHERE rkey = 'same-text'", [])
        .unwrap();
    let markdown = result("markdown");
    assert!(markdown.contains("/profile/did:test:mirror/post/close>)"));
    assert!(markdown.contains(&format!(
        "  ```\n  {legacy_uri}\n  ```\n\n````\n{BUS_UPDATE}\n````\n\n- "
    )));
    assert!(markdown.contains("## 同学发了另一条说明 校车\n"));
    assert!(markdown.contains("## 图片动态\n"));
    assert!(!markdown.contains("\n```\n```\n"));

    let original: Value = serde_json::from_str(&digest(dir.path(), &["--format", "json"])).unwrap();
    assert_eq!(original["posts"].as_array().unwrap().len(), 6);
}

#[test]
fn an_unlisted_original_before_the_window_prevents_repost_only_progress() {
    let dir = tempfile::tempdir().unwrap();
    let conn = create_db(dir.path());
    let now = Utc::now();
    let images = json!([{ "cid": cid_from_bytes(b"gate notice") }]).to_string();
    for (key, platform, school, source, hours, text, attachments) in [
        (
            "original",
            "dlxy",
            12,
            "ncut-dlxy",
            30,
            "北门　封闭",
            images.as_str(),
        ),
        (
            "older-copy",
            "xym",
            3,
            "ncut-xym",
            26,
            "北门 封闭",
            images.as_str(),
        ),
        (
            "copy",
            "xym",
            3,
            "ncut-xym",
            1,
            "北门 封闭",
            images.as_str(),
        ),
        ("open", "dlxy", 12, "ncut-dlxy", 3, "北门现已开放", "[]"),
    ] {
        insert_post(
            &conn,
            key,
            platform,
            school,
            source,
            now - Duration::hours(hours),
            text,
            attachments,
        );
    }
    let report = |args: &[&str]| -> Value {
        let mut flags = vec!["--events", "--format", "json", "--hours", "24"];
        flags.extend_from_slice(args);
        serde_json::from_str(&digest(dir.path(), &flags)).unwrap()
    };
    let all = report(&[]);
    assert_eq!(all["events"].as_array().unwrap().len(), 1);
    assert_eq!(all["events"][0]["updates"][0]["text"], "北门现已开放");

    let rules = dir.path().join("events.toml");
    std::fs::write(&rules, format!(
        "[[events]]\nid = 'gate'\ntitle = '北门'\nposts = ['{POST_PREFIX}/copy', '{POST_PREFIX}/open']"
    )).unwrap();
    let confirmed = report(&["--event-rules", rules.to_str().unwrap()]);
    let updates = confirmed["events"][0]["updates"].as_array().unwrap();
    assert_eq!(updates.len(), 2);
    let sources: Vec<_> = updates[0]["sources"]
        .as_array()
        .unwrap()
        .iter()
        .map(|source| source["uri"].as_str().unwrap())
        .collect();
    assert_eq!(
        sources,
        [
            format!("{POST_PREFIX}/original"),
            format!("{POST_PREFIX}/copy")
        ]
    );
    assert_eq!(updates[1]["text"], "北门现已开放");

    // With just this source the 26-hour-old copy establishes the origin.
    assert_eq!(report(&["--source", "ncut-xym"])["events"], json!([]));
    conn.execute("DELETE FROM posts WHERE rkey = 'older-copy'", [])
        .unwrap();
    let filtered = report(&["--source", "ncut-xym"]);
    assert_eq!(
        filtered["events"][0]["updates"][0]["sources"][0]["uri"],
        format!("{POST_PREFIX}/copy")
    );
}

#[test]
fn event_rules_follow_uri_redirects_and_reject_conflicting_owners() {
    let dir = tempfile::tempdir().unwrap();
    let conn = create_db(dir.path());
    insert_post(
        &conn,
        "notice",
        "xym",
        3,
        "ncut-xym",
        Utc::now() - Duration::hours(1),
        "北门现已开放",
        "[]",
    );
    let old = "at://did:test:previous/app.bsky.feed.post/notice";
    let current = format!("{POST_PREFIX}/notice");
    conn.execute(
        "INSERT INTO uri_redirects VALUES (?1, ?2, ?3)",
        params![old, current, Utc::now().to_rfc3339()],
    )
    .unwrap();
    let store = SqliteStore::open_read_only(StorageConfig {
        db_path: dir.path().join("campus.db"),
        ..StorageConfig::default()
    })
    .unwrap();
    let report =
        |rules: &str| store.collect_event_timeline(24, 10, None, &toml::from_str(rules).unwrap());
    let gate = "[[events]]\nid = 'gate'\ntitle = '北门'\n";
    for members in [format!("'{old}'"), format!("'{old}', '{current}'")] {
        let result = report(&format!("{gate}posts = [{members}]")).unwrap();
        assert_eq!(result.events.len(), 1);
        assert_eq!(result.events[0].id, "gate");
        let sources = &result.events[0].updates[0].sources;
        assert_eq!(sources.len(), 1);
        assert_eq!(sources[0].uri, current);
    }
    let error = report(&format!(
        "{gate}posts = ['{old}']\n[[events]]\nid = 'other'\ntitle = '另一事件'\nposts = ['{current}']"
    )).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("assigned to both gate and other")
    );
}

fn create_db(dir: &Path) -> Connection {
    let storage = StorageConfig {
        db_path: dir.join("campus.db"),
        ..StorageConfig::default()
    };
    SqliteStore::open(storage.clone()).unwrap();
    let conn = Connection::open(storage.db_path).unwrap();
    conn.execute(
        "INSERT INTO users(did, handle, created_at) VALUES (?1, 'mirror.test', ?2)",
        params![ACTOR, Utc::now().to_rfc3339()],
    )
    .unwrap();
    conn
}

fn seed_posts(conn: &Connection) -> String {
    let now = Utc::now();
    let cid = cid_from_bytes(b"synthetic campus map");
    let images = json!([{ "cid": cid }]).to_string();
    let other_image = json!([{ "cid": cid_from_bytes(b"another campus map") }]).to_string();
    for (key, platform, school, source, hours_ago, text, images) in [
        (
            "close",
            "dlxy",
            12,
            "ncut-dlxy",
            30,
            CLOSURE,
            images.as_str(),
        ),
        ("copy", "xym", 3, "ncut-xym", 1, CLOSURE, images.as_str()),
        ("bus", "xym", 3, "ncut-xym", 4, BUS_UPDATE, images.as_str()),
        ("open", "dlxy", 12, "ncut-dlxy", 3, "北门现已开放", "[]"),
        (
            "pending",
            "xym",
            3,
            "ncut-xym",
            2,
            "同学发了另一条说明\r校车",
            images.as_str(),
        ),
        (
            "other-school",
            "xym",
            12,
            "other-xym",
            1,
            CLOSURE,
            images.as_str(),
        ),
        (
            "same-text",
            "xym",
            3,
            "ncut-xym",
            5,
            CLOSURE,
            other_image.as_str(),
        ),
    ] {
        insert_post(
            conn,
            key,
            platform,
            school,
            source,
            now - Duration::hours(hours_ago),
            text,
            images,
        );
    }
    cid
}

#[allow(clippy::too_many_arguments)]
fn insert_post(
    conn: &Connection,
    key: &str,
    platform: &str,
    school: i64,
    source: &str,
    time: DateTime<Utc>,
    text: &str,
    images: &str,
) {
    conn.execute(
        "INSERT INTO posts(uri, rkey, cid, author_did, text, images_json, source, school_id,
                           source_key, created_at)
         VALUES (?1, ?2, 'test', ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        params![
            format!("{POST_PREFIX}/{key}"),
            key,
            ACTOR,
            text,
            images,
            platform,
            school,
            source,
            time.to_rfc3339()
        ],
    )
    .unwrap();
}

fn digest(dir: &Path, args: &[&str]) -> String {
    let output = Command::new(env!("CARGO_BIN_EXE_campus-sync"))
        .args(["--config", "missing.toml", "--db", "campus.db", "digest"])
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}
