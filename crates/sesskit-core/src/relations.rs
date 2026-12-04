//! Session relation evidence from explicitly located histories.

use std::collections::HashSet;
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::Path;

use serde::Serialize;
use serde_json::Value;
use sesskit_stats::jsonl;

use crate::{ApiError, EXIT_ERROR};

pub const RELATIONS_SCHEMA: &str = "sesskit.session-relations/v1";

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum Kind {
    Subagent,
    Continuation,
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum Direction {
    Parent,
    Child,
    Successor,
}

#[derive(Serialize)]
pub struct Relation {
    kind: Kind,
    direction: Direction,
    target: Option<String>,
    evidence: Evidence,
}

#[derive(Serialize)]
struct Evidence {
    origin: &'static str,
    field: &'static str,
    record: String,
}

fn relation(
    kind: Kind,
    direction: Direction,
    target: Option<&str>,
    field: &'static str,
    record: String,
) -> Relation {
    Relation {
        kind,
        direction,
        target: target
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned),
        evidence: Evidence {
            origin: "native",
            field,
            record,
        },
    }
}

fn file_relations(runtime: &str, path: &Path) -> Result<Vec<Relation>, ApiError> {
    let file = File::open(path)
        .map_err(|e| ApiError::not_found(format!("cannot open session history: {e}")))?;
    let mut reader = BufReader::new(file);
    let mut line = Vec::new();
    let mut relations = Vec::new();
    let mut successor = None;
    let mut line_no = 0;
    let mut has_agent_call = false;
    loop {
        line.clear();
        let bytes = reader
            .read_until(b'\n', &mut line)
            .map_err(|e| ApiError::not_found(format!("cannot read session history: {e}")))?;
        if bytes == 0 || line.last() != Some(&b'\n') {
            break;
        }
        line_no += 1;
        let [entry_type, custom_type] = jsonl::top_level(&line, [b"type", b"customType"]);
        let entry_type = entry_type.and_then(jsonl::Raw::str);
        let file_record = || format!("line:{line_no}");
        match runtime {
            "pi" if custom_type.and_then(jsonl::Raw::str) == Some("subagents:record") => {
                if let Some(entry) = jsonl::parse(&line) {
                    let record = entry["id"]
                        .as_str()
                        .map(|id| format!("entry:{id}"))
                        .unwrap_or_else(file_record);
                    relations.push(relation(
                        Kind::Subagent,
                        Direction::Child,
                        entry["data"]["id"].as_str(),
                        "customType",
                        record,
                    ));
                }
            }
            "claude" if entry_type == Some("continued-in") => {
                if let Some(entry) = jsonl::parse(&line) {
                    if let Some(id) = entry["continuedInSessionId"]
                        .as_str()
                        .filter(|id| !id.trim().is_empty())
                    {
                        successor = Some(relation(
                            Kind::Continuation,
                            Direction::Successor,
                            Some(id),
                            "continuedInSessionId",
                            file_record(),
                        ));
                    }
                }
            }
            "claude" if !has_agent_call && entry_type == Some("assistant") => {
                let row = sesskit_stats::projection::listing_value(&line, "claude_relations");
                has_agent_call = row
                    .and_then(|entry| {
                        Some(
                            entry["message"]["content"]
                                .as_array()?
                                .iter()
                                .any(|part| part["type"] == "tool_use" && part["name"] == "Agent"),
                        )
                    })
                    .unwrap_or(false);
                if has_agent_call {
                    relations.push(relation(
                        Kind::Subagent,
                        Direction::Child,
                        None,
                        "message.content",
                        file_record(),
                    ));
                }
            }
            "codex" if entry_type == Some("session_meta") => {
                if let [Some(jsonl::Raw::Obj(payload))] = jsonl::top_level(&line, [b"payload"]) {
                    let [thread_source, source] =
                        jsonl::top_level(payload, [b"thread_source", b"source"]);
                    let field = if thread_source.and_then(jsonl::Raw::str) == Some("subagent") {
                        Some("payload.thread_source")
                    } else if let Some(jsonl::Raw::Obj(source)) = source {
                        jsonl::top_level(source, [b"subagent"])[0]
                            .is_some()
                            .then_some("payload.source.subagent")
                    } else {
                        None
                    };
                    if let Some(field) = field {
                        relations.push(relation(
                            Kind::Subagent,
                            Direction::Parent,
                            None,
                            field,
                            file_record(),
                        ));
                    }
                }
                break;
            }
            _ => {}
        }
    }
    if let Some(successor) = successor {
        relations.insert(0, successor);
    }
    Ok(relations)
}

