//! Native SQLite transcript rows. Connections remain WAL-visible and read-only.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use rusqlite::{params, Connection};
use serde_json::Value;

use super::{Sink, TranscriptEvent};
use crate::envelope::ApiError;
use crate::models::SessionInfo;
use crate::parsers::{cursor, opencode, parse_json_timestamp};

fn unreadable(e: impl std::fmt::Display) -> ApiError {
    ApiError::not_found(format!("cannot read SQLite session history: {e}"))
}

fn string(value: &Value) -> Option<String> {
    value.as_str().filter(|s| !s.is_empty()).map(str::to_owned)
}

pub(super) fn tool_input(raw: &Value) -> Option<Value> {
    if raw.is_null() {
        return None;
    }
    Some(
        raw.as_str()
            .and_then(|s| serde_json::from_str(s).ok())
            .unwrap_or_else(|| raw.clone()),
    )
}

fn open_part(sink: &mut Sink, part: &Value, role: &str, id: &str, ts: Option<f64>, v2: bool) {
    if part["synthetic"].as_bool() == Some(true) {
        return;
    }
    match part["type"].as_str() {
        Some("text") if matches!(role, "user" | "assistant") => {
            if let Some(text) = string(&part["text"]) {
                sink.push_text(
                    if role == "user" {
                        "user_message"
                    } else {
                        "assistant_message"
                    },
                    ts,
                    text,
                );
            }
        }
        Some("reasoning" | "thinking" | "compaction") => {
            if let Some(text) = string(&part["text"]).or_else(|| string(&part["state"]["summary"]))
            {
                sink.push_text("thinking", ts, text);
            }
        }
        Some("tool") => {
            let state = &part["state"];
            let call_id = string(&part[if v2 { "id" } else { "callID" }])
                .or_else(|| (!id.is_empty()).then(|| id.to_owned()));
            let name =
                string(&part[if v2 { "name" } else { "tool" }]).unwrap_or_else(|| "tool".into());
            sink.push_tool_call(ts, call_id.clone(), name, tool_input(&state["input"]));
            let status = state["status"].as_str();
            if matches!(status, Some("completed" | "error")) {
                let failed = status == Some("error");
                let key = if failed {
                    "error"
                } else if v2 {
                    "content"
                } else {
                    "output"
                };
                sink.push_tool_result(
                    ts,
                    call_id,
                    Some(if failed { "error" } else { "ok" }.into()),
                    sink.output(state.get(key)),
                );
            }
        }
        _ => {}
    }
}

fn opencode_v2(conn: &Connection, id: &str, sink: &mut Sink) -> Result<bool, ApiError> {
    if !opencode::table_exists(conn, "session_message") {
        return Ok(false);
    }
    let mut statement = conn.prepare("SELECT id, type, data, time_created FROM session_message WHERE session_id=?1 ORDER BY seq,id").map_err(unreadable)?;
    let mut rows = statement.query([id]).map_err(unreadable)?;
    let mut found = false;
    while let Some(row) = rows.next().map_err(unreadable)? {
        found = true;
        let mid: String = row.get(0).map_err(unreadable)?;
        let role: String = row
            .get::<_, Option<String>>(1)
            .map_err(unreadable)?
            .unwrap_or_default();
        let Some(raw) = row.get::<_, Option<String>>(2).map_err(unreadable)? else {
            continue;
        };
        let Ok(data) = serde_json::from_str::<Value>(&raw) else {
            continue;
        };
        let ts = parse_json_timestamp(data["time"].get("created")).or_else(|| {
            row.get::<_, f64>(3)
                .ok()
                .map(|t| if t > 1e12 { t / 1000.0 } else { t })
        });
        match role.as_str() {
            "user" => sink.push_text("user_message", ts, opencode::extract_v2_text(&data)),
            "assistant" => {
                let before = sink.events.len();
                if let Some(parts) = data["content"]
                    .as_array()
                    .or_else(|| data["parts"].as_array())
                {
                    for part in parts {
                        open_part(sink, part, "assistant", &mid, ts, true);
                    }
                } else if let Some(text) =
                    string(&data["content"]).or_else(|| string(&data["text"]))
                {
                    sink.push_text("assistant_message", ts, text);
                }
                if !sink.events[before..]
                    .iter()
                    .any(|e| e.event_type == "assistant_message")
                {
                    if let Some(error) = opencode::error_text_from_value(&data) {
                        sink.push_text("assistant_message", ts, error);
                    }
                }
            }
            "compaction" => {
                if let Some(text) = string(&data["summary"]) {
                    sink.push_text("thinking", ts, text);
                }
            }
            _ => {}
        }
    }
    Ok(found)
}

