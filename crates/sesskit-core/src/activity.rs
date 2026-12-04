//! Typed history events shared by read views. Internal until the evidence and
//! revision contract is ready to version independently of transcript v1.

use serde_json::Value;

use crate::models::ConversationMessage;

pub(crate) struct Event<'a> {
    pub timestamp: Option<f64>,
    pub kind: Kind<'a>,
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
