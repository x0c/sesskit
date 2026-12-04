//! Typed history events shared by read views. The publishable message evidence
//! projection is versioned independently of the internal event model.

use serde::Serialize;
use serde_json::Value;

use crate::models::ConversationMessage;

mod snapshot;
pub use snapshot::{read_activity, ActivitySnapshot, ACTIVITY_SCHEMA};

pub(crate) struct Event<'a> {
    pub timestamp: Option<f64>,
    pub kind: Kind<'a>,
    pub source: Record<'a>,
}

#[derive(Clone, Copy)]
pub(crate) struct Record<'a> {
    pub family: &'static str,
    pub message_id: Option<&'a str>,
    pub part_id: Option<&'a str>,
}

pub(crate) enum Kind<'a> {
    UserText {
        source: String,
        normalized: Option<String>,
    },
    AssistantText(&'a str),
    // The legacy transcript also accepted bare strings in content arrays.
    LegacyAssistantText(&'a str),
    ErrorOnly {
        text: &'a str,
        legacy_transcript: bool,
    },
    Thinking(&'a str),
    ToolCall {
        id: Option<&'a str>,
        name: &'a str,
        input: Option<&'a Value>,
    },
    ToolResult {
        call_id: Option<&'a str>,
        failed: Option<bool>,
        output: Option<&'a Value>,
    },
}

pub const MESSAGE_EVIDENCE_SCHEMA: &str = "sesskit.message-evidence/v1";

#[derive(Serialize)]
pub struct MessageEvidence {
    pub seq: usize,
    pub role: &'static str,
    pub text: String,
    pub timestamp: Option<f64>,
    pub origin: Option<&'static str>,
    pub source_family: &'static str,
    pub native_message_id: Option<String>,
    pub native_part_id: Option<String>,
}

impl MessageEvidence {
    fn from_message(seq: usize, message: ConversationMessage, source: Record<'_>) -> Self {
        Self {
            seq,
            role: message.role,
            text: message.text,
            timestamp: message.timestamp,
            origin: (message.role == "user").then_some("human"),
            source_family: source.family,
            native_message_id: source
                .message_id
                .filter(|id| !id.is_empty())
                .map(str::to_owned),
            native_part_id: source
                .part_id
                .filter(|id| !id.is_empty())
                .map(str::to_owned),
        }
    }
}

impl Event<'_> {
    pub(crate) fn into_conversation(self, include_errors: bool) -> Option<ConversationMessage> {
        let (role, text) = match self.kind {
            Kind::UserText { source, normalized } => ("user", normalized.unwrap_or(source)),
            Kind::AssistantText(text) => ("assistant", text.to_owned()),
            Kind::ErrorOnly { text, .. } if include_errors => ("assistant", text.to_owned()),
            _ => return None,
        };
        (!text.is_empty()).then_some(ConversationMessage {
            role,
            text,
            timestamp: self.timestamp,
        })
    }
}

/// Read visible messages and their native provenance from an explicit history locator.
pub fn read_message_evidence(
    runtime: &str,
    id: &str,
    path: &str,
    include_errors: bool,
) -> Result<Vec<MessageEvidence>, crate::ApiError> {
    use crate::parsers::{claude, codex, cursor, opencode::history, pi};

    if id.trim().is_empty() {
        return Err(crate::ApiError::usage(
            "message evidence requires a full native session ID",
        ));
    }
    let mut seq = 0;
    let project = |message, source: Record<'_>| {
        seq += 1;
        MessageEvidence::from_message(seq, message, source)
    };
    match runtime {
        "claude" => return claude::read_messages(path, include_errors, project),
        "codex" => return codex::read_messages(path, include_errors, project),
        "cursor" => return cursor::read_messages(path, project),
        _ => {}
    }
    let mut messages = Vec::new();
    let visit = |event: Event<'_>| {
        let source = event.source;
        if let Some(message) = event.into_conversation(include_errors) {
            messages.push(MessageEvidence::from_message(
                messages.len() + 1,
                message,
                source,
            ));
        }
    };
    match runtime {
        "pi" => pi::visit_history(path, pi::HistoryDetail::Conversation, visit)?,
        "opencode" => history::visit_history(
            std::path::Path::new(path),
            id,
            history::Detail::Conversation,
            visit,
        )?,
        _ => {
            return Err(crate::ApiError::new(
                "unsupported",
                format!("message evidence is not available for {runtime}"),
                crate::EXIT_ERROR,
            ))
        }
    }
    Ok(messages)
}
