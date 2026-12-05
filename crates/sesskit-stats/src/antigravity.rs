//! Antigravity (`agy` / Antigravity IDE) session transcripts and summaries.
//!
//! Real-row token semantics verified against live `~/.gemini/antigravity-cli/`
//! (`v1.5.8`) `transcript_full.jsonl` logs:
//! - Consecutive `PLANNER_RESPONSE` rows show `input_tokens` equals only the
//!   newly uncached input delta while `cache_read_tokens` tracks the prefix
//!   carried from prior turns (e.g. step 2 `in=22438, cache=0, out=612` ->
//!   step 4 `in=2946, cache=22439` -> step 9 `in=6018, cache=25386`, where
//!   each step's `cache_read_tokens` equals previous `in + cache_read + 1`).
//!   Therefore `input_tokens` is UNCACHED input, so `Normalized::inclusive`
//!   sums `input_tokens + cache_read_tokens` into `input_total`.
//! - `CHECKPOINT` compaction rows (e.g. step 101 `# Resuming from a compaction`
//!   carrying `in=5027, cache=253022, out=7975` between step 99
//!   `PLANNER_RESPONSE` `in=3608, cache=249413` and step 102 `in=32288, cache=0`)
//!   are independent LLM summarization calls, not cumulative turn rollups.

use std::path::Path;

use serde_json::Value;

use crate::jsonl;
use crate::session::{cwd_exclusion, Builder, Runtime, SessionStats, Window};
use crate::usage::{Counter, Normalized, Observation, Scope};

pub use sesskit_core::parsers::antigravity::{
    conv_id_and_root, cwd_from_workspace_uris, discover, read_summary_meta, SummaryMeta, ROOT_NAMES,
};

struct ParsedRow {
    step_index: Option<i64>,
    line_idx: usize,
    kind: String,
    source: Option<String>,
    ts: Option<f64>,
    user_prompt: bool,
    model_selection: Option<String>,
    input_tokens: Option<i64>,
    cache_read_tokens: Option<i64>,
    output_tokens: Option<i64>,
}

fn unwrap_user_request(content: &str) -> &str {
    if let Some(start) = content.find("<USER_REQUEST>") {
        let after = &content[start + "<USER_REQUEST>".len()..];
        if let Some(end) = after.find("</USER_REQUEST>") {
            return after[..end].trim();
        }
    }
    let mut end = content.len();
    for marker in ["<ADDITIONAL_METADATA>", "<USER_SETTINGS_CHANGE>"] {
        if let Some(pos) = content.find(marker) {
            end = end.min(pos);
        }
    }
    content[..end].trim()
}

pub fn model_name_from_user_input(content: &str) -> Option<String> {
    let open = "<USER_SETTINGS_CHANGE>";
    let pos = content.rfind(open)?;
    let after_open = &content[pos + open.len()..];
    let block = match after_open.find("</USER_SETTINGS_CHANGE>") {
        Some(close) => &after_open[..close],
        None => after_open,
    };
    let setting_pos = block.find("`Model Selection`")?;
    let after_setting = &block[setting_pos + "`Model Selection`".len()..];
    let from_pos = after_setting.find("from")?;
    let after_from = &after_setting[from_pos + "from".len()..];
    let to_pos = after_from.find(" to ")?;
    let raw = after_from[to_pos + " to ".len()..].trim_start();
    let mut cut = raw.len();
    for (idx, ch) in raw.char_indices() {
        if ch == '\n' || ch == '\r' || ch == '<' {
            cut = idx;
            break;
        }
        if ch == '.' {
            let next = raw[idx + 1..].chars().next();
            if next.is_none() || next.is_some_and(|c| c.is_whitespace() || c == '<') {
                cut = idx;
                break;
            }
        }
    }
    let model = raw[..cut].trim().trim_end_matches('.').trim();
    if model.is_empty() {
        None
    } else {
        Some(model.to_string())
    }
}

fn int_of(v: Option<&Value>) -> Option<i64> {
    match v {
        Some(Value::Number(n)) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
        _ => None,
    }
}

