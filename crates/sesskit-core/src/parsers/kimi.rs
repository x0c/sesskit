//! Kimi Code parser (`~/.kimi/sessions/<workspace-hash>/<session-id>/wire.jsonl`).

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use rayon::prelude::*;
use serde_json::Value;
use sesskit_stats::jsonl;

use crate::envelope::ApiError;
use crate::models::{
    clip_chars, display_cwd, effective_session_time, ConversationMessage, SessionInfo,
    EXCERPT_LIMIT, STATUS_ABORTED, STATUS_DONE, STATUS_NONE, STATUS_PENDING,
};
use crate::parsers::{
    cwd_exists, env_dir, file_mtime_and_size, parse_json_timestamp, RuntimeParser, ScanOptions,
};
use crate::timeutil::format_message_time;

pub struct KimiParser;

pub(crate) fn kimi_homes(home: &Path) -> Vec<PathBuf> {
    if let Some(explicit) = env_dir("KIMI_HOME") {
        return vec![explicit];
    }
    vec![home.join(".kimi-code"), home.join(".kimi")]
}

fn read_state_json(session_dir: &Path) -> Option<Value> {
    let raw = std::fs::read_to_string(session_dir.join("state.json")).ok()?;
    serde_json::from_str(&raw).ok()
}

fn load_workspace_map(home: &Path) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for kh in kimi_homes(home) {
        let cfg = kh.join("kimi.json");
        let Ok(raw) = std::fs::read_to_string(&cfg) else {
            continue;
        };
        let Ok(val) = serde_json::from_str::<Value>(&raw) else {
            continue;
        };
        if let Some(arr) = val.get("work_dirs").and_then(Value::as_array) {
            for item in arr {
                if let Some(path) = item.get("path").and_then(Value::as_str) {
                    if let Some(hash) = item.get("hash").and_then(Value::as_str) {
                        map.insert(hash.to_string(), path.to_string());
                    }
                }
            }
        }
    }
    map
}

fn extract_kimi_text_field(val: &Value) -> Option<String> {
    if let Some(s) = val.as_str() {
        let t = s.trim();
        return if t.is_empty() {
            None
        } else {
            Some(t.to_string())
        };
    }
    if let Some(arr) = val.as_array() {
        let mut parts = Vec::new();
        for item in arr {
            if let Some(obj) = item.as_object() {
                if obj.get("type").and_then(Value::as_str) == Some("text") {
                    if let Some(t) = obj.get("text").and_then(Value::as_str) {
                        let trimmed = t.trim();
                        if !trimmed.is_empty() {
                            parts.push(trimmed.to_string());
                        }
                    }
                }
            } else if let Some(s) = item.as_str() {
                let trimmed = s.trim();
                if !trimmed.is_empty() {
                    parts.push(trimmed.to_string());
                }
            }
        }
        if !parts.is_empty() {
            return Some(parts.join("\n"));
        }
    }
    None
}

fn user_text_from_entry(entry: &Value) -> Option<String> {
    // Protocol v1.5: top-level `type == "turn.prompt"` with `input`.
    if entry.get("type").and_then(Value::as_str) == Some("turn.prompt") {
        if let Some(input) = entry.get("input") {
            return extract_kimi_text_field(input);
        }
    }
    // Legacy wire protocol: `message.type == "TurnBegin"`.
    let msg = entry.get("message").and_then(Value::as_object)?;
    if msg.get("type").and_then(Value::as_str) != Some("TurnBegin") {
        return None;
    }
    let payload = msg.get("payload").and_then(Value::as_object)?;
    extract_kimi_text_field(payload.get("user_input")?)
}

