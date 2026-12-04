//! Unified transcript event stream (`sesskit.transcript/v1`) and `share` command.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::Serialize;
use serde_json::Value;
use sesskit_stats::jsonl;

use crate::commands::resolve_ref;
use crate::describe::RUNTIMES;
use crate::envelope::{ok, ApiError, EXIT_USAGE};
use crate::models::{SessionInfo, DEFAULT_LIST_FIELDS};
use crate::parsers::{parse_json_timestamp, parser_by_id, ScanOptions};
use crate::paths::{assert_not_history_path, atomic_write_json};

pub const TRANSCRIPT_SCHEMA_ID: &str = "sesskit.transcript/v1";

pub const EVENT_TYPES: &[&str] = &[
    "user_message",
    "assistant_message",
    "thinking",
    "tool_call",
    "tool_result",
];

#[derive(Debug, Clone, Serialize)]
pub struct TranscriptEvent {
    #[serde(rename = "type")]
    pub event_type: &'static str,
    pub seq: usize,
    pub ts: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub call_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output: Option<Value>,
}

struct Sink {
    events: Vec<TranscriptEvent>,
}

impl Sink {
    fn new() -> Self {
        Self { events: Vec::new() }
    }

    fn push_text(&mut self, event_type: &'static str, ts: Option<f64>, text: String) {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return;
        }
        let seq = self.events.len() + 1;
        self.events.push(TranscriptEvent {
            event_type,
            seq,
            ts,
            text: Some(trimmed.to_string()),
            id: None,
            name: None,
            kind: None,
            input: None,
            call_id: None,
            status: None,
            output: None,
        });
    }

    fn push_tool_call(
        &mut self,
        ts: Option<f64>,
        id: Option<String>,
        name: String,
        input: Option<Value>,
    ) {
        let seq = self.events.len() + 1;
        let kind = classify_tool(&name).to_string();
        self.events.push(TranscriptEvent {
            event_type: "tool_call",
            seq,
            ts,
            text: None,
            id,
            name: Some(name),
            kind: Some(kind),
            input,
            call_id: None,
            status: None,
            output: None,
        });
    }

    fn push_tool_result(
        &mut self,
        ts: Option<f64>,
        call_id: Option<String>,
        status: Option<String>,
        output: Option<Value>,
    ) {
        let seq = self.events.len() + 1;
        self.events.push(TranscriptEvent {
            event_type: "tool_result",
            seq,
            ts,
            text: None,
            id: None,
            name: None,
            kind: None,
            input: None,
            call_id,
            status,
            output,
        });
    }
}

pub fn classify_tool(name: &str) -> &'static str {
    let low = name.to_lowercase();
    if low.contains("bash")
        || low.contains("shell")
        || low.contains("exec")
        || low.contains("command")
        || low.contains("terminal")
    {
        "shell"
    } else if low.contains("read") || low.contains("view") || low.contains("cat") {
        "read"
    } else if low.contains("write")
        || low.contains("edit")
        || low.contains("patch")
        || low.contains("replace")
    {
        "edit"
    } else if low.contains("grep")
        || low.contains("find")
        || low.contains("glob")
        || low.contains("search")
        || low.contains("list")
    {
        "search"
    } else if low.contains("web") || low.contains("fetch") || low.contains("http") {
        "web"
    } else if low.contains("skill") {
        "skill"
    } else {
        "other"
    }
}

pub fn count_events(events: &[TranscriptEvent]) -> BTreeMap<&'static str, usize> {
    let mut counts: BTreeMap<&'static str, usize> = EVENT_TYPES.iter().map(|&k| (k, 0)).collect();
    for ev in events {
        if let Some(slot) = counts.get_mut(ev.event_type) {
            *slot += 1;
        }
    }
    counts
}

