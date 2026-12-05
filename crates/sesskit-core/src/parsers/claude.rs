//! Claude Code parser (`~/.claude/projects/<slug>/<session-id>.jsonl`).

use std::path::{Path, PathBuf};

use rayon::prelude::*;
use serde_json::Value;
use sesskit_stats::jsonl;

use crate::envelope::ApiError;
use crate::models::{
    clip_chars, display_cwd, effective_session_time, ConversationMessage, SessionInfo,
    EXCERPT_LIMIT, STATUS_ABORTED, STATUS_DONE, STATUS_NONE, STATUS_PENDING,
};
use crate::parsers::cache::{finalize_session, CacheWrite, SessionMetaCache};
use crate::parsers::{
    collect_jsonl_files, env_dir, parse_json_timestamp, RuntimeParser, ScanOptions,
};
use crate::timeutil::format_message_time;

pub struct ClaudeParser;

pub(crate) fn projects_root(home: &Path) -> PathBuf {
    env_dir("CLAUDE_CONFIG_DIR")
        .unwrap_or_else(|| home.join(".claude"))
        .join("projects")
}

fn is_interrupted_marker(text: &str) -> bool {
    let t = text.trim();
    t == "[Request interrupted by user]" || t == "[Request interrupted by user for tool use]"
}

fn extract_tag(text: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = text.find(&open)? + open.len();
    let end = text[start..].find(&close)? + start;
    let inner = text[start..end].trim();
    if inner.is_empty() {
        None
    } else {
        Some(inner.to_string())
    }
}

fn extract_text(content: Option<&Value>) -> String {
    let Some(val) = content else {
        return String::new();
    };
    let raw = if let Some(s) = val.as_str() {
        s.to_string()
    } else if let Some(arr) = val.as_array() {
        let mut parts = Vec::new();
        for block in arr {
            if let Some(obj) = block.as_object() {
                if obj.get("type").and_then(Value::as_str) == Some("text") {
                    if let Some(t) = obj.get("text").and_then(Value::as_str) {
                        let trimmed = t.trim();
                        if !trimmed.is_empty() {
                            parts.push(trimmed.to_string());
                        }
                    }
                }
            } else if let Some(s) = block.as_str() {
                let trimmed = s.trim();
                if !trimmed.is_empty() {
                    parts.push(trimmed.to_string());
                }
            }
        }
        parts.join("\n")
    } else {
        return String::new();
    };

    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    // Unwrap Claude slash-command wrappers (`<command-name>` + `<command-args>`).
    if trimmed.contains("<command-name>") {
        if let Some(cmd) = extract_tag(trimmed, "command-name") {
            if let Some(args) = extract_tag(trimmed, "command-args") {
                return format!("{cmd} {args}");
            }
            return cmd;
        }
    }
    if trimmed.starts_with("<local-command-stdout>")
        || trimmed.starts_with("<local-command-caveat>")
    {
        return String::new();
    }
    trimmed.to_string()
}

pub(crate) fn queued_command_text(entry: &Value) -> Option<&str> {
    if entry["type"].as_str() != Some("attachment")
        || entry["isMeta"].as_bool() == Some(true)
        || entry["isSidechain"].as_bool() == Some(true)
    {
        return None;
    }
    let a = &entry["attachment"];
    if a["type"].as_str() != Some("queued_command")
        || !(matches!(a["origin"]["kind"].as_str(), Some("human" | "user"))
            || a["humanTurn"].as_bool() == Some(true))
    {
        return None;
    }
    let text = a["prompt"].as_str()?.trim();
    (!text.is_empty()
        && !is_interrupted_marker(text)
        && !text
            .chars()
            .take(200)
            .collect::<String>()
            .to_ascii_lowercase()
            .contains("<task-notification"))
    .then_some(text)
}

