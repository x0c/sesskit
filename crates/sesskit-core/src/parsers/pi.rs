//! Pi coding agent parser (`~/.pi/agent/sessions/<cwd-slug>/<time>_<id>.jsonl`).

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use rayon::prelude::*;
use serde_json::Value;
use sesskit_stats::jsonl;

use crate::activity::{Event, Kind, Record};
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

pub struct PiParser;

pub(crate) fn sessions_root(home: &Path) -> PathBuf {
    env_dir("PI_CODING_AGENT_SESSION_DIR").unwrap_or_else(|| {
        env_dir("PI_CODING_AGENT_DIR")
            .unwrap_or_else(|| home.join(".pi").join("agent"))
            .join("sessions")
    })
}

fn extract_content_text(content: Option<&Value>) -> String {
    let Some(val) = content else {
        return String::new();
    };
    if let Some(s) = val.as_str() {
        return s.trim().to_string();
    }
    if let Some(arr) = val.as_array() {
        let mut parts: Vec<String> = Vec::new();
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
            }
        }
        return parts.join("\n\n");
    }
    String::new()
}

/// Recover human arguments or the explicit command from native skill blocks.
pub(crate) fn unwrap_user_text(text: &str) -> String {
    let mut rest = text.trim();
    let mut names = Vec::new();
    while let Some((name, tail)) = skill_block_prefix(rest) {
        names.push(format!("/skill:{name}"));
        rest = tail.trim();
    }
    if rest.is_empty() {
        names.join(" ")
    } else {
        rest.to_owned()
    }
}

fn skill_block_prefix(text: &str) -> Option<(&str, &str)> {
    let text = text.strip_prefix("<skill name=\"")?;
    let (name, text) = text.split_once("\" location=\"")?;
    if name.len() > 64
        || !name.split('-').all(|part| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        })
    {
        return None;
    }
    let (location, body) = text.split_once("\">")?;
    if location.is_empty() || location.contains(['"', '\r', '\n']) {
        return None;
    }
    const CLOSE: &str = "</skill>";
    let tail = body
        .match_indices("\n</skill>")
        .map(|(i, _)| &body[i + 1 + CLOSE.len()..])
        .find(|tail| tail.is_empty() || tail.starts_with('\n') || tail.starts_with("\r\n"))
        .or_else(|| body.split_once(CLOSE).map(|(_, tail)| tail))?;
    Some((name, tail))
}

fn user_message_text(content: Option<&Value>) -> String {
    unwrap_user_text(&extract_content_text(content))
}

fn parse_entries(bytes: &[u8]) -> Vec<Value> {
    jsonl::lines(bytes, 0)
        .filter_map(|line| {
            let tool_result = line.len() >= 4096
                && matches!(jsonl::top_level(line, [b"message"])[0], Some(jsonl::Raw::Obj(m))
                    if jsonl::top_level(m, [b"role"])[0].and_then(jsonl::Raw::str) == Some("toolResult"));
            let profile = if tool_result { "pi_tool_result" } else { "pi_list" };
            sesskit_stats::projection::listing_value(line, profile)
        })
        .filter(Value::is_object)
        .collect()
}

/// Follow `parentId` from the last id-bearing entry to the root; fall back to flat order for v1 files.
pub(crate) fn active_messages<'a>(entries: &'a [Value]) -> Vec<&'a Value> {
    let mut by_id: HashMap<&'a str, &'a Value> = HashMap::new();
    let mut last_id: Option<&'a str> = None;
    let mut all_msgs_have_id = true;

    for item in entries {
        let kind = item.get("type").and_then(Value::as_str);
        let id = item
            .get("id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        if let Some(id_str) = id {
            by_id.insert(id_str, item);
            last_id = Some(id_str);
        } else if kind == Some("message") {
            all_msgs_have_id = false;
        }
    }

    if !all_msgs_have_id || last_id.is_none() {
        return entries
            .iter()
            .filter(|e| e.get("type").and_then(Value::as_str) == Some("message"))
            .filter(|e| e.get("message").is_some_and(Value::is_object))
            .collect();
    }

    let mut branch: Vec<&'a Value> = Vec::new();
    let mut seen: HashSet<&'a str> = HashSet::new();
    let mut cur = last_id;
    while let Some(id) = cur {
        if !seen.insert(id) {
            break;
        }
        let Some(&entry) = by_id.get(id) else {
            break;
        };
        if entry.get("type").and_then(Value::as_str) == Some("message")
            && entry.get("message").is_some_and(Value::is_object)
        {
            branch.push(entry);
        }
        cur = entry
            .get("parentId")
            .and_then(Value::as_str)
            .filter(|p| !p.is_empty() && by_id.contains_key(p));
    }
    branch.reverse();
    branch
}

