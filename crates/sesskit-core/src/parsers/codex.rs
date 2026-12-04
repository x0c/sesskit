//! Codex CLI parser (`~/.codex/sessions/YYYY/MM/DD/*.jsonl`).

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
    collect_jsonl_files, cwd_exists, env_dir, parse_json_timestamp, RuntimeParser, ScanOptions,
};
use crate::timeutil::format_message_time;

pub struct CodexParser;

pub(crate) fn codex_home(home: &Path) -> PathBuf {
    env_dir("CODEX_HOME").unwrap_or_else(|| home.join(".codex"))
}

fn load_session_index(home: &Path) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let path = codex_home(home).join("session_index.jsonl");
    let Ok(bytes) = std::fs::read(&path) else {
        return map;
    };
    for line in jsonl::lines(&bytes, 0) {
        let Some(entry) = jsonl::parse(line) else {
            continue;
        };
        let Some(id) = entry
            .get("id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        if let Some(name) = entry
            .get("thread_name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            map.insert(id.to_string(), name.to_string());
        }
    }
    map
}

fn extract_uuid_from_filename(path: &Path) -> Option<String> {
    let stem = path.file_stem()?.to_str()?;
    // Filename pattern: rollout-YYYY-MM-DDTHH-MM-SS-<uuid>
    if let Some(tail) = stem
        .len()
        .checked_sub(36)
        .and_then(|offset| stem.get(offset..))
    {
        let hyphen_positions = [8, 13, 18, 23];
        if hyphen_positions
            .iter()
            .all(|&pos| tail.as_bytes().get(pos) == Some(&b'-'))
        {
            return Some(tail.to_string());
        }
    }
    Some(stem.to_string())
}

fn is_injected_context(text: &str) -> bool {
    let t = text.trim();
    t.starts_with("<environment_context>")
        || t.starts_with("<permissions instructions>")
        || t.starts_with("<INSTRUCTIONS>")
        || t.starts_with("# AGENTS.md instructions")
        || t.starts_with("<skill>")
        || t.starts_with("<turn_aborted>")
}

fn response_message_text(payload: &Value, expected_role: &str) -> String {
    if payload.get("type").and_then(Value::as_str) != Some("message") {
        return String::new();
    }
    if payload.get("role").and_then(Value::as_str) != Some(expected_role) {
        return String::new();
    }
    let Some(content) = payload.get("content").and_then(Value::as_array) else {
        return String::new();
    };
    let mut parts = Vec::new();
    for item in content {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let kind = obj.get("type").and_then(Value::as_str).unwrap_or("");
        if (expected_role == "user" && matches!(kind, "input_text" | "text"))
            || (expected_role == "assistant" && matches!(kind, "output_text" | "text"))
        {
            if let Some(t) = obj.get("text").and_then(Value::as_str) {
                let trimmed = t.trim();
                if !trimmed.is_empty() {
                    parts.push(trimmed.to_string());
                }
            }
        }
    }
    parts.join("\n").trim().to_string()
}

pub(crate) fn user_message_text(entry: &Value) -> String {
    let entry_type = entry.get("type").and_then(Value::as_str).unwrap_or("");
    let Some(payload) = entry.get("payload") else {
        return String::new();
    };
    let text = if entry_type == "event_msg"
        && payload.get("type").and_then(Value::as_str) == Some("user_message")
    {
        payload
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string()
    } else if entry_type == "response_item" {
        response_message_text(payload, "user")
    } else {
        String::new()
    };
    if is_injected_context(&text) {
        String::new()
    } else {
        text
    }
}

pub(crate) fn assistant_message_text(entry: &Value) -> String {
    let entry_type = entry.get("type").and_then(Value::as_str).unwrap_or("");
    let Some(payload) = entry.get("payload") else {
        return String::new();
    };
    if entry_type == "event_msg"
        && payload.get("type").and_then(Value::as_str) == Some("agent_message")
    {
        return payload
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
    }
    if entry_type == "response_item" {
        return response_message_text(payload, "assistant");
    }
    String::new()
}

pub(crate) fn task_complete_error_text(payload: &Value) -> Option<String> {
    let err = payload.get("error")?;
    if let Some(s) = err.as_str() {
        let t = s.trim();
        if !t.is_empty() {
            return Some(t.to_string());
        }
    } else if let Some(obj) = err.as_object() {
        for key in ["message", "codex_error_info"] {
            if let Some(m) = obj.get(key).and_then(Value::as_str) {
                let t = m.trim();
                if !t.is_empty() {
                    return Some(t.to_string());
                }
            }
        }
    }
    None
}