fn assistant_part_text(entry: &Value) -> Option<String> {
    // Protocol v1.5: `type == "context.append_message"` with `message.role == "assistant"`.
    if entry.get("type").and_then(Value::as_str) == Some("context.append_message") {
        let msg = entry.get("message").and_then(Value::as_object)?;
        if msg.get("role").and_then(Value::as_str) == Some("assistant") {
            return msg.get("content").and_then(extract_kimi_text_field);
        }
        return None;
    }
    // Legacy wire protocol: `message.type == "ContentPart"`.
    let msg = entry.get("message").and_then(Value::as_object)?;
    if msg.get("type").and_then(Value::as_str) != Some("ContentPart") {
        return None;
    }
    let payload = msg.get("payload").and_then(Value::as_object)?;
    if payload.get("type").and_then(Value::as_str) != Some("text") {
        return None;
    }
    payload
        .get("text")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn parse_wire_file(
    wire_path: &Path,
    session_dir: &Path,
    file_mtime: f64,
    size_bytes: u64,
    ws_map: &HashMap<String, String>,
    opts: &ScanOptions,
) -> Option<SessionInfo> {
    let state = read_state_json(session_dir);
    let session_id = state
        .as_ref()
        .and_then(|s| s.get("id").and_then(Value::as_str))
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| session_dir.file_name()?.to_str().map(str::to_string))?;
    let ws_hash = session_dir.parent()?.file_name()?.to_str()?;
    let cwd = state
        .as_ref()
        .and_then(|s| s.get("cwd").and_then(Value::as_str))
        .map(str::to_string)
        .or_else(|| ws_map.get(ws_hash).cloned())
        .unwrap_or_default();
    if !opts.include_missing_cwd && !cwd_exists(&cwd) {
        return None;
    }

    let bytes = std::fs::read(wire_path).ok()?;
    let mut first_user = String::new();
    let mut last_user = String::new();
    let mut last_agent = String::new();
    let mut last_user_pos: isize = -1;
    let mut last_agent_pos: isize = -1;
    let mut last_msg_type: Option<String> = None;
    let mut event_time: Option<f64> = None;

    for (idx, line) in jsonl::lines(&bytes, 0).enumerate() {
        let Some(entry) = jsonl::parse(line) else {
            continue;
        };
        if !entry.is_object() {
            continue;
        }
        if let Some(ts) = parse_json_timestamp(entry.get("timestamp"))
            .or_else(|| parse_json_timestamp(entry.get("time")))
        {
            event_time = Some(event_time.map_or(ts, |c| c.max(ts)));
        }
        let pos = idx as isize;
        if let Some(u) = user_text_from_entry(&entry) {
            if first_user.is_empty() {
                first_user = u.clone();
            }
            last_user = u;
            last_user_pos = pos;
            last_msg_type = Some("TurnBegin".to_string());
            continue;
        }
        if let Some(a) = assistant_part_text(&entry) {
            last_agent = a;
            last_agent_pos = pos;
            last_msg_type = Some("ContentPart".to_string());
            continue;
        }
        if let Some(et) = entry.get("type").and_then(Value::as_str) {
            if et == "turn.ended" {
                let reason = entry.get("reason").and_then(Value::as_str).unwrap_or("");
                if matches!(reason, "failed" | "interrupted" | "error" | "aborted") {
                    last_msg_type = Some("Error".to_string());
                    if let Some(err_txt) = entry
                        .get("error")
                        .and_then(|e| {
                            e.as_str()
                                .or_else(|| e.get("message").and_then(Value::as_str))
                        })
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        last_agent = err_txt.to_string();
                        last_agent_pos = pos;
                    }
                } else if matches!(reason, "completed" | "complete" | "success" | "stop") {
                    last_msg_type = Some("TurnEnd".to_string());
                }
                continue;
            }
        }
        if let Some(mt) = entry
            .get("message")
            .and_then(|m| m.get("type"))
            .and_then(Value::as_str)
        {
            if matches!(mt, "TurnEnd" | "Error" | "TurnInterrupted") {
                last_msg_type = Some(mt.to_string());
            }
        }
    }

    if first_user.is_empty() {
        return None;
    }

    let status_tag = match last_msg_type.as_deref() {
        Some("TurnEnd") => STATUS_DONE,
        Some("Error" | "TurnInterrupted") => STATUS_ABORTED,
        Some("TurnBegin") => STATUS_PENDING,
        _ => STATUS_NONE,
    };

    let last_msg_role = if last_user_pos > last_agent_pos {
        Some("user".to_string())
    } else if last_agent_pos > last_user_pos {
        Some("assistant".to_string())
    } else {
        None
    };

    let (mtime, time_source) = effective_session_time(file_mtime, event_time);
    let short_id: String = session_id.chars().take(8).collect();
    let fallback_title: String = first_user.chars().take(60).collect();

    Some(SessionInfo {
        source: "kimi".to_string(),
        id: session_id,
        short_id,
        cwd_display: display_cwd(&cwd, &opts.home),
        cwd,
        mtime,
        display_time: format_message_time(mtime),
        time_source: time_source.to_string(),
        event_time,
        file_mtime,
        size_bytes,
        size_kb: size_bytes as f64 / 1024.0,
        native_title: None,
        fallback_title,
        status_tag: status_tag.to_string(),
        live: false,
        pid: None,
        first_user_msg: clip_chars(&first_user, EXCERPT_LIMIT),
        last_user_msg: clip_chars(&last_user, EXCERPT_LIMIT),
        last_agent_msg: clip_chars(&last_agent, EXCERPT_LIMIT),
        last_msg_role,
        path: wire_path.to_string_lossy().to_string(),
        loop_count: None,
    })
}

