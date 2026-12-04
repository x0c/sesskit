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
use crate::paths::{assert_safe_output, atomic_write_json};

mod sqlite;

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

impl TranscriptEvent {
    pub(crate) fn into_json(self) -> Value {
        let mut object = serde_json::Map::new();
        object.insert("type".into(), self.event_type.into());
        object.insert("seq".into(), self.seq.into());
        object.insert("ts".into(), self.ts.into());
        for (key, text) in [
            ("text", self.text),
            ("id", self.id),
            ("name", self.name),
            ("kind", self.kind),
            ("call_id", self.call_id),
            ("status", self.status),
        ] {
            if let Some(text) = text {
                object.insert(key.into(), Value::String(text));
            }
        }
        if let Some(input) = self.input {
            object.insert("input".into(), input);
        }
        if let Some(output) = self.output {
            object.insert("output".into(), output);
        }
        Value::Object(object)
    }
}

struct Sink {
    events: Vec<TranscriptEvent>,
    keep_output: bool,
    offset: usize,
    previous: Option<(String, Option<String>)>,
}

impl Sink {
    fn new(keep_output: bool) -> Self {
        Self {
            events: Vec::new(),
            keep_output,
            offset: 0,
            previous: None,
        }
    }

    fn after(previous: &[Value]) -> Self {
        let last = previous.last();
        let previous_text = last.and_then(|e| {
            Some((
                e["type"].as_str()?.to_owned(),
                e["text"].as_str().map(str::to_owned),
            ))
        });
        Self {
            events: Vec::new(),
            offset: previous.len(),
            keep_output: true,
            previous: previous_text,
        }
    }

    fn output(&self, value: Option<&Value>) -> Option<Value> {
        if self.keep_output {
            value.cloned()
        } else {
            None
        }
    }

    fn next_seq(&self) -> usize {
        self.offset + self.events.len() + 1
    }

    fn push_text(&mut self, event_type: &'static str, ts: Option<f64>, text: String) {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return;
        }
        let seq = self.next_seq();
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

    fn push_distinct_text(&mut self, event_type: &'static str, ts: Option<f64>, text: String) {
        let duplicate = if let Some(last) = self.events.last() {
            last.event_type == event_type && last.text.as_deref() == Some(text.trim())
        } else {
            self.previous.as_ref().is_some_and(|(kind, text_before)| {
                kind == event_type && text_before.as_deref() == Some(text.trim())
            })
        };
        if duplicate {
            return;
        }
        self.push_text(event_type, ts, text);
    }

