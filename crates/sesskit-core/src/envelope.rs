//! JSON envelope helpers and exit codes for the SessKit CLI.

use std::io::{self, Write};

use serde::Serialize;

pub const API_VERSION: u32 = 1;
pub const TOOL_VERSION: &str = env!("CARGO_PKG_VERSION");

pub const EXIT_OK: i32 = 0;
pub const EXIT_ERROR: i32 = 1;
pub const EXIT_USAGE: i32 = 2;
pub const EXIT_NOT_FOUND: i32 = 3;
pub const EXIT_AMBIGUOUS: i32 = 5;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApiError {
    pub code: String,
    pub message: String,
    pub exit_code: i32,
    pub hint: Option<String>,
    pub next_commands: Vec<String>,
}

impl ApiError {
    pub fn new(code: impl Into<String>, message: impl Into<String>, exit_code: i32) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            exit_code,
            hint: None,
            next_commands: Vec::new(),
        }
    }

    pub fn usage(message: impl Into<String>) -> Self {
        Self::new("usage_error", message, EXIT_USAGE)
    }

    pub fn not_found(message: impl Into<String>) -> Self {
        Self::new("not_found", message, EXIT_NOT_FOUND)
    }

    pub fn with_hint(mut self, hint: impl Into<String>) -> Self {
        self.hint = Some(hint.into());
        self
    }

    pub fn with_next_commands(
        mut self,
        commands: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        self.next_commands = commands.into_iter().map(Into::into).collect();
        self
    }
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ApiError {}

#[derive(Debug, Clone, Serialize)]
pub struct Meta {
    pub version: u32,
    pub tool_version: &'static str,
}

impl Default for Meta {
    fn default() -> Self {
        Self {
            version: API_VERSION,
            tool_version: TOOL_VERSION,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ErrorBody {
    pub code: String,
    pub message: String,
    pub hint: Option<String>,
    pub next_commands: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Envelope<T: Serialize> {
    pub ok: bool,
    pub data: Option<T>,
    pub error: Option<ErrorBody>,
    pub meta: Meta,
}

pub fn ok<T: Serialize>(data: T) -> Envelope<T> {
    Envelope {
        ok: true,
        data: Some(data),
        error: None,
        meta: Meta::default(),
    }
}

pub fn err(exc: &ApiError) -> Envelope<serde_json::Value> {
    Envelope {
        ok: false,
        data: None,
        error: Some(ErrorBody {
            code: exc.code.clone(),
            message: exc.message.clone(),
            hint: exc.hint.clone(),
            next_commands: exc.next_commands.clone(),
        }),
        meta: Meta::default(),
    }
}

/// Write one newline-terminated JSON document without allocating its rendered bytes.
pub fn write_json<T: Serialize>(
    writer: &mut impl Write,
    payload: &T,
    compact: bool,
) -> io::Result<()> {
    if compact {
        serde_json::to_writer(&mut *writer, payload)?;
    } else {
        serde_json::to_writer_pretty(&mut *writer, payload)?;
    }
    writer.write_all(b"\n")
}

pub fn render_json<T: Serialize>(payload: &T, compact: bool) -> Result<String, serde_json::Error> {
    if compact {
        serde_json::to_string(payload)
    } else {
        serde_json::to_string_pretty(payload)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ok_envelope_matches_contract() {
        let env = ok(serde_json::json!({"name": "sesskit", "version": TOOL_VERSION}));
        let val = serde_json::to_value(&env).unwrap();
        assert_eq!(val["ok"], true);
        assert!(val["error"].is_null());
        assert_eq!(val["meta"]["version"], 1);
        assert_eq!(val["meta"]["tool_version"], TOOL_VERSION);
    }

    #[test]
    fn err_envelope_matches_contract() {
        let e = ApiError::not_found("unknown command: foo");
        let env = err(&e);
        let val = serde_json::to_value(&env).unwrap();
        assert_eq!(val["ok"], false);
        assert!(val["data"].is_null());
        assert_eq!(val["error"]["code"], "not_found");
        assert_eq!(val["error"]["message"], "unknown command: foo");
        assert!(val["error"]["hint"].is_null());
        assert_eq!(val["error"]["next_commands"], serde_json::json!([]));
    }
}
