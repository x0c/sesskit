//! Codex CLI parser (`~/.codex/sessions/YYYY/MM/DD/*.jsonl`).

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use rayon::prelude::*;
use serde_json::Value;
use sesskit_stats::jsonl;

use crate::envelope::ApiError;
use crate::models::{
    clip_chars, display_cwd, effective_session_time, ConversationMessage, SessionInfo,
    EXCERPT_LIMIT,
};
use crate::parsers::cache::{finalize_session as finalize_cached, CacheWrite, SessionMetaCache};
use crate::parsers::{
    collect_jsonl_files, env_dir, parse_json_timestamp, RuntimeParser, ScanOptions,
};
use crate::timeutil::format_message_time;

pub(crate) mod turn;
use turn::TurnState;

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

fn parse_session_file_raw(
    path: &Path,
    file_mtime: f64,
    size_bytes: u64,
    index: &HashMap<String, String>,
    home: &Path,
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
    let mut turn = TurnState::default();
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
            turn.observe(&entry, true, false);
            continue;
        }

        let a_txt = assistant_message_text(&entry);
        if !a_txt.is_empty() {
            last_agent = a_txt;
            last_agent_pos = pos;
            turn.observe(&entry, false, true);
            continue;
        }

        if !turn.observe(&entry, false, false) {
            continue;
        }
        if entry_type == "event_msg" {
            if let Some(p) = payload {
                let pt = p.get("type").and_then(Value::as_str).unwrap_or("");
                match pt {
                    "task_complete" => {
                        if let Some(text) = task_complete_error_text(p) {
                            last_agent = text;
                            last_agent_pos = pos;
                        } else if let Some(text) = p
                            .get("last_agent_message")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                        {
                            last_agent = text.to_owned();
                            last_agent_pos = pos;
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
                    }
                    _ => {}
                }
            }
        }
    }

    if first_user.is_empty() {
        return None;
    }

    let id = session_id.or_else(|| extract_uuid_from_filename(path))?;
    let native_title = index.get(&id).cloned();

    let status_tag = turn.status_tag();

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

fn finalize_session(
    info: SessionInfo,
    index: &HashMap<String, String>,
    opts: &ScanOptions,
) -> Option<SessionInfo> {
    let title = index.get(&info.id).cloned();
    finalize_cached(info, opts, Some(title))
}