fn opencode_v1(conn: &Connection, id: &str, sink: &mut Sink) -> Result<(), ApiError> {
    if !opencode::table_exists(conn, "message") || !opencode::table_exists(conn, "part") {
        return Ok(());
    }
    let mut msgs = conn
        .prepare(
            "SELECT id,data,time_created FROM message WHERE session_id=?1 ORDER BY time_created,id",
        )
        .map_err(unreadable)?;
    let mut parts = conn
        .prepare("SELECT id,data FROM part WHERE message_id=?1 ORDER BY id")
        .map_err(unreadable)?;
    let mut rows = msgs.query([id]).map_err(unreadable)?;
    while let Some(row) = rows.next().map_err(unreadable)? {
        let mid: String = row.get(0).map_err(unreadable)?;
        let Some(raw) = row.get::<_, Option<String>>(1).map_err(unreadable)? else {
            continue;
        };
        let Ok(data) = serde_json::from_str::<Value>(&raw) else {
            continue;
        };
        let role = data["role"].as_str().unwrap_or("");
        let ts = parse_json_timestamp(data["time"].get("created")).or_else(|| {
            row.get::<_, f64>(2)
                .ok()
                .map(|t| if t > 1e12 { t / 1000.0 } else { t })
        });
        let before = sink.events.len();
        let mut part_rows = parts.query(params![mid]).map_err(unreadable)?;
        while let Some(p) = part_rows.next().map_err(unreadable)? {
            let pid: String = p.get(0).map_err(unreadable)?;
            let Some(raw) = p.get::<_, Option<String>>(1).map_err(unreadable)? else {
                continue;
            };
            if let Ok(data) = serde_json::from_str::<Value>(&raw) {
                open_part(sink, &data, role, &pid, ts, false);
            }
        }
        if role == "assistant"
            && !sink.events[before..]
                .iter()
                .any(|e| e.event_type == "assistant_message")
        {
            if let Some(error) = opencode::error_text_from_value(&data) {
                sink.push_text("assistant_message", ts, error);
            }
        }
    }
    Ok(())
}

pub(super) fn opencode_events(
    session: &SessionInfo,
    keep_output: bool,
) -> Result<Vec<TranscriptEvent>, ApiError> {
    let conn = opencode::connect_ro(Path::new(&session.path)).map_err(unreadable)?;
    let mut sink = Sink::new(keep_output);
    if !opencode_v2(&conn, &session.id, &mut sink)? {
        opencode_v1(&conn, &session.id, &mut sink)?;
    }
    Ok(sink.events)
}

pub(super) fn cursor_events(
    session: &SessionInfo,
    keep_output: bool,
) -> Result<Vec<TranscriptEvent>, ApiError> {
    let (dir, path) = cursor::history_paths(Path::new(&session.path));
    let mut sink = Sink::new(keep_output);
    if let Err(error) = cursor_store(&path, &mut sink) {
        let prompts = cursor::prompt_history(&dir);
        if prompts.is_empty() {
            return Err(error);
        }
        sink = Sink::new(keep_output);
        for text in prompts.into_iter().rev() {
            sink.push_text("user_message", None, text);
        }
    } else if sink.events.is_empty() {
        for text in cursor::prompt_history(&dir).into_iter().rev() {
            sink.push_text("user_message", None, text);
        }
    }
    Ok(sink.events)
}

fn result(sink: &mut Sink, id: Option<String>, output: Option<Value>) {
    let status = output
        .as_ref()
        .and_then(|v| v["isError"].as_bool())
        .map(|failed| if failed { "error" } else { "ok" });
    sink.push_tool_result(
        None,
        id,
        status.map(str::to_owned),
        if sink.keep_output { output } else { None },
    );
}

