use campus_sync::store::cid::cid_from_bytes;
use campus_sync::store::sqlite::replay;
use serde_json::json;

const FIXTURE: &[u8] = include_bytes!("fixtures/replay-north-gate.ndjson");

#[test]
fn replay_reports_parent_and_media_changes_with_stable_actor_identities() {
    let report = serde_json::to_value(replay::run(FIXTURE).unwrap()).unwrap();
    let repeated = serde_json::to_value(replay::run(FIXTURE).unwrap()).unwrap();
    assert_eq!(report, repeated);
    assert_eq!(report["version"], 1);
    assert_eq!(report["now"], "2026-11-30T08:00:00Z");

    let batches = report["batches"].as_array().unwrap();
    assert_eq!(batches.len(), 3);
    let first = batches[0]["changes"].as_array().unwrap();
    assert_eq!(first.len(), 2);
    assert_eq!(first[0]["external_id"], "xym:comment:102");
    assert_eq!(first[0]["parent_external_id"], "xym:post:100");
    assert_eq!(first[0]["root_external_id"], "xym:post:100");
    assert_eq!(first[0]["images"], json!([]));
    assert_eq!(
        first[0]["author"],
        json!({
            "kind": "anonymous",
            "scope": "xym:100:匿名同学",
            "display_name": "匿名同学",
            "avatar_cid": null,
            "created_at": "2026-11-30T08:00:00+00:00"
        })
    );
    assert_eq!(first[1]["external_id"], "xym:post:100");
    assert_eq!(first[1]["author"]["uid"], "5");
    assert_eq!(
        first[1]["author"]["avatar_cid"],
        cid_from_bytes(b"fixture avatar")
    );

    let second = batches[1]["changes"].as_array().unwrap();
    assert_eq!(second.len(), 2);
    assert_eq!(second[0]["external_id"], "xym:comment:101");
    assert_eq!(second[1]["external_id"], "xym:comment:102");
    assert_eq!(second[1]["parent_external_id"], "xym:comment:101");
    assert_eq!(second[1]["root_external_id"], "xym:post:100");
    assert_eq!(
        second[1]["images"],
        json!([{"cid": cid_from_bytes(b"fixture north gate"), "width": 640, "height": 480}])
    );
    assert_eq!(batches[2]["changes"], json!([]));
}
