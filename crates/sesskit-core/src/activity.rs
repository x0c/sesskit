//! Typed history events shared by read views. The publishable message evidence
//! projection is versioned independently of the internal event model.

use serde::Serialize;
use serde_json::Value;

use crate::models::ConversationMessage;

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

impl Event<'_> {
    fn into_message_evidence(self, seq: usize, include_errors: bool) -> Option<MessageEvidence> {
        let source = self.source;
        let origin = matches!(&self.kind, Kind::UserText { .. }).then_some("human");
        let message = self.into_conversation(include_errors)?;
        Some(MessageEvidence {
            seq,
            role: message.role,
            text: message.text,
            timestamp: message.timestamp,
            origin,
            source_family: source.family,
            native_message_id: source
                .message_id
                .filter(|id| !id.is_empty())
                .map(str::to_owned),
            native_part_id: source
                .part_id
                .filter(|id| !id.is_empty())
                .map(str::to_owned),
        })
    }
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
    use crate::parsers::{opencode::history, pi};

    if id.trim().is_empty() {
        return Err(crate::ApiError::usage(
            "message evidence requires a full native session ID",
        ));
    }
    let mut messages = Vec::new();
    let visit = |event: Event<'_>| {
        if let Some(message) = event.into_message_evidence(messages.len() + 1, include_errors) {
            messages.push(message);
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