fn parse_session_file(
    path: &Path,
    file_mtime: f64,
    size_bytes: u64,
    index: &HashMap<String, String>,
    opts: &ScanOptions,
    count_loops: bool,
) -> Option<SessionInfo> {
    let bytes = std::fs::read(path).ok()?;
    let mut session_id: Option<String> = None;
    let mut cwd = String::new();
    let mut first_user = String::new();
    let mut last_user = String::new();
    let mut last_agent = String::new();
    let mut last_user_pos: isize = -1;
    let mut last_agent_pos: isize = -1;
    let mut last_event_type: Option<String> = None;
    let mut task_complete_had_error = false;
    let mut event_time: Option<f64> = None;

    for (idx, line) in jsonl::lines(&bytes, 0).enumerate() {
        let Some(entry) = sesskit_stats::projection::listing_value(line, "codex_list") else {
            continue;
        };
        if !entry.is_object() {
            continue;
        }
        let entry_type = entry.get("type").and_then(Value::as_str).unwrap_or("");
        let payload = entry.get("payload");

        if entry_type == "session_meta" {
            if let Some(p) = payload {
                if p["thread_source"].as_str() == Some("subagent")
                    || p["source"].get("subagent").is_some()
                {
                    return None;
                }
                if session_id.is_none() {
                    session_id = p
                        .get("id")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string);
                }
                if cwd.is_empty() {
                    if let Some(c) = p
                        .get("cwd")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                    {
                        cwd = c.to_string();
                    }
                }
            }
            continue;
        }

        if let Some(ts) = parse_json_timestamp(entry.get("timestamp")) {
            event_time = Some(event_time.map_or(ts, |cur| cur.max(ts)));
        }

        let pos = idx as isize;
        let u_txt = user_message_text(&entry);
        if !u_txt.is_empty() {
            if first_user.is_empty() {
                first_user = u_txt.clone();
            }
            last_user = u_txt;
            last_user_pos = pos;
            last_event_type = Some("user_message".to_string());
            task_complete_had_error = false;
            continue;
        }

        let a_txt = assistant_message_text(&entry);
        if !a_txt.is_empty() {
            last_agent = a_txt;
            last_agent_pos = pos;
            last_event_type = Some("agent_message".to_string());
            task_complete_had_error = false;
            continue;
        }

        if entry_type == "event_msg" {
            if let Some(p) = payload {
                let pt = p.get("type").and_then(Value::as_str).unwrap_or("");
                match pt {
                    "task_complete" => {
                        if let Some(err_txt) = task_complete_error_text(p) {
                            task_complete_had_error = true;
                            last_agent = err_txt;
                            last_agent_pos = pos;
                            last_event_type = Some("error".to_string());
                        } else {
                            if let Some(msg) = p
                                .get("last_agent_message")
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                            {
                                last_agent = msg.to_string();
                                last_agent_pos = pos;
                            }
                            last_event_type = Some("task_complete".to_string());
                            task_complete_had_error = false;
                        }
                    }
                    "turn_aborted" | "error" => {
                        if let Some(msg) = p
                            .get("message")
                            .or_else(|| p.get("reason"))
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                        {
                            last_agent = msg.to_string();
                            last_agent_pos = pos;
                        }
                        last_event_type = Some(pt.to_string());
                    }
                    _ => {}
                }
            }
        }
    }

    if first_user.is_empty() {
        return None;
    }
    if !opts.include_missing_cwd && !cwd_exists(&cwd) {
        return None;
    }

    let id = session_id.or_else(|| extract_uuid_from_filename(path))?;
    let native_title = index.get(&id).cloned();

    let status_tag = if task_complete_had_error {
        STATUS_ABORTED
    } else {
        match last_event_type.as_deref() {
            Some("task_complete") => STATUS_DONE,
            Some("turn_aborted" | "error") => STATUS_ABORTED,
            Some("user_message") => STATUS_PENDING,
            _ => STATUS_NONE,
        }
    };

    let last_msg_role = if last_user_pos > last_agent_pos {
        Some("user".to_string())
    } else if last_agent_pos > last_user_pos {
        Some("assistant".to_string())
    } else {
        None
    };

    let (mtime, time_source) = effective_session_time(file_mtime, event_time);
    let short_id: String = id.chars().take(8).collect();
    let fallback_title: String = native_title
        .as_deref()
        .unwrap_or(&first_user)
        .chars()
        .take(60)
        .collect();
    let loop_count = if count_loops {
        sesskit_stats::loops::codex_from_bytes(&bytes)
            .ok()
            .flatten()
    } else {
        None
    };

    Some(SessionInfo {
        source: "codex".to_string(),
        id,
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
        native_title,
        fallback_title,
        status_tag: status_tag.to_string(),
        live: false,
        pid: None,
        first_user_msg: clip_chars(&first_user, EXCERPT_LIMIT),
        last_user_msg: clip_chars(&last_user, EXCERPT_LIMIT),
        last_agent_msg: clip_chars(&last_agent, EXCERPT_LIMIT),
        last_msg_role,
        path: path.to_string_lossy().to_string(),
        loop_count,
    })
}