impl RuntimeParser for KimiParser {
    fn id(&self) -> &'static str {
        "kimi"
    }

    fn scan_sessions(&self, opts: &ScanOptions) -> Result<Vec<SessionInfo>, String> {
        let ws_map = load_workspace_map(&opts.home);
        let mut wires: Vec<(PathBuf, PathBuf, f64, u64)> = Vec::new();

        for kh in kimi_homes(&opts.home) {
            let root = kh.join("sessions");
            let Ok(workspaces) = std::fs::read_dir(&root) else {
                continue;
            };
            for ws in workspaces.flatten() {
                if !ws.file_type().is_ok_and(|t| t.is_dir()) {
                    continue;
                }
                let Ok(sess_dirs) = std::fs::read_dir(ws.path()) else {
                    continue;
                };
                for sdir in sess_dirs.flatten() {
                    let sdir_path = sdir.path();
                    let main_wire = sdir_path.join("agents").join("main").join("wire.jsonl");
                    let legacy_wire = sdir_path.join("wire.jsonl");
                    let chosen = if main_wire.is_file() {
                        main_wire
                    } else if legacy_wire.is_file() {
                        legacy_wire
                    } else {
                        continue;
                    };
                    if let Some((mtime, size)) = file_mtime_and_size(&chosen) {
                        wires.push((chosen, sdir_path, mtime, size));
                    }
                }
            }
        }

        wires.sort_by(|a, b| b.2.total_cmp(&a.2));
        let scan_cap = opts.limit.saturating_mul(4).max(40);
        let candidates = &wires[..wires.len().min(scan_cap)];

        let mut sessions: Vec<SessionInfo> = candidates
            .par_iter()
            .filter_map(|(wire, sdir, mtime, size)| {
                parse_wire_file(wire, sdir, *mtime, *size, &ws_map, opts)
            })
            .collect();

        sessions.sort_by(|a, b| b.mtime.total_cmp(&a.mtime));
        sessions.truncate(opts.limit);
        Ok(sessions)
    }

    fn load_history(
        &self,
        _id: &str,
        history_path: &str,
        _include_errors: bool,
    ) -> Result<Vec<ConversationMessage>, ApiError> {
        let bytes = std::fs::read(history_path).map_err(|e| {
            ApiError::not_found(format!(
                "cannot read Kimi session history {}: {e}",
                history_path
            ))
        })?;
        let mut messages: Vec<ConversationMessage> = Vec::new();
        let mut pending_assistant: Vec<String> = Vec::new();
        let mut pending_ts: Option<f64> = None;

        let flush =
            |msgs: &mut Vec<ConversationMessage>, buf: &mut Vec<String>, ts: &mut Option<f64>| {
                if !buf.is_empty() {
                    msgs.push(ConversationMessage {
                        role: "assistant",
                        text: buf.join("\n\n"),
                        timestamp: ts.take(),
                    });
                    buf.clear();
                }
            };

        for line in jsonl::lines(&bytes, 0) {
            let Some(entry) = jsonl::parse(line) else {
                continue;
            };
            let ts = parse_json_timestamp(entry.get("timestamp"));
            if let Some(u) = user_text_from_entry(&entry) {
                flush(&mut messages, &mut pending_assistant, &mut pending_ts);
                messages.push(ConversationMessage {
                    role: "user",
                    text: u,
                    timestamp: ts,
                });
                continue;
            }
            if let Some(a) = assistant_part_text(&entry) {
                if pending_assistant.is_empty() {
                    pending_ts = ts;
                }
                pending_assistant.push(a);
            }
        }
        flush(&mut messages, &mut pending_assistant, &mut pending_ts);
        Ok(messages)
    }
}
