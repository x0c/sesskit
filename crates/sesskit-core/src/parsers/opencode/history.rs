//! One ordered, WAL-visible OpenCode history read for conversation and transcript.

use std::path::Path;

use rusqlite::{types::ValueRef, Connection, Row};
use serde_json::Value;

use super::{connect_ro, error_text_from_value, extract_v2_text, table_exists};
use crate::activity::{Event, Kind, Record};
use crate::envelope::ApiError;
use crate::parsers::parse_json_timestamp;

#[cfg(test)]
mod tests;

#[derive(Clone, Copy)]
pub(crate) enum Detail {
    Conversation,
    Transcript,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Family {
    V1,
    V2,
}

fn unreadable(error: impl std::fmt::Display) -> ApiError {
    ApiError::not_found(format!("cannot read OpenCode session history: {error}"))
}

fn has_row(conn: &Connection, sql: &str, id: &str) -> Result<bool, ApiError> {
    conn.query_row(sql, [id], |row| row.get(0))
        .map_err(unreadable)
}

fn json(
    row: &Row<'_>,
    column: usize,
    detail: Detail,
    profile: &str,
) -> Result<Option<Value>, ApiError> {
    let bytes = match row.get_ref(column).map_err(unreadable)? {
        ValueRef::Text(bytes) | ValueRef::Blob(bytes) => bytes,
        _ => return Ok(None),
    };
    Ok(match detail {
        Detail::Conversation => sesskit_stats::projection::listing_value(bytes, profile),
        Detail::Transcript => serde_json::from_slice(bytes).ok(),
    })
}

fn timestamp(data: &Value, row: &Row<'_>, column: usize) -> Option<f64> {
    parse_json_timestamp(data["time"].get("created")).or_else(|| {
        row.get::<_, f64>(column)
            .ok()
            .map(|t| if t > 1e12 { t / 1000.0 } else { t })
    })
}

fn nonblank(text: &Value) -> Option<&str> {
    text.as_str().map(str::trim).filter(|s| !s.is_empty())
}

fn visit_part(
    part: &Value,
    role: &str,
    id: &str,
    family: Family,
    mut visit: impl FnMut(Kind<'_>),
) -> bool {
    if part["synthetic"].as_bool() == Some(true) || part["synthetic"].as_i64() == Some(1) {
        return false;
    }
    match part["type"].as_str() {
        Some("text") => {
            if let Some(text) = nonblank(&part["text"]) {
                match role {
                    "user" => visit(Kind::UserText {
                        source: text.to_owned(),
                        normalized: None,
                    }),
                    "assistant" => {
                        visit(Kind::AssistantText(text));
                        return true;
                    }
                    _ => {}
                }
            }
        }
        Some("reasoning" | "thinking" | "compaction") => {
            if let Some(text) =
                nonblank(&part["text"]).or_else(|| nonblank(&part["state"]["summary"]))
            {
                visit(Kind::Thinking(text));
            }
        }
        Some("tool") => {
            let state = &part["state"];
            let (identity, tool, success_output) = if family == Family::V2 {
                ("id", "name", "content")
            } else {
                ("callID", "tool", "output")
            };
            let call_id = part[identity]
                .as_str()
                .filter(|s| !s.is_empty())
                .or_else(|| (!id.is_empty()).then_some(id));
            let name = part[tool]
                .as_str()
                .filter(|s| !s.is_empty())
                .unwrap_or("tool");
            let raw = state.get("input").filter(|input| !input.is_null());
            let decoded = raw
                .and_then(Value::as_str)
                .and_then(|s| serde_json::from_str(s).ok());
            visit(Kind::ToolCall {
                id: call_id,
                name,
                input: decoded.as_ref().or(raw),
            });
            if let Some(status @ ("completed" | "error")) = state["status"].as_str() {
                let failed = status == "error";
                visit(Kind::ToolResult {
                    call_id,
                    failed: Some(failed),
                    output: state.get(if failed { "error" } else { success_output }),
                });
            }
        }
        _ => {}
    }
    false
}

fn visit_v2(
    conn: &Connection,
    id: &str,
    detail: Detail,
    mut visit: impl FnMut(Event<'_>),
) -> Result<(), ApiError> {
    let mut query = conn.prepare("SELECT id,type,data,time_created FROM session_message WHERE session_id=?1 ORDER BY seq,time_created,id").map_err(unreadable)?;
    let mut rows = query.query([id]).map_err(unreadable)?;
    while let Some(row) = rows.next().map_err(unreadable)? {
        let id: String = row.get(0).map_err(unreadable)?;
        let role = row.get_ref(1).map_err(unreadable)?.as_str().unwrap_or("");
        let Some(data) = json(row, 2, detail, "opencode_history")? else {
            continue;
        };
        let timestamp = timestamp(&data, row, 3);
        let source = Record {
            family: "opencode_v2_message",
            message_id: Some(&id),
            part_id: None,
        };
        let mut emit = |kind: Kind<'_>| {
            visit(Event {
                timestamp,
                kind,
                source,
            })
        };
        match role {
            "user" => {
                // Native v2 user data is already the human input. Leading/trailing
                // whitespace is evidence, while v1 wire serialization trims it.
                let source = match data["text"].as_str() {
                    Some(text) => text.to_owned(),
                    None => extract_v2_text(&data),
                };
                if !source.trim().is_empty() {
                    emit(Kind::UserText {
                        source,
                        normalized: None,
                    });
                }
            }
            "assistant" => {
                let mut has_text = false;
                if let Some(parts) = data["content"]
                    .as_array()
                    .or_else(|| data["parts"].as_array())
                {
                    for part in parts {
                        has_text |= visit_part(part, role, &id, Family::V2, &mut emit);
                    }
                } else if let Some(text) =
                    nonblank(&data["content"]).or_else(|| nonblank(&data["text"]))
                {
                    emit(Kind::AssistantText(text));
                    has_text = true;
                }
                if !has_text {
                    if let Some(error) = error_text_from_value(&data) {
                        emit(Kind::ErrorOnly {
                            text: &error,
                            legacy_transcript: true,
                        });
                    }
                }
            }
            "compaction" => {
                if let Some(text) = nonblank(&data["summary"]) {
                    emit(Kind::Thinking(text));
                }
            }
            _ => {}
        }
    }
    Ok(())
}

fn visit_v1(
    conn: &Connection,
    id: &str,
    detail: Detail,
    mut visit: impl FnMut(Event<'_>),
) -> Result<(), ApiError> {
    let mut messages = conn
        .prepare(
            "SELECT id,data,time_created FROM message WHERE session_id=?1 ORDER BY time_created,id",
        )
        .map_err(unreadable)?;
    let mut parts = conn
        .prepare("SELECT id,data FROM part WHERE message_id=?1 ORDER BY id")
        .map_err(unreadable)?;
    let mut rows = messages.query([id]).map_err(unreadable)?;
    while let Some(row) = rows.next().map_err(unreadable)? {
        let id: String = row.get(0).map_err(unreadable)?;
        let Some(data) = json(row, 1, detail, "opencode_history")? else {
            continue;
        };
        let role = data["role"].as_str().unwrap_or("");
        let timestamp = timestamp(&data, row, 2);
        let source = Record {
            family: "opencode_v1_message",
            message_id: Some(&id),
            part_id: None,
        };
        let mut has_text = false;
        let mut part_rows = parts.query([&id]).map_err(unreadable)?;
        while let Some(row) = part_rows.next().map_err(unreadable)? {
            let part_id: String = row.get(0).map_err(unreadable)?;
            if let Some(part) = json(row, 1, detail, "opencode_history_part")? {
                has_text |= visit_part(&part, role, &part_id, Family::V1, |kind| {
                    let source = Record {
                        part_id: Some(&part_id),
                        ..source
                    };
                    visit(Event {
                        timestamp,
                        kind,
                        source,
                    });
                });
            }
        }
        if role == "assistant" && !has_text {
            if let Some(error) = error_text_from_value(&data) {
                visit(Event {
                    timestamp,
                    source,
                    kind: Kind::ErrorOnly {
                        text: &error,
                        legacy_transcript: true,
                    },
                });
            }
        }
    }
    Ok(())
}

#[derive(Clone, Copy)]
struct SchemaFlags {
    has_message: bool,
    has_part: bool,
    has_session: bool,
    has_session_message: bool,
    has_session_v2: bool,
}

impl SchemaFlags {
    fn probe(conn: &Connection) -> Self {
        Self {
            has_message: table_exists(conn, "message"),
            has_part: table_exists(conn, "part"),
            has_session: table_exists(conn, "session"),
            has_session_message: table_exists(conn, "session_message"),
            has_session_v2: table_exists(conn, "session_v2"),
        }
    }
}

fn family_with_schema(
    conn: &Connection,
    schema: SchemaFlags,
    id: &str,
) -> Result<Family, ApiError> {
    let v1 = schema.has_message && schema.has_part;
    if v1
        && schema.has_session
        && has_row(conn, "SELECT EXISTS(SELECT 1 FROM session WHERE id=?1)", id)?
    {
        return Ok(Family::V1);
    }
    if schema.has_session_message
        && (has_row(
            conn,
            "SELECT EXISTS(SELECT 1 FROM session_message WHERE session_id=?1)",
            id,
        )? || (schema.has_session_v2
            && has_row(
                conn,
                "SELECT EXISTS(SELECT 1 FROM session_v2 WHERE id=?1)",
                id,
            )?))
    {
        return Ok(Family::V2);
    }
    if v1
        && has_row(
            conn,
            "SELECT EXISTS(SELECT 1 FROM message WHERE session_id=?1)",
            id,
        )?
    {
        return Ok(Family::V1);
    }
    Err(ApiError::not_found(format!(
        "OpenCode history not found for {id}"
    )))
}

struct CachedOpenCodeConn {
    path: std::path::PathBuf,
    conn: Connection,
    schema: SchemaFlags,
}

thread_local! {
    static OPENCODE_RO_CONN: std::cell::RefCell<Option<CachedOpenCodeConn>> =
        const { std::cell::RefCell::new(None) };
}

fn with_ro_conn<T>(
    path: &Path,
    f: impl FnOnce(&mut Connection, SchemaFlags) -> Result<T, ApiError>,
) -> Result<T, ApiError> {
    OPENCODE_RO_CONN.with(|cell| {
        let mut slot = cell.borrow_mut();
        let needs_open = match slot.as_ref() {
            Some(c) => c.path != path,
            None => true,
        };
        if needs_open {
            let conn = connect_ro(path).map_err(unreadable)?;
            let schema = SchemaFlags::probe(&conn);
            *slot = Some(CachedOpenCodeConn {
                path: path.to_path_buf(),
                conn,
                schema,
            });
        }
        let cached = slot.as_mut().unwrap();
        let schema = cached.schema;
        let res = f(&mut cached.conn, schema);
        if res.is_err() {
            *slot = None;
        }
        res
    })
}

fn visit_snapshot_with_schema(
    conn: &mut Connection,
    schema: SchemaFlags,
    id: &str,
    detail: Detail,
    visit: impl FnMut(Event<'_>),
) -> Result<(), ApiError> {
    // Pin one revision before family detection and release it before returning.
    let tx = conn.transaction().map_err(unreadable)?;
    match family_with_schema(&tx, schema, id)? {
        Family::V1 => visit_v1(&tx, id, detail, visit)?,
        Family::V2 => visit_v2(&tx, id, detail, visit)?,
    }
    tx.commit().map_err(unreadable)
}

#[cfg(test)]
fn visit_snapshot(
    conn: &mut Connection,
    id: &str,
    detail: Detail,
    visit: impl FnMut(Event<'_>),
) -> Result<(), ApiError> {
    let schema = SchemaFlags::probe(conn);
    visit_snapshot_with_schema(conn, schema, id, detail, visit)
}

pub(crate) fn visit_history(
    path: &Path,
    id: &str,
    detail: Detail,
    visit: impl FnMut(Event<'_>),
) -> Result<(), ApiError> {
    with_ro_conn(path, |conn, schema| {
        visit_snapshot_with_schema(conn, schema, id, detail, visit)
    })
}

/// Fast SQLite LIKE prefilter for `search --deep`: avoids JSON parsing for
/// OpenCode sessions whose raw `data` columns cannot possibly match all ASCII keywords.
pub(crate) fn might_contain_all_ascii_ci(path: &Path, id: &str, keywords: &[String]) -> bool {
    if keywords
        .iter()
        .any(|kw| kw.contains('%') || kw.contains('_'))
    {
        return true;
    }
    let patterns: Vec<String> = keywords.iter().map(|kw| format!("%{kw}%")).collect();
    with_ro_conn(path, |conn, schema| {
        let fam = match family_with_schema(conn, schema, id) {
            Ok(f) => f,
            Err(_) => return Ok(true),
        };
        match fam {
            Family::V2 => {
                let mut stmt = conn
                    .prepare_cached(
                        "SELECT EXISTS(SELECT 1 FROM session_message WHERE session_id=?1 AND data LIKE ?2)",
                    )
                    .map_err(unreadable)?;
                for pat in &patterns {
                    let hit: bool = stmt.query_row([id, pat.as_str()], |r| r.get(0)).unwrap_or(true);
                    if !hit {
                        return Ok(false);
                    }
                }
                Ok(true)
            }
            Family::V1 => {
                let mut stmt = conn
                    .prepare_cached(
                        "SELECT EXISTS(SELECT 1 FROM part WHERE session_id=?1 AND data LIKE ?2)",
                    )
                    .map_err(unreadable)?;
                for pat in &patterns {
                    let hit: bool = stmt.query_row([id, pat.as_str()], |r| r.get(0)).unwrap_or(true);
                    if !hit {
                        return Ok(false);
                    }
                }
                Ok(true)
            }
        }
    })
    .unwrap_or(true)
}
