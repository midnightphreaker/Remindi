use remindi_codex::bridge::*;
use serde_json::json;

#[test]
fn deadlines_and_isolation() {
    let target = Target::new("home", "thread");
    let item = json!({"id":"abc","project_id":"home","source_session_id":"thread","message":"check","state":"scheduled","occurrence_no":1,"next_fire_at":"1970-01-01T00:01:43Z"});
    let mut page = json!({"items":[item],"next_cursor":null});
    let first = scan(&target, &page, 100000).unwrap();
    assert_eq!(first.delay_ms, 3000);
    assert!(first.due.is_empty());
    let due = scan(&target, &page, 103000).unwrap();
    assert_eq!(due.due.len(), 1);
    page["items"][0]["state"] = json!("snoozed");
    page["items"][0]["snooze_until"] = json!("1970-01-01T00:01:45Z");
    assert_eq!(scan(&target, &page, 103000).unwrap().delay_ms, 2000);
    page["items"][0]["state"] = json!("cancelled");
    assert!(scan(&target, &page, 110000).unwrap().due.is_empty());
    page["items"][0]["state"] = json!("scheduled");
    page["items"][0]["source_session_id"] = json!("other");
    assert!(scan(&target, &page, 110000).unwrap().due.is_empty());
    page["items"][0]["source_session_id"] = json!(null);
    assert!(scan(&target, &page, 110000).unwrap().due.is_empty());
    page["items"][0]["next_fire_at"] = json!(null);
    assert!(scan(&target, &page, 110000).unwrap().due.is_empty());
}

#[test]
fn receipts_survive_restart_and_recurrence() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("inbox");
    let target = Target::new("home", "thread");
    let mut page = json!({"items":[{"id":"abc","project_id":"home","source_session_id":"thread","message":"check","state":"due","occurrence_no":1,"next_fire_at":"1970-01-01T00:01:43Z"}]});
    let due = scan(&target, &page, 103000).unwrap().due;
    let db = Inbox::open(&path).unwrap();
    assert_eq!(db.deliver(&target, &due, "display").unwrap().len(), 1);
    assert_eq!(db.deliver(&target, &due, "prompt").unwrap().len(), 1);
    drop(db);
    let db = Inbox::open(&path).unwrap();
    assert!(db.deliver(&target, &due, "prompt").unwrap().is_empty());
    page["items"][0]["occurrence_no"] = json!(2);
    let due = scan(&target, &page, 103000).unwrap().due;
    assert_eq!(db.deliver(&target, &due, "prompt").unwrap().len(), 1);
}