pub(crate) fn system_error_text(entry: &Value) -> Option<String> {
    if entry.get("type").and_then(Value::as_str) != Some("system") {
        return None;
    }
    let subtype = entry.get("subtype").and_then(Value::as_str).unwrap_or("");
    if subtype != "api_error" && subtype != "error" {
        return None;
    }
    if let Some(err_obj) = entry.get("error").and_then(Value::as_object) {
        if let Some(msg) = err_obj.get("message").and_then(Value::as_str) {
            let t = msg.trim();
            if !t.is_empty() {
                return Some(t.to_string());
            }
        }
    }
    entry
        .get("content")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn parse_session_file_raw(
    path: &Path,
    file_mtime: f64,
    size_bytes: u64,
    home: &Path,
    count_loops: bool,
) -> Option<SessionInfo> {
    let bytes = std::fs::read(path).ok()?;
    let mut session_id: Option<String> = None;
    let mut cwd = String::new();
    let mut native_title: Option<String> = None;
    let mut first_user = String::new();
    let mut last_user = String::new();
    let mut last_agent = String::new();
    let mut last_user_pos: isize = -1;
    let mut last_agent_pos: isize = -1;
    let mut last_role: Option<&str> = None;
    let mut last_stop_reason: Option<String> = None;
    let mut last_is_error = false;
    let mut last_interrupted = false;
    let mut event_time: Option<f64> = None;

    for (idx, line) in jsonl::lines(&bytes, 0).enumerate() {
        let Some(entry) = jsonl::parse(line) else {
            continue;
        };
        if !entry.is_object() {
            continue;
        }
        if entry.get("isMeta").and_then(Value::as_bool) == Some(true)
            || entry.get("isSidechain").and_then(Value::as_bool) == Some(true)
        {
            continue;
        }
        if session_id.is_none() {
            if let Some(sid) = entry
                .get("sessionId")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                session_id = Some(sid.to_string());
            }
        }
        if cwd.is_empty() {
            if let Some(c) = entry
                .get("cwd")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                cwd = c.to_string();
            }
        }

        let entry_type = entry.get("type").and_then(Value::as_str).unwrap_or("");
        if entry_type == "custom-title" {
            if let Some(t) = entry
                .get("customTitle")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                native_title = Some(t.to_string());
            }
            continue;
        }
        if entry_type == "agent-name" && native_title.is_none() {
            if let Some(t) = entry
                .get("agentName")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                native_title = Some(t.to_string());
            }
            continue;
        }

        if let Some(ts) = parse_json_timestamp(entry.get("timestamp")) {
            event_time = Some(event_time.map_or(ts, |cur| cur.max(ts)));
        }

        let pos = idx as isize;
        if let Some(err_text) = system_error_text(&entry) {
            last_agent = err_text;
            last_agent_pos = pos;
            last_is_error = true;
            last_role = Some("assistant");
            continue;
        }

        if let Some(text) = queued_command_text(&entry) {
            if first_user.is_empty() {
                first_user = text.to_owned();
            }
            last_user = text.to_owned();
            last_user_pos = pos;
            last_role = Some("user");
            last_is_error = false;
            last_interrupted = false;
            continue;
        }
        if entry_type == "user" {
            let origin_kind = entry
                .get("origin")
                .and_then(Value::as_object)
                .and_then(|o| o.get("kind"))
                .and_then(Value::as_str);
            if matches!(origin_kind, Some(k) if k != "human") {
                continue;
            }
            let text = extract_text(entry.get("message").and_then(|m| m.get("content")));
            if is_interrupted_marker(&text) {
                last_interrupted = true;
                continue;
            }
            if !text.is_empty() {
                if first_user.is_empty() {
                    first_user = text.clone();
                }
                last_user = text;
                last_user_pos = pos;
                last_role = Some("user");
                last_is_error = false;
                last_interrupted = false;
            }
        } else if entry_type == "assistant" {
            let Some(msg) = entry.get("message").and_then(Value::as_object) else {
                continue;
            };
            let is_api_err = entry.get("isApiErrorMessage").and_then(Value::as_bool) == Some(true);
            let text = extract_text(msg.get("content"));
            let stop_reason = msg
                .get("stop_reason")
                .and_then(Value::as_str)
                .map(str::to_string);
            if !text.is_empty() {
                last_agent = text;
                last_agent_pos = pos;
            }
            last_role = Some("assistant");
            last_stop_reason = stop_reason;
            last_is_error = is_api_err;
            last_interrupted = false;
        }
    }

    if first_user.is_empty() {
        return None;
    }

    let id = session_id.unwrap_or_else(|| {
        path.file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_string()
    });
    if id.is_empty() {
        return None;
    }

    let status_tag = if last_is_error || last_interrupted {
        STATUS_ABORTED
    } else if last_role == Some("user") {
        STATUS_PENDING
    } else if last_role == Some("assistant")
        && matches!(
            last_stop_reason.as_deref(),
            Some("end_turn" | "stop_sequence")
        )
    {
        STATUS_DONE
    } else {
        STATUS_NONE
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
        sesskit_stats::loops::claude_from_bytes(&bytes)
            .ok()
            .flatten()
    } else {
        None
    };

    Some(SessionInfo {
        source: "claude".to_string(),
        id,
        short_id,
        cwd_display: display_cwd(&cwd, home),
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

fn parse_session_file(
    path: &Path,
    file_mtime: f64,
    size_bytes: u64,
    opts: &ScanOptions,
    count_loops: bool,
) -> Option<SessionInfo> {
    parse_session_file_raw(path, file_mtime, size_bytes, &opts.home, count_loops)
        .and_then(|info| finalize_session(info, opts, None))
}

impl RuntimeParser for ClaudeParser {
    fn id(&self) -> &'static str {
        "claude"
    }

    fn scan_sessions(&self, opts: &ScanOptions) -> Result<Vec<SessionInfo>, String> {
        self.scan_projected(opts, true)
    }

    fn scan_projected(
        &self,
        opts: &ScanOptions,
        loop_count: bool,
    ) -> Result<Vec<SessionInfo>, String> {
        let projects = projects_root(&opts.home);
        let mut files = Vec::new();
        collect_jsonl_files(&projects, 1, &mut files);
        // Keep only top-level project session files (subagents live deeper).
        files.retain(|(p, _, _)| p.parent().and_then(Path::parent) == Some(projects.as_path()));
        files.sort_by(|a, b| b.1.total_cmp(&a.1));

        let scan_cap = opts.limit.saturating_mul(4).max(40);
        let candidates = &files[..files.len().min(scan_cap)];

        let mut cache = SessionMetaCache::open(&opts.home);
        let mut pending_writes: Vec<CacheWrite> = Vec::new();
        let mut sessions = Vec::new();
        let mut misses: Vec<&(PathBuf, f64, u64)> = Vec::new();
        for entry in candidates {
            if let Some(cached) = cache.as_ref().and_then(|c| {
                entry.0.to_str().and_then(|key| {
                    c.get(
                        "claude",
                        key,
                        entry.1.to_bits() as i64,
                        entry.2 as i64,
                        loop_count,
                    )
                })
            }) {
                if let Some(info) = cached.and_then(|info| finalize_session(info, opts, None)) {
                    sessions.push(info);
                }
            } else {
                misses.push(entry);
            }
        }
        let workers = rayon::current_num_threads().clamp(1, 4);
        for chunk in misses.chunks(workers) {
            let parsed: Vec<_> = chunk
                .par_iter()
                .map(|(path, mtime, size)| {
                    let raw = parse_session_file_raw(path, *mtime, *size, &opts.home, loop_count);
                    (path, *mtime, *size, raw)
                })
                .collect();
            for (path, mtime, size, raw) in parsed {
                if cache.is_some() {
                    let payload = raw
                        .as_ref()
                        .and_then(|info| serde_json::to_string(info).ok());
                    pending_writes.push(CacheWrite {
                        key: path.to_string_lossy().to_string(),
                        stamp_a: mtime.to_bits() as i64,
                        stamp_b: size as i64,
                        is_empty: raw.is_none(),
                        payload,
                    });
                }
                if let Some(info) = raw.and_then(|info| finalize_session(info, opts, None)) {
                    sessions.push(info);
                }
            }
        }
        if let Some(cache) = cache.as_mut() {
            cache.put_batch("claude", loop_count, &pending_writes);
        }

        sessions.sort_by(|a, b| b.mtime.total_cmp(&a.mtime));
        sessions.truncate(opts.limit);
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
        if id.len() != 36 || !id.bytes().all(|c| c == b'-' || c.is_ascii_hexdigit()) {
            return None;
        }
        let mut files = Vec::new();
        collect_jsonl_files(&projects_root(&opts.home), 1, &mut files);
        let mut exact = files
            .into_iter()
            .filter(|(path, _, _)| path.file_stem().and_then(|s| s.to_str()) == Some(id))
            .filter_map(|(path, mtime, size)| {
                parse_session_file(&path, mtime, size, opts, loop_count)
            })
            .filter(|session| session.id == id);
        let first = exact.next()?;
        exact.next().is_none().then_some(first)
    }

    fn load_history(
        &self,
        _id: &str,
        history_path: &str,
        include_errors: bool,
    ) -> Result<Vec<ConversationMessage>, ApiError> {
        read_messages(history_path, include_errors, |message, _| message)
    }
}

fn native_message_id(entry: &Value) -> Option<String> {
    entry["message"]["id"]
        .as_str()
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
}

pub(crate) fn read_messages<T>(
    path: &str,
    include_errors: bool,
    mut project: impl FnMut(ConversationMessage, crate::activity::Record<'_>) -> T,
) -> Result<Vec<T>, ApiError> {
    let bytes = std::fs::read(path).map_err(|e| {
        ApiError::not_found(format!("cannot read Claude session history {path}: {e}"))
    })?;
    let mut messages: Vec<(ConversationMessage, Option<String>)> = Vec::new();
    let mut pending_error: Option<(String, Option<f64>)> = None;

    let flush_error = |msgs: &mut Vec<(ConversationMessage, Option<String>)>,
                       pending: &mut Option<(String, Option<f64>)>| {
        if let Some((text, ts)) = pending.take() {
            if msgs
                .last()
                .is_none_or(|(m, _)| m.role != "assistant" || m.text != text)
            {
                msgs.push((
                    ConversationMessage {
                        role: "assistant",
                        text,
                        timestamp: ts,
                    },
                    None,
                ));
            }
        }
    };

    for line in jsonl::lines(&bytes, 0) {
        let Some(entry) = jsonl::parse(line) else {
            continue;
        };
        if !entry.is_object() {
            continue;
        }
        if entry.get("isMeta").and_then(Value::as_bool) == Some(true)
            || entry.get("isSidechain").and_then(Value::as_bool) == Some(true)
        {
            continue;
        }
        let ts = parse_json_timestamp(entry.get("timestamp"));
        if let Some(err_txt) = system_error_text(&entry) {
            pending_error = Some((err_txt, ts));
            continue;
        }
        if let Some(text) = queued_command_text(&entry) {
            if include_errors {
                flush_error(&mut messages, &mut pending_error);
            } else {
                pending_error = None;
            }
            messages.push((
                ConversationMessage {
                    role: "user",
                    text: text.to_owned(),
                    timestamp: ts,
                },
                native_message_id(&entry),
            ));
            continue;
        }
        let entry_type = entry.get("type").and_then(Value::as_str).unwrap_or("");
        if entry_type == "user" {
            let origin_kind = entry
                .get("origin")
                .and_then(Value::as_object)
                .and_then(|o| o.get("kind"))
                .and_then(Value::as_str);
            if matches!(origin_kind, Some(k) if k != "human") {
                continue;
            }
            let text = extract_text(entry.get("message").and_then(|m| m.get("content")));
            if !text.is_empty() && !is_interrupted_marker(&text) {
                if include_errors {
                    flush_error(&mut messages, &mut pending_error);
                } else {
                    pending_error = None;
                }
                messages.push((
                    ConversationMessage {
                        role: "user",
                        text,
                        timestamp: ts,
                    },
                    native_message_id(&entry),
                ));
            }
        } else if entry_type == "assistant" {
            let is_api_err = entry.get("isApiErrorMessage").and_then(Value::as_bool) == Some(true);
            let text = extract_text(entry.get("message").and_then(|m| m.get("content")));
            if text.is_empty() {
                continue;
            }
            if is_api_err && !include_errors {
                continue;
            }
            pending_error = None;
            if messages
                .last()
                .is_none_or(|(m, _)| m.role != "assistant" || m.text != text)
            {
                messages.push((
                    ConversationMessage {
                        role: "assistant",
                        text,
                        timestamp: ts,
                    },
                    native_message_id(&entry),
                ));
            }
        }
    }
    if include_errors {
        flush_error(&mut messages, &mut pending_error);
    }
    Ok(messages
        .into_iter()
        .map(|(message, id)| {
            project(
                message,
                crate::activity::Record {
                    family: "claude_message",
                    message_id: id.as_deref(),
                    part_id: None,
                },
            )
        })
        .collect())
}