fn load_pi_events(path: &str) -> Result<Vec<TranscriptEvent>, ApiError> {
    let bytes = std::fs::read(path)
        .map_err(|e| ApiError::not_found(format!("cannot read Pi history {path}: {e}")))?;
    let mut sink = Sink::new();
    for line in jsonl::lines(&bytes, 0) {
        let Some(entry) = jsonl::parse(line) else {
            continue;
        };
        if entry.get("type").and_then(Value::as_str) != Some("message") {
            continue;
        }
        let Some(msg) = entry.get("message").and_then(Value::as_object) else {
            continue;
        };
        let ts = parse_json_timestamp(entry.get("timestamp"))
            .or_else(|| parse_json_timestamp(msg.get("timestamp")));
        let role = msg.get("role").and_then(Value::as_str).unwrap_or("");
        match role {
            "user" => {
                if let Some(s) = msg.get("content").and_then(Value::as_str) {
                    sink.push_text("user_message", ts, s.to_string());
                } else if let Some(arr) = msg.get("content").and_then(Value::as_array) {
                    for b in arr {
                        if b.get("type").and_then(Value::as_str) == Some("text") {
                            if let Some(t) = b.get("text").and_then(Value::as_str) {
                                sink.push_text("user_message", ts, t.to_string());
                            }
                        }
                    }
                }
            }
            "assistant" => {
                let mut had_any = false;
                if let Some(arr) = msg.get("content").and_then(Value::as_array) {
                    for b in arr {
                        let btype = b.get("type").and_then(Value::as_str).unwrap_or("");
                        match btype {
                            "thinking" => {
                                if let Some(t) = b
                                    .get("thinking")
                                    .or_else(|| b.get("text"))
                                    .and_then(Value::as_str)
                                {
                                    sink.push_text("thinking", ts, t.to_string());
                                    had_any = true;
                                }
                            }
                            "text" => {
                                if let Some(t) = b.get("text").and_then(Value::as_str) {
                                    sink.push_text("assistant_message", ts, t.to_string());
                                    had_any = true;
                                }
                            }
                            "toolCall" | "tool_use" => {
                                let name = b
                                    .get("name")
                                    .and_then(Value::as_str)
                                    .unwrap_or("tool")
                                    .to_string();
                                let id = b.get("id").and_then(Value::as_str).map(str::to_string);
                                let input = b
                                    .get("arguments")
                                    .or_else(|| b.get("input"))
                                    .cloned();
                                sink.push_tool_call(ts, id, name, input);
                                had_any = true;
                            }
                            _ => {}
                        }
                    }
                }
                if !had_any {
                    if let Some(err_txt) = msg
                        .get("errorMessage")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        sink.push_text("assistant_message", ts, err_txt.to_string());
                    }
                }
            }
            "toolResult" => {
                let call_id = msg
                    .get("toolCallId")
                    .or_else(|| msg.get("call_id"))
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let is_err = msg.get("isError").and_then(Value::as_bool) == Some(true);
                let status = Some(if is_err { "error" } else { "ok" }.to_string());
                let output = msg.get("content").cloned();
                sink.push_tool_result(ts, call_id, status, output);
            }
            _ => {}
        }
    }
    Ok(sink.events)
}

fn load_claude_events(path: &str) -> Result<Vec<TranscriptEvent>, ApiError> {
    let bytes = std::fs::read(path)
        .map_err(|e| ApiError::not_found(format!("cannot read Claude history {path}: {e}")))?;
    let mut sink = Sink::new();
    for line in jsonl::lines(&bytes, 0) {
        let Some(entry) = jsonl::parse(line) else {
            continue;
        };
        if entry.get("isMeta").and_then(Value::as_bool) == Some(true)
            || entry.get("isSidechain").and_then(Value::as_bool) == Some(true)
        {
            continue;
        }
        let ts = parse_json_timestamp(entry.get("timestamp"));
        let et = entry.get("type").and_then(Value::as_str).unwrap_or("");
        if et == "user" {
            if let Some(content) = entry.get("message").and_then(|m| m.get("content")) {
                if let Some(s) = content.as_str() {
                    sink.push_text("user_message", ts, s.to_string());
                } else if let Some(arr) = content.as_array() {
                    for b in arr {
                        let bt = b.get("type").and_then(Value::as_str).unwrap_or("");
                        if bt == "text" {
                            if let Some(t) = b.get("text").and_then(Value::as_str) {
                                sink.push_text("user_message", ts, t.to_string());
                            }
                        } else if bt == "tool_result" {
                            let call_id = b
                                .get("tool_use_id")
                                .and_then(Value::as_str)
                                .map(str::to_string);
                            let is_err = b.get("is_error").and_then(Value::as_bool) == Some(true);
                            let status = Some(if is_err { "error" } else { "ok" }.to_string());
                            sink.push_tool_result(ts, call_id, status, b.get("content").cloned());
                        }
                    }
                }
            }
        } else if et == "assistant" {
            if let Some(arr) = entry
                .get("message")
                .and_then(|m| m.get("content"))
                .and_then(Value::as_array)
            {
                for b in arr {
                    let bt = b.get("type").and_then(Value::as_str).unwrap_or("");
                    match bt {
                        "thinking" => {
                            if let Some(t) = b.get("thinking").and_then(Value::as_str) {
                                sink.push_text("thinking", ts, t.to_string());
                            }
                        }
                        "text" => {
                            if let Some(t) = b.get("text").and_then(Value::as_str) {
                                sink.push_text("assistant_message", ts, t.to_string());
                            }
                        }
                        "tool_use" => {
                            let name = b
                                .get("name")
                                .and_then(Value::as_str)
                                .unwrap_or("tool")
                                .to_string();
                            let id = b.get("id").and_then(Value::as_str).map(str::to_string);
                            sink.push_tool_call(ts, id, name, b.get("input").cloned());
                        }
                        _ => {}
                    }
                }
            }
        }
    }
    Ok(sink.events)
}

