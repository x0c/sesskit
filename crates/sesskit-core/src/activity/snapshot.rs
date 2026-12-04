//! Versioned, read-only activity snapshots (`sesskit.activity/v1`).
//! Source-specific boundaries remain in runtime adapters.

use std::collections::hash_map::DefaultHasher;
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::io::Read;
use std::path::Path;

use serde::Serialize;
use serde_json::Value;

use crate::parsers::codex;
use crate::transcript::{visit_codex_rows, TranscriptEvent};
use crate::{ApiError, EXIT_ERROR};

#[path = "runtimes.rs"]
mod runtimes;

pub const ACTIVITY_SCHEMA: &str = "sesskit.activity/v1";

#[derive(Serialize)]
pub struct ActivitySnapshot {
    pub(super) schema: &'static str,
    pub(super) runtime: &'static str,
    pub(super) id: String,
    pub(super) state: &'static str,
    pub(super) revision: String,
    pub(super) events: Vec<ActivityEvent>,
    pub(super) turns: Vec<Turn>,
}

impl ActivitySnapshot {
    pub(crate) fn invariants_hold(&self) -> bool {
        let contiguous = self
            .events
            .iter()
            .enumerate()
            .all(|(idx, ev)| ev.seq == idx + 1);
        let len = self.events.len();
        let valid_turns = self.turns.iter().all(|t| {
            t.start_seq >= 1
                && t.start_seq <= t.end_seq
                && t.end_seq <= len
                && matches!(
                    t.outcome.status,
                    "in_progress"
                        | "awaiting_input"
                        | "completed"
                        | "failed"
                        | "interrupted"
                        | "rejected"
                        | "unknown"
                )
        });
        contiguous && valid_turns && !self.revision.is_empty()
    }
}

#[derive(Serialize)]
pub(super) struct ActivityEvent {
    pub(super) seq: usize,
    #[serde(rename = "type")]
    pub(super) kind: &'static str,
    pub(super) ts: Option<f64>,
    pub(super) turn_id: Option<String>,
    pub(super) message_id: Option<String>,
    pub(super) origin: Option<&'static str>,
    pub(super) evidence: Evidence,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) call_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) stop_reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) raw_input: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) raw_output: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) result: Option<ToolResultOutcome>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) error: Option<EventError>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) usage: Option<Usage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) interaction: Option<Interaction>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) terminal: Option<Outcome>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) turn_link: Option<&'static str>,
}

impl ActivityEvent {
    pub(super) fn base(
        seq: usize,
        kind: &'static str,
        ts: Option<f64>,
        evidence: Evidence,
    ) -> Self {
        Self {
            seq,
            kind,
            ts,
            turn_id: None,
            message_id: None,
            origin: None,
            evidence,
            text: None,
            name: None,
            call_id: None,
            stop_reason: None,
            raw_input: None,
            raw_output: None,
            result: None,
            error: None,
            usage: None,
            interaction: None,
            terminal: None,
            turn_link: None,
        }
    }
}

#[derive(Clone, Serialize)]
pub(super) struct Evidence {
    pub(super) origin: &'static str,
    pub(super) record: Option<String>,
    pub(super) field: &'static str,
}

#[derive(Serialize)]
pub(super) struct Turn {
    // This ID is native when present; ranges, not generated pseudo-IDs,
    // identify provisional turns within a revision.
    pub(super) turn_id: Option<String>,
    pub(super) start_seq: usize,
    pub(super) end_seq: usize,
    pub(super) outcome: Outcome,
}

#[derive(Clone, Serialize)]
pub(super) struct Outcome {
    pub(super) status: &'static str,
    pub(super) evidence: Evidence,
    pub(super) stop_reason: Option<String>,
    pub(super) error: Option<NativeError>,
}

#[derive(Clone, Serialize)]
pub(super) struct NativeError {
    pub(super) message: Option<String>,
    pub(super) code: Option<String>,
}

#[derive(Clone, Serialize)]
pub(super) struct EventError {
    pub(super) kind: &'static str,
    pub(super) message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) code: Option<String>,
    pub(super) evidence: Evidence,
}

#[derive(Clone, Serialize)]
pub(super) struct ToolResultOutcome {
    pub(super) status: &'static str,
    pub(super) evidence: Evidence,
}

#[derive(Clone, Serialize)]
pub(super) struct Usage {
    pub(super) model: Option<String>,
    pub(super) input_tokens: Option<u64>,
    pub(super) output_tokens: Option<u64>,
    pub(super) cache_read_tokens: Option<u64>,
    pub(super) cache_write_tokens: Option<u64>,
    pub(super) evidence: Evidence,
}

