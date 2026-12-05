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
use crate::parsers::cache::{finalize_session, fnv1a_bytes, CacheWrite, SessionMetaCache};
use crate::parsers::{env_dir, file_mtime_and_size, RuntimeParser, ScanOptions};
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
    let raw = if let Some(s) = content.as_str() {
        s.to_owned()
    } else {
        content
            .as_array()?
            .iter()
            .filter_map(|item| {
                item.as_str().or_else(|| {
                    let part = item.as_object()?;
                    match part.get("type") {
                        None | Some(Value::Null) => part.get("text")?.as_str(),
                        Some(kind) if kind.as_str() == Some("text") => part.get("text")?.as_str(),
                        _ => None,
                    }
                })
            })
            .filter(|text| !text.is_empty())
            .collect::<Vec<_>>()
            .join("\n")
    };
    let text = if expected_role == "user" {
        if raw
            .trim_start()
            .starts_with("[Previous conversation summary]:")
        {
            return None;
        }
        if let Some((query, _)) = raw
            .split_once("<user_query>")
            .and_then(|(_, suffix)| suffix.split_once("</user_query>"))
        {
            query
        } else {
            if raw.chars().take(80).any(|ch| ch == '<') || raw.chars().take(2001).count() > 2000 {
                return None;
            }
            &raw
        }
    } else {
        &raw
    }
    .trim();
    (!text.is_empty()).then(|| text.to_owned())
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

fn chat_stamp(dir: &Path) -> Option<(i64, i64)> {
    let (meta_mtime, meta_size) = file_mtime_and_size(&dir.join("meta.json"))?;
    let (store_mtime, store_size) = file_mtime_and_size(&dir.join("store.db")).unwrap_or((0.0, 0));
    let (prompt_mtime, prompt_size) =
        file_mtime_and_size(&dir.join("prompt_history.json")).unwrap_or((0.0, 0));
    let stamp_a = fnv1a_bytes(&[
        &meta_mtime.to_bits().to_le_bytes(),
        &store_mtime.to_bits().to_le_bytes(),
        &prompt_mtime.to_bits().to_le_bytes(),
    ]);
    let stamp_b = (meta_size
        .saturating_add(store_size)
        .saturating_add(prompt_size)) as i64;
    Some((stamp_a, stamp_b))
}

/// Conversation-level stamp for `loop_count` reads against SQLite `store.db`.
/// Unlike list-level `chat_stamp`, this includes `store.db-wal` so uncheckpointed
/// WAL appends invalidate cached `loop_count` values.
fn chat_loop_stamp(dir: &Path, base_a: i64, base_b: i64) -> (i64, i64) {
    let (wal_mtime, wal_size) = file_mtime_and_size(&dir.join("store.db-wal")).unwrap_or((0.0, 0));
    let stamp_a = fnv1a_bytes(&[&base_a.to_le_bytes(), &wal_mtime.to_bits().to_le_bytes()]);
    let stamp_b = (base_b as u64).saturating_add(wal_size) as i64;
    (stamp_a, stamp_b)
}

