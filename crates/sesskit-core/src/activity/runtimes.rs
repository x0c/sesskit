//! Runtime-specific `sesskit.activity/v1` snapshot adapters for Claude, Pi,
//! Antigravity, OpenCode, and Cursor.

use std::collections::hash_map::DefaultHasher;
use std::collections::{HashMap, HashSet, VecDeque};
use std::hash::{Hash, Hasher};
use std::path::Path;

use rusqlite::{types::ValueRef, Connection};
use serde_json::Value;
use sesskit_stats::jsonl;

use super::{
    classify_error_kind, finish_snapshot, label, line_evidence, read_committed_jsonl, unreadable,
    ActivityEvent, ActivitySnapshot, EventError, Evidence, Interaction, NativeError, Outcome,
    ToolResultOutcome, Turn, Usage,
};
use crate::parsers::{
    antigravity as ag, antigravity_errors, claude, cursor, opencode, parse_json_timestamp, pi,
};
use crate::ApiError;

fn rec_evidence(origin: &'static str, record: String, field: &'static str) -> Evidence {
    Evidence {
        origin,
        record: Some(record),
        field,
    }
}

fn unknown_evidence(field: &'static str) -> Evidence {
    Evidence {
        origin: "unknown",
        record: None,
        field,
    }
}

fn decode_tool_input(raw: Option<&Value>) -> Option<Value> {
    let raw = raw.filter(|v| !v.is_null())?;
    Some(
        raw.as_str()
            .and_then(|s| serde_json::from_str(s).ok())
            .unwrap_or_else(|| raw.clone()),
    )
}

fn model_name(val: Option<&Value>) -> Option<String> {
    val.and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != "<synthetic>")
        .map(str::to_owned)
}

fn u64_opt(val: Option<&Value>) -> Option<u64> {
    val.and_then(|v| {
        v.as_u64()
            .or_else(|| v.as_i64().and_then(|n| u64::try_from(n).ok()))
            .or_else(|| {
                v.as_f64()
                    .filter(|f| f.is_finite() && *f >= 0.0)
                    .map(|f| f as u64)
            })
    })
}

fn non_empty_usage(
    model: Option<String>,
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    cache_read_tokens: Option<u64>,
    cache_write_tokens: Option<u64>,
    evidence: Evidence,
) -> Option<Usage> {
    if model.is_none()
        && input_tokens.is_none()
        && output_tokens.is_none()
        && cache_read_tokens.is_none()
        && cache_write_tokens.is_none()
    {
        return None;
    }
    Some(Usage {
        model,
        input_tokens,
        output_tokens,
        cache_read_tokens,
        cache_write_tokens,
        evidence,
    })
}

#[derive(Default)]
struct OpenTurn {
    turn_index: usize,
    has_user: bool,
    has_clean_assistant_reply: bool,
    has_assistant_activity: bool,
    open_calls: HashSet<String>,
    unkeyed_calls: usize,
    pending_questions: HashMap<String, usize>,
    native_terminal: Option<Outcome>,
    last_stop_reason: Option<String>,
}

/// Shared user-delimited turn builder for runtimes without native turn envelopes.
struct SpanActivity {
    allow_inferred_tail_completion: bool,
    events: Vec<ActivityEvent>,
    turns: Vec<Turn>,
    current: Option<OpenTurn>,
}

impl SpanActivity {
    fn new(allow_inferred_tail_completion: bool) -> Self {
        Self {
            allow_inferred_tail_completion,
            events: Vec::new(),
            turns: Vec::new(),
            current: None,
        }
    }

    fn close_superseded_turn(&mut self) {
        let Some(open) = self.current.take() else {
            return;
        };
        let end_seq = self.turns[open.turn_index].end_seq;
        let last_record = self
            .events
            .get(end_seq.saturating_sub(1))
            .and_then(|e| e.evidence.record.clone());
        let outcome = if let Some(mut term) = open.native_terminal {
            if term.status == "completed" && (!open.open_calls.is_empty() || open.unkeyed_calls > 0)
            {
                Outcome {
                    status: "unknown",
                    evidence: unknown_evidence("unmatched_tool_call"),
                    stop_reason: term.stop_reason.take(),
                    error: None,
                }
            } else if term.status == "in_progress" {
                Outcome {
                    status: "unknown",
                    evidence: unknown_evidence("superseded"),
                    stop_reason: term.stop_reason.take(),
                    error: None,
                }
            } else {
                term
            }
        } else if open.has_assistant_activity
            && open.open_calls.is_empty()
            && open.unkeyed_calls == 0
        {
            Outcome {
                status: "completed",
                evidence: Evidence {
                    origin: "inferred",
                    record: last_record,
                    field: "turn_boundary",
                },
                stop_reason: open.last_stop_reason,
                error: None,
            }
        } else {
            Outcome {
                status: "unknown",
                evidence: unknown_evidence("superseded"),
                stop_reason: open.last_stop_reason,
                error: None,
            }
        };
        self.turns[open.turn_index].outcome = outcome;
    }

    fn ensure_open_turn(
        &mut self,
        seq: usize,
        evidence: Evidence,
        has_user: bool,
    ) -> &mut OpenTurn {
        if self.current.is_none() {
            let idx = self.turns.len();
            self.turns.push(Turn {
                turn_id: None,
                start_seq: seq,
                end_seq: seq,
                outcome: Outcome {
                    status: "in_progress",
                    evidence,
                    stop_reason: None,
                    error: None,
                },
            });
            self.current = Some(OpenTurn {
                turn_index: idx,
                has_user,
                ..OpenTurn::default()
            });
        }
        self.current.as_mut().unwrap()
    }

    fn push_human_user(
        &mut self,
        ts: Option<f64>,
        message_id: Option<String>,
        text: String,
        evidence: Evidence,
    ) {
        if text.trim().is_empty() {
            return;
        }
        if self.current.is_some() {
            self.close_superseded_turn();
        }
        let seq = self.events.len() + 1;
        let mut ev = ActivityEvent::base(seq, "user_message", ts, evidence.clone());
        ev.message_id = message_id;
        ev.origin = Some("human");
        ev.text = Some(text);
        self.events.push(ev);
        let turn_idx = {
            let open = self.ensure_open_turn(seq, evidence, true);
            open.has_user = true;
            open.turn_index
        };
        self.turns[turn_idx].end_seq = seq;
    }

    fn push_event(&mut self, mut ev: ActivityEvent, is_question_call: bool) -> usize {
        let seq = self.events.len() + 1;
        ev.seq = seq;
        let ev_evidence = ev.evidence.clone();
        if is_question_call {
            ev.interaction = Some(Interaction {
                purpose: "question",
                resolution: "pending",
                request_id: ev.call_id.clone(),
                evidence: ev_evidence.clone(),
            });
        }
        let kind = ev.kind;
        let has_error = ev.error.is_some();
        let call_id = ev.call_id.clone();
        let stop_reason = ev.stop_reason.clone();
        let result_status = ev.result.as_ref().map(|r| r.status);
        let has_nonempty_output = ev
            .raw_output
            .as_ref()
            .is_some_and(|v| !v.is_null() && v.as_str().is_none_or(|s| !s.trim().is_empty()));

        self.events.push(ev);
        let (turn_idx, resolved_question) =
            {
                let open = self.ensure_open_turn(seq, ev_evidence, false);
                if let Some(sr) = stop_reason {
                    open.last_stop_reason = Some(sr);
                }
                let mut q_resolved = None;
                match kind {
                    "assistant_message" => {
                        open.has_assistant_activity = true;
                        if !has_error {
                            open.has_clean_assistant_reply = true;
                            if open
                                .native_terminal
                                .as_ref()
                                .is_some_and(|t| matches!(t.status, "failed" | "interrupted"))
                            {
                                open.native_terminal = None;
                            }
                        }
                    }
                    "thinking" => {
                        open.has_assistant_activity = true;
                    }
                    "tool_call" => {
                        open.has_assistant_activity = true;
                        if open.native_terminal.as_ref().is_some_and(|t| {
                            matches!(t.status, "failed" | "interrupted" | "completed")
                        }) {
                            open.native_terminal = None;
                        }
                        if let Some(cid) = call_id {
                            open.open_calls.insert(cid.clone());
                            if is_question_call {
                                open.pending_questions.insert(cid, seq - 1);
                            }
                        } else {
                            open.unkeyed_calls += 1;
                        }
                    }
                    "tool_result" => {
                        open.has_assistant_activity = true;
                        q_resolved = if let Some(cid) = call_id.as_deref() {
                            open.open_calls.remove(cid);
                            open.pending_questions.remove(cid)
                        } else {
                            if open.unkeyed_calls > 0 {
                                open.unkeyed_calls -= 1;
                            }
                            None
                        };
                    }
                    _ => {}
                }
                (open.turn_index, q_resolved)
            };
        if let Some(q_idx) = resolved_question {
            let answered = match result_status {
                Some("ok") => true,
                Some("error") => false,
                _ => has_nonempty_output,
            };
            if let Some(inter) = self.events[q_idx].interaction.as_mut() {
                inter.resolution = if answered { "answered" } else { "unknown" };
            }
        }
        self.turns[turn_idx].end_seq = seq;
        seq - 1
    }

    fn set_native_terminal(&mut self, outcome: Outcome) {
        if let Some(open) = self.current.as_mut() {
            if outcome.stop_reason.is_some() {
                open.last_stop_reason = outcome.stop_reason.clone();
            }
            open.native_terminal = Some(outcome);
        }
    }

