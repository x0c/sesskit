//! Cursor Agent parser (`~/.cursor/chats/<workspace-hash>/<chat-id>/store.db`).

use std::path::{Path, PathBuf};
use std::time::Duration;

use rayon::prelude::*;
use rusqlite::{Connection, OpenFlags};
use serde_json::Value;

use crate::envelope::ApiError;
use crate::models::{
    clip_chars, display_cwd, effective_session_time, ConversationMessage, SessionInfo,
    EXCERPT_LIMIT, STATUS_NONE, STATUS_PENDING,
};
use crate::parsers::{cwd_exists, env_dir, file_mtime_and_size, RuntimeParser, ScanOptions};
use crate::timeutil::format_message_time;

pub struct CursorParser;

pub(crate) fn chats_root(home: &Path) -> PathBuf {
    env_dir("CURSOR_CHATS_DIR").unwrap_or_else(|| home.join(".cursor").join("chats"))
}

pub(crate) fn connect_ro(path: &Path) -> Result<Connection, String> {
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| e.to_string())?;
    let _ = conn.busy_timeout(Duration::from_millis(250));
    Ok(conn)
}

pub(crate) fn extract_blob_text(obj: &Value, expected_role: &str) -> Option<String> {
    if obj.get("role").and_then(Value::as_str) != Some(expected_role) {
        return None;
    }
    let content = obj.get("content")?;
    if let Some(s) = content.as_str() {
        let t = s.trim();
        if !t.is_empty() {
            return Some(t.to_string());
        }
        return None;
    }
    if let Some(arr) = content.as_array() {
        let mut parts = Vec::new();
        for item in arr {
            if let Some(m) = item.as_object() {
                if m.get("type").and_then(Value::as_str) == Some("text") {
                    if let Some(t) = m.get("text").and_then(Value::as_str) {
                        let trimmed = t.trim();
                        if !trimmed.is_empty() {
                            parts.push(trimmed.to_string());
                        }
                    }
                }
            }
        }
        if !parts.is_empty() {
            return Some(parts.join("\n"));
        }
    }
    None
}

fn read_meta_json_file(chat_dir: &Path) -> Option<Value> {
    let raw = std::fs::read_to_string(chat_dir.join("meta.json")).ok()?;
    serde_json::from_str(&raw).ok()
}

pub(crate) fn history_paths(path: &Path) -> (PathBuf, PathBuf) {
    if path.is_dir() {
        (path.to_path_buf(), path.join("store.db"))
    } else {
        (
            path.parent().unwrap_or(Path::new(".")).to_path_buf(),
            path.to_path_buf(),
        )
    }
}

pub(crate) fn prompt_history(dir: &Path) -> Vec<String> {
    std::fs::read(dir.join("prompt_history.json"))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Vec<String>>(&bytes).ok())
        .unwrap_or_default()
        .into_iter()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .collect()
}

fn parse_chat(dir: &Path, opts: &ScanOptions) -> Option<SessionInfo> {
    let meta = read_meta_json_file(dir)?;
    if meta["hasConversation"].as_bool() == Some(false)
        || meta["isSubagent"].as_bool() == Some(true)
    {
        return None;
    }
    let id = dir.file_name()?.to_str()?.to_owned();
    let cwd = meta["cwd"].as_str().unwrap_or("").trim().to_owned();
    if !opts.include_missing_cwd && !cwd_exists(&cwd) {
        return None;
    }
    let prompts = prompt_history(dir);
    let first = prompts.last().map(String::as_str).unwrap_or("");
    let last = prompts.first().map(String::as_str).unwrap_or("");
    let native_title = meta["title"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let store = dir.join("store.db");
    if first.is_empty() && native_title.is_none() {
        let conn = connect_ro(&store).ok()?;
        let has_rows: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM blobs WHERE substr(data,1,1)=X'7B')",
                [],
                |row| row.get(0),
            )
            .ok()?;
        if !has_rows {
            return None;
        }
    }
    let (file_mtime, meta_bytes) = file_mtime_and_size(&dir.join("meta.json"))?;
    let size_bytes = meta_bytes + std::fs::metadata(&store).map(|m| m.len()).unwrap_or(0);
    let event_time = meta["updatedAtMs"]
        .as_f64()
        .or_else(|| meta["createdAtMs"].as_f64())
        .filter(|t| t.is_finite() && *t > 0.0)
        .map(|t| t / 1000.0);
    let (mtime, time_source) = effective_session_time(file_mtime, event_time);
    let status_tag = match (last.is_empty(), native_title.is_some()) {
        (false, true) => crate::models::STATUS_DONE,
        (false, false) => STATUS_PENDING,
        _ => STATUS_NONE,
    };
    let path = if store.is_file() {
        store
    } else {
        dir.to_path_buf()
    };
    Some(SessionInfo {
        source: "cursor".into(),
        short_id: id.chars().take(8).collect(),
        id,
        cwd_display: display_cwd(&cwd, &opts.home),
        cwd,
        mtime,
        display_time: format_message_time(mtime),
        time_source: time_source.into(),
        event_time,
        file_mtime,
        size_bytes,
        size_kb: size_bytes as f64 / 1024.0,
        fallback_title: native_title
            .as_deref()
            .unwrap_or(first)
            .lines()
            .next()
            .unwrap_or("")
            .chars()
            .take(60)
            .collect(),
        native_title,
        status_tag: status_tag.into(),
        live: false,
        pid: None,
        first_user_msg: clip_chars(first, EXCERPT_LIMIT),
        last_user_msg: clip_chars(last, EXCERPT_LIMIT),
        last_agent_msg: String::new(),
        last_msg_role: (!last.is_empty()).then(|| "user".into()),
        path: path.to_string_lossy().into_owned(),
        loop_count: None,
    })
}