fn cursor_relations(path: &Path) -> Result<Vec<Relation>, ApiError> {
    use rusqlite::{types::ValueRef, OptionalExtension};
    let (dir, store) = crate::parsers::cursor::history_paths(path);
    if !store.is_file() && dir.join("prompt_history.json").is_file() {
        return Ok(Vec::new());
    }
    let conn = crate::parsers::cursor::connect_ro(&store).map_err(ApiError::not_found)?;
    let table = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='meta')",
            [],
            |r| r.get::<_, bool>(0),
        )
        .map_err(|e| ApiError::not_found(e.to_string()))?;
    if !table {
        return Ok(Vec::new());
    }
    let value = conn
        .query_row("SELECT value FROM meta WHERE key='0'", [], |r| {
            Ok(match r.get_ref(0)? {
                ValueRef::Text(data) | ValueRef::Blob(data) => decode_cursor_meta(data),
                _ => None,
            })
        })
        .optional()
        .map_err(|e| ApiError::not_found(e.to_string()))?
        .flatten();
    let Some(value) = value else {
        return Ok(Vec::new());
    };
    let info = &value["subagentInfo"];
    let target = ["rootParentAgentId", "parentAgentId"]
        .into_iter()
        .find_map(|field| {
            info[field]
                .as_str()
                .map(str::trim)
                .filter(|id| !id.is_empty())
        });
    Ok(target
        .map(|id| {
            relation(
                Kind::Subagent,
                Direction::Parent,
                Some(id),
                "subagentInfo",
                "meta:0".into(),
            )
        })
        .into_iter()
        .collect())
}

fn decode_cursor_meta(data: &[u8]) -> Option<Value> {
    if let Ok(value @ Value::Object(_)) = serde_json::from_slice(data) {
        return Some(value);
    }
    let hex: Vec<_> = data
        .iter()
        .copied()
        .filter(|b| !b.is_ascii_whitespace())
        .collect();
    if !hex.len().is_multiple_of(2) {
        return None;
    }
    let decoded = hex
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| {
            Some(((pair[0] as char).to_digit(16)? * 16 + (pair[1] as char).to_digit(16)?) as u8)
        })
        .collect::<Option<Vec<_>>>()?;
    jsonl::parse(&decoded)
}

/// Read one hop of native history relations, without discovery or guessed links.
pub fn read_relations(runtime: &str, id: &str, path: &str) -> Result<Vec<Relation>, ApiError> {
    if id.trim().is_empty() {
        return Err(ApiError::usage(
            "relations require a full native session ID",
        ));
    }
    let mut relations = match runtime {
        "pi" | "claude" | "codex" => file_relations(runtime, Path::new(path))?,
        "cursor" => cursor_relations(Path::new(path))?,
        _ => {
            return Err(ApiError::new(
                "unsupported",
                format!("session relations are not available for {runtime}"),
                EXIT_ERROR,
            ))
        }
    };
    let mut seen = HashSet::new();
    relations.retain(|r| match &r.target {
        Some(target) => target != id && seen.insert((r.evidence.field, target.clone())),
        None => true,
    });
    Ok(relations)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursor_reads_current_parent_from_the_wal_and_handles_hex_meta() {
        let dir = std::env::temp_dir().join(format!(
            "sesskit-relation-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir(&dir).unwrap();
        let db = dir.join("store.db");
        let writer = rusqlite::Connection::open(&db).unwrap();
        writer.execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0; CREATE TABLE meta(key TEXT, value BLOB);").unwrap();
        let content = br#"{"subagentInfo":{"rootParentAgentId":"root","parentAgentId":"parent"}}"#;
        let hex: String = content.iter().map(|b| format!("{b:02x}")).collect();
        writer
            .execute("INSERT INTO meta VALUES('0',?1)", [hex.as_bytes()])
            .unwrap();
        let output = read_relations("cursor", "child", db.to_str().unwrap()).unwrap();
        assert_eq!(output.len(), 1);
        let output = serde_json::to_value(&output[0]).unwrap();
        assert_eq!(output["direction"], "parent");
        assert_eq!(output["target"], "root");
        assert_eq!(output["evidence"]["field"], "subagentInfo");
        drop(writer);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