    fn push_lifecycle_terminal(
        &mut self,
        ts: Option<f64>,
        outcome: Outcome,
        error: Option<EventError>,
    ) {
        let seq = self.events.len() + 1;
        let ev_evidence = outcome.evidence.clone();
        let mut ev = ActivityEvent::base(seq, "turn_end", ts, ev_evidence.clone());
        ev.stop_reason = outcome.stop_reason.clone();
        ev.terminal = Some(outcome.clone());
        ev.error = error;
        self.events.push(ev);
        let turn_idx = self.ensure_open_turn(seq, ev_evidence, false).turn_index;
        self.turns[turn_idx].end_seq = seq;
        self.set_native_terminal(outcome);
    }

    fn finish(mut self) -> (Vec<ActivityEvent>, Vec<Turn>) {
        if let Some(open) = self.current.take() {
            let end_seq = self.turns[open.turn_index].end_seq;
            let last_ev = self.events.get(end_seq.saturating_sub(1));
            let last_record = last_ev.and_then(|e| e.evidence.record.clone());
            let last_is_clean_assistant =
                last_ev.is_some_and(|e| e.kind == "assistant_message" && e.error.is_none());

            let outcome = if !open.pending_questions.is_empty() {
                let q_ev = open
                    .pending_questions
                    .values()
                    .copied()
                    .max()
                    .and_then(|i| self.events.get(i));
                Outcome {
                    status: "awaiting_input",
                    evidence: q_ev
                        .map(|e| e.evidence.clone())
                        .unwrap_or_else(|| unknown_evidence("interaction")),
                    stop_reason: open.last_stop_reason,
                    error: None,
                }
            } else if let Some(mut term) = open.native_terminal {
                if term.status == "completed"
                    && (!open.open_calls.is_empty() || open.unkeyed_calls > 0)
                {
                    Outcome {
                        status: "unknown",
                        evidence: unknown_evidence("unmatched_tool_call"),
                        stop_reason: term.stop_reason.take(),
                        error: None,
                    }
                } else {
                    term
                }
            } else if !open.has_assistant_activity {
                Outcome {
                    status: "in_progress",
                    evidence: Evidence {
                        origin: "inferred",
                        record: last_record,
                        field: "tail_role",
                    },
                    stop_reason: open.last_stop_reason,
                    error: None,
                }
            } else if !open.open_calls.is_empty() || open.unkeyed_calls > 0 {
                Outcome {
                    status: "unknown",
                    evidence: unknown_evidence("unmatched_tool_call"),
                    stop_reason: open.last_stop_reason,
                    error: None,
                }
            } else if self.allow_inferred_tail_completion && last_is_clean_assistant {
                Outcome {
                    status: "completed",
                    evidence: Evidence {
                        origin: "inferred",
                        record: last_record,
                        field: "turn_tail",
                    },
                    stop_reason: open.last_stop_reason,
                    error: None,
                }
            } else {
                Outcome {
                    status: "in_progress",
                    evidence: Evidence {
                        origin: "inferred",
                        record: last_record,
                        field: "turn_tail",
                    },
                    stop_reason: open.last_stop_reason,
                    error: None,
                }
            };
            self.turns[open.turn_index].outcome = outcome;
        }
        (self.events, self.turns)
    }
}

// ---------------------------------------------------------------------------
// Claude
// ---------------------------------------------------------------------------

fn is_claude_interrupt(text: &str) -> bool {
    let t = text.trim();
    t == "[Request interrupted by user]" || t == "[Request interrupted by user for tool use]"
}

fn extract_tag(text: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = text.find(&open)? + open.len();
    let end = text[start..].find(&close)? + start;
    let inner = text[start..end].trim();
    (!inner.is_empty()).then(|| inner.to_owned())
}

fn normalize_claude_user_text(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.starts_with("<local-command-stdout>")
        || trimmed.starts_with("<local-command-caveat>")
    {
        return None;
    }
    if trimmed.contains("<command-name>") {
        if let Some(cmd) = extract_tag(trimmed, "command-name") {
            if let Some(args) = extract_tag(trimmed, "command-args") {
                return Some(format!("{cmd} {args}"));
            }
            return Some(cmd);
        }
    }
    Some(trimmed.to_owned())
}

fn claude_usage(msg: &Value, line: usize) -> Option<Usage> {
    let u = msg.get("usage");
    non_empty_usage(
        model_name(msg.get("model")),
        u.and_then(|v| u64_opt(v.get("input_tokens"))),
        u.and_then(|v| u64_opt(v.get("output_tokens"))),
        u.and_then(|v| {
            u64_opt(
                v.get("cache_read_input_tokens")
                    .or_else(|| v.get("cache_read_tokens")),
            )
        }),
        u.and_then(|v| {
            u64_opt(
                v.get("cache_creation_input_tokens")
                    .or_else(|| v.get("cache_write_tokens")),
            )
        }),
        line_evidence("native", line, "message.usage"),
    )
}