fn load_codex_events(path: &str) -> Result<Vec<TranscriptEvent>, ApiError> {
    let bytes = std::fs::read(path)
        .map_err(|e| ApiError::not_found(format!("cannot read Codex history {path}: {e}")))?;
    let mut sink = Sink::new();
    for line in jsonl::lines(&bytes, 0) {
        let Some(entry) = jsonl::parse(line) else {
            continue;
        };
        let Some(payload) = entry.get("payload").and_then(Value::as_object) else {
            continue;
        };
        let ts = parse_json_timestamp(entry.get("timestamp"));
        let et = entry.get("type").and_then(Value::as_str).unwrap_or("");
        let pt = payload.get("type").and_then(Value::as_str).unwrap_or("");
        match (et, pt) {
            ("event_msg", "user_message") => {
                if let Some(m) = payload.get("message").and_then(Value::as_str) {
                    sink.push_text("user_message", ts, m.to_string());
                }
            }
            ("event_msg", "agent_message") => {
                if let Some(m) = payload.get("message").and_then(Value::as_str) {
                    sink.push_text("assistant_message", ts, m.to_string());
                }
            }
            ("response_item", "reasoning") => {
                if let Some(summary) = payload.get("summary").and_then(Value::as_array) {
                    for s in summary {
                        if let Some(t) = s.get("text").and_then(Value::as_str) {
                            sink.push_text("thinking", ts, t.to_string());
                        }
                    }
                }
            }
            ("response_item", "function_call" | "custom_tool_call") => {
                let name = payload
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("tool")
                    .to_string();
                let id = payload
                    .get("call_id")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let input = payload
                    .get("arguments")
                    .or_else(|| payload.get("input"))
                    .cloned();
                sink.push_tool_call(ts, id, name, input);
            }
            ("response_item", "function_call_output" | "custom_tool_call_output") => {
                let call_id = payload
                    .get("call_id")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                sink.push_tool_result(ts, call_id, None, payload.get("output").cloned());
            }
            _ => {}
        }
    }
    Ok(sink.events)
}

fn load_antigravity_events(path: &str) -> Result<Vec<TranscriptEvent>, ApiError> {
    let bytes = std::fs::read(path)
        .map_err(|e| ApiError::not_found(format!("cannot read Antigravity history {path}: {e}")))?;
    let mut sink = Sink::new();
    for line in jsonl::lines(&bytes, 0) {
        let Some(entry) = jsonl::parse(line) else {
            continue;
        };
        let ts = parse_json_timestamp(entry.get("timestamp"))
            .or_else(|| parse_json_timestamp(entry.get("created_at")));
        let kind = entry.get("type").and_then(Value::as_str).unwrap_or("");
        match kind {
            "USER_INPUT" => {
                if let Some(raw) = entry.get("content").and_then(Value::as_str) {
                    if !(raw.contains("<SYSTEM_MESSAGE>") && !raw.contains("<USER_REQUEST>")) {
                        let text = if let Some(s) = raw.find("<USER_REQUEST>") {
                            let rest = &raw[s + "<USER_REQUEST>".len()..];
                            rest.find("</USER_REQUEST>").map_or(rest, |e| &rest[..e])
                        } else {
                            raw
                        };
                        sink.push_text("user_message", ts, text.to_string());
                    }
                }
            }
            "PLANNER_RESPONSE" => {
                if let Some(thought) = entry.get("thought").and_then(Value::as_str) {
                    sink.push_text("thinking", ts, thought.to_string());
                }
                if let Some(resp) = entry.get("response").and_then(Value::as_str) {
                    sink.push_text("assistant_message", ts, resp.to_string());
                }
                if let Some(calls) = entry.get("tool_calls").and_then(Value::as_array) {
                    for tc in calls {
                        let name = tc
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or("tool")
                            .to_string();
                        let id = tc.get("id").and_then(Value::as_str).map(str::to_string);
                        let input = tc.get("args").or_else(|| tc.get("arguments")).cloned();
                        sink.push_tool_call(ts, id, name, input);
                    }
                }
            }
            "ERROR_MESSAGE" | "ERROR" => {
                for key in ["error", "message", "content"] {
                    if let Some(s) = entry.get(key).and_then(Value::as_str) {
                        sink.push_text("assistant_message", ts, s.to_string());
                        break;
                    }
                }
            }
            _ => {}
        }
    }
    Ok(sink.events)
}

