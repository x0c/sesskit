//! Antigravity (`agy` / Antigravity IDE) parser over `brain/<cid>/.system_generated/logs/transcript*.jsonl`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use rayon::prelude::*;
use rusqlite::{Connection, OpenFlags};
use serde_json::Value;

use crate::envelope::ApiError;
use crate::models::{
    clip_chars, display_cwd, effective_session_time, ConversationMessage, SessionInfo,
    EXCERPT_LIMIT, STATUS_ABORTED, STATUS_DONE, STATUS_NONE, STATUS_PENDING,
};
use crate::parsers::cache::{finalize_session, CacheWrite, SessionMetaCache};
use crate::parsers::{file_mtime_and_size, parse_json_timestamp, RuntimeParser, ScanOptions};
use crate::timeutil::format_message_time;

pub const ROOT_NAMES: &[&str] = &[
    ".gemini/antigravity",
    ".gemini/antigravity-cli",
    ".gemini/antigravity-ide",
    ".gemini/antigravity-backup",
    ".gemini/antigravity-acp",
    ".config/antigravity",
];

#[derive(Default, Debug, Clone)]
pub struct SummaryMeta {
    pub cwd: Option<String>,
    pub is_subagent: bool,
}

fn file_mtime_secs(path: &Path) -> Option<f64> {
    let m = std::fs::metadata(path).ok()?.modified().ok()?;
    Some(m.duration_since(SystemTime::UNIX_EPOCH).ok()?.as_secs_f64())
}