#[derive(Clone, Serialize)]
pub(super) struct Interaction {
    pub(super) purpose: &'static str,
    pub(super) resolution: &'static str,
    pub(super) request_id: Option<String>,
    pub(super) evidence: Evidence,
}

pub(super) fn label(value: &Value) -> Option<&str> {
    value.as_str().map(str::trim).filter(|s| !s.is_empty())
}

pub(super) fn line_evidence(origin: &'static str, line: usize, field: &'static str) -> Evidence {
    Evidence {
        origin,
        record: Some(format!("line:{line}")),
        field,
    }
}

pub(super) fn classify_error_kind(code: Option<&str>, message: &str) -> &'static str {
    let code_low = code.unwrap_or("").to_ascii_lowercase();
    let msg_low = message.to_ascii_lowercase();
    let has = |needle: &str| code_low.contains(needle) || msg_low.contains(needle);

    if has("usage_limit")
        || has("insufficient_quota")
        || has("quota")
        || has("session limit")
        || has("insufficient credit")
        || has("billing")
    {
        "quota_exhausted"
    } else if has("rate_limit") || has("rate limit") || has("too many requests") || has("429") {
        "rate_limited"
    } else if has("authentication")
        || has("unauthorized")
        || has("invalid_api_key")
        || has("forbidden")
        || code_low == "401"
        || code_low == "403"
    {
        "auth"
    } else if has("context_length")
        || has("context_window")
        || has("context overflow")
        || has("prompt is too long")
        || has("max_tokens")
    {
        "context_length"
    } else if has("overloaded") || code_low == "529" || code_low == "503" {
        "provider_overloaded"
    } else if has("policy") || has("content_filter") || has("safety") {
        "policy_blocked"
    } else if has("interrupted") || has("aborted") || has("cancelled") || has("canceled") {
        "user_interrupt"
    } else if has("timed out") || has("timeout") || has("deadline exceeded") {
        "timeout"
    } else if has("provider")
        || has("api_error")
        || has("apierror")
        || code_low == "500"
        || code_low == "502"
    {
        "provider_error"
    } else {
        "unknown"
    }
}

pub(super) fn finish_snapshot(
    runtime: &'static str,
    id: &str,
    revision_hash: u64,
    events: Vec<ActivityEvent>,
    turns: Vec<Turn>,
) -> ActivitySnapshot {
    let state = if events.is_empty() {
        "empty"
    } else {
        "available"
    };
    ActivitySnapshot {
        schema: ACTIVITY_SCHEMA,
        runtime,
        id: id.to_owned(),
        state,
        revision: format!("{revision_hash:016x}"),
        events,
        turns,
    }
}

/// Capture the opened file length once and truncate to the last committed newline.
pub(super) fn read_committed_jsonl(path: &Path, id: &str) -> Result<(Vec<u8>, u64), ApiError> {
    let mut file = std::fs::File::open(path).map_err(unreadable)?;
    let before = file.metadata().map_err(unreadable)?;
    let len = before.len();
    let mut bytes = Vec::new();
    (&mut file)
        .take(len)
        .read_to_end(&mut bytes)
        .map_err(unreadable)?;
    let after = file.metadata().map_err(unreadable)?;
    if bytes.len() as u64 != len
        || after.len() != len
        || before.modified().ok() != after.modified().ok()
    {
        return Err(ApiError::new(
            "history_changed",
            "history changed during activity read",
            EXIT_ERROR,
        ));
    }
    bytes.truncate(
        bytes
            .iter()
            .rposition(|b| *b == b'\n')
            .map_or(0, |at| at + 1),
    );
    let mut hash = DefaultHasher::new();
    path.hash(&mut hash);
    id.hash(&mut hash);
    bytes.hash(&mut hash);
    Ok((bytes, hash.finish()))
}

pub(super) fn unreadable(error: impl std::fmt::Display) -> ApiError {
    ApiError::not_found(format!("cannot read activity history: {error}"))
}

impl Outcome {
    fn in_progress(origin: &'static str, line: usize, field: &'static str) -> Self {
        Self {
            status: "in_progress",
            evidence: line_evidence(origin, line, field),
            stop_reason: None,
            error: None,
        }
    }