fn parse_chat_raw(dir: &Path, home: &Path) -> Option<SessionInfo> {
    let meta = read_meta_json_file(dir)?;
    if meta["hasConversation"].as_bool() == Some(false)
        || meta["isSubagent"].as_bool() == Some(true)
    {
        return None;
    }
    let id = dir.file_name()?.to_str()?.to_owned();
    let cwd = meta["cwd"].as_str().unwrap_or("").trim().to_owned();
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
        cwd_display: display_cwd(&cwd, home),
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

fn parse_chat(dir: &Path, opts: &ScanOptions) -> Option<SessionInfo> {
    parse_chat_raw(dir, &opts.home).and_then(|info| finalize_session(info, opts, None))
}

/// Fast SQLite LIKE prefilter for `search --deep` on Cursor `store.db` + `prompt_history.json`.
pub(crate) fn might_contain_all_ascii_ci(path: &str, keywords: &[String]) -> bool {
    if keywords
        .iter()
        .any(|kw| kw.contains('%') || kw.contains('_'))
    {
        return true;
    }
    let (dir, store) = history_paths(Path::new(path));
    if let Ok(conn) = connect_ro(&store) {
        if let Ok(mut stmt) = conn.prepare(
            "SELECT EXISTS(SELECT 1 FROM blobs WHERE substr(data,1,1)=X'7B' AND CAST(data AS TEXT) LIKE ?1)",
        ) {
            let mut all_in_blobs = true;
            for kw in keywords {
                let pat = format!("%{kw}%");
                let hit: bool = stmt.query_row([pat.as_str()], |r| r.get(0)).unwrap_or(true);
                if !hit {
                    all_in_blobs = false;
                    break;
                }
            }
            if all_in_blobs {
                return true;
            }
        }
    }
    if let Ok(raw) = std::fs::read_to_string(dir.join("prompt_history.json")) {
        let low = raw.to_lowercase();
        return keywords.iter().all(|kw| low.contains(kw.as_str()));
    }
    false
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
        // Fast skip for giant tool/system blobs before JSON deserialization.
        if memchr::memmem::find(bytes, b"\"user\"").is_none()
            && memchr::memmem::find(bytes, b"\"assistant\"").is_none()
        {
            continue;
        }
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
        let mut cache = SessionMetaCache::open(&opts.home);
        let mut pending_meta_writes: Vec<CacheWrite> = Vec::new();
        let mut pending_loop_writes: Vec<CacheWrite> = Vec::new();
        // Track (session, dir_key, loop_stamp_a, loop_stamp_b, needs_loop_count)
        let mut entries: Vec<(SessionInfo, String, i64, i64, bool)> = Vec::new();
        if let Ok(workspaces) = std::fs::read_dir(root) {
            for workspace in workspaces.flatten() {
                if !workspace.file_type().is_ok_and(|t| t.is_dir()) {
                    continue;
                }
                if let Ok(chats) = std::fs::read_dir(workspace.path()) {
                    for chat in chats.flatten() {
                        let dir = chat.path();
                        let Some((stamp_a, stamp_b)) = chat_stamp(&dir) else {
                            continue;
                        };
                        let (loop_a, loop_b) = if loop_count {
                            chat_loop_stamp(&dir, stamp_a, stamp_b)
                        } else {
                            (stamp_a, stamp_b)
                        };
                        let key = dir.to_string_lossy().into_owned();
                        if loop_count {
                            if let Some(cached) = cache
                                .as_ref()
                                .and_then(|c| c.get("cursor", &key, loop_a, loop_b, true))
                            {
                                if let Some(info) =
                                    cached.and_then(|info| finalize_session(info, opts, None))
                                {
                                    entries.push((info, key, loop_a, loop_b, false));
                                }
                                continue;
                            }
                        }
                        if let Some(cached) = cache
                            .as_ref()
                            .and_then(|c| c.get("cursor", &key, stamp_a, stamp_b, false))
                        {
                            if let Some(info) =
                                cached.and_then(|info| finalize_session(info, opts, None))
                            {
                                entries.push((info, key, loop_a, loop_b, loop_count));
                            }
                            continue;
                        }
                        let raw = parse_chat_raw(&dir, &opts.home);
                        if cache.is_some() {
                            let payload = raw
                                .as_ref()
                                .and_then(|info| serde_json::to_string(info).ok());
                            pending_meta_writes.push(CacheWrite {
                                key: key.clone(),
                                stamp_a,
                                stamp_b,
                                is_empty: raw.is_none(),
                                payload,
                            });
                        }
                        if let Some(info) = raw.and_then(|info| finalize_session(info, opts, None))
                        {
                            entries.push((info, key, loop_a, loop_b, loop_count));
                        }
                    }
                }
            }
        }
        entries.sort_by(|a, b| b.0.mtime.total_cmp(&a.0.mtime));
        entries.truncate(opts.limit);
        if loop_count {
            let workers = rayon::current_num_threads().clamp(1, 4);
            let need_indices: Vec<usize> = entries
                .iter()
                .enumerate()
                .filter_map(|(i, e)| e.4.then_some(i))
                .collect();
            for chunk in need_indices.chunks(workers) {
                let computed: Vec<(usize, Option<u64>)> = chunk
                    .par_iter()
                    .map(|&idx| {
                        let (_, path) = history_paths(Path::new(&entries[idx].0.path));
                        let count = sesskit_stats::loops::cursor_from_store(&path)
                            .ok()
                            .flatten();
                        (idx, count)
                    })
                    .collect();
                for (idx, count) in computed {
                    entries[idx].0.loop_count = count;
                    if cache.is_some() {
                        let payload = serde_json::to_string(&entries[idx].0).ok();
                        pending_loop_writes.push(CacheWrite {
                            key: entries[idx].1.clone(),
                            stamp_a: entries[idx].2,
                            stamp_b: entries[idx].3,
                            is_empty: false,
                            payload,
                        });
                    }
                }
            }
        }
        if let Some(cache) = cache.as_mut() {
            cache.put_batch("cursor", false, &pending_meta_writes);
            cache.put_batch("cursor", true, &pending_loop_writes);
        }
        Ok(entries.into_iter().map(|e| e.0).collect())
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

    fn load_history(
        &self,
        _id: &str,
        history_path: &str,
        _include_errors: bool,
    ) -> Result<Vec<ConversationMessage>, ApiError> {
        read_messages(history_path, |message, _| message)
    }
}

pub(crate) fn read_messages<T>(
    path: &str,
    mut project: impl FnMut(ConversationMessage, crate::activity::Record<'_>) -> T,
) -> Result<Vec<T>, ApiError> {
    use crate::activity::Record;

    let (dir, store) = history_paths(Path::new(path));
    let loaded = load_store(&store);
    if loaded.as_ref().is_ok_and(|messages| !messages.is_empty()) {
        return Ok(loaded
            .map_err(ApiError::not_found)?
            .into_iter()
            .map(|message| {
                project(
                    message,
                    Record {
                        family: "cursor_blob",
                        message_id: None,
                        part_id: None,
                    },
                )
            })
            .collect());
    }
    let prompts = prompt_history(&dir);
    if !prompts.is_empty() {
        return Ok(prompts
            .into_iter()
            .rev()
            .map(|text| {
                project(
                    ConversationMessage {
                        role: "user",
                        text,
                        timestamp: None,
                    },
                    Record {
                        family: "cursor_prompt_history",
                        message_id: None,
                        part_id: None,
                    },
                )
            })
            .collect());
    }
    loaded.map(|_| Vec::new()).map_err(ApiError::not_found)
}

#[cfg(test)]
mod tests {
    use super::extract_blob_text;
    use serde_json::json;

    #[test]
    fn plain_text_uses_current_query_and_drops_replayed_context() {
        let query = json!({"role":"user","content":[
            {"text":"<user_info>Context</user_info>"},
            {"type":"text","text":"<user_query>Real request</user_query>"}
        ]});
        assert_eq!(
            extract_blob_text(&query, "user").as_deref(),
            Some("Real request")
        );
        let replay = json!({"role":"user","content":" [Previous conversation summary]:\n<user_query>Old request</user_query>"});
        assert_eq!(extract_blob_text(&replay, "user"), None);
        let context = json!({"role":"user","content":"<user_info>Context only</user_info>"});
        assert_eq!(extract_blob_text(&context, "user"), None);
        let response = json!({"role":"assistant","content":["First",{"text":" Second"}]});
        assert_eq!(
            extract_blob_text(&response, "assistant").as_deref(),
            Some("First\n Second")
        );
    }
}