/// Discover Antigravity transcripts modified at or after `start` (epoch secs),
/// preferring `transcript_full.jsonl` over `transcript.jsonl` per conversation.
pub fn discover(home: &Path, start: f64) -> Vec<PathBuf> {
    let mut best: HashMap<String, (PathBuf, bool, f64)> = HashMap::new();
    for root in ROOT_NAMES {
        let brain = home.join(root).join("brain");
        let Ok(entries) = std::fs::read_dir(&brain) else {
            continue;
        };
        for entry in entries.flatten() {
            let conv_dir = entry.path();
            if !entry.file_type().is_ok_and(|ft| ft.is_dir()) {
                continue;
            }
            let Some(cid) = entry.file_name().to_str().map(str::to_string) else {
                continue;
            };
            let logs = conv_dir.join(".system_generated").join("logs");
            let full = logs.join("transcript_full.jsonl");
            let slim = logs.join("transcript.jsonl");
            let (chosen, is_full) = if full.is_file() {
                (full, true)
            } else if slim.is_file() {
                (slim, false)
            } else {
                continue;
            };
            let Some(file_mtime) = file_mtime_secs(&chosen) else {
                continue;
            };
            if file_mtime < start {
                continue;
            }
            match best.get(&cid) {
                None => {
                    best.insert(cid, (chosen, is_full, file_mtime));
                }
                Some((prev_path, prev_full, prev_mtime)) => {
                    let take = (is_full && !*prev_full)
                        || (is_full == *prev_full
                            && (file_mtime > *prev_mtime
                                || (file_mtime == *prev_mtime && chosen < *prev_path)));
                    if take {
                        best.insert(cid, (chosen, is_full, file_mtime));
                    }
                }
            }
        }
    }
    let mut out: Vec<PathBuf> = best.into_values().map(|(p, _, _)| p).collect();
    out.sort();
    out
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn decode_file_uri(uri: &str) -> Option<String> {
    let trimmed = uri.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(rest) = trimmed.strip_prefix("file://") {
        let decoded = percent_decode(rest);
        if !decoded.is_empty() {
            return Some(decoded);
        }
    } else if trimmed.starts_with('/') {
        return Some(trimmed.to_string());
    }
    None
}

pub fn cwd_from_workspace_uris(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(list) = serde_json::from_str::<Vec<String>>(trimmed) {
        for item in list {
            if let Some(cwd) = decode_file_uri(&item) {
                return Some(cwd);
            }
        }
    }
    let stripped = trimmed
        .trim_start_matches('[')
        .trim_end_matches(']')
        .split(',')
        .next()
        .unwrap_or("")
        .trim()
        .trim_matches('"')
        .trim_matches('\'');
    decode_file_uri(stripped)
}

pub fn read_summary_meta(root: &Path, cid: &str) -> SummaryMeta {
    let db = root.join("conversation_summaries.db");
    if !db.is_file() {
        return SummaryMeta::default();
    }
    let Ok(conn) = Connection::open_with_flags(
        &db,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    ) else {
        return SummaryMeta::default();
    };
    let _ = conn.busy_timeout(Duration::from_millis(500));

    let mut meta = SummaryMeta::default();
    if let Ok(mut stmt) = conn.prepare(
        "SELECT workspace_uris, parent_conversation_id, nesting_depth          FROM conversation_summaries WHERE conversation_id = ?1 LIMIT 1",
    ) {
        if let Ok(Some((uris, parent_cid, depth))) = stmt
            .query_row([cid], |row| {
                Ok((
                    row.get::<_, Option<String>>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, Option<i64>>(2)?,
                ))
            })
            .map(Some)
        {
            meta.cwd = uris.as_deref().and_then(cwd_from_workspace_uris);
            let has_parent = parent_cid.as_deref().is_some_and(|p| !p.trim().is_empty());
            let has_depth = depth.unwrap_or(0) > 0;
            meta.is_subagent = has_parent || has_depth;
        }
    } else if let Ok(mut stmt) = conn.prepare(
        "SELECT workspace_uris FROM conversation_summaries WHERE conversation_id = ?1 LIMIT 1",
    ) {
        if let Ok(uris) = stmt.query_row([cid], |row| row.get::<_, Option<String>>(0)) {
            meta.cwd = uris.as_deref().and_then(cwd_from_workspace_uris);
        }
    }

    if !meta.is_subagent {
        if let Ok(mut stmt) = conn.prepare(
            "SELECT parent_id FROM conversation_parents WHERE conversation_id = ?1 LIMIT 1",
        ) {
            if let Ok(parent_id) = stmt.query_row([cid], |row| row.get::<_, Option<String>>(0)) {
                if parent_id.as_deref().is_some_and(|p| !p.trim().is_empty()) {
                    meta.is_subagent = true;
                }
            }
        }
    }
    meta
}

pub struct AntigravityParser;

pub fn conv_id_and_root(path: &Path) -> Option<(String, Option<PathBuf>)> {
    if let Some(logs_dir) = path
        .parent()
        .filter(|p| p.file_name().is_some_and(|n| n == "logs"))
    {
        if let Some(sys_dir) = logs_dir
            .parent()
            .filter(|p| p.file_name().is_some_and(|n| n == ".system_generated"))
        {
            if let Some(conv_dir) = sys_dir.parent() {
                if let Some(cid) = conv_dir.file_name().and_then(|n| n.to_str()) {
                    if let Some(brain_dir) = conv_dir
                        .parent()
                        .filter(|p| p.file_name().is_some_and(|n| n == "brain"))
                    {
                        if let Some(root) = brain_dir.parent() {
                            return Some((cid.to_string(), Some(root.to_path_buf())));
                        }
                    }
                }
            }
        }
    }
    let cid = path.file_stem()?.to_str()?.to_string();
    Some((cid, None))
}

fn read_summary_title(root: &Path, cid: &str) -> Option<String> {
    let db = root.join("conversation_summaries.db");
    if !db.is_file() {
        return None;
    }
    let conn = Connection::open_with_flags(
        &db,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .ok()?;
    let _ = conn.busy_timeout(Duration::from_millis(250));
    conn.query_row(
        "SELECT title FROM conversation_summaries WHERE conversation_id = ?1 LIMIT 1",
        [cid],
        |r| r.get::<_, Option<String>>(0),
    )
    .ok()
    .flatten()
    .map(|s| s.trim().to_string())
    .filter(|s| !s.is_empty())
}

pub(crate) fn unwrap_user_request(content: &str) -> String {
    if let Some(start) = content.find("<USER_REQUEST>") {
        let rest = &content[start + "<USER_REQUEST>".len()..];
        let inner = if let Some(end) = rest.find("</USER_REQUEST>") {
            &rest[..end]
        } else {
            rest
        };
        return inner.trim().to_string();
    }
    content.trim().to_string()
}

pub(crate) fn is_human_user_row(entry: &Value) -> bool {
    let kind = entry.get("type").and_then(Value::as_str).unwrap_or("");
    if kind != "USER_INPUT" {
        return false;
    }
    if let Some(src) = entry.get("source").and_then(Value::as_str) {
        if matches!(
            src,
            "SYSTEM" | "SUBAGENT" | "BACKGROUND_TASK" | "SCHEDULE" | "TOOL"
        ) {
            return false;
        }
    }
    let raw = entry.get("content").and_then(Value::as_str).unwrap_or("");
    !raw.contains("<SYSTEM_MESSAGE>") || raw.contains("<USER_REQUEST>")
}

pub(crate) fn extract_planner_text(entry: &Value) -> String {
    for key in ["response", "text", "content", "message"] {
        if let Some(s) = entry.get(key).and_then(Value::as_str) {
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                return trimmed.to_string();
            }
        }
    }
    String::new()
}

pub(crate) fn extract_error_text(entry: &Value) -> Option<String> {
    let kind = entry.get("type").and_then(Value::as_str).unwrap_or("");
    if kind == "ERROR_MESSAGE" || kind == "ERROR" {
        for key in ["error", "message", "content", "detail"] {
            if let Some(s) = entry.get(key).and_then(Value::as_str) {
                let t = s.trim();
                if !t.is_empty() {
                    return Some(t.to_string());
                }
            }
        }
    }
    None
}

fn load_summary_titles(root: &Path) -> std::collections::HashMap<String, String> {
    let mut map = std::collections::HashMap::new();
    let db = root.join("conversation_summaries.db");
    if !db.is_file() {
        return map;
    }
    let Ok(conn) = Connection::open_with_flags(
        &db,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    ) else {
        return map;
    };
    let _ = conn.busy_timeout(Duration::from_millis(250));
    let Ok(mut stmt) = conn.prepare("SELECT conversation_id, title FROM conversation_summaries")
    else {
        return map;
    };
    if let Ok(rows) = stmt.query_map([], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?))
    }) {
        for (cid, title_opt) in rows.flatten() {
            if let Some(title) = title_opt
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
            {
                map.insert(cid, title);
            }
        }
    }
    map
}