fn parse_session_file(
    path: &Path,
    file_mtime: f64,
    size_bytes: u64,
    index: &HashMap<String, String>,
    opts: &ScanOptions,
    count_loops: bool,
) -> Option<SessionInfo> {
    parse_session_file_raw(path, file_mtime, size_bytes, index, &opts.home, count_loops)
        .and_then(|info| finalize_session(info, index, opts))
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

        let mut cache = SessionMetaCache::open(&opts.home);
        let mut pending_writes: Vec<CacheWrite> = Vec::new();
        let mut sessions = Vec::new();
        let workers = rayon::current_num_threads().clamp(1, 4);
        let mut idx_pos = 0usize;
        while sessions.len() < opts.limit && idx_pos < files.len() {
            let mut misses: Vec<&(PathBuf, f64, u64)> = Vec::new();
            let max_misses = (opts.limit - sessions.len()).min(workers).max(1);
            while sessions.len() < opts.limit && idx_pos < files.len() && misses.len() < max_misses
            {
                let entry = &files[idx_pos];
                idx_pos += 1;
                if let Some(cached) = cache.as_ref().and_then(|c| {
                    entry.0.to_str().and_then(|key| {
                        c.get(
                            "codex",
                            key,
                            entry.1.to_bits() as i64,
                            entry.2 as i64,
                            loop_count,
                        )
                    })
                }) {
                    if let Some(info) = cached.and_then(|info| finalize_session(info, &index, opts))
                    {
                        sessions.push(info);
                    }
                } else {
                    misses.push(entry);
                }
            }
            if !misses.is_empty() {
                let parsed: Vec<_> = misses
                    .par_iter()
                    .map(|(path, mtime, size)| {
                        let raw = parse_session_file_raw(
                            path, *mtime, *size, &index, &opts.home, loop_count,
                        );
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
                    if sessions.len() < opts.limit {
                        if let Some(info) =
                            raw.and_then(|info| finalize_session(info, &index, opts))
                        {
                            sessions.push(info);
                        }
                    }
                }
            }
        }
        if !pending_writes.is_empty() {
            if let Some(cache) = cache.as_mut() {
                cache.put_batch("codex", loop_count, &pending_writes);
            }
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
        read_messages(history_path, include_errors, |message, _| message)
    }
}

/// Project one locally resolved session through the same plain-message filter
/// for callers that need either text alone or the native message record ID.
/// Streams the JSONL file via a 64 KiB `BufReader` to avoid buffering giant files in RAM.
pub(crate) fn read_messages<T>(
    path: &str,
    include_errors: bool,
    mut project: impl FnMut(ConversationMessage, crate::activity::Record<'_>) -> T,
) -> Result<Vec<T>, ApiError> {
    use std::io::{BufRead, BufReader};
    let file = std::fs::File::open(path).map_err(|e| {
        ApiError::not_found(format!("cannot read Codex session history {path}: {e}"))
    })?;
    let mut reader = BufReader::with_capacity(64 * 1024, file);
    let mut line_buf = Vec::with_capacity(8 * 1024);
    let mut messages = Vec::new();
    let mut previous: Option<(ConversationMessage, Option<String>)> = None;
    loop {
        line_buf.clear();
        let n = reader.read_until(b'\n', &mut line_buf).map_err(|e| {
            ApiError::not_found(format!("cannot read Codex session history {path}: {e}"))
        })?;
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
        let Some(entry) = sesskit_stats::projection::listing_value(line, "codex_list") else {
            continue;
        };
        let Some(payload) = entry.get("payload").filter(|p| p.is_object()) else {
            continue;
        };
        let user = user_message_text(&entry);
        let (role, text) = if !user.is_empty() {
            ("user", user)
        } else {
            let mut assistant = assistant_message_text(&entry);
            if assistant.is_empty()
                && entry["type"] == "event_msg"
                && payload["type"] == "task_complete"
            {
                assistant = payload["last_agent_message"]
                    .as_str()
                    .unwrap_or("")
                    .trim()
                    .to_owned();
                if assistant.is_empty() && include_errors {
                    assistant = task_complete_error_text(payload).unwrap_or_default();
                }
            }
            ("assistant", assistant)
        };
        if text.is_empty()
            || previous
                .as_ref()
                .is_some_and(|(prior, _)| prior.role == role && prior.text == text)
        {
            continue;
        }
        let native_message_id = if entry["type"] == "response_item" && payload["type"] == "message"
        {
            payload["id"]
                .as_str()
                .filter(|id| !id.is_empty())
                .map(str::to_owned)
        } else {
            None
        };
        let message = ConversationMessage {
            role,
            text,
            timestamp: parse_json_timestamp(entry.get("timestamp")),
        };
        if let Some((message, id)) = previous.replace((message, native_message_id)) {
            messages.push(project(message, codex_record(id.as_deref())));
        }
    }
    if let Some((message, id)) = previous {
        messages.push(project(message, codex_record(id.as_deref())));
    }
    Ok(messages)
}

fn codex_record(id: Option<&str>) -> crate::activity::Record<'_> {
    crate::activity::Record {
        family: "codex_rollout_message",
        message_id: id,
        part_id: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn codex_cache_hits_invalidates_and_respects_cwd_and_title_overlay() {
        let home =
            std::env::temp_dir().join(format!("sesskit-codex-cache-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&home);
        let existing_cwd = home.join("project");
        let missing_cwd = home.join("deleted-project");
        fs::create_dir_all(&existing_cwd).unwrap();
        let sessions_dir = home.join(".codex/sessions/2026/12/05");
        fs::create_dir_all(&sessions_dir).unwrap();

        let sid1 = "11111111-1111-1111-1111-111111111111";
        let sid2 = "22222222-2222-2222-2222-222222222222";
        let f1 = sessions_dir.join(format!("rollout-2026-12-05T00-00-00-{sid1}.jsonl"));
        let f2 = sessions_dir.join(format!("rollout-2026-12-05T00-00-01-{sid2}.jsonl"));

        let line_meta_1 = serde_json::json!({
            "type": "session_meta",
            "timestamp": "2026-12-05T00:00:00Z",
            "payload": {"id": sid1, "cwd": existing_cwd.to_string_lossy()}
        });
        let line_user_1 = serde_json::json!({
            "type": "event_msg",
            "timestamp": "2026-12-05T00:00:01Z",
            "payload": {"type": "user_message", "message": "hello first"}
        });
        fs::write(&f1, format!("{line_meta_1}\n{line_user_1}\n")).unwrap();

        let line_meta_2 = serde_json::json!({
            "type": "session_meta",
            "timestamp": "2026-12-05T00:00:02Z",
            "payload": {"id": sid2, "cwd": missing_cwd.to_string_lossy()}
        });
        let line_user_2 = serde_json::json!({
            "type": "event_msg",
            "timestamp": "2026-12-05T00:00:03Z",
            "payload": {"type": "user_message", "message": "missing cwd msg"}
        });
        fs::write(&f2, format!("{line_meta_2}\n{line_user_2}\n")).unwrap();

        let parser = CodexParser;
        let opts_strict = ScanOptions {
            limit: 10,
            include_missing_cwd: false,
            home: home.clone(),
        };
        let first = parser.scan_projected(&opts_strict, false).unwrap();
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].id, sid1);
        assert!(SessionMetaCache::cache_path(&home).exists());

        // Warm cache with include_missing_cwd = true must return both sessions.
        let opts_all = ScanOptions {
            limit: 10,
            include_missing_cwd: true,
            home: home.clone(),
        };
        let all = parser.scan_projected(&opts_all, false).unwrap();
        assert_eq!(all.len(), 2);

        // Updating session_index.jsonl must overlay fresh native_title on cache hit.
        let index_path = home.join(".codex/session_index.jsonl");
        let index_line = serde_json::json!({"id": sid1, "thread_name": "Renamed Title"});
        fs::write(&index_path, format!("{index_line}\n")).unwrap();
        let titled = parser.scan_projected(&opts_strict, false).unwrap();
        assert_eq!(titled[0].native_title.as_deref(), Some("Renamed Title"));
        assert_eq!(titled[0].fallback_title, "Renamed Title");

        // Appending a new user message must invalidate cache entry via size/mtime.
        let line_user_1b = serde_json::json!({
            "type": "event_msg",
            "timestamp": "2026-12-05T00:05:00Z",
            "payload": {"type": "user_message", "message": "updated last message"}
        });
        fs::write(
            &f1,
            format!("{line_meta_1}\n{line_user_1}\n{line_user_1b}\n"),
        )
        .unwrap();
        let updated = parser.scan_projected(&opts_strict, false).unwrap();
        assert_eq!(updated[0].last_user_msg, "updated last message");
        let _ = fs::remove_dir_all(&home);
    }
}
