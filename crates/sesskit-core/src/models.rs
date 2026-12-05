//! Cross-runtime normalized session and conversation models.

use std::collections::HashSet;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::timeutil::format_message_time;

pub const STATUS_ABORTED: &str = "⚠️已中断";
pub const STATUS_PENDING: &str = "⏳待回复";
pub const STATUS_DONE: &str = "✅已完成";
pub const STATUS_NONE: &str = "";

pub const EXCERPT_LIMIT: usize = 300;
pub const SUMMARY_TRIM_LEN: usize = 120;

pub const DEFAULT_LIST_FIELDS: &[&str] = &[
    "id",
    "short_id",
    "runtime",
    "title",
    "status",
    "live",
    "mtime",
    "cwd_display",
    "last_user",
    "last_agent",
];

pub const DEFAULT_SEARCH_FIELDS: &[&str] = &[
    "id",
    "short_id",
    "runtime",
    "title",
    "status",
    "live",
    "mtime",
    "cwd_display",
    "last_user",
    "last_agent",
    "matched_via",
    "matched_fields",
    "score",
];

pub const DEFAULT_SHOW_FIELDS: &[&str] = &[
    "id",
    "short_id",
    "runtime",
    "title",
    "status",
    "live",
    "mtime",
    "cwd_display",
    "last_user",
    "last_agent",
    "messages",
    "message_count_shown",
    "message_count_total",
];

pub fn status_label(status_tag: &str) -> &'static str {
    match status_tag {
        STATUS_DONE => "done",
        STATUS_PENDING => "pending",
        STATUS_ABORTED => "aborted",
        _ => "unknown",
    }
}

pub fn display_cwd(cwd: &str, home: &Path) -> String {
    if cwd.is_empty() {
        return String::new();
    }
    let home_str = home.to_string_lossy();
    if !home_str.is_empty() && cwd == home_str.as_ref() {
        return "~".to_string();
    }
    if let Some(rest) = cwd.strip_prefix(home_str.as_ref()) {
        if rest.starts_with('/') {
            return format!("~{rest}");
        }
    }
    cwd.to_string()
}

pub fn clip_chars(text: &str, max_chars: usize) -> String {
    let trimmed = text.trim();
    if trimmed.chars().count() <= max_chars {
        return trimmed.to_string();
    }
    trimmed.chars().take(max_chars).collect()
}

pub fn trim_summary(text: &str, limit: usize) -> String {
    let trimmed = text.trim();
    if trimmed.chars().count() <= limit {
        return trimmed.to_string();
    }
    let mut out: String = trimmed.chars().take(limit).collect();
    out.push('…');
    out
}

pub fn effective_session_time(file_mtime: f64, event_time: Option<f64>) -> (f64, &'static str) {
    match event_time {
        Some(et) if et.is_finite() && et > 0.0 => (et, "event"),
        _ => (file_mtime, "file_mtime"),
    }
}

/// Unified session metadata returned by every runtime parser.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionInfo {
    pub source: String,
    pub id: String,
    pub short_id: String,
    pub cwd: String,
    pub cwd_display: String,
    pub mtime: f64,
    pub display_time: String,
    pub time_source: String,
    pub event_time: Option<f64>,
    pub file_mtime: f64,
    pub size_bytes: u64,
    pub size_kb: f64,
    pub native_title: Option<String>,
    pub fallback_title: String,
    pub status_tag: String,
    pub live: bool,
    pub pid: Option<u32>,
    pub first_user_msg: String,
    pub last_user_msg: String,
    pub last_agent_msg: String,
    pub last_msg_role: Option<String>,
    pub path: String,
    pub loop_count: Option<u64>,
}

impl SessionInfo {
    pub fn key(&self) -> String {
        format!("{}:{}", self.source, self.id)
    }

