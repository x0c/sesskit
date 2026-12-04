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

fn chats_root(home: &Path) -> PathBuf {
    env_dir("CURSOR_CHATS_DIR").unwrap_or_else(|| home.join(".cursor").join("chats"))
}

fn connect_ro(path: &Path) -> Result<Connection, String> {
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| e.to_string())?;
    let _ = conn.busy_timeout(Duration::from_millis(250));
    Ok(conn)
}

fn extract_blob_text(obj: &Value, expected_role: &str) -> Option<String> {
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

fn read_meta_hex_json(conn: &Connection) -> Option<Value> {
    let raw: String = conn
        .query_row("SELECT value FROM meta WHERE key = '0' LIMIT 1", [], |r| {
            r.get(0)
        })
        .ok()?;
    if raw.starts_with('{') {
        return serde_json::from_str(&raw).ok();
    }
    // Cursor stores meta['0'] as hex-encoded UTF-8 JSON.
    let bytes = hex_decode(&raw)?;
    serde_json::from_slice(&bytes).ok()
}

fn hex_decode(s: &str) -> Option<Vec<u8>> {
    let clean = s.trim();
    if !clean.len().is_multiple_of(2) {
        return None;
    }
    let mut out = Vec::with_capacity(clean.len() / 2);
    let bytes = clean.as_bytes();
    for i in (0..bytes.len()).step_by(2) {
        let hi = (bytes[i] as char).to_digit(16)?;
        let lo = (bytes[i + 1] as char).to_digit(16)?;
        out.push(((hi << 4) | lo) as u8);
    }
    Some(out)
}

fn read_meta_json_file(chat_dir: &Path) -> Option<Value> {
    let raw = std::fs::read_to_string(chat_dir.join("meta.json")).ok()?;
    serde_json::from_str(&raw).ok()
}

fn parse_store(
    store_path: &Path,
    file_mtime: f64,
    size_bytes: u64,
    opts: &ScanOptions,
) -> Option<SessionInfo> {
    let conn = connect_ro(store_path).ok()?;
    let db_meta = read_meta_hex_json(&conn);
    let chat_dir = store_path.parent()?;
    let file_meta = read_meta_json_file(chat_dir);
    let dir_id = chat_dir.file_name()?.to_str()?.to_string();

    let session_id = db_meta
        .as_ref()
        .and_then(|m| m.get("agentId").and_then(Value::as_str))
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or(dir_id);
    let native_title = file_meta
        .as_ref()
        .and_then(|m| m.get("title").and_then(Value::as_str))
        .or_else(|| db_meta.as_ref().and_then(|m| m.get("name").and_then(Value::as_str)))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let cwd = file_meta
        .as_ref()
        .and_then(|m| m.get("cwd").and_then(Value::as_str))
        .or_else(|| {
            db_meta.as_ref().and_then(|m| {
                m.get("workspacePath")
                    .or_else(|| m.get("cwd"))
                    .and_then(Value::as_str)
            })
        })
        .unwrap_or("")
        .to_string();
    if !opts.include_missing_cwd && !cwd_exists(&cwd) {
        return None;
    }

    let mut stmt = conn
        .prepare("SELECT data FROM blobs WHERE substr(data, 1, 1) = X'7B' ORDER BY rowid")
        .ok()?;
    let rows = stmt
        .query_map([], |r| r.get::<_, Vec<u8>>(0))
        .ok()?;

    let mut first_user = String::new();
    let mut last_user = String::new();
    let mut last_agent = String::new();
    let mut last_user_pos: isize = -1;
    let mut last_agent_pos: isize = -1;
    let mut last_role: Option<&str> = None;

    for (idx, raw) in rows.flatten().enumerate() {
        let Ok(obj) = serde_json::from_slice::<Value>(&raw) else {
            continue;
        };
        let pos = idx as isize;
        if let Some(u) = extract_blob_text(&obj, "user") {
            if first_user.is_empty() {
                first_user = u.clone();
            }
            last_user = u;
            last_user_pos = pos;
            last_role = Some("user");
        } else if let Some(a) = extract_blob_text(&obj, "assistant") {
            last_agent = a;
            last_agent_pos = pos;
            last_role = Some("assistant");
        }
    }

    if first_user.is_empty() {
        return None;
    }

    let last_msg_role = if last_user_pos > last_agent_pos {
        Some("user".to_string())
    } else if last_agent_pos > last_user_pos {
        Some("assistant".to_string())
    } else {
        None
    };

    let status_tag = if last_role == Some("user") {
        STATUS_PENDING
    } else {
        STATUS_NONE
    };
    let meta_event_time = file_meta
        .as_ref()
        .and_then(|m| m.get("updatedAtMs").and_then(Value::as_f64))
        .filter(|v| v.is_finite() && *v > 0.0)
        .map(|ms| if ms > 1e12 { ms / 1000.0 } else { ms });
    let (mtime, time_source) = effective_session_time(file_mtime, meta_event_time);
    let short_id: String = session_id.chars().take(8).collect();
    let fallback_title: String = native_title
        .as_deref()
        .unwrap_or(&first_user)
        .chars()
        .take(60)
        .collect();
    let loop_count = sesskit_stats::loops::cursor_from_store(store_path).ok().flatten();

    Some(SessionInfo {
        source: "cursor".to_string(),
        id: session_id,
        short_id,
        cwd_display: display_cwd(&cwd, &opts.home),
        cwd,
        mtime,
        display_time: format_message_time(mtime),
        time_source: time_source.to_string(),
        event_time: meta_event_time,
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
        path: store_path.to_string_lossy().to_string(),
        loop_count,
    })
}

impl RuntimeParser for CursorParser {
    fn id(&self) -> &'static str {
        "cursor"
    }

    fn scan_sessions(&self, opts: &ScanOptions) -> Result<Vec<SessionInfo>, String> {
        let root = chats_root(&opts.home);
        let mut stores: Vec<(PathBuf, f64, u64)> = Vec::new();
        if let Ok(workspaces) = std::fs::read_dir(&root) {
            for ws in workspaces.flatten() {
                if !ws.file_type().is_ok_and(|t| t.is_dir()) {
                    continue;
                }
                if let Ok(chats) = std::fs::read_dir(ws.path()) {
                    for chat in chats.flatten() {
                        let db = chat.path().join("store.db");
                        if db.is_file() {
                            if let Some((mtime, size)) = file_mtime_and_size(&db) {
                                stores.push((db, mtime, size));
                            }
                        }
                    }
                }
            }
        }
        stores.sort_by(|a, b| b.1.total_cmp(&a.1));
        let scan_cap = opts.limit.saturating_mul(4).max(40);
        let candidates = &stores[..stores.len().min(scan_cap)];

        let mut sessions: Vec<SessionInfo> = candidates
            .par_iter()
            .filter_map(|(p, mtime, size)| parse_store(p, *mtime, *size, opts))
            .collect();
        sessions.sort_by(|a, b| b.mtime.total_cmp(&a.mtime));
        sessions.truncate(opts.limit);
        Ok(sessions)
    }

    fn load_conversation(
        &self,
        session: &SessionInfo,
        _include_errors: bool,
    ) -> Result<Vec<ConversationMessage>, ApiError> {
        let path = Path::new(&session.path);
        let store_path = if path.is_dir() {
            path.join("store.db")
        } else {
            path.to_path_buf()
        };
        let conn = connect_ro(&store_path).map_err(|e| {
            ApiError::not_found(format!(
                "cannot open Cursor store {}: {e}",
                store_path.display()
            ))
        })?;
        let mut stmt = conn
            .prepare("SELECT data FROM blobs WHERE substr(data, 1, 1) = X'7B' ORDER BY rowid")
            .map_err(|e| ApiError::not_found(e.to_string()))?;
        let rows = stmt
            .query_map([], |r| r.get::<_, Vec<u8>>(0))
            .map_err(|e| ApiError::not_found(e.to_string()))?;

        let mut messages = Vec::new();
        for raw in rows.flatten() {
            let Ok(obj) = serde_json::from_slice::<Value>(&raw) else {
                continue;
            };
            if let Some(u) = extract_blob_text(&obj, "user") {
                messages.push(ConversationMessage {
                    role: "user",
                    text: u,
                    timestamp: None,
                });
            } else if let Some(a) = extract_blob_text(&obj, "assistant") {
                messages.push(ConversationMessage {
                    role: "assistant",
                    text: a,
                    timestamp: None,
                });
            }
        }
        Ok(messages)
    }
}