fn cursor_store(path: &Path, sink: &mut Sink) -> Result<(), ApiError> {
    let conn = cursor::connect_ro(path).map_err(unreadable)?;
    let mut statement = conn
        .prepare("SELECT data FROM blobs WHERE substr(data,1,1)=X'7B' ORDER BY rowid")
        .map_err(unreadable)?;
    let mut rows = statement.query([]).map_err(unreadable)?;
    let mut seen_calls = HashSet::new();
    let mut held = Vec::new();
    let mut by_id = HashMap::new();
    while let Some(row) = rows.next().map_err(unreadable)? {
        let raw = row
            .get_ref(0)
            .and_then(|r| r.as_blob().map_err(Into::into))
            .map_err(unreadable)?;
        let Ok(data) = serde_json::from_slice::<Value>(raw) else {
            continue;
        };
        match data["role"].as_str() {
            Some("user") => {
                if let Some(text) = cursor::extract_blob_text(&data, "user") {
                    sink.push_text("user_message", None, text);
                }
            }
            Some("assistant") => {
                if let Some(parts) = data["content"].as_array() {
                    for part in parts {
                        match part["type"].as_str() {
                            Some("thinking" | "reasoning") => {
                                if let Some(t) =
                                    string(&part["text"]).or_else(|| string(&part["thinking"]))
                                {
                                    sink.push_text("thinking", None, t);
                                }
                            }
                            Some("text") => {
                                if let Some(t) = string(&part["text"]) {
                                    sink.push_text("assistant_message", None, t);
                                }
                            }
                            Some("tool-call") => {
                                let id = string(&part["toolCallId"]);
                                sink.push_tool_call(
                                    None,
                                    id.clone(),
                                    string(&part["toolName"]).unwrap_or_else(|| "tool".into()),
                                    tool_input(&part["args"]),
                                );
                                if let Some(id) = id {
                                    if let Some(index) = by_id.remove(&id) {
                                        if let Some((id, output)) =
                                            held.get_mut(index).and_then(Option::take)
                                        {
                                            result(sink, id, output);
                                        }
                                    }
                                    seen_calls.insert(id);
                                }
                            }
                            _ => {}
                        }
                    }
                } else if let Some(t) = string(&data["content"]) {
                    sink.push_text("assistant_message", None, t);
                }
            }
            Some("tool") => {
                for part in data["content"].as_array().into_iter().flatten() {
                    if part["type"].as_str() != Some("tool-result") {
                        continue;
                    }
                    let id = string(&part["toolCallId"]);
                    let output = part.get("result").cloned();
                    if let Some(id) = id.as_ref().filter(|i| !seen_calls.contains(*i)) {
                        if let Some(index) = by_id.insert(id.clone(), held.len()) {
                            held[index] = None;
                        }
                        held.push(Some((Some(id.clone()), output)));
                    } else {
                        result(sink, id, output);
                    }
                }
            }
            _ => {}
        }
    }
    for (id, output) in held.into_iter().flatten() {
        result(sink, id, output);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn opencode_v2_preserves_tool_pair_and_error_only_message() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE session_message(id TEXT,session_id TEXT,type TEXT,data TEXT,time_created INTEGER,seq INTEGER)").unwrap();
        let rows = [
            ("user", json!({"text":"hello"})),
            (
                "assistant",
                json!({"content":[{"type":"tool","id":"id1","name":"read","state":{"input":{"path":"tmp"},"status":"completed","content":"ok"}}]}),
            ),
            (
                "assistant",
                json!({"error":{"data":{"message":"quota exceeded"}}}),
            ),
        ];
        for (i, (role, row)) in rows.iter().enumerate() {
            db.execute("INSERT INTO session_message VALUES (CAST(?1 AS TEXT),'sample',?2,?3,1760000000000,?1)",params![i,role,row.to_string()]).unwrap();
        }
        let mut sink = Sink::new(true);
        assert!(opencode_v2(&db, "sample", &mut sink).unwrap());
        assert_eq!(
            sink.events.iter().map(|e| e.event_type).collect::<Vec<_>>(),
            [
                "user_message",
                "tool_call",
                "tool_result",
                "assistant_message"
            ]
        );
        assert_eq!(sink.events[2].call_id.as_deref(), Some("id1"));
        assert_eq!(sink.events[2].status.as_deref(), Some("ok"));
        assert_eq!(sink.events[3].text.as_deref(), Some("quota exceeded"));
    }

    #[test]
    fn cursor_pairs_result_written_before_call() {
        let root = std::env::temp_dir().join(format!(
            "sesskit-cursor-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join("store.db");
        let db = Connection::open(&path).unwrap();
        db.execute("CREATE TABLE blobs(data BLOB)", []).unwrap();
        let rows = [
            json!({"role":"tool","content":[{"type":"tool-result","toolCallId":"id1","result":{"isError":true}}]}),
            json!({"role":"assistant","content":[{"type":"reasoning","text":"think"},{"type":"tool-call","toolCallId":"id1","toolName":"read","args":"{}"},{"type":"text","text":"done"}]}),
        ];
        for row in rows {
            db.execute(
                "INSERT INTO blobs VALUES (?1)",
                [row.to_string().as_bytes()],
            )
            .unwrap();
        }
        drop(db);
        let mut sink = Sink::new(true);
        cursor_store(&path, &mut sink).unwrap();
        assert_eq!(
            sink.events.iter().map(|e| e.event_type).collect::<Vec<_>>(),
            ["thinking", "tool_call", "tool_result", "assistant_message"]
        );
        assert_eq!(sink.events[2].call_id.as_deref(), Some("id1"));
        assert_eq!(sink.events[2].status.as_deref(), Some("error"));
        std::fs::remove_dir_all(root).unwrap();
    }
}