    pub fn resolve_title(&self) -> String {
        if let Some(ref native) = self.native_title {
            let t = native.trim();
            if !t.is_empty() {
                return t.to_string();
            }
        }
        let fb = self.fallback_title.trim();
        if !fb.is_empty() {
            return fb.to_string();
        }
        let first = self.first_user_msg.trim();
        if !first.is_empty() {
            return first.chars().take(60).collect();
        }
        if !self.short_id.is_empty() {
            return self.short_id.clone();
        }
        self.id.clone()
    }

    /// Format into the CLI `schemas/session.v1.json` JSON object, optionally filtered by `fields`.
    pub fn to_cli_payload(&self, fields: Option<&[String]>) -> serde_json::Value {
        let size_kb_rounded = (self.size_kb * 10.0).round() / 10.0;
        let mut payload = serde_json::json!({
            "runtime": self.source,
            "id": self.id,
            "short_id": self.short_id,
            "title": self.resolve_title(),
            "cwd": self.cwd,
            "cwd_display": self.cwd_display,
            "time": self.display_time,
            "mtime": self.mtime,
            "size_kb": size_kb_rounded,
            "loop_count": self.loop_count,
            "status": status_label(&self.status_tag),
            "status_tag": self.status_tag,
            "history_path": self.path,
            "live": self.live,
            "pid": self.pid,
            "last_user": trim_summary(&self.last_user_msg, SUMMARY_TRIM_LEN),
            "last_agent": trim_summary(&self.last_agent_msg, SUMMARY_TRIM_LEN),
            "last_msg_role": self.last_msg_role,
        });
        if fields.is_some_and(|fields| fields.iter().any(|key| key == "first_user")) {
            payload["first_user"] = clip_chars(&self.first_user_msg, EXCERPT_LIMIT).into();
        }
        apply_fields(payload, fields)
    }
}

/// Filter a JSON object to only the requested keys when `fields` is `Some`.
pub fn apply_fields(payload: serde_json::Value, fields: Option<&[String]>) -> serde_json::Value {
    let Some(list) = fields else {
        return payload;
    };
    if list.is_empty() {
        return payload;
    }
    let keep: HashSet<&str> = list.iter().map(String::as_str).collect();
    match payload {
        serde_json::Value::Object(map) => {
            let filtered = map
                .into_iter()
                .filter(|(k, _)| keep.contains(k.as_str()))
                .collect();
            serde_json::Value::Object(filtered)
        }
        other => other,
    }
}

/// One user or assistant plain-text message (`schemas/conversation.v1.json`).
#[derive(Debug, Clone, PartialEq)]
pub struct ConversationMessage {
    pub role: &'static str,
    pub text: String,
    pub timestamp: Option<f64>,
}

impl ConversationMessage {
    pub fn into_cli_json(self) -> serde_json::Value {
        let time = self.timestamp.map(format_message_time);
        serde_json::Value::Object(
            [
                ("role".into(), self.role.into()),
                ("text".into(), serde_json::Value::String(self.text)),
                ("time".into(), time.into()),
                ("mtime".into(), self.timestamp.into()),
            ]
            .into_iter()
            .collect(),
        )
    }

    pub fn to_cli_json(&self) -> serde_json::Value {
        serde_json::json!({
            "role": self.role,
            "text": self.text,
            "time": self.timestamp.map(format_message_time),
            "mtime": self.timestamp,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_labels_match_python() {
        assert_eq!(status_label(STATUS_DONE), "done");
        assert_eq!(status_label(STATUS_PENDING), "pending");
        assert_eq!(status_label(STATUS_ABORTED), "aborted");
        assert_eq!(status_label(STATUS_NONE), "unknown");
    }

    #[test]
    fn trim_summary_adds_ellipsis_over_limit() {
        let short = "hello world";
        assert_eq!(trim_summary(short, 120), "hello world");
        let long = "a".repeat(130);
        let trimmed = trim_summary(&long, 120);
        assert_eq!(trimmed.chars().count(), 121);
        assert!(trimmed.ends_with('…'));
    }
}