impl RuntimeParser for CodexParser {
    fn id(&self) -> &'static str {
        "codex"
    }

    fn scan_sessions(&self, opts: &ScanOptions) -> Result<Vec<SessionInfo>, String> {
        self.scan_projected(opts, true)
    }

    fn scan_projected(
        &self,
        opts: &ScanOptions,
        loop_count: bool,
    ) -> Result<Vec<SessionInfo>, String> {
        let root = codex_home(&opts.home).join("sessions");
        let index = load_session_index(&opts.home);
        let mut files = Vec::new();
        collect_jsonl_files(&root, 4, &mut files);
        files.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| b.0.cmp(&a.0)));

        // Select via file freshness, as the released scanner did. Once the
        // quota is filled, older files need not have their rollout decoded.
        let mut sessions = Vec::new();
        let mut remaining = files.as_slice();
        let workers = rayon::current_num_threads().max(1);
        while sessions.len() < opts.limit && !remaining.is_empty() {
            let batch_size = (opts.limit - sessions.len())
                .min(workers.saturating_mul(4))
                .max(1);
            let (batch, rest) = remaining.split_at(batch_size.min(remaining.len()));
            let found: Vec<_> = batch
                .par_iter()
                .map(|(path, mtime, size)| {
                    parse_session_file(path, *mtime, *size, &index, opts, loop_count)
                })
                .collect();
            sessions.extend(found.into_iter().flatten());
            remaining = rest;
        }
        sessions.sort_by(|a, b| b.mtime.total_cmp(&a.mtime));
        Ok(sessions)
    }

    fn find_exact(&self, id: &str, opts: &ScanOptions) -> Option<SessionInfo> {
        self.find_exact_projected(id, opts, true)
    }

    fn find_exact_projected(
        &self,
        id: &str,
        opts: &ScanOptions,
        loop_count: bool,
    ) -> Option<SessionInfo> {
        if id.len() != 36
            || !id.bytes().enumerate().all(|(i, b)| {
                if matches!(i, 8 | 13 | 18 | 23) {
                    b == b'-'
                } else {
                    b.is_ascii_hexdigit()
                }
            })
        {
            return None;
        }
        let mut files = Vec::new();
        collect_jsonl_files(&codex_home(&opts.home).join("sessions"), 4, &mut files);
        let index = load_session_index(&opts.home);
        let rollout_suffix = format!("{id}_");
        files
            .into_iter()
            .filter(|(path, _, _)| {
                path.file_stem()
                    .and_then(|s| s.to_str())
                    .is_some_and(|stem| stem.ends_with(id) || stem.contains(&rollout_suffix))
            })
            .filter_map(|(path, mtime, size)| {
                parse_session_file(&path, mtime, size, &index, opts, loop_count)
            })
            .filter(|session| session.id == id)
            .max_by(|a, b| a.mtime.total_cmp(&b.mtime))
    }

    fn load_history(
        &self,
        _id: &str,
        history_path: &str,
        include_errors: bool,
    ) -> Result<Vec<ConversationMessage>, ApiError> {
        let bytes = std::fs::read(history_path).map_err(|e| {
            ApiError::not_found(format!(
                "cannot read Codex session history {}: {e}",
                history_path
            ))
        })?;
        let mut messages: Vec<ConversationMessage> = Vec::new();

        for line in jsonl::lines(&bytes, 0) {
            let Some(entry) = sesskit_stats::projection::listing_value(line, "codex_list") else {
                continue;
            };
            let Some(payload) = entry.get("payload").filter(|p| p.is_object()) else {
                continue;
            };
            let ts = parse_json_timestamp(entry.get("timestamp"));
            let u_txt = user_message_text(&entry);
            if !u_txt.is_empty() {
                if messages
                    .last()
                    .is_none_or(|m| m.role != "user" || m.text != u_txt)
                {
                    messages.push(ConversationMessage {
                        role: "user",
                        text: u_txt,
                        timestamp: ts,
                    });
                }
                continue;
            }
            let a_txt = assistant_message_text(&entry);
            if !a_txt.is_empty() {
                if messages
                    .last()
                    .is_none_or(|m| m.role != "assistant" || m.text != a_txt)
                {
                    messages.push(ConversationMessage {
                        role: "assistant",
                        text: a_txt,
                        timestamp: ts,
                    });
                }
                continue;
            }
            if entry.get("type").and_then(Value::as_str) == Some("event_msg") {
                let pt = payload.get("type").and_then(Value::as_str).unwrap_or("");
                if pt == "task_complete" {
                    let mut text = payload
                        .get("last_agent_message")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .trim()
                        .to_string();
                    if text.is_empty() && include_errors {
                        if let Some(err_txt) = task_complete_error_text(payload) {
                            text = err_txt;
                        }
                    }
                    if !text.is_empty()
                        && messages
                            .last()
                            .is_none_or(|m| m.role != "assistant" || m.text != text)
                    {
                        messages.push(ConversationMessage {
                            role: "assistant",
                            text,
                            timestamp: ts,
                        });
                    }
                }
            }
        }
        Ok(messages)
    }
}
