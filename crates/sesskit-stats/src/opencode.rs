//! OpenCode: SQLite `opencode.db` (v1 `session`/`message`, v2 `session_v2`/`session_message`).

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use rayon::prelude::*;
use rusqlite::{Connection, OpenFlags};
use serde_json::Value;

use crate::jsonl::{self, Raw};
use crate::session::{cwd_exclusion, Builder, Runtime, SessionStats, Window};
use crate::usage::{int_of, Counter, Normalized, Observation, Scope};

/// `<data>/opencode/opencode.db` with `<data>` = `XDG_DATA_HOME` or
/// `~/.local/share` on every OS, plus channel databases `opencode-<channel>.db`
/// beside it. `OPENCODE_DB` names the file (relative to the data dir) or an
/// absolute path; `:memory:` means no file. The legacy `OPENCODE_DATA_DIR`
/// (comma separated directories) honored by the Python parser is kept.
pub fn db_paths(home: &Path) -> Vec<PathBuf> {
    let base = std::env::var("XDG_DATA_HOME")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".local").join("share"));
    let mut dirs = vec![base.join("opencode")];
    if let Ok(v) = std::env::var("OPENCODE_DATA_DIR") {
        dirs.extend(
            v.split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(PathBuf::from),
        );
    }
    let mut out: Vec<PathBuf> = Vec::new();
    match std::env::var("OPENCODE_DB")
        .ok()
        .filter(|v| !v.trim().is_empty())
    {
        Some(v) if v == ":memory:" => {}
        Some(v) => {
            let p = PathBuf::from(&v);
            out.push(if p.is_absolute() { p } else { dirs[0].join(p) });
        }
        None => {
            for dir in &dirs {
                let Ok(entries) = std::fs::read_dir(dir) else {
                    continue;
                };
                for e in entries.flatten() {
                    let name = e.file_name();
                    let name = name.to_string_lossy();
                    if name == "opencode.db"
                        || (name.starts_with("opencode-") && name.ends_with(".db"))
                    {
                        out.push(e.path());
                    }
                }
            }
        }
    }
    out.retain(|p| p.is_file());
    out.sort();
    out.dedup();
    out
}

/// `collect_opencode_observations` for one message row, reading only the
/// top-level fields it needs (`tokens`, `cost`, `modelID`, `model.id`, ids).
fn observe(data: &str, row_id: &str, ts: Option<f64>, out: &mut Vec<Observation>) {
    let data = data.as_bytes();
    let [tokens, cost, model_id, model, id, message_id, message_id2] = jsonl::top_level(
        data,
        [
            b"tokens",
            b"cost",
            b"modelID",
            b"model",
            b"id",
            b"message_id",
            b"messageId",
        ],
    );
    if !data.starts_with(b"{") && !data.trim_ascii_start().starts_with(b"{") {
        return; // not a JSON object row
    }
    let tokens: Option<Value> = match tokens {
        Some(Raw::Obj(t)) => serde_json::from_slice(t).ok(),
        _ => None,
    };
    let cache = tokens
        .as_ref()
        .and_then(|t| t.get("cache"))
        .filter(|c| c.is_object());
    let input = tokens.as_ref().and_then(|t| int_of(t.get("input")));
    let output = tokens.as_ref().and_then(|t| int_of(t.get("output")));
    let reasoning = tokens.as_ref().and_then(|t| int_of(t.get("reasoning")));
    let cache_read = cache.and_then(|c| int_of(c.get("read")));
    let cache_write = cache.and_then(|c| int_of(c.get("write")));
    // Python: bools are not costs; non-negative numbers are.
    let cost = match cost {
        Some(Raw::Lit(l)) if l != b"true" && l != b"false" && l != b"null" => {
            std::str::from_utf8(l)
                .ok()
                .and_then(|v| v.parse::<f64>().ok())
                .filter(|v| *v >= 0.0)
        }
        _ => None,
    };
    let mut model_name = model_id.and_then(Raw::str).map(str::to_string);
    if let Some(Raw::Obj(m)) = model {
        if let Some(nested) = jsonl::top_level(m, [b"id"])[0].and_then(Raw::str) {
            if !nested.trim().is_empty() {
                model_name = Some(nested.trim().to_string());
            }
        }
    }
    let model_name = model_name
        .map(|m| m.trim().to_string())
        .filter(|m| !m.is_empty());
    if [input, output, cache_read, cache_write, reasoning]
        .iter()
        .all(Option::is_none)
        && cost.is_none()
        && model_name.is_none()
    {
        return;
    }
    // data.setdefault("id", row_id); then id or message_id or messageId (truthy).
    let pick = |raw: Option<Raw>| -> Option<Option<String>> {
        match raw {
            None => None,
            Some(Raw::Str(b"")) => None,
            Some(Raw::Str(v)) => Some(std::str::from_utf8(v).ok().map(str::to_string)),
            Some(Raw::Lit(b"null" | b"false" | b"0")) => None,
            Some(_) => Some(None), // truthy non-string: unknown record
        }
    };
    let mid: Option<String> = match id {
        None => Some(row_id.to_owned()),
        some => pick(some)
            .or_else(|| pick(message_id))
            .or_else(|| pick(message_id2))
            .flatten(),
    };
    let in_parts: Vec<i64> = [input, cache_read, cache_write]
        .iter()
        .flatten()
        .copied()
        .collect();
    let out_parts: Vec<i64> = [output, reasoning].iter().flatten().copied().collect();
    let input_total = (!in_parts.is_empty()).then(|| in_parts.iter().sum());
    let output_total = (!out_parts.is_empty()).then(|| out_parts.iter().sum());
    let total = match (input_total, output_total) {
        (Some(i), Some(o)) => Some(i + o),
        _ => None,
    };
    out.push(Observation {
        record: format!("message:{row_id}"),
        scope: Scope::Message,
        counter: Counter::Absolute,
        response_id: None,
        turn_id: None,
        message_id: mid.clone(),
        scope_id: mid,
        counter_name: None,
        model: model_name,
        context_model: None,
        normalized: Normalized {
            input_total,
            input_uncached: input,
            cache_read,
            cache_write,
            output_total,
            reasoning,
            total,
            reported_total: None,
            cost,
        },
        ts,
    });
}