/// Field retention affects decoding cost, not event interpretation.
pub(crate) enum HistoryDetail {
    Conversation,
    Transcript { keep_output: bool },
}

pub(crate) fn visit_history(
    path: &str,
    detail: HistoryDetail,
    mut visit: impl FnMut(Event<'_>),
) -> Result<(), ApiError> {
    use std::io::{BufRead, BufReader};
    let file = std::fs::File::open(path)
        .map_err(|e| ApiError::not_found(format!("cannot read Pi history {path}: {e}")))?;
    let mut reader = BufReader::with_capacity(64 * 1024, file);
    let mut line_buf = Vec::with_capacity(8 * 1024);
    let mut entries = Vec::new();
    loop {
        line_buf.clear();
        let n = reader
            .read_until(b'\n', &mut line_buf)
            .map_err(|e| ApiError::not_found(format!("cannot read Pi history {path}: {e}")))?;
        if n == 0 || line_buf.last() != Some(&b'\n') {
            break;
        }
        let mut line = &line_buf[..line_buf.len() - 1];
        if line.last() == Some(&b'\r') {
            line = &line[..line.len() - 1];
        }
        if line.is_empty() {
            continue;
        }
        let parsed = match detail {
            HistoryDetail::Conversation => {
                let tool_result = line.len() >= 4096
                    && matches!(jsonl::top_level(line, [b"message"])[0], Some(jsonl::Raw::Obj(m))
                        if jsonl::top_level(m, [b"role"])[0].and_then(jsonl::Raw::str) == Some("toolResult"));
                let profile = if tool_result {
                    "pi_tool_result"
                } else {
                    "pi_list"
                };
                sesskit_stats::projection::listing_value(line, profile).filter(Value::is_object)
            }
            HistoryDetail::Transcript { keep_output } => {
                if !keep_output
                    && line.len() >= 4096
                    && matches!(jsonl::top_level(line, [b"message"])[0], Some(jsonl::Raw::Obj(m))
                        if jsonl::top_level(m, [b"role"])[0].and_then(jsonl::Raw::str) == Some("toolResult"))
                {
                    sesskit_stats::projection::listing_value(line, "pi_tool_result")
                } else {
                    jsonl::parse(line)
                }
            }
        };
        if let Some(v) = parsed {
            entries.push(v);
        }
    }
    for entry in active_messages(&entries) {
        if let Some(msg) = entry.get("message") {
            let timestamp = parse_json_timestamp(entry.get("timestamp"))
                .or_else(|| parse_json_timestamp(msg.get("timestamp")));
            let source = Record {
                family: "pi_entry",
                message_id: entry["id"].as_str(),
                part_id: None,
            };
            visit_message(msg, |kind| {
                visit(Event {
                    timestamp,
                    kind,
                    source,
                })
            });
        }
    }
    Ok(())
}

fn visit_message<'a>(message: &'a Value, mut visit: impl FnMut(Kind<'a>)) {
    let content = message.get("content");
    match message["role"].as_str() {
        Some("user") => {
            let source = extract_content_text(content);
            if !source.is_empty() {
                let normalized = source
                    .starts_with("<skill name=")
                    .then(|| unwrap_user_text(&source));
                visit(Kind::UserText { source, normalized });
            }
        }
        Some("assistant") => visit_assistant(message, content, visit),
        Some("toolResult") => visit(Kind::ToolResult {
            call_id: message
                .get("toolCallId")
                .or_else(|| message.get("call_id"))
                .and_then(Value::as_str),
            failed: message.get("isError").and_then(Value::as_bool),
            output: content,
        }),
        _ => {}
    }
}

fn nonblank(value: Option<&Value>) -> Option<&str> {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn visit_assistant<'a>(
    message: &'a Value,
    content: Option<&'a Value>,
    mut visit: impl FnMut(Kind<'a>),
) {
    let mut has_text = false;
    let mut has_legacy_text = false;
    if let Some(text) = nonblank(content) {
        visit(Kind::AssistantText(text));
        has_text = true;
    }
    if let Some(parts) = content.and_then(Value::as_array) {
        for part in parts {
            match part["type"].as_str() {
                Some("text") => {
                    if let Some(text) = nonblank(part.get("text")) {
                        visit(Kind::AssistantText(text));
                        has_text = true;
                    }
                }
                Some("thinking") => {
                    if let Some(text) = nonblank(part.get("thinking").or_else(|| part.get("text")))
                    {
                        visit(Kind::Thinking(text));
                    }
                }
                Some("toolCall" | "tool_use") => {
                    visit(Kind::ToolCall {
                        id: part["id"].as_str(),
                        name: part["name"].as_str().unwrap_or("tool"),
                        input: part.get("arguments").or_else(|| part.get("input")),
                    });
                }
                _ => {
                    if let Some(text) = nonblank(Some(part)) {
                        visit(Kind::LegacyAssistantText(text));
                        has_legacy_text = true;
                    }
                }
            }
        }
    }
    if !has_text {
        if let Some(text) = nonblank(message.get("errorMessage")) {
            visit(Kind::ErrorOnly {
                text,
                legacy_transcript: !has_legacy_text,
            });
        }
    }
}

fn parse_session_file_raw(
    path: &Path,
    file_mtime: f64,
    size_bytes: u64,
    home: &Path,
) -> Option<SessionInfo> {
    let bytes = std::fs::read(path).ok()?;
    let entries = parse_entries(&bytes);
    let header = entries.first()?;
    if header.get("type").and_then(Value::as_str) != Some("session") {
        return None;
    }
    let session_id = header
        .get("id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())?
        .to_string();
    let cwd = header
        .get("cwd")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();

    let branch = active_messages(&entries);
    let mut first_user = String::new();
    let mut last_user = String::new();
    let mut last_agent = String::new();
    let mut last_user_pos: isize = -1;
    let mut last_text_agent_pos: isize = -1;
    let mut newest_assistant_pos: isize = -1;
    let mut newest_content_pos: isize = -1;
    let mut error_placeholder: Option<(isize, String)> = None;
    let mut last_role: Option<&str> = None;
    let mut last_stop_reason: Option<String> = None;
    let mut last_assistant_has_text = false;
    let mut event_time: Option<f64> = None;

    for (idx, item) in branch.iter().enumerate() {
        let pos = idx as isize;
        let msg = item.get("message")?;
        let role = msg.get("role").and_then(Value::as_str).unwrap_or("");
        if let Some(ts) = parse_json_timestamp(item.get("timestamp"))
            .or_else(|| parse_json_timestamp(msg.get("timestamp")))
        {
            event_time = Some(event_time.map_or(ts, |cur| cur.max(ts)));
        }

        if role == "user" {
            let text = user_message_text(msg.get("content"));
            if !text.is_empty() {
                if first_user.is_empty() {
                    first_user = text.clone();
                }
                last_user = text;
                last_user_pos = pos;
                newest_content_pos = pos;
            }
            last_role = Some("user");
        } else if role == "assistant" {
            newest_assistant_pos = pos;
            let text = extract_content_text(msg.get("content"));
            let stop_reason = msg
                .get("stopReason")
                .and_then(Value::as_str)
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());
            let error_msg = msg
                .get("errorMessage")
                .and_then(Value::as_str)
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());

            if !text.is_empty() {
                last_agent = text;
                last_text_agent_pos = pos;
                newest_content_pos = pos;
                last_assistant_has_text = true;
            } else {
                last_assistant_has_text = false;
                if let Some(err_txt) = error_msg {
                    error_placeholder = Some((pos, err_txt));
                }
            }
            last_role = Some("assistant");
            last_stop_reason = stop_reason;
        }
    }

    if first_user.is_empty() {
        return None;
    }

    let mut last_agent_pos = last_text_agent_pos;
    if let Some((err_pos, err_text)) = error_placeholder {
        if err_pos == newest_assistant_pos && err_pos > newest_content_pos {
            last_agent = err_text;
            last_agent_pos = err_pos;
        }
    }

    let last_msg_role = if last_user_pos > last_agent_pos {
        Some("user".to_string())
    } else if last_agent_pos > last_user_pos {
        Some("assistant".to_string())
    } else {
        None
    };

    let native_title = entries.iter().find_map(|item| {
        if item.get("type").and_then(Value::as_str) == Some("session_info") {
            item.get("name")
                .and_then(Value::as_str)
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        } else {
            None
        }
    });

    let status_tag = match last_stop_reason.as_deref() {
        Some("error" | "aborted") => STATUS_ABORTED,
        _ if last_role == Some("user") => STATUS_PENDING,
        Some("stop") if last_role == Some("assistant") && last_assistant_has_text => STATUS_DONE,
        _ => STATUS_NONE,
    };

    let (mtime, time_source) = effective_session_time(file_mtime, event_time);
    let short_id: String = session_id.chars().take(12).collect();
    let fallback_title: String = native_title
        .as_deref()
        .unwrap_or(&first_user)
        .chars()
        .take(60)
        .collect();
    let loop_count = Some(
        branch
            .iter()
            .filter(|entry| {
                let msg = &entry["message"];
                if msg["role"].as_str() != Some("assistant") {
                    return false;
                }
                let nonempty = |value: &Value| value.as_str().is_some_and(|s| !s.trim().is_empty());
                let content = &msg["content"];
                nonempty(content)
                    || content.as_array().is_some_and(|parts| {
                        parts
                            .iter()
                            .any(|part| match part["type"].as_str().map(str::trim) {
                                None | Some("") => false,
                                Some("text" | "thinking") => {
                                    nonempty(&part["text"]) || nonempty(&part["thinking"])
                                }
                                Some(_) => true,
                            })
                    })
            })
            .count() as u64,
    );

    Some(SessionInfo {
        source: "pi".to_string(),
        id: session_id,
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
) -> Option<SessionInfo> {
    parse_session_file_raw(path, file_mtime, size_bytes, &opts.home)
        .and_then(|info| finalize_session(info, opts, None))
}

impl RuntimeParser for PiParser {
    fn id(&self) -> &'static str {
        "pi"
    }

    fn scan_sessions(&self, opts: &ScanOptions) -> Result<Vec<SessionInfo>, String> {
        let root = sessions_root(&opts.home);
        let mut files = Vec::new();
        collect_jsonl_files(&root, 2, &mut files);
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
                    c.get("pi", key, entry.1.to_bits() as i64, entry.2 as i64, true)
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
                    let raw = parse_session_file_raw(path, *mtime, *size, &opts.home);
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
            cache.put_batch("pi", true, &pending_writes);
        }

        sessions.sort_by(|a, b| b.mtime.total_cmp(&a.mtime));
        sessions.truncate(opts.limit);
        Ok(sessions)
    }

    fn find_exact(&self, id: &str, opts: &ScanOptions) -> Option<SessionInfo> {
        if !(id.len() == 8 || id.len() == 36)
            || !id.bytes().all(|c| c == b'-' || c.is_ascii_hexdigit())
        {
            return None;
        }
        let suffix = format!("_{id}");
        let mut files = Vec::new();
        collect_jsonl_files(&sessions_root(&opts.home), 2, &mut files);
        let mut exact = files
            .into_iter()
            .filter(|(path, _, _)| {
                path.file_stem()
                    .and_then(|s| s.to_str())
                    .is_some_and(|name| name.ends_with(&suffix))
            })
            .filter_map(|(path, mtime, size)| parse_session_file(&path, mtime, size, opts))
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
        let mut messages = Vec::new();
        visit_history(history_path, HistoryDetail::Conversation, |event| {
            if let Some(message) = event.into_conversation(include_errors) {
                messages.push(message);
            }
        })?;
        Ok(messages)
    }
}

#[cfg(test)]
mod tests {
    use super::{extract_content_text, unwrap_user_text};
    use serde_json::json;

    #[test]
    fn plain_text_keeps_native_skill_commands_and_paragraphs() {
        let block = "<skill name=\"doc-update\" location=\"/skills/doc-update/SKILL.md\">\nInstructions.\n</skill>";
        assert_eq!(unwrap_user_text(block), "/skill:doc-update");
        assert_eq!(
            unwrap_user_text(&format!("{block}\nA request")),
            "A request"
        );
        let lookalike = "<skill name=\"typo\">A sample</skill>";
        assert_eq!(unwrap_user_text(lookalike), lookalike);
        let content = json!([
            {"type":"text","text":" First "},
            {"type":"thinking","text":"not conversation"},
            {"type":"text","text":"Second"}
        ]);
        assert_eq!(extract_content_text(Some(&content)), "First\n\nSecond");
    }

    #[test]
    fn error_message_with_tool_call_projects_into_both_conversation_and_transcript() {
        let msg = json!({
            "role": "assistant",
            "stopReason": "error",
            "errorMessage": "Codex error: flagged mid-turn",
            "content": [
                {"type": "thinking", "thinking": "checking"},
                {"type": "toolCall", "id": "c1", "name": "bash", "arguments": {"cmd": "ls"}}
            ]
        });
        let mut saw_error_in_transcript = false;
        super::visit_assistant(&msg, msg.get("content"), |kind| {
            if let crate::activity::Kind::ErrorOnly {
                text,
                legacy_transcript,
            } = kind
            {
                assert_eq!(text, "Codex error: flagged mid-turn");
                saw_error_in_transcript = legacy_transcript;
            }
        });
        assert!(
            saw_error_in_transcript,
            "error-only assistant turn with toolCall must keep legacy_transcript=true"
        );
    }
}
