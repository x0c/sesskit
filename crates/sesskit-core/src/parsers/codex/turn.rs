//! Codex rollout turn evidence, shared by listing, replay and incremental follow.

use serde_json::{json, Value};

use crate::models::{status_label, STATUS_ABORTED, STATUS_DONE, STATUS_NONE, STATUS_PENDING};

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Status {
    #[default]
    Unknown,
    Prompt,
    Started,
    Completed,
    Aborted,
}

#[derive(Default)]
pub(crate) struct TurnState {
    status: Status,
    turn_id: Option<String>,
    bound_turn: bool,
}

impl TurnState {
    /// Returns false for terminal evidence belonging to a different known turn.
    pub(crate) fn observe(
        &mut self,
        entry: &Value,
        human_text: bool,
        assistant_text: bool,
    ) -> bool {
        let payload = &entry["payload"];
        let id = payload["turn_id"].as_str().filter(|id| !id.is_empty());
        let native = (entry["type"].as_str() == Some("event_msg"))
            .then(|| payload["type"].as_str())
            .flatten();
        if matches!(native, Some("task_started" | "turn_started")) {
            self.status = Status::Started;
            self.turn_id = id.map(str::to_owned);
            self.bound_turn = id.is_some();
        } else if human_text {
            if self.status != Status::Started || self.other_turn(id) {
                self.status = Status::Prompt;
                self.turn_id = id.map(str::to_owned);
                self.bound_turn = id.is_some();
            }
        } else if matches!(native, Some("task_complete" | "turn_aborted" | "error")) {
            if self.bound_turn && self.other_turn(id) {
                return false;
            }
            if let Some(id) = id {
                self.turn_id = Some(id.to_owned());
            }
            self.status = if terminal_kind(entry) == Some("completed") {
                Status::Completed
            } else {
                Status::Aborted
            };
        } else if assistant_text
            && (self.status == Status::Prompt
                || (!self.bound_turn && self.status != Status::Started))
        {
            // Unbound text cannot extend earlier terminal evidence to a new
            // turn. An observed native start still keeps its turn pending.
            self.status = Status::Unknown;
            self.turn_id = None;
            self.bound_turn = false;
        }
        true
    }

    fn other_turn(&self, id: Option<&str>) -> bool {
        self.turn_id
            .as_deref()
            .zip(id)
            .is_some_and(|(known, seen)| known != seen)
    }

    pub(crate) fn status_tag(&self) -> &'static str {
        match self.status {
            Status::Unknown => STATUS_NONE,
            Status::Prompt | Status::Started => STATUS_PENDING,
            Status::Completed => STATUS_DONE,
            Status::Aborted => STATUS_ABORTED,
        }
    }

    pub(crate) fn outcome(&self) -> Value {
        let origin = match self.status {
            Status::Unknown => "unknown",
            Status::Prompt => "inferred",
            Status::Started | Status::Completed | Status::Aborted => "native",
        };
        let mut outcome =
            json!({"status": status_label(self.status_tag()), "evidence": {"origin": origin}});
        if let Some(id) = &self.turn_id {
            outcome["turn_id"] = id.as_str().into();
        }
        outcome
    }
}

pub(crate) fn is_start(entry: &Value) -> bool {
    entry["type"] == "event_msg"
        && matches!(
            entry["payload"]["type"].as_str(),
            Some("task_started" | "turn_started")
        )
}

pub(crate) fn terminal_kind(entry: &Value) -> Option<&'static str> {
    if entry["type"] != "event_msg" {
        return None;
    }
    let payload = &entry["payload"];
    match payload["type"].as_str()? {
        "task_complete" if !has_error(payload.get("error")) => Some("completed"),
        "task_complete" | "error" => Some("failed"),
        "turn_aborted" => Some("interrupted"),
        _ => None,
    }
}

fn has_error(error: Option<&Value>) -> bool {
    match error {
        None | Some(Value::Null | Value::Bool(false)) => false,
        Some(Value::String(text)) => !text.trim().is_empty(),
        Some(Value::Object(fields)) => !fields.is_empty(),
        Some(Value::Array(items)) => !items.is_empty(),
        Some(_) => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(kind: &str, id: &str) -> Value {
        json!({"type":"event_msg","payload":{"type":kind,"turn_id":id}})
    }

    #[test]
    fn late_terminal_record_does_not_finish_the_active_turn() {
        let mut turn = TurnState::default();
        turn.observe(&record("task_started", "first"), false, false);
        turn.observe(&record("task_complete", "first"), false, false);
        assert_eq!(turn.status_tag(), STATUS_DONE);
        turn.observe(&record("task_started", "next"), false, false);
        assert!(!turn.observe(&record("task_complete", "first"), false, false));
        assert!(!turn.observe(&record("turn_aborted", "first"), false, false));
        assert_eq!(turn.status_tag(), STATUS_PENDING);
        assert_eq!(turn.outcome()["turn_id"], "next");
        let mut failed = record("task_complete", "next");
        failed["payload"]["error"] = json!({"code":"overloaded"});
        assert!(turn.observe(&failed, false, false));
        assert_eq!(turn.status_tag(), STATUS_ABORTED);
        assert_eq!(turn.outcome()["evidence"]["origin"], "native");
    }

    #[test]
    fn unbound_legacy_terminals_and_inferred_prompts_keep_their_evidence() {
        let mut turn = TurnState::default();
        turn.observe(&record("user_message", ""), true, false);
        assert_eq!(turn.status_tag(), STATUS_PENDING);
        assert_eq!(turn.outcome()["evidence"]["origin"], "inferred");
        turn.observe(&record("agent_message", ""), false, true);
        assert_eq!(turn.status_tag(), STATUS_NONE);
        assert!(turn.observe(&record("task_complete", "first"), false, false));
        assert!(turn.observe(&record("turn_aborted", "second"), false, false));
        assert_eq!(turn.status_tag(), STATUS_ABORTED);
        assert_eq!(turn.outcome()["turn_id"], "second");
    }
}