fn load_store(path: &Path) -> Result<Vec<ConversationMessage>, String> {
    let conn = connect_ro(path)?;
    let mut stmt = conn
        .prepare("SELECT data FROM blobs WHERE substr(data,1,1)=X'7B' ORDER BY rowid")
        .map_err(|e| e.to_string())?;
    let mut rows = stmt.query([]).map_err(|e| e.to_string())?;
    let mut messages = Vec::new();
    while let Some(row) = rows.next().map_err(|e| e.to_string())? {
        let raw = row.get_ref(0).map_err(|e| e.to_string())?;
        let Ok(bytes) = raw.as_blob() else {
            continue;
        };
        let Some(obj) = sesskit_stats::projection::listing_value(bytes, "cursor_text") else {
            continue;
        };
        for role in ["user", "assistant"] {
            if let Some(text) = extract_blob_text(&obj, role) {
                messages.push(ConversationMessage {
                    role,
                    text,
                    timestamp: None,
                });
            }
        }
    }
    Ok(messages)
}

impl RuntimeParser for CursorParser {
    fn id(&self) -> &'static str {
        "cursor"
    }

    fn scan_sessions(&self, opts: &ScanOptions) -> Result<Vec<SessionInfo>, String> {
        self.scan_projected(opts, true)
    }

    fn scan_projected(
        &self,
        opts: &ScanOptions,
        loop_count: bool,
    ) -> Result<Vec<SessionInfo>, String> {
        let root = chats_root(&opts.home);
        let mut sessions = Vec::new();
        if let Ok(workspaces) = std::fs::read_dir(root) {
            for workspace in workspaces.flatten() {
                if !workspace.file_type().is_ok_and(|t| t.is_dir()) {
                    continue;
                }
                if let Ok(chats) = std::fs::read_dir(workspace.path()) {
                    sessions.extend(
                        chats
                            .flatten()
                            .filter_map(|chat| parse_chat(&chat.path(), opts)),
                    );
                }
            }
        }
        sessions.sort_by(|a, b| b.mtime.total_cmp(&a.mtime));
        sessions.truncate(opts.limit);
        if loop_count {
            sessions.par_iter_mut().for_each(|session| {
                let (_, path) = history_paths(Path::new(&session.path));
                session.loop_count = sesskit_stats::loops::cursor_from_store(&path)
                    .ok()
                    .flatten();
            });
        }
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
            || !id.bytes().enumerate().all(|(index, byte)| {
                if matches!(index, 8 | 13 | 18 | 23) {
                    byte == b'-'
                } else {
                    byte.is_ascii_hexdigit()
                }
            })
        {
            return None;
        }
        let mut matches = std::fs::read_dir(chats_root(&opts.home))
            .ok()?
            .flatten()
            .filter(|workspace| workspace.file_type().is_ok_and(|t| t.is_dir()))
            .filter_map(|workspace| parse_chat(&workspace.path().join(id), opts));
        let mut first = matches.next()?;
        if matches.next().is_some() {
            return None;
        }
        if loop_count {
            let (_, store) = history_paths(Path::new(&first.path));
            first.loop_count = sesskit_stats::loops::cursor_from_store(&store)
                .ok()
                .flatten();
        }
        Some(first)
    }

    fn load_conversation(
        &self,
        session: &SessionInfo,
        _include_errors: bool,
    ) -> Result<Vec<ConversationMessage>, ApiError> {
        let (dir, store) = history_paths(Path::new(&session.path));
        let loaded = load_store(&store);
        if loaded.as_ref().is_ok_and(|messages| !messages.is_empty()) {
            return loaded.map_err(ApiError::not_found);
        }
        let prompts = prompt_history(&dir);
        if !prompts.is_empty() {
            return Ok(prompts
                .into_iter()
                .rev()
                .map(|text| ConversationMessage {
                    role: "user",
                    text,
                    timestamp: None,
                })
                .collect());
        }
        loaded.map_err(ApiError::not_found)
    }
}