fn table_set(conn: &Connection) -> rusqlite::Result<Vec<String>> {
    let mut stmt = conn.prepare("SELECT name FROM sqlite_master WHERE type='table'")?;
    let names = stmt
        .query_map([], |r| r.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(names)
}

/// Read only one session's usage, without scanning other histories.
pub fn read_observations(db: &Path, id: &str) -> Result<Vec<Observation>, rusqlite::Error> {
    let conn = Connection::open_with_flags(
        db,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.busy_timeout(std::time::Duration::from_millis(500))?;
    let tables = table_set(&conn)?;
    let tx = conn.unchecked_transaction()?;
    let mut observations = Vec::new();
    for (table, order) in [
        ("message", "time_created,id"),
        ("session_message", "seq,id"),
    ] {
        if !tables.iter().any(|t| t == table) {
            continue;
        }
        let mut stmt = tx.prepare(&format!(
            "SELECT id,time_created,data FROM {table} WHERE session_id=?1 ORDER BY {order}"
        ))?;
        let mut rows = stmt.query([id])?;
        let mut seen = false;
        while let Some(row) = rows.next()? {
            seen = true;
            let Some(data) = text_column(row, 2)? else {
                continue;
            };
            let Some(mid) = text_column(row, 0)? else {
                continue;
            };
            let ts = row.get::<_, Option<i64>>(1)?.map(|ms| ms as f64 / 1000.0);
            observe(data, mid, ts, &mut observations);
        }
        if seen {
            return Ok(observations);
        }
    }
    Ok(observations)
}

/// All listed (top-level, unarchived) sessions updated inside the window.
pub fn read(db: &Path, window: &Window) -> Vec<SessionStats> {
    let Ok(conn) = Connection::open_with_flags(
        db,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    ) else {
        return Vec::new();
    };
    let _ = conn.busy_timeout(std::time::Duration::from_millis(500));
    let Ok(tables) = table_set(&conn) else {
        return Vec::new();
    };
    let has = |t: &str| tables.iter().any(|n| n == t);
    let start_ms = (window.start * 1000.0) as i64;
    let tx = conn.unchecked_transaction().ok();

    // (session id, directory, is_v2)
    let mut sessions: Vec<(String, Option<String>, bool)> = Vec::new();
    if has("session") {
        if let Ok(mut stmt) = conn.prepare(
            "SELECT id, directory FROM session WHERE parent_id IS NULL AND time_archived IS NULL AND time_updated >= ?1",
        ) {
            let mapped = stmt.query_map([start_ms], |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?)));
            if let Ok(rows) = mapped {
                sessions.extend(rows.flatten().map(|(id, dir)| (id, dir, false)));
            }
        }
    }
    if has("session_v2") {
        let sql = if has("session") {
            "SELECT id, directory FROM session_v2 s WHERE parent_id IS NULL AND time_archived IS NULL AND time_updated >= ?1 \
             AND NOT EXISTS (SELECT 1 FROM session old WHERE old.id = s.id)"
        } else {
            "SELECT id, directory FROM session_v2 WHERE parent_id IS NULL AND time_archived IS NULL AND time_updated >= ?1"
        };
        if let Ok(mut stmt) = conn.prepare(sql) {
            let mapped = stmt.query_map([start_ms], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?))
            });
            if let Ok(rows) = mapped {
                sessions.extend(rows.flatten().map(|(id, dir)| (id, dir, true)));
            }
        }
    }

    drop(tx);
    let since = if window.full { i64::MIN } else { start_ms };
    let threads = rayon::current_num_threads().max(1);
    let chunk = sessions.len().div_ceil(threads * 2).max(1);
    let db = db.to_path_buf();
    sessions
        .par_chunks(chunk)
        .flat_map_iter(|part| read_chunk(&db, part, since, window))
        .collect()
}

