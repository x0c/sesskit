//! OpenCode parser (SQLite `opencode.db`: v1 `session`/`message`/`part` and v2 `session_v2`/`session_message`).

use std::collections::HashMap;
use std::path::Path;
use std::time::Duration;

use rusqlite::{Connection, OpenFlags};
use serde_json::Value;

use crate::envelope::ApiError;
use crate::models::{
    clip_chars, display_cwd, effective_session_time, ConversationMessage, SessionInfo,
    EXCERPT_LIMIT, STATUS_ABORTED, STATUS_DONE, STATUS_NONE, STATUS_PENDING,
};
use crate::parsers::cache::{finalize_session, fnv1a_bytes, CacheWrite, SessionMetaCache};
use crate::parsers::{cwd_exists, RuntimeParser, ScanOptions};
use crate::timeutil::format_message_time;

pub(crate) mod history;

pub struct OpenCodeParser;

pub(crate) fn connect_ro(path: &Path) -> Result<Connection, String> {
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| e.to_string())?;
    let _ = conn.busy_timeout(Duration::from_millis(250));
    Ok(conn)
}

pub(crate) fn table_exists(conn: &Connection, name: &str) -> bool {
    conn.query_row(
        "SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1 LIMIT 1",
        [name],
        |_| Ok(()),
    )
    .is_ok()
}