    fn terminal(status: &'static str, payload: &Value, line: usize) -> Self {
        let explicit_error = codex::task_complete_error_text(payload);
        let error = (status != "completed").then(|| NativeError {
            message: explicit_error.or_else(|| {
                label(&payload["message"])
                    .or_else(|| label(&payload["reason"]))
                    .map(str::to_owned)
            }),
            code: label(&payload["error"]["code"])
                .or_else(|| label(&payload["codex_error_info"]))
                .or_else(|| label(&payload["error"]["codex_error_info"]))
                .map(str::to_owned),
        });
        Self {
            status,
            evidence: line_evidence("native", line, "payload.type"),
            stop_reason: label(&payload["reason"]).map(str::to_owned),
            error,
        }
    }
}

#[derive(Default)]
struct CodexActivity {
    events: Vec<ActivityEvent>,
    turns: Vec<Turn>,
    active: Option<usize>,
    pending_questions: HashMap<String, usize>,
}

impl CodexActivity {
    fn start(&mut self, id: Option<&str>, outcome: Outcome) {
        let start = self.events.len() + 1;
        self.turns.push(Turn {
            turn_id: id.map(str::to_owned),
            start_seq: start,
            end_seq: start - 1,
            outcome,
        });
        self.active = Some(self.turns.len() - 1);
        self.pending_questions.clear();
    }

    fn row(&mut self, line: usize, entry: &Value, events: Vec<TranscriptEvent>) -> bool {
        let payload = &entry["payload"];
        let id = label(&payload["turn_id"]);
        let start = codex::turn::is_start(entry);
        let end = codex::turn::terminal_kind(entry);
        let is_human = events.iter().any(|e| e.event_type == "user_message");
        if start {
            let outcome = Outcome::in_progress("native", line, "payload.type");
            if let Some(active) = self.active.filter(|&i| {
                let t = &self.turns[i];
                t.outcome.status == "in_progress"
                    && ((t.turn_id.is_none() && t.outcome.evidence.origin == "inferred")
                        || (id.is_some() && t.turn_id.as_deref() == id))
            }) {
                self.turns[active].turn_id = id.map(str::to_owned);
                self.turns[active].outcome = outcome;
            } else {
                self.start(id, outcome);
            }
        } else if is_human
            && self.active.is_none_or(|i| {
                let t = &self.turns[i];
                t.outcome.status != "in_progress"
                    || t.turn_id.as_deref().zip(id).is_some_and(|(a, b)| a != b)
            })
        {
            self.start(id, Outcome::in_progress("inferred", line, "user_message"));
        }

        let active = self.active.filter(|&i| {
            let t = &self.turns[i];
            if !matches!(t.outcome.status, "in_progress" | "awaiting_input") {
                return false;
            }
            let bound = t.turn_id.as_deref();
            if end.is_some() {
                return bound == id;
            }
            !bound.zip(id).is_some_and(|(a, b)| a != b)
        });
        let turn_id = active
            .and_then(|i| self.turns[i].turn_id.clone())
            .or_else(|| id.map(str::to_owned));
        let native_message_id = (entry["type"] == "response_item" && payload["type"] == "message")
            .then(|| label(&payload["id"]))
            .flatten();
        if start {
            self.lifecycle(
                line,
                entry,
                turn_id.clone(),
                "turn_start",
                None,
                None,
                active.is_some(),
            );
        }
        let terminal_outcome = end.map(|status| Outcome::terminal(status, payload, line));
        let terminal_event_error = terminal_outcome.as_ref().and_then(|out| {
            let err = out.error.as_ref()?;
            let msg = err.message.clone().or_else(|| err.code.clone())?;
            let kind = if out.status == "interrupted" {
                "user_interrupt"
            } else {
                classify_error_kind(err.code.as_deref(), &msg)
            };
            Some(EventError {
                kind,
                message: msg,
                code: err.code.clone(),
                evidence: line_evidence("native", line, "payload"),
            })
        });

        let visible = end.is_none() || (end == Some("completed") && active.is_some());
        let mut attached_error_to_text = false;
        if visible {
            for atom in events {
                let seq = self.events.len() + 1;
                let call_id = atom.call_id.or(atom.id);
                let mut ev = ActivityEvent::base(
                    seq,
                    atom.event_type,
                    atom.ts,
                    line_evidence("native", line, "payload"),
                );
                ev.turn_id = turn_id.clone();
                ev.message_id = native_message_id.map(str::to_owned);
                ev.origin = (atom.event_type == "user_message").then_some("human");
                ev.text = atom.text;
                ev.name = atom.name;
                ev.call_id = call_id.clone();
                ev.raw_input = atom.input;
                ev.raw_output = atom.output;
                ev.turn_link = Some(if active.is_some() {
                    "attached"
                } else {
                    "unassigned"
                });

                if ev.kind == "tool_call" && ev.name.as_deref() == Some("request_user_input") {
                    ev.interaction = Some(Interaction {
                        purpose: "question",
                        resolution: "pending",
                        request_id: call_id.clone(),
                        evidence: line_evidence("native", line, "payload.name"),
                    });
                    if let Some(cid) = call_id {
                        self.pending_questions.insert(cid, seq - 1);
                    }
                } else if ev.kind == "tool_result" {
                    if let Some(cid) = call_id.as_deref() {
                        if let Some(q_idx) = self.pending_questions.remove(cid) {
                            let answered = ev
                                .raw_output
                                .as_ref()
                                .and_then(|v| {
                                    v.as_str()
                                        .and_then(|s| serde_json::from_str::<Value>(s).ok())
                                        .or_else(|| Some(v.clone()))
                                })
                                .is_some_and(|v| v.get("answers").is_some());
                            if let Some(inter) = self.events[q_idx].interaction.as_mut() {
                                inter.resolution = if answered { "answered" } else { "unknown" };
                            }
                        }
                    }
                }
                if ev.kind == "assistant_message"
                    && terminal_event_error.is_some()
                    && active.is_some()
                {
                    ev.error = terminal_event_error.clone();
                    attached_error_to_text = true;
                }
                self.events.push(ev);
            }
        }
        if let Some(outcome) = terminal_outcome {
            let lifecycle_err = (!attached_error_to_text && active.is_some())
                .then(|| terminal_event_error.clone())
                .flatten();
            self.lifecycle(
                line,
                entry,
                turn_id,
                "turn_end",
                Some(outcome.clone()),
                lifecycle_err,
                active.is_some(),
            );
            if let Some(i) = active {
                self.turns[i].outcome = outcome;
                self.active = None;
                self.pending_questions.clear();
            }
        }
        if let Some(i) = active {
            self.turns[i].end_seq = self.events.len();
            if self.active == Some(i) {
                if !self.pending_questions.is_empty() {
                    self.turns[i].outcome.status = "awaiting_input";
                    self.turns[i].outcome.evidence = line_evidence("native", line, "payload.name");
                } else if self.turns[i].outcome.status == "awaiting_input" {
                    self.turns[i].outcome.status = "in_progress";
                }
            }
        }
        visible
    }