fn text_column<'row>(
    row: &'row rusqlite::Row<'_>,
    column: usize,
) -> rusqlite::Result<Option<&'row str>> {
    match row.get_ref(column)? {
        rusqlite::types::ValueRef::Null => Ok(None),
        value => value.as_str().map(Some).map_err(Into::into),
    }
}

struct PendingSession {
    builder: Builder,
    v2: Vec<(Option<i64>, String, Observation)>,
    sequenced: bool,
}

impl PendingSession {
    fn finish(mut self, window: &Window) -> SessionStats {
        if self.sequenced {
            self.v2
                .sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        }
        self.builder
            .observations
            .extend(self.v2.into_iter().map(|(_, _, observation)| observation));
        self.builder.finish(window)
    }
}

/// Read indexed rows on a private connection and keep only compact observations.
/// V2 usage retains seq/id ordering without holding the original message bodies.
fn read_chunk(
    db: &Path,
    sessions: &[(String, Option<String>, bool)],
    since: i64,
    window: &Window,
) -> Vec<SessionStats> {
    let mut accumulators: Vec<_> = sessions
        .iter()
        .map(|(id, dir, v2)| {
            let mut builder = Builder::new(Runtime::Opencode, id.clone());
            builder.cwd = dir.clone().filter(|d| !d.is_empty());
            builder.excluded = cwd_exclusion(builder.cwd.as_deref());
            builder.loop_count = (window.full && *v2).then_some(0);
            PendingSession {
                builder,
                v2: Vec::new(),
                sequenced: false,
            }
        })
        .collect();
    let indices: HashMap<_, _> = sessions
        .iter()
        .enumerate()
        .map(|(index, (id, _, _))| (id.as_str(), index))
        .collect();
    if let Ok(conn) = Connection::open_with_flags(
        db,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    ) {
        let _ = conn.busy_timeout(std::time::Duration::from_millis(500));
        let _ = conn.execute_batch("PRAGMA mmap_size = 4294967296;");
        for v2 in [false, true] {
            let ids: Vec<_> = sessions
                .iter()
                .filter(|s| s.2 == v2)
                .map(|s| s.0.as_str())
                .collect();
            if ids.is_empty() {
                continue;
            }
            let marks = vec!["?"; ids.len()].join(",");
            let columns = if v2 {
                "session_id,id,time_created,data,seq,type"
            } else {
                "session_id,id,time_created,data,NULL,NULL"
            };
            let table = if v2 { "session_message" } else { "message" };
            let sql = format!("SELECT {columns} FROM {table} WHERE session_id IN ({marks}) AND time_created >= ? ORDER BY session_id,time_created,id");
            let Ok(mut stmt) = conn.prepare(&sql) else {
                continue;
            };
            let params = ids
                .iter()
                .map(|s| s as &dyn rusqlite::ToSql)
                .chain(std::iter::once(&since as &dyn rusqlite::ToSql));
            let Ok(mut rows) = stmt.query(rusqlite::params_from_iter(params)) else {
                continue;
            };
            let mut one = Vec::with_capacity(1);
            while let Ok(Some(row)) = rows.next() {
                let (Ok(Some(sid)), Ok(Some(mid)), Ok(time), Ok(Some(data))) = (
                    text_column(row, 0),
                    text_column(row, 1),
                    row.get::<_, Option<i64>>(2),
                    text_column(row, 3),
                ) else {
                    continue;
                };
                let Some(session) = indices.get(sid).and_then(|&i| accumulators.get_mut(i)) else {
                    continue;
                };
                let Ok(seq) = row.get::<_, Option<i64>>(4) else {
                    continue;
                };
                session.sequenced |= seq.is_some();
                let ts = time.map(|ms| ms as f64 / 1000.0);
                if let Some(ts) = ts {
                    session.builder.activity.push(ts);
                }
                if let Some(loops) = session.builder.loop_count.as_mut() {
                    if matches!(text_column(row, 5), Ok(Some("assistant")))
                        && crate::opencode_list::is_valid_assistant_raw(data)
                    {
                        *loops += 1;
                    }
                }
                session.builder.examined += data.len() as u64;
                if v2 {
                    observe(data, mid, ts, &mut one);
                    if let Some(observation) = one.pop() {
                        session.v2.push((seq, mid.to_owned(), observation));
                    }
                } else {
                    observe(data, mid, ts, &mut session.builder.observations);
                }
            }
        }
    }
    accumulators.into_iter().map(|s| s.finish(window)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn indexed_stats_keep_timing_usage_and_loop_facts() {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "sesskit-opencode-stats-{}-{unique}",
            std::process::id()
        ));
        std::fs::create_dir(&dir).unwrap();
        let db = dir.join("opencode.db");
        {
            let conn = Connection::open(&db).unwrap();
            conn.execute_batch("CREATE TABLE session_v2(id TEXT PRIMARY KEY,directory TEXT,parent_id TEXT,time_archived INTEGER,time_updated INTEGER);
                CREATE TABLE session_message(id TEXT PRIMARY KEY,session_id TEXT,type TEXT,time_created INTEGER,seq INTEGER,data TEXT);
                CREATE INDEX sm_time ON session_message(session_id,time_created,id);").unwrap();
            conn.execute(
                "INSERT INTO session_v2 VALUES ('s',?1,NULL,NULL,3000)",
                [dir.to_str().unwrap()],
            )
            .unwrap();
            let rows = [
                (
                    "assistant",
                    3000,
                    1,
                    json!({"finish":"stop","tokens":{"input":30,"output":6},"model":{"id":"model-a"},"content":[{"type":"tool","state":{"output":"x".repeat(1024*1024)}}]}),
                ),
                ("user", 2000, 0, json!({"text":"hello"})),
                (
                    "assistant",
                    2500,
                    2,
                    json!({"finish":"stop","tokens":{"input":20,"output":5},"model":{"id":"model-b"}}),
                ),
            ];
            for (role, ts, seq, data) in rows {
                conn.execute(
                    "INSERT INTO session_message VALUES (?1,'s',?2,?3,?4,?5)",
                    rusqlite::params![seq.to_string(), role, ts, seq, data.to_string()],
                )
                .unwrap();
            }
        }
        let window = Window {
            start: 0.0,
            end: 4.0,
            full: true,
        };
        let stats = read(&db, &window).pop().unwrap();
        assert_eq!(stats.activity, [2.0, 2.5, 3.0]);
        assert_eq!(stats.window_tokens, 61);
        assert_eq!(stats.loop_count, Some(2));
        assert!(stats.examined > 1024 * 1024);
        assert_eq!(
            read_observations(&db, "s")
                .unwrap()
                .iter()
                .map(|o| o.ts)
                .collect::<Vec<_>>(),
            [Some(3.0), Some(2.5)]
        );
        std::fs::remove_dir_all(dir).unwrap();
    }
}