/// Load unified transcript events (`sesskit.transcript/v1`) for any runtime session.
pub fn load_events(session: &SessionInfo) -> Result<Vec<TranscriptEvent>, ApiError> {
    match session.source.as_str() {
        "pi" => load_pi_events(&session.path),
        "claude" => load_claude_events(&session.path),
        "codex" => load_codex_events(&session.path),
        "antigravity" => load_antigravity_events(&session.path),
        _ => {
            // OpenCode / Cursor / Kimi fallback to plain-text conversation projection.
            let Some(parser) = parser_by_id(&session.source) else {
                return Err(ApiError::not_found(format!(
                    "unregistered runtime: {}",
                    session.source
                )));
            };
            let messages = parser.load_conversation(session, true)?;
            let mut sink = Sink::new();
            for m in messages {
                let et = if m.role == "user" {
                    "user_message"
                } else {
                    "assistant_message"
                };
                sink.push_text(et, m.timestamp, m.text);
            }
            Ok(sink.events)
        }
    }
}

#[derive(Debug, Clone)]
pub struct ShareQuery {
    pub home: PathBuf,
    pub session_ref: String,
    pub limit: usize,
    pub include_missing_cwd: bool,
    pub compact: bool,
    pub out: Option<PathBuf>,
}

fn runtime_display_name(id: &str) -> &'static str {
    RUNTIMES
        .iter()
        .find(|r| r.id == id)
        .map(|r| r.display_name)
        .unwrap_or("Unknown")
}

pub fn run_share(q: &ShareQuery) -> Result<serde_json::Value, ApiError> {
    let opts = ScanOptions {
        limit: q.limit,
        include_missing_cwd: q.include_missing_cwd,
        home: q.home.clone(),
    };
    let session = resolve_ref(&q.session_ref, &opts)?;
    let Some(parser) = parser_by_id(&session.source) else {
        return Err(ApiError::not_found(format!(
            "unregistered runtime: {}",
            session.source
        )));
    };
    // Surface missing/unreadable history as an error, matching Python build_share_payload.
    let _ = parser.load_conversation(&session, false)?;
    let events = load_events(&session)?;
    let counts = count_events(&events);
    let event_count = events.len();

    let mut payload = session.to_cli_payload(None);
    if let Some(obj) = payload.as_object_mut() {
        obj.insert(
            "schema".to_string(),
            serde_json::json!(TRANSCRIPT_SCHEMA_ID),
        );
        obj.insert(
            "runtime_name".to_string(),
            serde_json::json!(runtime_display_name(&session.source)),
        );
        obj.insert(
            "events".to_string(),
            serde_json::to_value(&events).unwrap_or_default(),
        );
        obj.insert("event_count".to_string(), serde_json::json!(event_count));
        obj.insert(
            "counts".to_string(),
            serde_json::to_value(&counts).unwrap_or_default(),
        );
    }

    let Some(ref out_path) = q.out else {
        return Ok(payload);
    };

    assert_not_history_path(out_path, &[Path::new(&session.path)]).map_err(ApiError::usage)?;
    let env = ok(&payload);
    let written = atomic_write_json(out_path, &env, q.compact)
        .map_err(|e| ApiError::new("usage_error", e.to_string(), EXIT_USAGE))?;
    let output_bytes = std::fs::metadata(&written).map(|m| m.len()).unwrap_or(0);

    let list_fields = if q.compact {
        Some(
            DEFAULT_LIST_FIELDS
                .iter()
                .map(|s| (*s).to_string())
                .collect::<Vec<_>>(),
        )
    } else {
        None
    };
    let mut summary = session.to_cli_payload(list_fields.as_deref());
    if let Some(obj) = summary.as_object_mut() {
        obj.insert(
            "schema".to_string(),
            serde_json::json!(TRANSCRIPT_SCHEMA_ID),
        );
        obj.insert(
            "output_path".to_string(),
            serde_json::json!(written.to_string_lossy()),
        );
        obj.insert("output_bytes".to_string(), serde_json::json!(output_bytes));
        obj.insert("event_count".to_string(), serde_json::json!(event_count));
        obj.insert(
            "counts".to_string(),
            serde_json::to_value(&counts).unwrap_or_default(),
        );
        obj.insert("events_omitted".to_string(), serde_json::json!(true));
    }
    Ok(summary)
}