pub(super) fn read_claude(id: &str, path: &Path) -> Result<ActivitySnapshot, ApiError> {
    let (bytes, hash) = read_committed_jsonl(path, id)?;
    let mut span = SpanActivity::new(false);

    for (idx, raw_line) in bytes.split(|&b| b == b'\n').enumerate() {
        if raw_line.is_empty() {
            continue;
        }
        let line = idx + 1;
        let Some(entry) = jsonl::parse(raw_line) else {
            continue;
        };
        if !entry.is_object()
            || entry["isMeta"].as_bool() == Some(true)
            || entry["isSidechain"].as_bool() == Some(true)
        {
            continue;
        }
        let ts = parse_json_timestamp(entry.get("timestamp"));
        let message_id = label(&entry["message"]["id"]).map(str::to_owned);

        if let Some(err_text) = claude::system_error_text(&entry) {
            let code = entry["error"]["status"]
                .as_i64()
                .map(|n| n.to_string())
                .or_else(|| label(&entry["error"]["code"]).map(str::to_owned));
            let kind = classify_error_kind(code.as_deref(), &err_text);
            let ev_err = EventError {
                kind,
                message: err_text.clone(),
                code: code.clone(),
                evidence: line_evidence("native", line, "error"),
            };
            let mut ev = ActivityEvent::base(
                0,
                "assistant_message",
                ts,
                line_evidence("native", line, "error"),
            );
            ev.text = Some(err_text.clone());
            ev.error = Some(ev_err);
            span.push_event(ev, false);
            span.set_native_terminal(Outcome {
                status: if kind == "user_interrupt" {
                    "interrupted"
                } else {
                    "failed"
                },
                evidence: line_evidence("native", line, "error"),
                stop_reason: None,
                error: Some(NativeError {
                    message: Some(err_text),
                    code,
                }),
            });
            continue;
        }

        if let Some(text) = claude::queued_command_text(&entry) {
            span.push_human_user(
                ts,
                message_id,
                text.to_owned(),
                line_evidence("native", line, "attachment.prompt"),
            );
            continue;
        }

        match entry["type"].as_str() {
            Some("user") => {
                let origin_kind = entry["origin"]["kind"].as_str();
                if matches!(origin_kind, Some(k) if k != "human") {
                    continue;
                }
                let content = &entry["message"]["content"];
                if let Some(s) = content.as_str() {
                    if is_claude_interrupt(s) {
                        let msg = s.trim().to_owned();
                        let ev_err = EventError {
                            kind: "user_interrupt",
                            message: msg.clone(),
                            code: None,
                            evidence: line_evidence("native", line, "message.content"),
                        };
                        span.push_lifecycle_terminal(
                            ts,
                            Outcome {
                                status: "interrupted",
                                evidence: line_evidence("native", line, "message.content"),
                                stop_reason: Some("user_interrupt".to_owned()),
                                error: Some(NativeError {
                                    message: Some(msg),
                                    code: None,
                                }),
                            },
                            Some(ev_err),
                        );
                    } else if let Some(text) = normalize_claude_user_text(s) {
                        span.push_human_user(
                            ts,
                            message_id,
                            text,
                            line_evidence("native", line, "message.content"),
                        );
                    }
                } else if let Some(arr) = content.as_array() {
                    let mut text_parts = Vec::new();
                    for block in arr {
                        match block["type"].as_str() {
                            Some("text") => {
                                if let Some(t) = block["text"].as_str() {
                                    if is_claude_interrupt(t) {
                                        let msg = t.trim().to_owned();
                                        let ev_err = EventError {
                                            kind: "user_interrupt",
                                            message: msg.clone(),
                                            code: None,
                                            evidence: line_evidence(
                                                "native",
                                                line,
                                                "message.content",
                                            ),
                                        };
                                        span.push_lifecycle_terminal(
                                            ts,
                                            Outcome {
                                                status: "interrupted",
                                                evidence: line_evidence(
                                                    "native",
                                                    line,
                                                    "message.content",
                                                ),
                                                stop_reason: Some("user_interrupt".to_owned()),
                                                error: Some(NativeError {
                                                    message: Some(msg),
                                                    code: None,
                                                }),
                                            },
                                            Some(ev_err),
                                        );
                                    } else if !t.trim().is_empty() {
                                        text_parts.push(t.trim());
                                    }
                                }
                            }
                            Some("tool_result") => {
                                let call_id = label(&block["tool_use_id"]).map(str::to_owned);
                                let result =
                                    block["is_error"].as_bool().map(|is_err| ToolResultOutcome {
                                        status: if is_err { "error" } else { "ok" },
                                        evidence: line_evidence("native", line, "is_error"),
                                    });
                                let mut ev = ActivityEvent::base(
                                    0,
                                    "tool_result",
                                    ts,
                                    line_evidence("native", line, "message.content"),
                                );
                                ev.message_id = message_id.clone();
                                ev.call_id = call_id;
                                ev.raw_output = block.get("content").cloned();
                                ev.result = result;
                                span.push_event(ev, false);
                            }
                            _ => {}
                        }
                    }
                    if !text_parts.is_empty() {
                        let joined = text_parts.join("\n");
                        if let Some(text) = normalize_claude_user_text(&joined) {
                            span.push_human_user(
                                ts,
                                message_id,
                                text,
                                line_evidence("native", line, "message.content"),
                            );
                        }
                    }
                }
            }
            Some("assistant") => {
                let msg = &entry["message"];
                if !msg.is_object() {
                    continue;
                }
                let is_api_err = entry["isApiErrorMessage"].as_bool() == Some(true);
                let stop_reason = label(&msg["stop_reason"]).map(str::to_owned);
                let mut pending_usage = if is_api_err {
                    None
                } else {
                    claude_usage(msg, line)
                };
                let mut emitted_indices = Vec::new();
                let mut text_blocks = Vec::new();

                let content = &msg["content"];
                if let Some(s) = label(content) {
                    text_blocks.push(s.to_owned());
                    let mut ev = ActivityEvent::base(
                        0,
                        "assistant_message",
                        ts,
                        line_evidence("native", line, "message.content"),
                    );
                    ev.message_id = message_id.clone();
                    ev.text = Some(s.to_owned());
                    ev.usage = pending_usage.take();
                    emitted_indices.push(span.push_event(ev, false));
                } else if let Some(arr) = content.as_array() {
                    for block in arr {
                        match block["type"].as_str() {
                            Some("thinking") => {
                                if let Some(t) =
                                    label(&block["thinking"]).or_else(|| label(&block["text"]))
                                {
                                    let mut ev = ActivityEvent::base(
                                        0,
                                        "thinking",
                                        ts,
                                        line_evidence("native", line, "message.content"),
                                    );
                                    ev.message_id = message_id.clone();
                                    ev.text = Some(t.to_owned());
                                    ev.usage = pending_usage.take();
                                    emitted_indices.push(span.push_event(ev, false));
                                }
                            }
                            Some("text") => {
                                if let Some(t) = label(&block["text"]) {
                                    text_blocks.push(t.to_owned());
                                    let mut ev = ActivityEvent::base(
                                        0,
                                        "assistant_message",
                                        ts,
                                        line_evidence("native", line, "message.content"),
                                    );
                                    ev.message_id = message_id.clone();
                                    ev.text = Some(t.to_owned());
                                    ev.usage = pending_usage.take();
                                    emitted_indices.push(span.push_event(ev, false));
                                }
                            }
                            Some("tool_use") => {
                                let name = label(&block["name"]).unwrap_or("tool").to_owned();
                                let call_id = label(&block["id"]).map(str::to_owned);
                                let is_question = name == "AskUserQuestion";
                                let mut ev = ActivityEvent::base(
                                    0,
                                    "tool_call",
                                    ts,
                                    line_evidence("native", line, "message.content"),
                                );
                                ev.message_id = message_id.clone();
                                ev.name = Some(name);
                                ev.call_id = call_id;
                                ev.raw_input = decode_tool_input(block.get("input"));
                                ev.usage = pending_usage.take();
                                emitted_indices.push(span.push_event(ev, is_question));
                            }
                            _ => {}
                        }
                    }
                }

                if let Some(&last_idx) = emitted_indices.last() {
                    span.events[last_idx].stop_reason = stop_reason.clone();
                }

                if is_api_err {
                    let code = entry["apiErrorStatus"]
                        .as_i64()
                        .map(|n| n.to_string())
                        .or_else(|| label(&entry["error"]).map(str::to_owned));
                    let err_msg = if !text_blocks.is_empty() {
                        text_blocks.join("\n")
                    } else {
                        label(&entry["error"]).unwrap_or("API error").to_owned()
                    };
                    let kind = classify_error_kind(code.as_deref(), &err_msg);
                    let ev_err = EventError {
                        kind,
                        message: err_msg.clone(),
                        code: code.clone(),
                        evidence: line_evidence("native", line, "isApiErrorMessage"),
                    };
                    if let Some(&last_idx) = emitted_indices.last() {
                        span.events[last_idx].error = Some(ev_err);
                    } else {
                        let mut ev = ActivityEvent::base(
                            0,
                            "assistant_message",
                            ts,
                            line_evidence("native", line, "isApiErrorMessage"),
                        );
                        ev.message_id = message_id;
                        ev.text = Some(err_msg.clone());
                        ev.stop_reason = stop_reason.clone();
                        ev.error = Some(ev_err);
                        span.push_event(ev, false);
                    }
                    span.set_native_terminal(Outcome {
                        status: "failed",
                        evidence: line_evidence("native", line, "isApiErrorMessage"),
                        stop_reason,
                        error: Some(NativeError {
                            message: Some(err_msg),
                            code,
                        }),
                    });
                } else if text_blocks
                    .last()
                    .is_some_and(|t| t.starts_with("You've hit your session limit"))
                {
                    let err_msg = text_blocks.last().cloned().unwrap_or_default();
                    if let Some(&last_idx) = emitted_indices.last() {
                        span.events[last_idx].error = Some(EventError {
                            kind: "quota_exhausted",
                            message: err_msg.clone(),
                            code: None,
                            evidence: line_evidence("native", line, "message.content"),
                        });
                    }
                    span.set_native_terminal(Outcome {
                        status: "failed",
                        evidence: line_evidence("native", line, "message.content"),
                        stop_reason,
                        error: Some(NativeError {
                            message: Some(err_msg),
                            code: None,
                        }),
                    });
                } else if let Some(ref sr) = stop_reason {
                    match sr.as_str() {
                        "end_turn" | "stop_sequence" => {
                            span.set_native_terminal(Outcome {
                                status: "completed",
                                evidence: line_evidence("native", line, "message.stop_reason"),
                                stop_reason: Some(sr.clone()),
                                error: None,
                            });
                        }
                        "max_tokens" => {
                            let msg_txt = "Reached max_tokens limit".to_owned();
                            if let Some(&last_idx) = emitted_indices.last() {
                                span.events[last_idx].error = Some(EventError {
                                    kind: "context_length",
                                    message: msg_txt.clone(),
                                    code: Some("max_tokens".to_owned()),
                                    evidence: line_evidence("native", line, "message.stop_reason"),
                                });
                            }
                            span.set_native_terminal(Outcome {
                                status: "failed",
                                evidence: line_evidence("native", line, "message.stop_reason"),
                                stop_reason: Some(sr.clone()),
                                error: Some(NativeError {
                                    message: Some(msg_txt),
                                    code: Some("max_tokens".to_owned()),
                                }),
                            });
                        }
                        "refusal" => {
                            span.set_native_terminal(Outcome {
                                status: "rejected",
                                evidence: line_evidence("native", line, "message.stop_reason"),
                                stop_reason: Some(sr.clone()),
                                error: None,
                            });
                        }
                        "tool_use" => {
                            span.set_native_terminal(Outcome {
                                status: "in_progress",
                                evidence: line_evidence("native", line, "message.stop_reason"),
                                stop_reason: Some(sr.clone()),
                                error: None,
                            });
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }

    let (events, turns) = span.finish();
    Ok(finish_snapshot("claude", id, hash, events, turns))
}

// ---------------------------------------------------------------------------
// Pi
// ---------------------------------------------------------------------------

fn pi_extract_user_text(content: Option<&Value>) -> String {
    let Some(val) = content else {
        return String::new();
    };
    let raw = if let Some(s) = val.as_str() {
        s.trim().to_owned()
    } else if let Some(arr) = val.as_array() {
        arr.iter()
            .filter_map(|b| {
                (b["type"].as_str() == Some("text"))
                    .then(|| label(&b["text"]))
                    .flatten()
            })
            .collect::<Vec<_>>()
            .join("\n\n")
    } else {
        String::new()
    };
    if raw.starts_with("<skill name=") {
        pi::unwrap_user_text(&raw)
    } else {
        raw
    }
}

fn pi_usage(msg: &Value, record: &str) -> Option<Usage> {
    let u = msg.get("usage");
    non_empty_usage(
        model_name(msg.get("model")),
        u.and_then(|v| u64_opt(v.get("input").or_else(|| v.get("input_tokens")))),
        u.and_then(|v| u64_opt(v.get("output").or_else(|| v.get("output_tokens")))),
        u.and_then(|v| u64_opt(v.get("cacheRead").or_else(|| v.get("cache_read_tokens")))),
        u.and_then(|v| u64_opt(v.get("cacheWrite").or_else(|| v.get("cache_write_tokens")))),
        rec_evidence("native", record.to_owned(), "message.usage"),
    )
}

pub(super) fn read_pi(id: &str, path: &Path) -> Result<ActivitySnapshot, ApiError> {
    let (bytes, hash) = read_committed_jsonl(path, id)?;
    let entries: Vec<Value> = bytes
        .split(|&b| b == b'\n')
        .filter(|line| !line.is_empty())
        .filter_map(jsonl::parse)
        .filter(Value::is_object)
        .collect();

    let mut span = SpanActivity::new(false);
    for (ordinal, entry) in pi::active_messages(&entries).into_iter().enumerate() {
        let Some(msg) = entry.get("message").filter(|v| v.is_object()) else {
            continue;
        };
        let ts = parse_json_timestamp(entry.get("timestamp"))
            .or_else(|| parse_json_timestamp(msg.get("timestamp")));
        let msg_id = label(&entry["id"]).map(str::to_owned);
        let record_tag = msg_id
            .as_deref()
            .map(|eid| format!("entry:{eid}"))
            .unwrap_or_else(|| format!("branch:{}", ordinal + 1));

        match msg["role"].as_str() {
            Some("user") => {
                let text = pi_extract_user_text(msg.get("content"));
                if !text.is_empty() {
                    span.push_human_user(
                        ts,
                        msg_id,
                        text,
                        rec_evidence("native", record_tag, "message.content"),
                    );
                }
            }
            Some("assistant") => {
                let stop_reason = label(&msg["stopReason"]).map(str::to_owned);
                let error_msg = label(&msg["errorMessage"]).map(str::to_owned);
                let is_error_turn = matches!(stop_reason.as_deref(), Some("error" | "aborted"))
                    || error_msg.is_some();
                let mut pending_usage =
                    if is_error_turn && msg["content"].as_array().is_some_and(Vec::is_empty) {
                        None
                    } else {
                        pi_usage(msg, &record_tag)
                    };
                let mut emitted = Vec::new();
                let mut has_text = false;

                let content = &msg["content"];
                if let Some(text) = label(content) {
                    has_text = true;
                    let mut ev = ActivityEvent::base(
                        0,
                        "assistant_message",
                        ts,
                        rec_evidence("native", record_tag.clone(), "message.content"),
                    );
                    ev.message_id = msg_id.clone();
                    ev.text = Some(text.to_owned());
                    ev.usage = pending_usage.take();
                    emitted.push(span.push_event(ev, false));
                } else if let Some(parts) = content.as_array() {
                    for part in parts {
                        match part["type"].as_str() {
                            Some("thinking") => {
                                if let Some(t) =
                                    label(&part["thinking"]).or_else(|| label(&part["text"]))
                                {
                                    let mut ev = ActivityEvent::base(
                                        0,
                                        "thinking",
                                        ts,
                                        rec_evidence(
                                            "native",
                                            record_tag.clone(),
                                            "message.content",
                                        ),
                                    );
                                    ev.message_id = msg_id.clone();
                                    ev.text = Some(t.to_owned());
                                    ev.usage = pending_usage.take();
                                    emitted.push(span.push_event(ev, false));
                                }
                            }
                            Some("text") => {
                                if let Some(t) = label(&part["text"]) {
                                    has_text = true;
                                    let mut ev = ActivityEvent::base(
                                        0,
                                        "assistant_message",
                                        ts,
                                        rec_evidence(
                                            "native",
                                            record_tag.clone(),
                                            "message.content",
                                        ),
                                    );
                                    ev.message_id = msg_id.clone();
                                    ev.text = Some(t.to_owned());
                                    ev.usage = pending_usage.take();
                                    emitted.push(span.push_event(ev, false));
                                }
                            }
                            Some("toolCall" | "tool_use") => {
                                let name = label(&part["name"]).unwrap_or("tool").to_owned();
                                let call_id = label(&part["id"]).map(str::to_owned);
                                let mut ev = ActivityEvent::base(
                                    0,
                                    "tool_call",
                                    ts,
                                    rec_evidence("native", record_tag.clone(), "message.content"),
                                );
                                ev.message_id = msg_id.clone();
                                ev.name = Some(name);
                                ev.call_id = call_id;
                                ev.raw_input = decode_tool_input(
                                    part.get("arguments").or_else(|| part.get("input")),
                                );
                                ev.usage = pending_usage.take();
                                emitted.push(span.push_event(ev, false));
                            }
                            _ => {
                                if let Some(t) = label(part) {
                                    has_text = true;
                                    let mut ev = ActivityEvent::base(
                                        0,
                                        "assistant_message",
                                        ts,
                                        rec_evidence(
                                            "native",
                                            record_tag.clone(),
                                            "message.content",
                                        ),
                                    );
                                    ev.message_id = msg_id.clone();
                                    ev.text = Some(t.to_owned());
                                    ev.usage = pending_usage.take();
                                    emitted.push(span.push_event(ev, false));
                                }
                            }
                        }
                    }
                }

                if !has_text {
                    if let Some(ref err_txt) = error_msg {
                        let kind = if stop_reason.as_deref() == Some("aborted") {
                            "user_interrupt"
                        } else {
                            classify_error_kind(stop_reason.as_deref(), err_txt)
                        };
                        let mut ev = ActivityEvent::base(
                            0,
                            "assistant_message",
                            ts,
                            rec_evidence("native", record_tag.clone(), "message.errorMessage"),
                        );
                        ev.message_id = msg_id.clone();
                        ev.text = Some(err_txt.clone());
                        ev.error = Some(EventError {
                            kind,
                            message: err_txt.clone(),
                            code: None,
                            evidence: rec_evidence(
                                "native",
                                record_tag.clone(),
                                "message.errorMessage",
                            ),
                        });
                        emitted.push(span.push_event(ev, false));
                    }
                } else if let Some(ref err_txt) = error_msg {
                    let kind = if stop_reason.as_deref() == Some("aborted") {
                        "user_interrupt"
                    } else {
                        classify_error_kind(stop_reason.as_deref(), err_txt)
                    };
                    if let Some(&last_idx) = emitted.last() {
                        span.events[last_idx].error = Some(EventError {
                            kind,
                            message: err_txt.clone(),
                            code: None,
                            evidence: rec_evidence(
                                "native",
                                record_tag.clone(),
                                "message.errorMessage",
                            ),
                        });
                    }
                }

                if let Some(&last_idx) = emitted.last() {
                    span.events[last_idx].stop_reason = stop_reason.clone();
                }

                if let Some(ref sr) = stop_reason {
                    match sr.as_str() {
                        "stop" if error_msg.is_none() => {
                            span.set_native_terminal(Outcome {
                                status: "completed",
                                evidence: rec_evidence("native", record_tag, "message.stopReason"),
                                stop_reason: Some(sr.clone()),
                                error: None,
                            });
                        }
                        "aborted" => {
                            let detail = error_msg.unwrap_or_else(|| "Request aborted".to_owned());
                            if emitted.is_empty() {
                                span.push_lifecycle_terminal(
                                    ts,
                                    Outcome {
                                        status: "interrupted",
                                        evidence: rec_evidence(
                                            "native",
                                            record_tag.clone(),
                                            "message.stopReason",
                                        ),
                                        stop_reason: Some(sr.clone()),
                                        error: Some(NativeError {
                                            message: Some(detail.clone()),
                                            code: None,
                                        }),
                                    },
                                    Some(EventError {
                                        kind: "user_interrupt",
                                        message: detail,
                                        code: None,
                                        evidence: rec_evidence(
                                            "native",
                                            record_tag,
                                            "message.stopReason",
                                        ),
                                    }),
                                );
                            } else {
                                span.set_native_terminal(Outcome {
                                    status: "interrupted",
                                    evidence: rec_evidence(
                                        "native",
                                        record_tag,
                                        "message.stopReason",
                                    ),
                                    stop_reason: Some(sr.clone()),
                                    error: Some(NativeError {
                                        message: Some(detail),
                                        code: None,
                                    }),
                                });
                            }
                        }
                        "error" | "length" => {
                            let detail = error_msg.unwrap_or_else(|| format!("Stopped with {sr}"));
                            let kind = if sr == "length" {
                                "context_length"
                            } else {
                                classify_error_kind(None, &detail)
                            };
                            if emitted.is_empty() {
                                span.push_lifecycle_terminal(
                                    ts,
                                    Outcome {
                                        status: "failed",
                                        evidence: rec_evidence(
                                            "native",
                                            record_tag.clone(),
                                            "message.stopReason",
                                        ),
                                        stop_reason: Some(sr.clone()),
                                        error: Some(NativeError {
                                            message: Some(detail.clone()),
                                            code: None,
                                        }),
                                    },
                                    Some(EventError {
                                        kind,
                                        message: detail,
                                        code: None,
                                        evidence: rec_evidence(
                                            "native",
                                            record_tag,
                                            "message.stopReason",
                                        ),
                                    }),
                                );
                            } else {
                                span.set_native_terminal(Outcome {
                                    status: "failed",
                                    evidence: rec_evidence(
                                        "native",
                                        record_tag,
                                        "message.stopReason",
                                    ),
                                    stop_reason: Some(sr.clone()),
                                    error: Some(NativeError {
                                        message: Some(detail),
                                        code: None,
                                    }),
                                });
                            }
                        }
                        "toolUse" => {
                            span.set_native_terminal(Outcome {
                                status: "in_progress",
                                evidence: rec_evidence("native", record_tag, "message.stopReason"),
                                stop_reason: Some(sr.clone()),
                                error: None,
                            });
                        }
                        _ => {}
                    }
                }
            }
            Some("toolResult") => {
                let call_id = label(&msg["toolCallId"])
                    .or_else(|| label(&msg["call_id"]))
                    .map(str::to_owned);
                let result = msg["isError"].as_bool().map(|is_err| ToolResultOutcome {
                    status: if is_err { "error" } else { "ok" },
                    evidence: rec_evidence("native", record_tag.clone(), "message.isError"),
                });
                let mut ev = ActivityEvent::base(
                    0,
                    "tool_result",
                    ts,
                    rec_evidence("native", record_tag, "message.content"),
                );
                ev.message_id = msg_id;
                ev.call_id = call_id;
                ev.raw_output = msg.get("content").cloned();
                ev.result = result;
                span.push_event(ev, false);
            }
            _ => {}
        }
    }

    let (events, turns) = span.finish();
    Ok(finish_snapshot("pi", id, hash, events, turns))
}

// ---------------------------------------------------------------------------
// Antigravity
// ---------------------------------------------------------------------------

fn ag_usage(entry: &Value, record: &str) -> Option<Usage> {
    let u = entry.get("usage").unwrap_or(entry);
    non_empty_usage(
        model_name(entry.get("model").or_else(|| u.get("model"))),
        u64_opt(u.get("input_tokens").or_else(|| u.get("prompt_tokens"))),
        u64_opt(
            u.get("output_tokens")
                .or_else(|| u.get("candidates_token_count")),
        ),
        u64_opt(
            u.get("cache_read_tokens")
                .or_else(|| u.get("cached_content_token_count")),
        ),
        u64_opt(u.get("cache_write_tokens")),
        rec_evidence("native", record.to_owned(), "usage"),
    )
}

pub(super) fn read_antigravity(id: &str, path: &Path) -> Result<ActivitySnapshot, ApiError> {
    let (bytes, base_hash) = read_committed_jsonl(path, id)?;
    let mut hash = DefaultHasher::new();
    base_hash.hash(&mut hash);
    let mut span = SpanActivity::new(false);
    let mut pending = VecDeque::<(Option<i64>, String, String)>::new();
    let mut prev_assistant_text: Option<String> = None;

    for (idx, entry) in antigravity_errors::rows(path, &bytes).enumerate() {
        if !entry.is_object() {
            continue;
        }
        let step = entry["step_index"].as_i64();
        let kind = entry["type"].as_str().unwrap_or("");
        let status = entry["status"].as_str().unwrap_or("");
        kind.hash(&mut hash);
        step.hash(&mut hash);
        status.hash(&mut hash);

        let record_tag = step
            .map(|s| format!("step:{s}"))
            .unwrap_or_else(|| format!("row:{}", idx + 1));
        let ts = parse_json_timestamp(entry.get("timestamp"))
            .or_else(|| parse_json_timestamp(entry.get("created_at")));

        match kind {
            "USER_INPUT" if ag::is_human_user_row(&entry) => {
                pending.clear();
                prev_assistant_text = None;
                if let Some(raw) = entry["content"].as_str() {
                    let text = ag::unwrap_user_request(raw);
                    if !text.is_empty() {
                        span.push_human_user(
                            ts,
                            None,
                            text,
                            rec_evidence("native", record_tag, "content"),
                        );
                    }
                }
            }
            "PLANNER_RESPONSE" => {
                let mut pending_usage = ag_usage(&entry, &record_tag);
                let mut emitted = Vec::new();

                if let Some(thought) =
                    label(&entry["thinking"]).or_else(|| label(&entry["thought"]))
                {
                    let mut ev = ActivityEvent::base(
                        0,
                        "thinking",
                        ts,
                        rec_evidence("native", record_tag.clone(), "thinking"),
                    );
                    ev.text = Some(thought.to_owned());
                    ev.usage = pending_usage.take();
                    emitted.push(span.push_event(ev, false));
                }

                let text = ag::extract_planner_text(&entry);
                if !text.is_empty() {
                    if prev_assistant_text.as_deref() != Some(text.as_str()) {
                        prev_assistant_text = Some(text.clone());
                        let mut ev = ActivityEvent::base(
                            0,
                            "assistant_message",
                            ts,
                            rec_evidence("native", record_tag.clone(), "response"),
                        );
                        ev.text = Some(text);
                        ev.usage = pending_usage.take();
                        emitted.push(span.push_event(ev, false));
                    }
                } else if let Some(err_txt) = ag::extract_error_text(&entry) {
                    let err_kind = classify_error_kind(None, &err_txt);
                    let mut ev = ActivityEvent::base(
                        0,
                        "assistant_message",
                        ts,
                        rec_evidence("native", record_tag.clone(), "error"),
                    );
                    ev.text = Some(err_txt.clone());
                    ev.error = Some(EventError {
                        kind: err_kind,
                        message: err_txt,
                        code: None,
                        evidence: rec_evidence("native", record_tag.clone(), "error"),
                    });
                    emitted.push(span.push_event(ev, false));
                }

                let calls = entry["tool_calls"].as_array();
                let has_calls = calls.is_some_and(|c| !c.is_empty());
                if let Some(calls) = calls {
                    for (c_idx, call) in calls.iter().enumerate().filter(|(_, c)| c.is_object()) {
                        let name = label(&call["name"]).unwrap_or("tool").to_owned();
                        let call_id = label(&call["id"])
                            .map(str::to_owned)
                            .unwrap_or_else(|| format!("{}-{c_idx}", idx + 1));
                        let is_question = name == "ask_question" || name.ends_with(":ask_question");
                        pending.push_back((
                            step.and_then(|s| s.checked_add(c_idx as i64 + 1)),
                            call_id.clone(),
                            name.clone(),
                        ));
                        let mut ev = ActivityEvent::base(
                            0,
                            "tool_call",
                            ts,
                            rec_evidence("native", record_tag.clone(), "tool_calls"),
                        );
                        ev.name = Some(name);
                        ev.call_id = Some(call_id);
                        ev.raw_input =
                            decode_tool_input(call.get("args").or_else(|| call.get("arguments")));
                        ev.usage = pending_usage.take();
                        emitted.push(span.push_event(ev, is_question));
                    }
                }

                if matches!(status, "CANCELED" | "CANCELLED") {
                    span.set_native_terminal(Outcome {
                        status: "interrupted",
                        evidence: rec_evidence("native", record_tag, "status"),
                        stop_reason: Some(status.to_owned()),
                        error: Some(NativeError {
                            message: Some("Cancelled".to_owned()),
                            code: None,
                        }),
                    });
                } else if status == "DONE" && !has_calls && prev_assistant_text.is_some() {
                    if let Some(&last_idx) = emitted.last() {
                        span.events[last_idx].stop_reason = Some("DONE".to_owned());
                    }
                    span.set_native_terminal(Outcome {
                        status: "completed",
                        evidence: rec_evidence("native", record_tag, "status"),
                        stop_reason: Some("DONE".to_owned()),
                        error: None,
                    });
                } else if has_calls {
                    span.set_native_terminal(Outcome {
                        status: "in_progress",
                        evidence: rec_evidence("native", record_tag, "tool_calls"),
                        stop_reason: None,
                        error: None,
                    });
                }
            }
            "ERROR_MESSAGE" | "ERROR" | "SYSTEM_MESSAGE" => {
                if let Some(err_txt) = ag::extract_error_text(&entry) {
                    err_txt.hash(&mut hash);
                    let err_kind = classify_error_kind(None, &err_txt);
                    let mut ev = ActivityEvent::base(
                        0,
                        "assistant_message",
                        ts,
                        rec_evidence("native", record_tag.clone(), "error"),
                    );
                    ev.text = Some(err_txt.clone());
                    ev.error = Some(EventError {
                        kind: err_kind,
                        message: err_txt.clone(),
                        code: None,
                        evidence: rec_evidence("native", record_tag.clone(), "error"),
                    });
                    span.push_event(ev, false);
                    span.set_native_terminal(Outcome {
                        status: if err_kind == "user_interrupt" {
                            "interrupted"
                        } else {
                            "failed"
                        },
                        evidence: rec_evidence("native", record_tag, "error"),
                        stop_reason: (!status.is_empty()).then(|| status.to_owned()),
                        error: Some(NativeError {
                            message: Some(err_txt),
                            code: None,
                        }),
                    });
                }
            }
            "RUN_COMMAND" | "VIEW_FILE" | "LIST_DIRECTORY" | "CODE_ACTION" | "SEARCH_WEB"
            | "GREP_SEARCH" | "GENERIC" => {
                let matched = pending
                    .iter()
                    .position(|(target, _, _)| target.is_some() && *target == step)
                    .and_then(|pos| pending.remove(pos))
                    .or_else(|| pending.pop_front());
                let raw_output = entry.get("content").or_else(|| entry.get("error")).cloned();
                if matched.is_some() || raw_output.is_some() {
                    let result = match status {
                        "DONE" => Some(ToolResultOutcome {
                            status: "ok",
                            evidence: rec_evidence("native", record_tag.clone(), "status"),
                        }),
                        "ERROR" | "INVALID" => Some(ToolResultOutcome {
                            status: "error",
                            evidence: rec_evidence("native", record_tag.clone(), "status"),
                        }),
                        _ => None,
                    };
                    let mut ev = ActivityEvent::base(
                        0,
                        "tool_result",
                        ts,
                        rec_evidence("native", record_tag, "status"),
                    );
                    if let Some((_, cid, cname)) = matched {
                        ev.call_id = Some(cid);
                        ev.name = Some(cname);
                    }
                    ev.raw_output = raw_output;
                    ev.result = result;
                    span.push_event(ev, false);
                }
            }
            _ => {}
        }
    }

    let (events, turns) = span.finish();
    Ok(finish_snapshot(
        "antigravity",
        id,
        hash.finish(),
        events,
        turns,
    ))
}

// ---------------------------------------------------------------------------
// OpenCode (SQLite V1 & V2, WAL-visible read transaction)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
enum OcFamily {
    V1,
    V2,
}

fn oc_has_row(conn: &Connection, sql: &str, id: &str) -> Result<bool, ApiError> {
    conn.query_row(sql, [id], |row| row.get(0))
        .map_err(unreadable)
}

fn oc_family(conn: &Connection, id: &str) -> Result<OcFamily, ApiError> {
    let v1 = opencode::table_exists(conn, "message") && opencode::table_exists(conn, "part");
    if v1
        && opencode::table_exists(conn, "session")
        && oc_has_row(conn, "SELECT EXISTS(SELECT 1 FROM session WHERE id=?1)", id)?
    {
        return Ok(OcFamily::V1);
    }
    if opencode::table_exists(conn, "session_message")
        && (oc_has_row(
            conn,
            "SELECT EXISTS(SELECT 1 FROM session_message WHERE session_id=?1)",
            id,
        )? || (opencode::table_exists(conn, "session_v2")
            && oc_has_row(
                conn,
                "SELECT EXISTS(SELECT 1 FROM session_v2 WHERE id=?1)",
                id,
            )?))
    {
        return Ok(OcFamily::V2);
    }
    if v1
        && oc_has_row(
            conn,
            "SELECT EXISTS(SELECT 1 FROM message WHERE session_id=?1)",
            id,
        )?
    {
        return Ok(OcFamily::V1);
    }
    Err(ApiError::not_found(format!(
        "OpenCode history not found for {id}"
    )))
}

fn oc_usage(data: &Value, record: &str) -> Option<Usage> {
    let tokens = data.get("tokens");
    let model = model_name(
        data.get("modelID")
            .or_else(|| data["model"].get("modelID"))
            .or_else(|| data.get("model")),
    );
    non_empty_usage(
        model,
        tokens.and_then(|t| u64_opt(t.get("input"))),
        tokens.and_then(|t| u64_opt(t.get("output"))),
        tokens.and_then(|t| u64_opt(t["cache"].get("read").or_else(|| t.get("cacheRead")))),
        tokens.and_then(|t| u64_opt(t["cache"].get("write").or_else(|| t.get("cacheWrite")))),
        rec_evidence("native", record.to_owned(), "tokens"),
    )
}

#[allow(clippy::too_many_arguments)]
fn oc_emit_part(
    span: &mut SpanActivity,
    part: &Value,
    role: &str,
    msg_id: &str,
    part_id: &str,
    family: OcFamily,
    ts: Option<f64>,
    pending_usage: &mut Option<Usage>,
    emitted: &mut Vec<usize>,
) -> bool {
    if part["synthetic"].as_bool() == Some(true) || part["synthetic"].as_i64() == Some(1) {
        return false;
    }
    let rec = if !part_id.is_empty() {
        format!("part:{part_id}")
    } else {
        format!("message:{msg_id}")
    };
    match part["type"].as_str() {
        Some("text") => {
            if let Some(text) = label(&part["text"]) {
                if role == "user" {
                    span.push_human_user(
                        ts,
                        Some(msg_id.to_owned()),
                        text.to_owned(),
                        rec_evidence("native", rec, "text"),
                    );
                } else if role == "assistant" {
                    let mut ev = ActivityEvent::base(
                        0,
                        "assistant_message",
                        ts,
                        rec_evidence("native", rec, "text"),
                    );
                    ev.message_id = Some(msg_id.to_owned());
                    ev.text = Some(text.to_owned());
                    ev.usage = pending_usage.take();
                    emitted.push(span.push_event(ev, false));
                    return true;
                }
            }
        }
        Some("reasoning" | "thinking" | "compaction") => {
            if let Some(text) = label(&part["text"]).or_else(|| label(&part["state"]["summary"])) {
                let mut ev =
                    ActivityEvent::base(0, "thinking", ts, rec_evidence("native", rec, "text"));
                ev.message_id = Some(msg_id.to_owned());
                ev.text = Some(text.to_owned());
                ev.usage = pending_usage.take();
                emitted.push(span.push_event(ev, false));
            }
        }
        Some("tool") => {
            let state = &part["state"];
            let (id_key, tool_key, ok_key) = if family == OcFamily::V2 {
                ("id", "name", "content")
            } else {
                ("callID", "tool", "output")
            };
            let call_id = label(&part[id_key])
                .or({
                    if !part_id.is_empty() {
                        Some(part_id)
                    } else if !msg_id.is_empty() {
                        Some(msg_id)
                    } else {
                        None
                    }
                })
                .map(str::to_owned);
            let name = label(&part[tool_key]).unwrap_or("tool").to_owned();
            let is_question = name == "question";
            let mut call_ev = ActivityEvent::base(
                0,
                "tool_call",
                ts,
                rec_evidence("native", rec.clone(), "state.input"),
            );
            call_ev.message_id = Some(msg_id.to_owned());
            call_ev.name = Some(name.clone());
            call_ev.call_id = call_id.clone();
            call_ev.raw_input = decode_tool_input(state.get("input"));
            call_ev.usage = pending_usage.take();
            emitted.push(span.push_event(call_ev, is_question));

            if let Some(status @ ("completed" | "error")) = state["status"].as_str() {
                let failed = status == "error";
                let mut res_ev = ActivityEvent::base(
                    0,
                    "tool_result",
                    ts,
                    rec_evidence("native", rec.clone(), "state.status"),
                );
                res_ev.message_id = Some(msg_id.to_owned());
                res_ev.name = Some(name);
                res_ev.call_id = call_id;
                res_ev.raw_output = state.get(if failed { "error" } else { ok_key }).cloned();
                res_ev.result = Some(ToolResultOutcome {
                    status: if failed { "error" } else { "ok" },
                    evidence: rec_evidence("native", rec, "state.status"),
                });
                emitted.push(span.push_event(res_ev, false));
            }
        }
        _ => {}
    }
    false
}

fn oc_apply_assistant_tail(
    span: &mut SpanActivity,
    data: &Value,
    msg_id: &str,
    ts: Option<f64>,
    has_text: bool,
    emitted: &mut Vec<usize>,
) {
    let rec = format!("message:{msg_id}");
    let finish = label(&data["finish"])
        .or_else(|| label(&data["finishReason"]))
        .map(str::to_owned);
    let err_txt = opencode::error_text_from_value(data);
    let err_code = label(&data["error"]["name"])
        .or_else(|| label(&data["error"]["code"]))
        .or_else(|| {
            data["error"]["data"]["statusCode"]
                .as_i64()
                .map(|_| "")
                .filter(|s| !s.is_empty())
        })
        .map(str::to_owned)
        .or_else(|| {
            data["error"]["data"]["statusCode"]
                .as_i64()
                .map(|n| n.to_string())
        });

    if let Some(ref et) = err_txt {
        let kind = classify_error_kind(err_code.as_deref(), et);
        let ev_err = EventError {
            kind,
            message: et.clone(),
            code: err_code.clone(),
            evidence: rec_evidence("native", rec.clone(), "error"),
        };
        if !has_text {
            let mut ev = ActivityEvent::base(
                0,
                "assistant_message",
                ts,
                rec_evidence("native", rec.clone(), "error"),
            );
            ev.message_id = Some(msg_id.to_owned());
            ev.text = Some(et.clone());
            ev.error = Some(ev_err);
            emitted.push(span.push_event(ev, false));
        } else if let Some(&last_idx) = emitted.last() {
            span.events[last_idx].error = Some(ev_err);
        }
    }

    if let Some(&last_idx) = emitted.last() {
        span.events[last_idx].stop_reason = finish.clone();
    }

    if let Some(et) = err_txt {
        let kind = classify_error_kind(err_code.as_deref(), &et);
        span.set_native_terminal(Outcome {
            status: if kind == "user_interrupt" {
                "interrupted"
            } else {
                "failed"
            },
            evidence: rec_evidence("native", rec, "error"),
            stop_reason: finish,
            error: Some(NativeError {
                message: Some(et),
                code: err_code,
            }),
        });
        return;
    }

    if let Some(ref fin) = finish {
        match fin.as_str() {
            "stop" | "end_turn" | "end-turn" => {
                span.set_native_terminal(Outcome {
                    status: "completed",
                    evidence: rec_evidence("native", rec, "finish"),
                    stop_reason: Some(fin.clone()),
                    error: None,
                });
            }
            "aborted" | "cancelled" | "canceled" => {
                span.set_native_terminal(Outcome {
                    status: "interrupted",
                    evidence: rec_evidence("native", rec, "finish"),
                    stop_reason: Some(fin.clone()),
                    error: Some(NativeError {
                        message: Some(format!("Finished with {fin}")),
                        code: None,
                    }),
                });
            }
            "error" | "length" | "max_tokens" => {
                span.set_native_terminal(Outcome {
                    status: "failed",
                    evidence: rec_evidence("native", rec, "finish"),
                    stop_reason: Some(fin.clone()),
                    error: Some(NativeError {
                        message: Some(format!("Finished with {fin}")),
                        code: None,
                    }),
                });
            }
            "tool-calls" | "tool_calls" => {
                span.set_native_terminal(Outcome {
                    status: "in_progress",
                    evidence: rec_evidence("native", rec, "finish"),
                    stop_reason: Some(fin.clone()),
                    error: None,
                });
            }
            _ => {}
        }
    }
}

pub(super) fn read_opencode(id: &str, path: &Path) -> Result<ActivitySnapshot, ApiError> {
    let mut conn = opencode::connect_ro(path).map_err(unreadable)?;
    let tx = conn.transaction().map_err(unreadable)?;
    let fam = oc_family(&tx, id)?;

    let mut hash = DefaultHasher::new();
    path.hash(&mut hash);
    id.hash(&mut hash);

    let mut span = SpanActivity::new(true);
    match fam {
        OcFamily::V2 => {
            1u8.hash(&mut hash);
            let mut query = tx
                .prepare("SELECT id,type,data,time_created FROM session_message WHERE session_id=?1 ORDER BY seq,time_created,id")
                .map_err(unreadable)?;
            let mut rows = query.query([id]).map_err(unreadable)?;
            while let Some(row) = rows.next().map_err(unreadable)? {
                let row_id: String = row.get(0).map_err(unreadable)?;
                let role = row.get_ref(1).map_err(unreadable)?.as_str().unwrap_or("");
                let bytes = match row.get_ref(2).map_err(unreadable)? {
                    ValueRef::Text(b) | ValueRef::Blob(b) => b,
                    _ => continue,
                };
                row_id.hash(&mut hash);
                role.hash(&mut hash);
                bytes.hash(&mut hash);

                let Ok(data) = serde_json::from_slice::<Value>(bytes) else {
                    continue;
                };
                let ts = parse_json_timestamp(data["time"].get("created")).or_else(|| {
                    row.get::<_, f64>(3)
                        .ok()
                        .map(|t| if t > 1e12 { t / 1000.0 } else { t })
                });

                match role {
                    "user" => {
                        let source = match data["text"].as_str() {
                            Some(t) => t.to_owned(),
                            None => opencode::extract_v2_text(&data),
                        };
                        if !source.trim().is_empty() {
                            span.push_human_user(
                                ts,
                                Some(row_id.clone()),
                                source,
                                rec_evidence("native", format!("message:{row_id}"), "text"),
                            );
                        }
                    }
                    "assistant" => {
                        let mut pending_usage = oc_usage(&data, &format!("message:{row_id}"));
                        let mut emitted = Vec::new();
                        let mut has_text = false;
                        if let Some(parts) = data["content"]
                            .as_array()
                            .or_else(|| data["parts"].as_array())
                        {
                            for part in parts {
                                has_text |= oc_emit_part(
                                    &mut span,
                                    part,
                                    "assistant",
                                    &row_id,
                                    "",
                                    OcFamily::V2,
                                    ts,
                                    &mut pending_usage,
                                    &mut emitted,
                                );
                            }
                        } else if let Some(text) =
                            label(&data["content"]).or_else(|| label(&data["text"]))
                        {
                            has_text = true;
                            let mut ev = ActivityEvent::base(
                                0,
                                "assistant_message",
                                ts,
                                rec_evidence("native", format!("message:{row_id}"), "text"),
                            );
                            ev.message_id = Some(row_id.clone());
                            ev.text = Some(text.to_owned());
                            ev.usage = pending_usage.take();
                            emitted.push(span.push_event(ev, false));
                        }
                        oc_apply_assistant_tail(
                            &mut span,
                            &data,
                            &row_id,
                            ts,
                            has_text,
                            &mut emitted,
                        );
                    }
                    "compaction" => {
                        if let Some(summary) = label(&data["summary"]) {
                            let mut ev = ActivityEvent::base(
                                0,
                                "thinking",
                                ts,
                                rec_evidence("native", format!("message:{row_id}"), "summary"),
                            );
                            ev.message_id = Some(row_id);
                            ev.text = Some(summary.to_owned());
                            span.push_event(ev, false);
                        }
                    }
                    "idle" if data["outcome"].as_str() == Some("failed") => {
                        let msg = label(&data["message"])
                            .unwrap_or("OpenCode turn failed")
                            .to_owned();
                        span.push_lifecycle_terminal(
                            ts,
                            Outcome {
                                status: "failed",
                                evidence: rec_evidence(
                                    "native",
                                    format!("message:{row_id}"),
                                    "outcome",
                                ),
                                stop_reason: Some("failed".to_owned()),
                                error: Some(NativeError {
                                    message: Some(msg.clone()),
                                    code: None,
                                }),
                            },
                            Some(EventError {
                                kind: classify_error_kind(None, &msg),
                                message: msg,
                                code: None,
                                evidence: rec_evidence(
                                    "native",
                                    format!("message:{row_id}"),
                                    "outcome",
                                ),
                            }),
                        );
                    }
                    _ => {}
                }
            }
        }
        OcFamily::V1 => {
            2u8.hash(&mut hash);
            let mut msg_stmt = tx
                .prepare("SELECT id,data,time_created FROM message WHERE session_id=?1 ORDER BY time_created,id")
                .map_err(unreadable)?;
            let mut part_stmt = tx
                .prepare("SELECT id,data FROM part WHERE message_id=?1 ORDER BY id")
                .map_err(unreadable)?;
            let mut mrows = msg_stmt.query([id]).map_err(unreadable)?;
            while let Some(row) = mrows.next().map_err(unreadable)? {
                let msg_id: String = row.get(0).map_err(unreadable)?;
                let bytes = match row.get_ref(1).map_err(unreadable)? {
                    ValueRef::Text(b) | ValueRef::Blob(b) => b,
                    _ => continue,
                };
                msg_id.hash(&mut hash);
                bytes.hash(&mut hash);
                let Ok(data) = serde_json::from_slice::<Value>(bytes) else {
                    continue;
                };
                let role = data["role"].as_str().unwrap_or("");
                let ts = parse_json_timestamp(data["time"].get("created")).or_else(|| {
                    row.get::<_, f64>(2)
                        .ok()
                        .map(|t| if t > 1e12 { t / 1000.0 } else { t })
                });

                let mut pending_usage = (role == "assistant")
                    .then(|| oc_usage(&data, &format!("message:{msg_id}")))
                    .flatten();
                let mut emitted = Vec::new();
                let mut has_text = false;
                let mut user_texts = Vec::new();

                let mut prows = part_stmt.query([&msg_id]).map_err(unreadable)?;
                while let Some(prow) = prows.next().map_err(unreadable)? {
                    let part_id: String = prow.get(0).map_err(unreadable)?;
                    let pbytes = match prow.get_ref(1).map_err(unreadable)? {
                        ValueRef::Text(b) | ValueRef::Blob(b) => b,
                        _ => continue,
                    };
                    part_id.hash(&mut hash);
                    pbytes.hash(&mut hash);
                    let Ok(part) = serde_json::from_slice::<Value>(pbytes) else {
                        continue;
                    };
                    if role == "user" {
                        if part["synthetic"].as_bool() != Some(true)
                            && part["synthetic"].as_i64() != Some(1)
                            && part["type"].as_str() == Some("text")
                        {
                            if let Some(t) = label(&part["text"]) {
                                user_texts.push(t.to_owned());
                            }
                        }
                    } else {
                        has_text |= oc_emit_part(
                            &mut span,
                            &part,
                            role,
                            &msg_id,
                            &part_id,
                            OcFamily::V1,
                            ts,
                            &mut pending_usage,
                            &mut emitted,
                        );
                    }
                }
                if role == "user" && !user_texts.is_empty() {
                    span.push_human_user(
                        ts,
                        Some(msg_id.clone()),
                        user_texts.join("\n\n"),
                        rec_evidence("native", format!("message:{msg_id}"), "part.text"),
                    );
                } else if role == "assistant" {
                    oc_apply_assistant_tail(&mut span, &data, &msg_id, ts, has_text, &mut emitted);
                }
            }
        }
    }
    tx.commit().map_err(unreadable)?;

    let (events, turns) = span.finish();
    Ok(finish_snapshot(
        "opencode",
        id,
        hash.finish(),
        events,
        turns,
    ))
}

// ---------------------------------------------------------------------------
// Cursor (SQLite `store.db` WAL-visible transaction + `prompt_history.json` fallback)
// ---------------------------------------------------------------------------

fn cursor_user_text(data: &Value) -> Option<String> {
    if data["role"].as_str() != Some("user") {
        return None;
    }
    let content = data.get("content")?;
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
            .filter(|t| !t.is_empty())
            .collect::<Vec<_>>()
            .join("\n")
    };
    if raw
        .trim_start()
        .starts_with("[Previous conversation summary]:")
    {
        return None;
    }
    let extracted = if let Some((_, suffix)) = raw.split_once("<user_query>") {
        let (query, _) = suffix.split_once("</user_query>")?;
        query
    } else {
        if raw.chars().take(80).any(|ch| ch == '<') {
            return None;
        }
        &raw
    };
    let trimmed = extracted.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

fn push_cursor_result(
    span: &mut SpanActivity,
    rowid: i64,
    call_id: Option<String>,
    output: Option<Value>,
) {
    let rec = format!("rowid:{rowid}");
    let result = output
        .as_ref()
        .and_then(|v| v["isError"].as_bool())
        .map(|failed| ToolResultOutcome {
            status: if failed { "error" } else { "ok" },
            evidence: rec_evidence("native", rec.clone(), "result.isError"),
        });
    let mut ev = ActivityEvent::base(
        0,
        "tool_result",
        None,
        rec_evidence("native", rec, "content"),
    );
    ev.call_id = call_id;
    ev.raw_output = output;
    ev.result = result;
    span.push_event(ev, false);
}

fn cursor_store_snapshot(
    store_path: &Path,
    span: &mut SpanActivity,
    hash: &mut DefaultHasher,
) -> Result<(), ApiError> {
    let mut conn = cursor::connect_ro(store_path).map_err(unreadable)?;
    let tx = conn.transaction().map_err(unreadable)?;
    let mut stmt = tx
        .prepare("SELECT rowid, data FROM blobs WHERE substr(data,1,1)=X'7B' ORDER BY rowid")
        .map_err(unreadable)?;
    let mut rows = stmt.query([]).map_err(unreadable)?;

    struct HeldResult {
        rowid: i64,
        call_id: Option<String>,
        output: Option<Value>,
    }
    let mut seen_calls = HashSet::new();
    let mut held: Vec<Option<HeldResult>> = Vec::new();
    let mut by_id: HashMap<String, usize> = HashMap::new();

    while let Some(row) = rows.next().map_err(unreadable)? {
        let rowid: i64 = row.get(0).map_err(unreadable)?;
        let raw = row
            .get_ref(1)
            .and_then(|r| r.as_blob().map_err(Into::into))
            .map_err(unreadable)?;
        rowid.hash(hash);
        raw.hash(hash);
        let Ok(data) = serde_json::from_slice::<Value>(raw) else {
            continue;
        };
        let rec = format!("rowid:{rowid}");
        match data["role"].as_str() {
            Some("user") => {
                if let Some(text) = cursor_user_text(&data) {
                    span.push_human_user(None, None, text, rec_evidence("native", rec, "content"));
                }
            }
            Some("assistant") => {
                if let Some(parts) = data["content"].as_array() {
                    for part in parts {
                        match part["type"].as_str() {
                            Some("thinking" | "reasoning") => {
                                if let Some(t) =
                                    label(&part["text"]).or_else(|| label(&part["thinking"]))
                                {
                                    let mut ev = ActivityEvent::base(
                                        0,
                                        "thinking",
                                        None,
                                        rec_evidence("native", rec.clone(), "content"),
                                    );
                                    ev.text = Some(t.to_owned());
                                    span.push_event(ev, false);
                                }
                            }
                            Some("text") => {
                                if let Some(t) = label(&part["text"]) {
                                    let mut ev = ActivityEvent::base(
                                        0,
                                        "assistant_message",
                                        None,
                                        rec_evidence("native", rec.clone(), "content"),
                                    );
                                    ev.text = Some(t.to_owned());
                                    span.push_event(ev, false);
                                }
                            }
                            Some("tool-call") => {
                                let call_id = label(&part["toolCallId"]).map(str::to_owned);
                                let name = label(&part["toolName"]).unwrap_or("tool").to_owned();
                                let is_question = name == "ask_question"
                                    || name == "cursor/ask_question"
                                    || name.ends_with("/ask_question");
                                let mut ev = ActivityEvent::base(
                                    0,
                                    "tool_call",
                                    None,
                                    rec_evidence("native", rec.clone(), "content"),
                                );
                                ev.name = Some(name);
                                ev.call_id = call_id.clone();
                                ev.raw_input = decode_tool_input(part.get("args"));
                                span.push_event(ev, is_question);

                                if let Some(cid) = call_id {
                                    if let Some(index) = by_id.remove(&cid) {
                                        if let Some(hr) = held.get_mut(index).and_then(Option::take)
                                        {
                                            push_cursor_result(
                                                span, hr.rowid, hr.call_id, hr.output,
                                            );
                                        }
                                    }
                                    seen_calls.insert(cid);
                                }
                            }
                            _ => {}
                        }
                    }
                } else if let Some(t) = label(&data["content"]) {
                    let mut ev = ActivityEvent::base(
                        0,
                        "assistant_message",
                        None,
                        rec_evidence("native", rec, "content"),
                    );
                    ev.text = Some(t.to_owned());
                    span.push_event(ev, false);
                }
            }
            Some("tool") => {
                for part in data["content"].as_array().into_iter().flatten() {
                    if part["type"].as_str() != Some("tool-result") {
                        continue;
                    }
                    let call_id = label(&part["toolCallId"]).map(str::to_owned);
                    let output = part.get("result").cloned();
                    if let Some(cid) = call_id.as_ref().filter(|i| !seen_calls.contains(*i)) {
                        if let Some(prev_idx) = by_id.insert(cid.clone(), held.len()) {
                            held[prev_idx] = None;
                        }
                        held.push(Some(HeldResult {
                            rowid,
                            call_id: Some(cid.clone()),
                            output,
                        }));
                    } else {
                        push_cursor_result(span, rowid, call_id, output);
                    }
                }
            }
            _ => {}
        }
    }
    for hr in held.into_iter().flatten() {
        push_cursor_result(span, hr.rowid, hr.call_id, hr.output);
    }
    drop(rows);
    drop(stmt);
    tx.commit().map_err(unreadable)?;
    Ok(())
}

pub(super) fn read_cursor(id: &str, path: &Path) -> Result<ActivitySnapshot, ApiError> {
    let (dir, store) = cursor::history_paths(path);
    let mut hash = DefaultHasher::new();
    path.hash(&mut hash);
    id.hash(&mut hash);

    let mut span = SpanActivity::new(true);
    match cursor_store_snapshot(&store, &mut span, &mut hash) {
        Ok(()) => {
            if span.events.is_empty() {
                let prompts = cursor::prompt_history(&dir);
                for (idx, text) in prompts.into_iter().rev().enumerate() {
                    text.hash(&mut hash);
                    span.push_human_user(
                        None,
                        None,
                        text,
                        rec_evidence("native", format!("prompt:{}", idx + 1), "prompt_history"),
                    );
                }
            }
        }
        Err(err) => {
            let prompts = cursor::prompt_history(&dir);
            if prompts.is_empty() {
                return Err(err);
            }
            span = SpanActivity::new(true);
            for (idx, text) in prompts.into_iter().rev().enumerate() {
                text.hash(&mut hash);
                span.push_human_user(
                    None,
                    None,
                    text,
                    rec_evidence("native", format!("prompt:{}", idx + 1), "prompt_history"),
                );
            }
        }
    }

    let (events, turns) = span.finish();
    Ok(finish_snapshot("cursor", id, hash.finish(), events, turns))
}

#[cfg(test)]
mod tests {
    use super::super::read_activity;
    use rusqlite::Connection;
    use serde_json::{json, Value};

    fn tmp_dir(tag: &str) -> std::path::PathBuf {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "sesskit-act-rt-{tag}-{}-{nonce}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn opencode_v2_wal_and_cursor_sqlite_activity_snapshots() {
        let dir = tmp_dir("sqlite");
        let oc_db = dir.join("opencode.db");
        let writer = Connection::open(&oc_db).unwrap();
        writer
            .execute_batch(
                "PRAGMA journal_mode=WAL;
                 CREATE TABLE session_v2 (id TEXT PRIMARY KEY, title TEXT, directory TEXT, parent_id TEXT, time_updated INTEGER);
                 CREATE TABLE session_message (id TEXT PRIMARY KEY, session_id TEXT, seq INTEGER, type TEXT, data TEXT, time_created INTEGER);",
            )
            .unwrap();
        writer
            .execute(
                "INSERT INTO session_v2 VALUES ('ses_oc1', 'Title', '/tmp', NULL, 1796000000000)",
                [],
            )
            .unwrap();
        writer
            .execute(
                "INSERT INTO session_message VALUES ('m1', 'ses_oc1', 1, 'user', ?1, 1796000001000)",
                [json!({"text": "Fix bug [session-control run=run_abc123 message=initial]"}).to_string()],
            )
            .unwrap();
        writer
            .execute(
                "INSERT INTO session_message VALUES ('m2', 'ses_oc1', 2, 'assistant', ?1, 1796000002000)",
                [json!({
                    "modelID": "claude-sonnet-4-5",
                    "tokens": {"input": 120, "output": 40, "cache": {"read": 10, "write": 5}},
                    "finish": "tool-calls",
                    "parts": [{"type": "tool", "id": "q1", "name": "question", "state": {"status": "running", "input": {"questions": []}}}]
                })
                .to_string()],
            )
            .unwrap();
        let snap1: Value =
            serde_json::to_value(read_activity("opencode", "ses_oc1", &oc_db).unwrap()).unwrap();
        assert_eq!(snap1["turns"][0]["outcome"]["status"], "awaiting_input");
        assert_eq!(snap1["events"][1]["interaction"]["resolution"], "pending");

        writer
            .execute(
                "UPDATE session_message SET data=?1 WHERE id='m2'",
                [json!({
                    "modelID": "claude-sonnet-4-5",
                    "tokens": {"input": 120, "output": 40, "cache": {"read": 10, "write": 5}},
                    "finish": "tool-calls",
                    "parts": [{"type": "tool", "id": "q1", "name": "question", "state": {"status": "completed", "input": {"questions": []}, "content": "yes"}}]
                })
                .to_string()],
            )
            .unwrap();
        writer
            .execute(
                "INSERT INTO session_message VALUES ('m3', 'ses_oc1', 3, 'assistant', ?1, 1796000003000)",
                [json!({
                    "modelID": "claude-sonnet-4-5",
                    "tokens": {"input": 150, "output": 30},
                    "finish": "stop",
                    "parts": [{"type": "text", "text": "All fixed"}]
                })
                .to_string()],
            )
            .unwrap();
        let snap2: Value =
            serde_json::to_value(read_activity("opencode", "ses_oc1", &oc_db).unwrap()).unwrap();
        assert_ne!(snap1["revision"], snap2["revision"]);
        assert_eq!(snap2["turns"][0]["outcome"]["status"], "completed");
        assert_eq!(snap2["turns"][0]["outcome"]["evidence"]["origin"], "native");
        assert_eq!(snap2["turns"][0]["outcome"]["stop_reason"], "stop");
        assert_eq!(snap2["events"][1]["interaction"]["resolution"], "answered");
        drop(writer);

        let cur_dir = dir.join("cursor_chat");
        std::fs::create_dir_all(&cur_dir).unwrap();
        let cur_db = cur_dir.join("store.db");
        let cconn = Connection::open(&cur_db).unwrap();
        cconn
            .execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE blobs(data BLOB);")
            .unwrap();
        for blob in [
            json!({"role": "user", "content": "<user_query>Inspect repo [session-control run=run_abc123 message=initial]</user_query>"}),
            json!({"role": "tool", "content": [{"type": "tool-result", "toolCallId": "c1", "result": {"isError": false, "output": "ok"}}]}),
            json!({"role": "assistant", "content": [
                {"type": "reasoning", "text": "thinking"},
                {"type": "tool-call", "toolCallId": "c1", "toolName": "read", "args": "{\"p\":1}"},
                {"type": "text", "text": "Inspection complete"}
            ]}),
        ] {
            cconn
                .execute(
                    "INSERT INTO blobs VALUES (?1)",
                    [blob.to_string().as_bytes()],
                )
                .unwrap();
        }
        let csnap: Value =
            serde_json::to_value(read_activity("cursor", "cur-1", &cur_db).unwrap()).unwrap();
        assert_eq!(csnap["turns"][0]["outcome"]["status"], "completed");
        assert_eq!(
            csnap["turns"][0]["outcome"]["evidence"]["origin"],
            "inferred"
        );
        let kinds: Vec<&str> = csnap["events"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["type"].as_str().unwrap())
            .collect();
        assert_eq!(
            kinds,
            [
                "user_message",
                "thinking",
                "tool_call",
                "tool_result",
                "assistant_message"
            ]
        );
        assert_eq!(csnap["events"][3]["result"]["status"], "ok");
        drop(cconn);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
