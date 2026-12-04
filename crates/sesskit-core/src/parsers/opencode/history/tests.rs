use super::{visit_history, visit_snapshot, Detail, Event, Kind};
use crate::parsers::ScanOptions;
use rusqlite::{params, Connection};
use serde_json::json;
use std::path::Path;

const LEGACY: &str = "CREATE TABLE session(id TEXT PRIMARY KEY);
    CREATE TABLE message(id TEXT,session_id TEXT,data TEXT,time_created INTEGER);
    CREATE TABLE part(id TEXT,message_id TEXT,data TEXT);";
const CURRENT: &str = "CREATE TABLE session_message(id TEXT,session_id TEXT,type TEXT,data TEXT,time_created INTEGER,seq INTEGER);";

fn v2(db: &Connection, id: &str, role: &str, time: i64, seq: i64, data: serde_json::Value) {
    db.execute(
        "INSERT INTO session_message VALUES (?1,'s',?2,?3,?4,?5)",
        params![id, role, data.to_string(), time, seq],
    )
    .unwrap();
}

fn messages(db: &mut Connection, errors: bool) -> Vec<String> {
    let mut messages = Vec::new();
    visit_snapshot(db, "s", Detail::Conversation, |event| {
        if let Some(message) = event.into_conversation(errors) {
            messages.push(message.text);
        }
    })
    .unwrap();
    messages
}

#[test]
fn migrated_session_family_does_not_depend_on_visible_content() {
    let mut db = Connection::open_in_memory().unwrap();
    db.execute_batch(LEGACY).unwrap();
    db.execute_batch(CURRENT).unwrap();
    db.execute_batch("CREATE TABLE session_v2(id TEXT,title TEXT,directory TEXT,time_updated INTEGER,parent_id TEXT);
        INSERT INTO session VALUES('s'); INSERT INTO session_v2 VALUES('s','shadow','/',1700000000000,NULL);").unwrap();
    v2(
        &db,
        "m2",
        "user",
        1_700_000_000_000,
        1,
        json!({"text":"shadowed"}),
    );
    assert!(messages(&mut db, false).is_empty());
    let opts = ScanOptions {
        home: "/".into(),
        limit: 5,
        include_missing_cwd: false,
    };
    assert!(
        super::super::scan_v2_db(Path::new("test.db"), &db, &opts, Some("s"))
            .unwrap()
            .is_empty()
    );
    db.execute_batch("INSERT INTO message VALUES('m1','s','{\"role\":\"user\"}',1700000000000);
        INSERT INTO part VALUES('p0','m1','{\"type\":\"text\",\"text\":\"context\",\"synthetic\":1}');
        INSERT INTO part VALUES('p1','m1','{\"type\":\"text\",\"text\":\"native\"}');").unwrap();
    assert_eq!(messages(&mut db, false), ["native"]);
    let mut seen = Vec::new();
    visit_snapshot(&mut db, "s", Detail::Conversation, |event| {
        seen.push((
            event.source.family,
            event.source.message_id.unwrap().to_owned(),
            event.source.part_id.unwrap().to_owned(),
        ));
    })
    .unwrap();
    assert_eq!(
        seen,
        [("opencode_v1_message", "m1".to_owned(), "p1".to_owned())]
    );
    assert_eq!(
        visit_snapshot(&mut db, "missing", Detail::Conversation, |_| {})
            .unwrap_err()
            .code,
        "not_found"
    );
}

#[test]
fn v2_preserves_native_text_and_projects_tool_and_error_evidence() {
    let mut db = Connection::open_in_memory().unwrap();
    db.execute_batch(CURRENT).unwrap();
    let base = 1_760_000_000_000;
    v2(
        &db,
        "u",
        "user",
        base,
        1,
        json!({"text":"  original\n", "time":{"created":base-100}}),
    );
    v2(
        &db,
        "a",
        "assistant",
        base + 300,
        2,
        json!({"error":{"data":{"message":"quota exceeded"}}}),
    );
    v2(
        &db,
        "z",
        "assistant",
        base + 200,
        2,
        json!({"content":[
            {"type":"text","text":"Before"},
            {"type":"tool","id":"t1","name":"read","state":{"input":"{\"path\":\"test\"}","status":"completed","content":"ok"}},
            {"type":"text","text":"After"}
        ]}),
    );
    assert_eq!(
        messages(&mut db, false),
        ["  original\n", "Before", "After"]
    );
    assert_eq!(
        messages(&mut db, true),
        ["  original\n", "Before", "After", "quota exceeded"]
    );
    let mut kinds = Vec::new();
    visit_snapshot(
        &mut db,
        "s",
        Detail::Transcript,
        |Event {
             kind, timestamp, ..
         }| {
            kinds.push(match kind {
                Kind::UserText { source, .. } => {
                    assert_eq!(source, "  original\n");
                    assert_eq!(timestamp, Some((base - 100) as f64 / 1000.0));
                    "user"
                }
                Kind::AssistantText("Before") => "before",
                Kind::AssistantText("After") => "after",
                Kind::ToolCall {
                    id: Some("t1"),
                    input: Some(input),
                    ..
                } => {
                    assert_eq!(input["path"], "test");
                    "call"
                }
                Kind::ToolResult {
                    call_id: Some("t1"),
                    failed: Some(false),
                    ..
                } => "result",
                Kind::ErrorOnly {
                    text: "quota exceeded",
                    legacy_transcript: true,
                } => "error",
                _ => panic!("unexpected activity variant"),
            });
        },
    )
    .unwrap();
    assert_eq!(
        kinds,
        ["user", "before", "call", "result", "after", "error"]
    );
}

#[test]
fn wal_update_is_visible_on_the_next_read_but_not_inside_the_snapshot() {
    let dir = std::env::temp_dir().join(format!(
        "sesskit-opencode-wal-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir(&dir).unwrap();
    let path = dir.join("history.db");
    let writer = Connection::open(&path).unwrap();
    writer
        .execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;")
        .unwrap();
    writer.execute_batch(LEGACY).unwrap();
    writer.execute_batch("INSERT INTO session VALUES('s');
        INSERT INTO message VALUES('m1','s','{\"role\":\"user\"}',1700000000000),('m2','s','{\"role\":\"assistant\"}',1700000000010);
        INSERT INTO part VALUES('p1','m1','{\"type\":\"text\",\"text\":\"question\"}'),('p2','m2','{\"type\":\"text\",\"text\":\"old\"}');").unwrap();
    let mut current = Vec::new();
    visit_history(&path, "s", Detail::Conversation, |event| {
        if current.is_empty() {
            let updated = json!({"type":"text","text":"updated"}).to_string();
            writer
                .execute("UPDATE part SET data=?1 WHERE id='p2'", [updated])
                .unwrap();
        }
        if let Some(message) = event.into_conversation(false) {
            current.push(message.text);
        }
    })
    .unwrap();
    assert_eq!(current, ["question", "old"]);
    let mut next = Vec::new();
    visit_history(&path, "s", Detail::Conversation, |event| {
        if let Some(message) = event.into_conversation(false) {
            next.push(message.text);
        }
    })
    .unwrap();
    assert_eq!(next, ["question", "updated"]);
    drop(writer);
    std::fs::remove_dir_all(&dir).unwrap();
}