pub(crate) fn error_text_from_value(val: &Value) -> Option<String> {
    let err = val.get("error")?;
    if err.is_null() {
        return None;
    }
    if let Some(s) = err.as_str() {
        let t = s.trim();
        if !t.is_empty() {
            return Some(t.to_string());
        }
    } else if let Some(obj) = err.as_object() {
        if let Some(data) = obj.get("data").and_then(Value::as_object) {
            if let Some(m) = data.get("message").and_then(Value::as_str) {
                let t = m.trim();
                if !t.is_empty() {
                    return Some(t.to_string());
                }
            }
        }
        for key in ["message", "name", "code"] {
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

pub(crate) fn extract_v2_text(data: &Value) -> String {
    if let Some(s) = data.get("text").and_then(Value::as_str) {
        let trimmed = s.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    if let Some(parts) = data.get("parts").and_then(Value::as_array) {
        let mut texts = Vec::new();
        for part in parts {
            if part.get("type").and_then(Value::as_str) == Some("text") {
                if let Some(t) = part.get("text").and_then(Value::as_str) {
                    let trimmed = t.trim();
                    if !trimmed.is_empty() {
                        texts.push(trimmed.to_string());
                    }
                }
            }
        }
        return texts.join("\n\n");
    }
    if let Some(content) = data.get("content") {
        if let Some(s) = content.as_str() {
            return s.trim().to_string();
        }
        if let Some(arr) = content.as_array() {
            let mut texts = Vec::new();
            for item in arr {
                if item.get("type").and_then(Value::as_str) == Some("text") {
                    if let Some(t) = item.get("text").and_then(Value::as_str) {
                        let trimmed = t.trim();
                        if !trimmed.is_empty() {
                            texts.push(trimmed.to_string());
                        }
                    }
                }
            }
            return texts.join("\n\n");
        }
    }
    String::new()
}

fn scan_v2_db(
    db_path: &Path,
    conn: &Connection,
    opts: &ScanOptions,
    exact: Option<&str>,
) -> Result<Vec<SessionInfo>, String> {
    if !table_exists(conn, "session_v2") || !table_exists(conn, "session_message") {
        return Ok(Vec::new());
    }
    let legacy = if table_exists(conn, "session")
        && table_exists(conn, "message")
        && table_exists(conn, "part")
    {
        " AND NOT EXISTS (SELECT 1 FROM session legacy WHERE legacy.id=s.id)"
    } else {
        ""
    };
    let mut sql = format!("SELECT id,title,directory,time_updated FROM session_v2 s WHERE (parent_id IS NULL OR parent_id=''){legacy}");
    let param = if let Some(id) = exact {
        sql.push_str(" AND s.id=?1");
        rusqlite::types::Value::Text(id.to_owned())
    } else {
        sql.push_str(" ORDER BY time_updated DESC LIMIT ?1");
        rusqlite::types::Value::Integer(
            opts.limit.saturating_mul(4).max(40).min(i64::MAX as usize) as i64
        )
    };
    let mut stmt = conn.prepare(&sql).map_err(|e| e.to_string())?;
    struct MetaRow {
        id: String,
        title: Option<String>,
        cwd: String,
        time_updated_raw: i64,
        time_updated: f64,
    }
    let mut metas: Vec<MetaRow> = Vec::new();
    let rows = stmt
        .query_map([param], |row| {
            let id: String = row.get(0)?;
            let title: Option<String> = row.get(1)?;
            let cwd: Option<String> = row.get(2)?;
            let time_updated_raw: i64 = row.get::<_, Option<i64>>(3)?.unwrap_or(0);
            Ok(MetaRow {
                id,
                title: title
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty()),
                cwd: cwd.unwrap_or_default(),
                time_updated_raw,
                time_updated: if time_updated_raw > 1_000_000_000_000 {
                    time_updated_raw as f64 / 1000.0
                } else {
                    time_updated_raw as f64
                },
            })
        })
        .map_err(|e| e.to_string())?;

    for row in rows.flatten() {
        if !opts.include_missing_cwd && !cwd_exists(&row.cwd) {
            continue;
        }
        metas.push(row);
    }
    if metas.is_empty() {
        return Ok(Vec::new());
    }

    let mut msg_stmt = conn
        .prepare(
            "SELECT type, data, time_created FROM session_message \
             WHERE session_id = ?1 ORDER BY seq ASC, id ASC",
        )
        .map_err(|e| e.to_string())?;

    let now_sec = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0);
    let mut cache = if exact.is_none() {
        SessionMetaCache::open(&opts.home)
    } else {
        None
    };
    let mut pending_writes: Vec<CacheWrite> = Vec::new();
    let db_prefix = db_path.to_string_lossy();

    let mut sessions = Vec::new();
    for meta in metas {
        if exact.is_none() && sessions.len() >= opts.limit {
            break;
        }
        let cacheable = exact.is_none() && (now_sec - meta.time_updated) >= 10.0;
        let cache_key = if cacheable {
            format!("{db_prefix}#v2#{}", meta.id)
        } else {
            String::new()
        };
        let stamp_b = if cacheable {
            fnv1a_bytes(&[
                meta.title.as_deref().unwrap_or("").as_bytes(),
                meta.cwd.as_bytes(),
            ])
        } else {
            0
        };
        if cacheable {
            if let Some(cached) = cache
                .as_ref()
                .and_then(|c| c.get("opencode", &cache_key, meta.time_updated_raw, stamp_b, true))
            {
                if let Some(info) = cached.and_then(|info| finalize_session(info, opts, None)) {
                    sessions.push(info);
                }
                continue;
            }
        }
        let mut first_user = String::new();
        let mut last_user = String::new();
        let mut last_agent = String::new();
        let mut last_user_pos: isize = -1;
        let mut last_agent_pos: isize = -1;
        let mut last_role: Option<&str> = None;
        let mut last_finish: Option<String> = None;
        let mut last_had_error = false;
        let mut event_time: Option<f64> = None;
        let mut size_bytes: u64 = 0;
        let mut loop_count: u64 = 0;

        let mut idle_failed = false;
        let mut mrows = msg_stmt.query([&meta.id]).map_err(|e| e.to_string())?;
        let mut idx = 0usize;
        while let Some(row) = mrows.next().map_err(|e| e.to_string())? {
            idx += 1;
            let row_type = row
                .get_ref(0)
                .ok()
                .and_then(|v| v.as_str().ok())
                .unwrap_or("");
            let raw = row.get_ref(1).map_err(|e| e.to_string())?;
            let raw_data = match raw {
                rusqlite::types::ValueRef::Text(data) | rusqlite::types::ValueRef::Blob(data) => {
                    data
                }
                _ => continue,
            };
            let tc = row.get::<_, Option<i64>>(2).map_err(|e| e.to_string())?;
            size_bytes += raw_data.len() as u64;
            if let Some(t) = tc {
                let ts = if t > 1_000_000_000_000 {
                    t as f64 / 1000.0
                } else {
                    t as f64
                };
                if ts > 0.0 {
                    event_time = Some(event_time.map_or(ts, |c| c.max(ts)));
                }
            }
            let Some(data) = sesskit_stats::projection::listing_value(raw_data, "opencode_list")
            else {
                continue;
            };
            let pos = idx as isize;
            let role = data.get("role").and_then(Value::as_str).unwrap_or(row_type);

            if row_type == "idle" && data["outcome"].as_str() == Some("failed") {
                idle_failed = true;
            }
            if role == "user" || row_type == "user" {
                idle_failed = false;
                last_finish = None;
                let text = extract_v2_text(&data);
                if !text.is_empty() {
                    if first_user.is_empty() {
                        first_user = text.clone();
                    }
                    last_user = text;
                    last_user_pos = pos;
                    last_role = Some("user");
                    last_had_error = false;
                }
            } else if role == "assistant" || row_type == "assistant" {
                idle_failed = false;
                loop_count +=
                    u64::from(sesskit_stats::opencode_list::is_valid_assistant_loop(&data));
                let text = extract_v2_text(&data);
                let err_txt = error_text_from_value(&data);
                let finish = data
                    .get("finish")
                    .or_else(|| data.get("finishReason"))
                    .and_then(Value::as_str)
                    .map(str::to_string);
                if !text.is_empty() {
                    last_agent = text;
                    last_agent_pos = pos;
                } else if let Some(ref et) = err_txt {
                    last_agent = et.clone();
                    last_agent_pos = pos;
                }
                last_role = Some("assistant");
                last_finish = finish;
                last_had_error = sesskit_stats::opencode_list::json_truthy(data.get("error"));
            }
        }

        if first_user.is_empty() {
            if cacheable && cache.is_some() {
                pending_writes.push(CacheWrite {
                    key: cache_key,
                    stamp_a: meta.time_updated_raw,
                    stamp_b,
                    is_empty: true,
                    payload: None,
                });
            }
            continue;
        }

        let status_tag = if last_had_error
            || matches!(
                last_finish.as_deref(),
                Some("error" | "aborted" | "cancelled")
            ) {
            STATUS_ABORTED
        } else if last_role == Some("user") {
            STATUS_PENDING
        } else if last_role == Some("assistant")
            && matches!(last_finish.as_deref(), Some("stop" | "end_turn"))
        {
            STATUS_DONE
        } else {
            STATUS_NONE
        };

        let status_tag = if status_tag != STATUS_DONE && idle_failed {
            STATUS_ABORTED
        } else {
            status_tag
        };

        let last_msg_role = if last_user_pos > last_agent_pos {
            Some("user".to_string())
        } else if last_agent_pos > last_user_pos {
            Some("assistant".to_string())
        } else {
            None
        };

        let (mtime, time_source) = effective_session_time(meta.time_updated, event_time);
        let short_id: String = meta.id.chars().take(12).collect();
        let fallback_title: String = meta
            .title
            .as_deref()
            .unwrap_or(&first_user)
            .chars()
            .take(60)
            .collect();

        let info = SessionInfo {
            source: "opencode".to_string(),
            id: meta.id,
            short_id,
            cwd_display: display_cwd(&meta.cwd, &opts.home),
            cwd: meta.cwd,
            mtime,
            display_time: format_message_time(mtime),
            time_source: time_source.to_string(),
            event_time,
            file_mtime: meta.time_updated,
            size_bytes,
            size_kb: size_bytes as f64 / 1024.0,
            native_title: meta.title,
            fallback_title,
            status_tag: status_tag.to_string(),
            live: false,
            pid: None,
            first_user_msg: clip_chars(&first_user, EXCERPT_LIMIT),
            last_user_msg: clip_chars(&last_user, EXCERPT_LIMIT),
            last_agent_msg: clip_chars(&last_agent, EXCERPT_LIMIT),
            last_msg_role,
            path: db_path.to_string_lossy().to_string(),
            loop_count: Some(loop_count),
        };
        if cacheable && cache.is_some() {
            let payload = serde_json::to_string(&info).ok();
            pending_writes.push(CacheWrite {
                key: cache_key,
                stamp_a: meta.time_updated_raw,
                stamp_b,
                is_empty: false,
                payload,
            });
        }
        sessions.push(info);
    }
    if let Some(cache) = cache.as_mut() {
        cache.put_batch("opencode", true, &pending_writes);
    }
    Ok(sessions)
}

fn scan_v1_db(
    db_path: &Path,
    conn: &Connection,
    opts: &ScanOptions,
    exact: Option<&str>,
) -> Result<Vec<SessionInfo>, String> {
    if !table_exists(conn, "session") || !table_exists(conn, "message") {
        return Ok(Vec::new());
    }
    let (sql, param) = if let Some(id) = exact {
        ("SELECT id, title, directory, time_updated FROM session WHERE id=?1 AND (parent_id IS NULL OR parent_id='')",
         rusqlite::types::Value::Text(id.to_owned()))
    } else {
        ("SELECT id, title, directory, time_updated FROM session WHERE (parent_id IS NULL OR parent_id='') ORDER BY time_updated DESC LIMIT ?1",
         rusqlite::types::Value::Integer(opts.limit.saturating_mul(4).max(40).min(i64::MAX as usize) as i64))
    };
    let mut stmt = conn.prepare(sql).map_err(|e| e.to_string())?;

    let mut sessions = Vec::new();
    let has_part = table_exists(conn, "part");
    let rows = stmt
        .query_map([param], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, Option<String>>(2)?.unwrap_or_default(),
                row.get::<_, Option<i64>>(3)?.unwrap_or(0),
            ))
        })
        .map_err(|e| e.to_string())?;

    let mut msg_stmt = conn
        .prepare("SELECT id, data, time_created FROM message WHERE session_id = ?1 ORDER BY time_created ASC, id ASC")
        .map_err(|e| e.to_string())?;
    let mut part_stmt = if has_part {
        Some(
            conn.prepare("SELECT data FROM part WHERE message_id = ?1 ORDER BY id ASC")
                .map_err(|e| e.to_string())?,
        )
    } else {
        None
    };

    let now_sec = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0);
    let mut cache = if exact.is_none() {
        SessionMetaCache::open(&opts.home)
    } else {
        None
    };
    let mut pending_writes: Vec<CacheWrite> = Vec::new();
    let db_prefix = db_path.to_string_lossy();

    for (id, title_opt, cwd, updated_raw) in rows.flatten() {
        if exact.is_none() && sessions.len() >= opts.limit {
            break;
        }
        if !opts.include_missing_cwd && !cwd_exists(&cwd) {
            continue;
        }
        let updated = if updated_raw > 1_000_000_000_000 {
            updated_raw as f64 / 1000.0
        } else {
            updated_raw as f64
        };
        let cacheable = exact.is_none() && (now_sec - updated) >= 10.0;
        let cache_key = if cacheable {
            format!("{db_prefix}#v1#{id}")
        } else {
            String::new()
        };
        let stamp_b = if cacheable {
            fnv1a_bytes(&[
                title_opt.as_deref().unwrap_or("").as_bytes(),
                cwd.as_bytes(),
            ])
        } else {
            0
        };
        if cacheable {
            if let Some(cached) = cache
                .as_ref()
                .and_then(|c| c.get("opencode", &cache_key, updated_raw, stamp_b, true))
            {
                if let Some(info) = cached.and_then(|info| finalize_session(info, opts, None)) {
                    sessions.push(info);
                }
                continue;
            }
        }
        let mut first_user = String::new();
        let mut last_user = String::new();
        let mut last_agent = String::new();
        let mut last_user_pos: isize = -1;
        let mut last_agent_pos: isize = -1;
        let mut last_role: Option<&str> = None;
        let mut last_finish: Option<String> = None;
        let mut last_had_error = false;
        let mut event_time: Option<f64> = None;
        let mut size_bytes: u64 = 0;
        let mut loop_count: u64 = 0;

        let Ok(mrows) = msg_stmt.query_map([&id], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, Option<String>>(1)?.unwrap_or_default(),
                r.get::<_, Option<i64>>(2)?,
            ))
        }) else {
            continue;
        };

        for (idx, (mid, raw_data, tc)) in mrows.flatten().enumerate() {
            size_bytes += raw_data.len() as u64;
            if let Some(t) = tc {
                let ts = if t > 1_000_000_000_000 {
                    t as f64 / 1000.0
                } else {
                    t as f64
                };
                if ts > 0.0 {
                    event_time = Some(event_time.map_or(ts, |c| c.max(ts)));
                }
            }
            let Ok(msg) = serde_json::from_str::<Value>(&raw_data) else {
                continue;
            };
            let role = msg.get("role").and_then(Value::as_str).unwrap_or("");
            let mut texts = Vec::new();
            if let Some(ref mut ps) = part_stmt {
                if let Ok(prows) = ps.query_map([&mid], |r| r.get::<_, Option<String>>(0)) {
                    for pdata in prows.flatten().flatten() {
                        size_bytes += pdata.len() as u64;
                        if !pdata.contains("\"text\"") {
                            continue;
                        }
                        if let Ok(part) = serde_json::from_str::<Value>(&pdata) {
                            if part.get("type").and_then(Value::as_str) == Some("text") {
                                if let Some(t) = part.get("text").and_then(Value::as_str) {
                                    let trimmed = t.trim();
                                    if !trimmed.is_empty() {
                                        texts.push(trimmed.to_string());
                                    }
                                }
                            }
                        }
                    }
                }
            }
            let text = texts.join("\n\n");
            let pos = idx as isize;
            if role == "user" {
                if !text.is_empty() {
                    if first_user.is_empty() {
                        first_user = text.clone();
                    }
                    last_user = text;
                    last_user_pos = pos;
                    last_role = Some("user");
                    last_had_error = false;
                }
            } else if role == "assistant" {
                loop_count += 1;
                let err_txt = error_text_from_value(&msg);
                let finish = msg
                    .get("finish")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                if !text.is_empty() {
                    last_agent = text;
                    last_agent_pos = pos;
                } else if let Some(ref et) = err_txt {
                    last_agent = et.clone();
                    last_agent_pos = pos;
                }
                last_role = Some("assistant");
                last_finish = finish;
                last_had_error = err_txt.is_some();
            }
        }

        if first_user.is_empty() {
            if cacheable && cache.is_some() {
                pending_writes.push(CacheWrite {
                    key: cache_key,
                    stamp_a: updated_raw,
                    stamp_b,
                    is_empty: true,
                    payload: None,
                });
            }
            continue;
        }
        let native_title = title_opt
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let status_tag = if last_had_error
            || matches!(
                last_finish.as_deref(),
                Some("error" | "aborted" | "cancelled")
            ) {
            STATUS_ABORTED
        } else if last_role == Some("user") {
            STATUS_PENDING
        } else if last_role == Some("assistant")
            && matches!(last_finish.as_deref(), Some("stop" | "end_turn"))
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
        let (mtime, time_source) = effective_session_time(updated, event_time);
        let short_id: String = id.chars().take(12).collect();
        let fallback_title: String = native_title
            .as_deref()
            .unwrap_or(&first_user)
            .chars()
            .take(60)
            .collect();

        let info = SessionInfo {
            source: "opencode".to_string(),
            id,
            short_id,
            cwd_display: display_cwd(&cwd, &opts.home),
            cwd,
            mtime,
            display_time: format_message_time(mtime),
            time_source: time_source.to_string(),
            event_time,
            file_mtime: updated,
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
            path: db_path.to_string_lossy().to_string(),
            loop_count: Some(loop_count),
        };
        if cacheable && cache.is_some() {
            let payload = serde_json::to_string(&info).ok();
            pending_writes.push(CacheWrite {
                key: cache_key,
                stamp_a: updated_raw,
                stamp_b,
                is_empty: false,
                payload,
            });
        }
        sessions.push(info);
    }
    if let Some(cache) = cache.as_mut() {
        cache.put_batch("opencode", true, &pending_writes);
    }
    Ok(sessions)
}