    fn push_tool_call(
        &mut self,
        ts: Option<f64>,
        id: Option<String>,
        name: String,
        input: Option<Value>,
    ) {
        let seq = self.next_seq();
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
        let seq = self.next_seq();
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

fn load_pi_events(path: &str, keep_output: bool) -> Result<Vec<TranscriptEvent>, ApiError> {
    let bytes = std::fs::read(path)
        .map_err(|e| ApiError::not_found(format!("cannot read Pi history {path}: {e}")))?;
    let mut sink = Sink::new(keep_output);
    let entries: Vec<_> = jsonl::lines(&bytes, 0)
        .filter_map(|line| {
            if !keep_output
                && line.len() >= 4096
                && matches!(jsonl::top_level(line,[b"message"])[0],Some(jsonl::Raw::Obj(m))
                if jsonl::top_level(m,[b"role"])[0].and_then(jsonl::Raw::str) == Some("toolResult"))
            {
                sesskit_stats::projection::listing_value(line, "pi_tool_result")
            } else {
                jsonl::parse(line)
            }
        })
        .collect();
    for entry in crate::parsers::pi::active_messages(&entries) {
        let Some(msg) = entry.get("message").and_then(Value::as_object) else {
            continue;
        };
        let ts = parse_json_timestamp(entry.get("timestamp"))
            .or_else(|| parse_json_timestamp(msg.get("timestamp")));
        let role = msg.get("role").and_then(Value::as_str).unwrap_or("");
        match role {
            "user" => sink.push_text(
                "user_message",
                ts,
                crate::parsers::pi::extract_content_text(msg.get("content")),
            ),
            "assistant" => {
                let mut had_text = false;
                if let Some(text) = msg
                    .get("content")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                {
                    sink.push_text("assistant_message", ts, text.to_owned());
                    had_text = true;
                }
                if let Some(arr) = msg.get("content").and_then(Value::as_array) {
                    for b in arr {
                        if let Some(text) = b.as_str().filter(|s| !s.trim().is_empty()) {
                            sink.push_text("assistant_message", ts, text.to_owned());
                            had_text = true;
                            continue;
                        }
                        let btype = b.get("type").and_then(Value::as_str).unwrap_or("");
                        match btype {
                            "thinking" => {
                                if let Some(t) = b
                                    .get("thinking")
                                    .or_else(|| b.get("text"))
                                    .and_then(Value::as_str)
                                {
                                    sink.push_text("thinking", ts, t.to_string());
                                }
                            }
                            "text" => {
                                if let Some(t) = b.get("text").and_then(Value::as_str) {
                                    sink.push_text("assistant_message", ts, t.to_string());
                                    had_text |= !t.trim().is_empty();
                                }
                            }
                            "toolCall" | "tool_use" => {
                                let name = b
                                    .get("name")
                                    .and_then(Value::as_str)
                                    .unwrap_or("tool")
                                    .to_string();
                                let id = b.get("id").and_then(Value::as_str).map(str::to_string);
                                let input = b.get("arguments").or_else(|| b.get("input")).cloned();
                                sink.push_tool_call(ts, id, name, input);
                                had_text = true;
                            }
                            _ => {}
                        }
                    }
                }
                if !had_text {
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
                let output = sink.output(msg.get("content"));
                sink.push_tool_result(ts, call_id, status, output);
            }
            _ => {}
        }
    }
    Ok(sink.events)
}

fn load_claude_events(path: &str, keep_output: bool) -> Result<Vec<TranscriptEvent>, ApiError> {
    let bytes = std::fs::read(path)
        .map_err(|e| ApiError::not_found(format!("cannot read Claude history {path}: {e}")))?;
    let mut sink = Sink::new(keep_output);
    append_claude_events(&bytes, &mut sink);
    Ok(sink.events)
}

fn append_claude_events(bytes: &[u8], sink: &mut Sink) {
    for line in jsonl::lines(bytes, 0) {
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
        if let Some(error) = crate::parsers::claude::system_error_text(&entry) {
            sink.push_text("assistant_message", ts, error);
            continue;
        }
        if let Some(text) = crate::parsers::claude::queued_command_text(&entry) {
            sink.push_text("user_message", ts, text.to_owned());
            continue;
        }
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
                            sink.push_tool_result(
                                ts,
                                call_id,
                                status,
                                sink.output(b.get("content")),
                            );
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
}

fn load_codex_events(path: &str, keep_output: bool) -> Result<Vec<TranscriptEvent>, ApiError> {
    let bytes = std::fs::read(path)
        .map_err(|e| ApiError::not_found(format!("cannot read Codex history {path}: {e}")))?;
    let mut sink = Sink::new(keep_output);
    append_codex_events(&bytes, &mut sink);
    Ok(sink.events)
}

fn append_codex_events(bytes: &[u8], sink: &mut Sink) {
    for line in jsonl::lines(bytes, 0) {
        let parsed = if sink.keep_output {
            jsonl::parse(line)
        } else {
            sesskit_stats::projection::listing_value(line, "codex_summary")
        };
        let Some(entry) = parsed else {
            continue;
        };
        let Some(payload) = entry.get("payload").and_then(Value::as_object) else {
            continue;
        };
        let ts = parse_json_timestamp(entry.get("timestamp"));
        let et = entry.get("type").and_then(Value::as_str).unwrap_or("");
        let pt = payload.get("type").and_then(Value::as_str).unwrap_or("");
        let text = crate::parsers::codex::user_message_text(&entry);
        if !text.is_empty() {
            sink.push_distinct_text("user_message", ts, text);
            continue;
        }
        let text = crate::parsers::codex::assistant_message_text(&entry);
        if !text.is_empty() {
            sink.push_distinct_text("assistant_message", ts, text);
            continue;
        }
        match (et, pt) {
            ("event_msg", "task_complete") => {
                if let Some(error) =
                    crate::parsers::codex::task_complete_error_text(&entry["payload"])
                {
                    sink.push_text("assistant_message", ts, error);
                } else if let Some(text) = payload.get("last_agent_message").and_then(Value::as_str)
                {
                    sink.push_distinct_text("assistant_message", ts, text.to_owned());
                }
            }
            ("event_msg", "error" | "turn_aborted") => {
                if let Some(error) = payload
                    .get("message")
                    .or_else(|| payload.get("reason"))
                    .and_then(Value::as_str)
                {
                    sink.push_text("assistant_message", ts, error.to_owned());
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
                sink.push_tool_result(ts, call_id, None, sink.output(payload.get("output")));
            }
            _ => {}
        }
    }
}

fn load_antigravity_events(
    path: &str,
    keep_output: bool,
) -> Result<Vec<TranscriptEvent>, ApiError> {
    use crate::parsers::{antigravity as ag, antigravity_errors};
    let bytes = std::fs::read(path)
        .map_err(|e| ApiError::not_found(format!("cannot read Antigravity history {path}: {e}")))?;
    let mut sink = Sink::new(keep_output);
    let mut pending = std::collections::VecDeque::<(Option<i64>, String)>::new();
    for (line, entry) in antigravity_errors::rows(Path::new(path), &bytes).enumerate() {
        let ts = parse_json_timestamp(entry.get("timestamp"))
            .or_else(|| parse_json_timestamp(entry.get("created_at")));
        let kind = entry["type"].as_str().unwrap_or("");
        let status = entry["status"].as_str().unwrap_or("");
        let step = entry["step_index"].as_i64();
        match kind {
            "USER_INPUT" if ag::is_human_user_row(&entry) => {
                pending.clear();
                if let Some(raw) = entry["content"].as_str() {
                    sink.push_text("user_message", ts, ag::unwrap_user_request(raw));
                }
            }
            "PLANNER_RESPONSE" => {
                if let Some(thought) = entry["thinking"]
                    .as_str()
                    .or_else(|| entry["thought"].as_str())
                {
                    sink.push_text("thinking", ts, thought.to_string());
                }
                let text = ag::extract_planner_text(&entry);
                if !text.is_empty() {
                    sink.push_distinct_text("assistant_message", ts, text);
                } else if let Some(error) = ag::extract_error_text(&entry) {
                    sink.push_text("assistant_message", ts, error);
                }
                if let Some(calls) = entry["tool_calls"].as_array() {
                    for (index, call) in calls.iter().enumerate().filter(|(_, c)| c.is_object()) {
                        let name = call["name"].as_str().unwrap_or("tool");
                        let id = call["id"]
                            .as_str()
                            .map(str::to_owned)
                            .unwrap_or_else(|| format!("{line}-{index}"));
                        let raw = call
                            .get("args")
                            .or_else(|| call.get("arguments"))
                            .unwrap_or(&Value::Null);
                        pending.push_back((
                            step.and_then(|s| s.checked_add(index as i64 + 1)),
                            id.clone(),
                        ));
                        sink.push_tool_call(ts, Some(id), name.into(), sqlite::tool_input(raw));
                    }
                }
            }
            "ERROR_MESSAGE" | "ERROR" | "SYSTEM_MESSAGE" => {
                if let Some(error) = ag::extract_error_text(&entry) {
                    sink.push_text("assistant_message", ts, error);
                }
            }
            "RUN_COMMAND" | "VIEW_FILE" | "LIST_DIRECTORY" | "CODE_ACTION" | "SEARCH_WEB"
            | "GREP_SEARCH" | "GENERIC" => {
                let id = pending
                    .iter()
                    .position(|(target, _)| target.is_some() && *target == step)
                    .and_then(|index| pending.remove(index))
                    .or_else(|| pending.pop_front())
                    .map(|(_, id)| id);
                let raw_output = entry.get("content").or_else(|| entry.get("error"));
                if id.is_some() || raw_output.is_some() {
                    let output = sink.output(raw_output);
                    let result = match status {
                        "DONE" => Some("ok".into()),
                        "ERROR" | "INVALID" => Some("error".into()),
                        _ => None,
                    };
                    sink.push_tool_result(ts, id, result, output);
                }
            }
            _ => {}
        }
    }
    Ok(sink.events)
}

pub(crate) fn append_jsonl_events(
    runtime: &str,
    bytes: &[u8],
    previous: &[Value],
) -> Vec<TranscriptEvent> {
    let mut sink = Sink::after(previous);
    match runtime {
        "codex" => append_codex_events(bytes, &mut sink),
        "claude" => append_claude_events(bytes, &mut sink),
        _ => {}
    }
    sink.events
}

/// Load unified transcript events (`sesskit.transcript/v1`) for any runtime session.
pub fn load_events(session: &SessionInfo) -> Result<Vec<TranscriptEvent>, ApiError> {
    load_events_with_output(session, true)
}

pub(crate) fn load_event_summary(session: &SessionInfo) -> Result<Vec<TranscriptEvent>, ApiError> {
    load_events_with_output(session, false)
}

fn load_events_with_output(
    session: &SessionInfo,
    keep_output: bool,
) -> Result<Vec<TranscriptEvent>, ApiError> {
    match session.source.as_str() {
        "pi" => load_pi_events(&session.path, keep_output),
        "claude" => load_claude_events(&session.path, keep_output),
        "codex" => load_codex_events(&session.path, keep_output),
        "antigravity" => load_antigravity_events(&session.path, keep_output),
        "opencode" => sqlite::opencode_events(session, keep_output),
        "cursor" => sqlite::cursor_events(session, keep_output),
        _ => {
            // Kimi retains its documented plain-text projection.
            let Some(parser) = parser_by_id(&session.source) else {
                return Err(ApiError::not_found(format!(
                    "unregistered runtime: {}",
                    session.source
                )));
            };
            let messages = parser.load_conversation(session, true)?;
            let mut sink = Sink::new(keep_output);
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
            Value::Array(events.into_iter().map(TranscriptEvent::into_json).collect()),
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

    assert_safe_output(out_path, &q.home, &[Path::new(&session.path)]).map_err(ApiError::usage)?;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compact_events_preserve_semantic_fields_and_sequence() {
        let input = format!(
            "{}\n",
            serde_json::json!({"type":"response_item","payload":{"type":"function_call_output","call_id":"c","output":"x".repeat(65536)}})
        );
        let mut full = Sink::new(true);
        let mut compact = Sink::new(false);
        append_codex_events(input.as_bytes(), &mut full);
        append_codex_events(input.as_bytes(), &mut compact);
        assert_eq!(full.events.len(), 1);
        assert_eq!(compact.events.len(), 1);
        let event = full.events.pop().unwrap();
        let serde_value = serde_json::to_value(&event).unwrap();
        assert_eq!(event.into_json(), serde_value);
        let mut summary = serde_value;
        summary.as_object_mut().unwrap().remove("output");
        assert_eq!(compact.events.pop().unwrap().into_json(), summary);
    }
}