    #[allow(clippy::too_many_arguments)]
    fn lifecycle(
        &mut self,
        line: usize,
        entry: &Value,
        turn_id: Option<String>,
        kind: &'static str,
        terminal: Option<Outcome>,
        error: Option<EventError>,
        attached: bool,
    ) {
        let mut ev = ActivityEvent::base(
            self.events.len() + 1,
            kind,
            crate::parsers::parse_json_timestamp(entry.get("timestamp")),
            line_evidence("native", line, "payload.type"),
        );
        ev.turn_id = turn_id;
        ev.terminal = terminal;
        ev.error = error;
        ev.turn_link = Some(if attached { "attached" } else { "unassigned" });
        self.events.push(ev);
    }
}

/// Read an activity snapshot from an explicitly selected history. A revision
/// identifies committed source bytes in this build; it is not a cursor or a
/// persistent generation and cannot establish continuity after a rewrite.
pub fn read_activity(runtime: &str, id: &str, path: &Path) -> Result<ActivitySnapshot, ApiError> {
    if id.trim().is_empty() {
        return Err(ApiError::usage(
            "activity requires a full native session ID",
        ));
    }
    match runtime {
        "codex" => {
            let (bytes, hash) = read_committed_jsonl(path, id)?;
            let mut activity = CodexActivity::default();
            visit_codex_rows(&bytes, |line, entry, events| {
                activity.row(line, entry, events)
            });
            Ok(finish_snapshot(
                "codex",
                id,
                hash,
                activity.events,
                activity.turns,
            ))
        }
        "claude" => runtimes::read_claude(id, path),
        "pi" => runtimes::read_pi(id, path),
        "antigravity" => runtimes::read_antigravity(id, path),
        "opencode" => runtimes::read_opencode(id, path),
        "cursor" => runtimes::read_cursor(id, path),
        _ => Err(ApiError::new(
            "unsupported",
            format!("activity snapshots are not available for {runtime}"),
            EXIT_ERROR,
        )),
    }
}