impl RuntimeParser for OpenCodeParser {
    fn id(&self) -> &'static str {
        "opencode"
    }

    fn scan_sessions(&self, opts: &ScanOptions) -> Result<Vec<SessionInfo>, String> {
        let dbs = sesskit_stats::opencode::db_paths(&opts.home);
        let mut by_id: HashMap<String, SessionInfo> = HashMap::new();
        for db in dbs {
            let Ok(conn) = connect_ro(&db) else {
                continue;
            };
            if let Ok(v2) = scan_v2_db(&db, &conn, opts, None) {
                for s in v2 {
                    by_id.entry(s.id.clone()).or_insert(s);
                }
            }
            if let Ok(v1) = scan_v1_db(&db, &conn, opts, None) {
                for s in v1 {
                    by_id.entry(s.id.clone()).or_insert(s);
                }
            }
        }
        let mut sessions: Vec<SessionInfo> = by_id.into_values().collect();
        sessions.sort_by(|a, b| b.mtime.total_cmp(&a.mtime));
        sessions.truncate(opts.limit);
        Ok(sessions)
    }

    fn find_exact(&self, id: &str, opts: &ScanOptions) -> Option<SessionInfo> {
        for db in sesskit_stats::opencode::db_paths(&opts.home) {
            let Ok(conn) = connect_ro(&db) else {
                continue;
            };
            if let Some(session) = scan_v2_db(&db, &conn, opts, Some(id))
                .ok()
                .and_then(|rows| rows.into_iter().next())
                .or_else(|| {
                    scan_v1_db(&db, &conn, opts, Some(id))
                        .ok()
                        .and_then(|rows| rows.into_iter().next())
                })
            {
                return Some(session);
            }
        }
        None
    }

    fn load_history(
        &self,
        id: &str,
        history_path: &str,
        include_errors: bool,
    ) -> Result<Vec<ConversationMessage>, ApiError> {
        let mut messages = Vec::new();
        history::visit_history(
            Path::new(history_path),
            id,
            history::Detail::Conversation,
            |event| {
                if let Some(message) = event.into_conversation(include_errors) {
                    messages.push(message);
                }
            },
        )?;
        Ok(messages)
    }
}
