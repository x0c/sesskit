//! Native SQLite transcript rows. Connections remain WAL-visible and read-only.

use std::collections::{HashMap, HashSet};
use std::path::Path;

#[cfg(test)]
use rusqlite::Connection;
use serde_json::Value;

use super::{Sink, TranscriptEvent};
use crate::envelope::ApiError;
use crate::models::SessionInfo;
use crate::parsers::{cursor, opencode::history};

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

pub(super) fn opencode_events(
    session: &SessionInfo,
    keep_output: bool,
) -> Result<Vec<TranscriptEvent>, ApiError> {
    let mut sink = Sink::new(keep_output);
    history::visit_history(
        Path::new(&session.path),
        &session.id,
        history::Detail::Transcript,
        |event| {
            sink.push_activity(event);
        },
    )?;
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