fn is_tool_row(kind: &str, source: Option<&str>) -> bool {
    matches!(
        kind,
        "RUN_COMMAND"
            | "VIEW_FILE"
            | "LIST_DIRECTORY"
            | "CODE_ACTION"
            | "SEARCH_WEB"
            | "GREP_SEARCH"
            | "GENERIC"
    ) || (source == Some("MODEL")
        && !matches!(kind, "PLANNER_RESPONSE" | "CHECKPOINT" | "SYSTEM_MESSAGE"))
}

pub fn read(path: &Path, window: &Window) -> Option<SessionStats> {
    read_builder(path, window, true).map(|builder| builder.finish(window))
}

pub fn read_observations(path: &Path) -> Option<Vec<Observation>> {
    let window = Window {
        start: 0.0,
        end: f64::MAX,
        full: true,
    };
    read_builder(path, &window, false).map(|builder| builder.observations)
}

fn read_builder(path: &Path, window: &Window, count_loops: bool) -> Option<Builder> {
    let (cid, root) = conv_id_and_root(path)?;
    let bytes = std::fs::read(path).ok()?;
    let mut b = Builder::new(Runtime::Antigravity, cid.clone());
    b.examined = bytes.len() as u64;

    let meta = root
        .as_deref()
        .map(|r| read_summary_meta(r, &cid))
        .unwrap_or_default();
    b.cwd = meta.cwd;

    let mut rows: Vec<ParsedRow> = Vec::new();
    for (line_idx, line) in jsonl::lines(&bytes, 0).enumerate() {
        let Some(entry) = jsonl::parse(line) else {
            continue;
        };
        let Some(obj) = entry.as_object() else {
            continue;
        };
        if !obj.contains_key("step_index") && !obj.contains_key("type") {
            continue;
        }
        let kind = obj
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let source = obj
            .get("source")
            .and_then(Value::as_str)
            .map(str::to_string);
        let step_index = obj.get("step_index").and_then(Value::as_i64);
        let ts = jsonl::parse_ts(obj.get("created_at"));
        let (user_prompt, model_selection) = if kind == "USER_INPUT" {
            let content = obj.get("content").and_then(Value::as_str).unwrap_or("");
            let unwrapped = unwrap_user_request(content);
            let prompt = !unwrapped.is_empty() && unwrapped != "None";
            let model = model_name_from_user_input(content);
            (prompt, model)
        } else {
            (false, None)
        };
        rows.push(ParsedRow {
            step_index,
            line_idx,
            kind,
            source,
            ts,
            user_prompt,
            model_selection,
            input_tokens: int_of(obj.get("input_tokens")),
            cache_read_tokens: int_of(obj.get("cache_read_tokens")),
            output_tokens: int_of(obj.get("output_tokens")),
        });
    }

    rows.sort_by(|a, c| {
        a.step_index
            .unwrap_or(i64::MAX)
            .cmp(&c.step_index.unwrap_or(i64::MAX))
            .then(a.line_idx.cmp(&c.line_idx))
    });

    let mut has_prompt = false;
    let mut current_model: Option<String> = None;
    for row in rows {
        if row.kind == "USER_INPUT" {
            if let Some(m) = row.model_selection {
                current_model = Some(m);
            }
            if row.user_prompt {
                has_prompt = true;
            }
            if let Some(t) = row.ts {
                b.activity.push(t);
            }
        } else if row.kind == "PLANNER_RESPONSE" || is_tool_row(&row.kind, row.source.as_deref()) {
            if let Some(t) = row.ts {
                b.activity.push(t);
            }
        }

        if (row.kind == "PLANNER_RESPONSE" || row.kind == "CHECKPOINT")
            && (row.input_tokens.is_some()
                || row.cache_read_tokens.is_some()
                || row.output_tokens.is_some())
        {
            let id = row
                .step_index
                .map(|s| format!("step:{s}"))
                .unwrap_or_else(|| format!("line:{}", row.line_idx));
            b.observations.push(Observation {
                record: String::new(),
                scope: Scope::Message,
                counter: Counter::Absolute,
                response_id: None,
                turn_id: None,
                message_id: Some(id.clone()),
                scope_id: Some(id),
                counter_name: None,
                model: None,
                context_model: current_model.clone(),
                normalized: Normalized::inclusive(
                    row.input_tokens,
                    row.cache_read_tokens,
                    None,
                    row.output_tokens,
                    None,
                    None,
                    None,
                ),
                ts: row.ts,
            });
        }
    }

    b.excluded = if meta.is_subagent {
        Some("subagent")
    } else if let Some(reason) = cwd_exclusion(b.cwd.as_deref()) {
        Some(reason)
    } else if !has_prompt {
        Some("empty_history")
    } else {
        None
    };

    if window.full && count_loops {
        b.loop_count = crate::loops::antigravity_from_bytes(&bytes).ok().flatten();
    }

    Some(b)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::collect;
    use rusqlite::Connection;
    use std::collections::HashMap;
    use std::path::PathBuf;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> Self {
            let p = std::env::temp_dir().join(format!(
                "sesskit-antigravity-test-{name}-{}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&p);
            std::fs::create_dir_all(&p).unwrap();
            Self(p)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn write_summaries_db(root: &Path, rows: &[(&str, &str, &str, i64)], parents: &[(&str, &str)]) {
        let conn = Connection::open(root.join("conversation_summaries.db")).unwrap();
        conn.execute_batch(
            "CREATE TABLE conversation_summaries (
                conversation_id TEXT PRIMARY KEY,
                workspace_uris TEXT NOT NULL DEFAULT '',
                parent_conversation_id TEXT NOT NULL DEFAULT '',
                nesting_depth INTEGER NOT NULL DEFAULT 0
            );
            CREATE TABLE conversation_parents (
                conversation_id TEXT PRIMARY KEY,
                parent_id TEXT NOT NULL
            );",
        )
        .unwrap();
        for (cid, uris, parent, depth) in rows {
            conn.execute(
                "INSERT INTO conversation_summaries VALUES (?1, ?2, ?3, ?4)",
                rusqlite::params![cid, uris, parent, depth],
            )
            .unwrap();
        }
        for (cid, pid) in parents {
            conn.execute(
                "INSERT INTO conversation_parents VALUES (?1, ?2)",
                rusqlite::params![cid, pid],
            )
            .unwrap();
        }
    }

    fn write_transcript(root: &Path, cid: &str, name: &str, lines: &[&str]) -> PathBuf {
        let dir = root
            .join("brain")
            .join(cid)
            .join(".system_generated")
            .join("logs");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(name);
        std::fs::write(&path, format!("{}\n", lines.join("\n"))).unwrap();
        path
    }

    #[test]
    fn tokens_sum_uncached_plus_cache_read_and_track_context_model() {
        let tmp = TempDir::new("tokens");
        let work = tmp.0.join("proj");
        std::fs::create_dir_all(&work).unwrap();
        let root = tmp.0.join(".gemini/antigravity-cli");
        std::fs::create_dir_all(&root).unwrap();
        let uri = serde_json::to_string(&vec![format!("file://{}", work.display())]).unwrap();
        write_summaries_db(&root, &[("conv-1", &uri, "", 0)], &[]);

        let l0 = r#"{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","created_at":"2026-11-10T10:00:00Z","content":"<USER_REQUEST>hello</USER_REQUEST><USER_SETTINGS_CHANGE>The user changed setting `Model Selection` from None to Gemini 4 Carbon (High). No need to comment.</USER_SETTINGS_CHANGE>"}"#;
        let l1 = r#"{"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-11-10T10:00:05Z","input_tokens":22438,"cache_read_tokens":0,"output_tokens":612,"content":"hi"}"#;
        let l2 = r#"{"step_index":2,"source":"MODEL","type":"GENERIC","status":"DONE","created_at":"2026-11-10T10:00:10Z","content":"ok"}"#;
        let l3 = r#"{"step_index":3,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-11-10T10:00:15Z","input_tokens":2946,"cache_read_tokens":22439,"output_tokens":345,"content":"done"}"#;
        let l4 = r#"{"step_index":4,"source":"SYSTEM","type":"CHECKPOINT","status":"DONE","created_at":"2026-11-10T10:00:20Z","input_tokens":100,"cache_read_tokens":200,"output_tokens":50,"content":"compact"}"#;
        let l5 = r#"{"step_index":5,"source":"SYSTEM","type":"SYSTEM_MESSAGE","status":"DONE","created_at":"2026-11-10T10:00:25Z","content":"ignored"}"#;
        let tpath = write_transcript(
            &root,
            "conv-1",
            "transcript_full.jsonl",
            &[l0, l1, l2, l3, l4, l5],
        );

        let window = Window {
            start: 1_700_000_000.0,
            end: 2_000_000_000.0,
            full: false,
        };
        let s = read(&tpath, &window).unwrap();
        assert_eq!(s.runtime, Runtime::Antigravity);
        assert_eq!(s.runtime.id(), "antigravity");
        assert!(s.excluded.is_none());
        // USER_INPUT (1) + PLANNER_RESPONSE (2) + GENERIC (1) = 4 activity timestamps
        // CHECKPOINT & SYSTEM_MESSAGE do not add to activity.
        assert_eq!(s.activity.len(), 4);
        // Step 1: 22438+0+612 = 23050; Step 3: 2946+22439+345 = 25730; Step 4 (CHECKPOINT): 100+200+50 = 350 -> 49130
        assert_eq!(s.window_tokens, 49_130);
        assert_eq!(s.known_total, Some(49_130));
        assert_eq!(
            s.window_models,
            vec![(Some("Gemini 4 Carbon (High)".to_string()), 49_130)]
        );
    }

    #[test]
    fn subagents_are_excluded_across_all_signals() {
        let tmp = TempDir::new("subagents");
        let work = tmp.0.join("proj");
        std::fs::create_dir_all(&work).unwrap();
        let root = tmp.0.join(".gemini/antigravity");
        std::fs::create_dir_all(&root).unwrap();
        let uri = serde_json::to_string(&vec![format!("file://{}", work.display())]).unwrap();
        write_summaries_db(
            &root,
            &[
                ("top", &uri, "", 0),
                ("sub-parent-col", &uri, "top", 0),
                ("sub-depth", &uri, "", 1),
                ("sub-table", &uri, "", 0),
            ],
            &[("sub-table", "top")],
        );
        let row = r#"{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","created_at":"2026-11-10T10:00:00Z","content":"<USER_REQUEST>hi</USER_REQUEST>"}"#;
        for cid in ["top", "sub-parent-col", "sub-depth", "sub-table"] {
            write_transcript(&root, cid, "transcript_full.jsonl", &[row]);
        }
        let window = Window {
            start: 0.0,
            end: 2_000_000_000.0,
            full: true,
        };
        let collected = collect(&tmp.0, &window);
        let by_id: HashMap<&str, &SessionStats> =
            collected.iter().map(|s| (s.id.as_str(), s)).collect();
        assert_eq!(by_id["top"].excluded, None);
        assert_eq!(by_id["sub-parent-col"].excluded, Some("subagent"));
        assert_eq!(by_id["sub-depth"].excluded, Some("subagent"));
        assert_eq!(by_id["sub-table"].excluded, Some("subagent"));
    }

    #[test]
    fn full_transcript_wins_over_slim_sibling() {
        let tmp = TempDir::new("full_pref");
        let root = tmp.0.join(".config/antigravity");
        std::fs::create_dir_all(&root).unwrap();
        let line = r#"{"step_index":0,"type":"USER_INPUT","created_at":"2026-11-10T10:00:00Z","content":"hi"}"#;
        write_transcript(&root, "cid-1", "transcript.jsonl", &[line]);
        let full = write_transcript(&root, "cid-1", "transcript_full.jsonl", &[line]);
        let found = discover(&tmp.0, 0.0);
        assert_eq!(found, vec![full]);
    }

    #[test]
    fn model_selection_handles_version_dots_and_trailing_period() {
        assert_eq!(
            model_name_from_user_input(
                "prefix <USER_SETTINGS_CHANGE>The user changed setting `Model Selection` from None to Gemini 2.5 Pro. No need to comment.</USER_SETTINGS_CHANGE>"
            ).as_deref(),
            Some("Gemini 2.5 Pro")
        );
        assert_eq!(
            model_name_from_user_input(
                "<USER_SETTINGS_CHANGE>The user changed setting `Model Selection` from Auto to Claude 4.5 Sonnet</USER_SETTINGS_CHANGE>"
            ).as_deref(),
            Some("Claude 4.5 Sonnet")
        );
    }
}