fn parse_transcript_raw(
    path: &Path,
    file_mtime: f64,
    size_bytes: u64,
    home: &Path,
    count_loops: bool,
) -> Option<SessionInfo> {
    let (cid, root_opt) = conv_id_and_root(path)?;
    let (cwd, is_subagent, native_title) = if let Some(ref root) = root_opt {
        let meta = read_summary_meta(root, &cid);
        let title = read_summary_title(root, &cid);
        (meta.cwd.unwrap_or_default(), meta.is_subagent, title)
    } else {
        (String::new(), false, None)
    };
    if is_subagent {
        return None;
    }

    let bytes = std::fs::read(path).ok()?;
    let mut first_user = String::new();
    let mut last_user = String::new();
    let mut last_agent = String::new();
    let mut last_user_pos: isize = -1;
    let mut last_agent_pos: isize = -1;
    let mut last_role: Option<&str> = None;
    let mut last_had_error = false;
    let mut event_time: Option<f64> = None;

    for (idx, entry) in super::antigravity_errors::rows(path, &bytes).enumerate() {
        if !entry.is_object() {
            continue;
        }
        if let Some(ts) = parse_json_timestamp(entry.get("timestamp"))
            .or_else(|| parse_json_timestamp(entry.get("created_at")))
        {
            event_time = Some(event_time.map_or(ts, |c| c.max(ts)));
        }

        let pos = idx as isize;
        let kind = entry.get("type").and_then(Value::as_str).unwrap_or("");
        if is_human_user_row(&entry) {
            let raw = entry.get("content").and_then(Value::as_str).unwrap_or("");
            let text = unwrap_user_request(raw);
            if !text.is_empty() {
                if first_user.is_empty() {
                    first_user = text.clone();
                }
                last_user = text;
                last_user_pos = pos;
                last_role = Some("user");
                last_had_error = false;
            }
        } else if kind == "PLANNER_RESPONSE" {
            let has_tool_calls = entry
                .get("tool_calls")
                .and_then(Value::as_array)
                .is_some_and(|a| !a.is_empty());
            let text = extract_planner_text(&entry);
            if !text.is_empty() {
                last_agent = text;
                last_agent_pos = pos;
            }
            last_role = if has_tool_calls {
                Some("user")
            } else {
                Some("assistant")
            };
            last_had_error = false;
        } else if let Some(err_txt) = extract_error_text(&entry) {
            last_agent = err_txt;
            last_agent_pos = pos;
            last_role = Some("assistant");
            last_had_error = true;
        }
    }

    if first_user.is_empty() {
        return None;
    }

    let status_tag = if last_had_error {
        STATUS_ABORTED
    } else if last_role == Some("user") {
        STATUS_PENDING
    } else if last_role == Some("assistant") {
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
    let short_id: String = cid.chars().take(8).collect();
    let fallback_title: String = native_title
        .as_deref()
        .unwrap_or(&first_user)
        .chars()
        .take(60)
        .collect();
    let loop_count = if count_loops {
        crate::loops::antigravity_from_bytes(&bytes).ok().flatten()
    } else {
        None
    };

    Some(SessionInfo {
        source: "antigravity".to_string(),
        id: cid,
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

impl RuntimeParser for AntigravityParser {
    fn id(&self) -> &'static str {
        "antigravity"
    }

    fn scan_sessions(&self, opts: &ScanOptions) -> Result<Vec<SessionInfo>, String> {
        self.scan_projected(opts, true)
    }

    fn scan_projected(
        &self,
        opts: &ScanOptions,
        loop_count: bool,
    ) -> Result<Vec<SessionInfo>, String> {
        let mut files: Vec<(PathBuf, f64, u64)> = discover(&opts.home, 0.0)
            .into_iter()
            .filter_map(|p| file_mtime_and_size(&p).map(|(m, s)| (p, m, s)))
            .collect();
        files.sort_by(|a, b| b.1.total_cmp(&a.1));

        let scan_cap = opts.limit.saturating_mul(4).max(40);
        let candidates = &files[..files.len().min(scan_cap)];

        let mut titles_by_root: std::collections::HashMap<
            PathBuf,
            std::collections::HashMap<String, String>,
        > = std::collections::HashMap::new();
        let mut cache = SessionMetaCache::open(&opts.home);
        let mut pending_writes: Vec<CacheWrite> = Vec::new();
        let mut sessions: Vec<SessionInfo> = Vec::new();
        let mut misses: Vec<&(PathBuf, f64, u64)> = Vec::new();

        for entry in candidates {
            if let Some(cached) = cache.as_ref().and_then(|c| {
                entry.0.to_str().and_then(|key| {
                    c.get(
                        "antigravity",
                        key,
                        entry.1.to_bits() as i64,
                        entry.2 as i64,
                        loop_count,
                    )
                })
            }) {
                if let Some(info) = cached {
                    let title_override =
                        conv_id_and_root(&entry.0)
                            .and_then(|(_, root)| root)
                            .map(|root| {
                                titles_by_root
                                    .entry(root.clone())
                                    .or_insert_with(|| load_summary_titles(&root))
                                    .get(&info.id)
                                    .cloned()
                            });
                    if let Some(done) = finalize_session(info, opts, title_override) {
                        sessions.push(done);
                    }
                }
            } else {
                misses.push(entry);
            }
        }

        let workers = rayon::current_num_threads().clamp(1, 4);
        for chunk in misses.chunks(workers) {
            let parsed: Vec<_> = chunk
                .par_iter()
                .map(|(p, mtime, size)| {
                    let raw = parse_transcript_raw(p, *mtime, *size, &opts.home, loop_count);
                    (p, *mtime, *size, raw)
                })
                .collect();
            for (p, mtime, size, raw) in parsed {
                if cache.is_some() {
                    let payload = raw
                        .as_ref()
                        .and_then(|info| serde_json::to_string(info).ok());
                    pending_writes.push(CacheWrite {
                        key: p.to_string_lossy().to_string(),
                        stamp_a: mtime.to_bits() as i64,
                        stamp_b: size as i64,
                        is_empty: raw.is_none(),
                        payload,
                    });
                }
                if let Some(done) = raw.and_then(|info| finalize_session(info, opts, None)) {
                    sessions.push(done);
                }
            }
        }
        if let Some(cache) = cache.as_mut() {
            cache.put_batch("antigravity", loop_count, &pending_writes);
        }

        sessions.sort_by(|a, b| b.mtime.total_cmp(&a.mtime));
        sessions.truncate(opts.limit);
        Ok(sessions)
    }

    fn load_history(
        &self,
        _id: &str,
        history_path: &str,
        include_errors: bool,
    ) -> Result<Vec<ConversationMessage>, ApiError> {
        let bytes = std::fs::read(history_path).map_err(|e| {
            ApiError::not_found(format!(
                "cannot read Antigravity transcript {}: {e}",
                history_path
            ))
        })?;
        let mut messages: Vec<ConversationMessage> = Vec::new();
        for entry in super::antigravity_errors::rows(Path::new(history_path), &bytes) {
            if !entry.is_object() {
                continue;
            }
            let ts = parse_json_timestamp(entry.get("timestamp"))
                .or_else(|| parse_json_timestamp(entry.get("created_at")));
            let kind = entry.get("type").and_then(Value::as_str).unwrap_or("");
            if is_human_user_row(&entry) {
                let raw = entry.get("content").and_then(Value::as_str).unwrap_or("");
                let text = unwrap_user_request(raw);
                if !text.is_empty() {
                    messages.push(ConversationMessage {
                        role: "user",
                        text,
                        timestamp: ts,
                    });
                }
            } else if kind == "PLANNER_RESPONSE" {
                let text = extract_planner_text(&entry);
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
            } else if include_errors {
                if let Some(err_txt) = extract_error_text(&entry) {
                    messages.push(ConversationMessage {
                        role: "assistant",
                        text: err_txt,
                        timestamp: ts,
                    });
                }
            }
        }
        Ok(messages)
    }
}
