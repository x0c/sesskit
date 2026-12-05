//! Runtime session scanners and conversation loaders.

pub mod antigravity;
pub(crate) mod antigravity_errors;
pub(crate) mod cache;
pub mod claude;
pub mod codex;
pub mod cursor;
pub mod kimi;
pub mod opencode;
pub mod pi;

use std::path::{Path, PathBuf};
use std::time::SystemTime;

use crate::envelope::ApiError;
use crate::models::{ConversationMessage, SessionInfo};

#[derive(Debug, Clone)]
pub struct ScanOptions {
    pub limit: usize,
    pub include_missing_cwd: bool,
    pub home: PathBuf,
}

pub trait RuntimeParser: Send + Sync {
    fn id(&self) -> &'static str;
    fn scan_sessions(&self, opts: &ScanOptions) -> Result<Vec<SessionInfo>, String>;
    /// Metadata projection: omitted loop counts must not affect session selection.
    fn scan_projected(
        &self,
        opts: &ScanOptions,
        _loop_count: bool,
    ) -> Result<Vec<SessionInfo>, String> {
        self.scan_sessions(opts)
    }
    fn find_exact(&self, _id: &str, _opts: &ScanOptions) -> Option<SessionInfo> {
        None
    }
    fn find_exact_projected(
        &self,
        id: &str,
        opts: &ScanOptions,
        _loop_count: bool,
    ) -> Option<SessionInfo> {
        self.find_exact(id, opts)
    }
    fn load_conversation(
        &self,
        session: &SessionInfo,
        include_errors: bool,
    ) -> Result<Vec<ConversationMessage>, ApiError> {
        self.load_history(&session.id, &session.path, include_errors)
    }

    /// Read a caller-resolved native history. This must not perform discovery.
    fn load_history(
        &self,
        id: &str,
        path: &str,
        include_errors: bool,
    ) -> Result<Vec<ConversationMessage>, ApiError>;
}

/// Process sessions in order with bounded in-flight history cost. Large or
/// un-sized histories run alone; multiple scans must not each buffer the fleet.
pub(crate) fn map_sessions<T: Send>(
    sessions: &[SessionInfo],
    f: impl Fn(&SessionInfo) -> T + Sync,
) -> Vec<T> {
    use rayon::prelude::*;
    const BATCH_BYTES: u64 = 32 * 1024 * 1024;
    let width = rayon::current_num_threads().clamp(1, 4);
    let mut output = Vec::with_capacity(sessions.len());
    let mut remaining = sessions;
    while !remaining.is_empty() {
        let mut bytes = 0u64;
        let len = remaining
            .iter()
            .take(width)
            .take_while(|s| {
                bytes = bytes.saturating_add(if s.size_bytes == 0 {
                    BATCH_BYTES
                } else {
                    s.size_bytes
                });
                bytes <= BATCH_BYTES
            })
            .count()
            .max(1);
        let (batch, rest) = remaining.split_at(len);
        if len == 1 {
            output.push(f(&batch[0]));
        } else {
            output.extend(batch.par_iter().map(&f).collect::<Vec<_>>());
        }
        remaining = rest;
    }
    output
}

pub fn registered_parsers() -> Vec<Box<dyn RuntimeParser>> {
    vec![
        Box::new(claude::ClaudeParser),
        Box::new(codex::CodexParser),
        Box::new(opencode::OpenCodeParser),
        Box::new(kimi::KimiParser),
        Box::new(cursor::CursorParser),
        Box::new(pi::PiParser),
        Box::new(antigravity::AntigravityParser),
    ]
}

pub fn parser_by_id(id: &str) -> Option<Box<dyn RuntimeParser>> {
    match id {
        "claude" => Some(Box::new(claude::ClaudeParser)),
        "codex" => Some(Box::new(codex::CodexParser)),
        "opencode" => Some(Box::new(opencode::OpenCodeParser)),
        "kimi" => Some(Box::new(kimi::KimiParser)),
        "cursor" => Some(Box::new(cursor::CursorParser)),
        "pi" => Some(Box::new(pi::PiParser)),
        "antigravity" => Some(Box::new(antigravity::AntigravityParser)),
        _ => None,
    }
}

pub(crate) fn env_dir(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

pub(crate) fn file_mtime_and_size(path: &Path) -> Option<(f64, u64)> {
    let meta = std::fs::metadata(path).ok()?;
    let mtime = meta
        .modified()
        .ok()?
        .duration_since(SystemTime::UNIX_EPOCH)
        .ok()?
        .as_secs_f64();
    Some((mtime, meta.len()))
}

pub(crate) fn cwd_exists(cwd: &str) -> bool {
    !cwd.is_empty() && Path::new(cwd).is_dir()
}

pub(crate) fn collect_jsonl_files(dir: &Path, depth: usize, out: &mut Vec<(PathBuf, f64, u64)>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if kind.is_dir() {
            if depth > 0 {
                collect_jsonl_files(&path, depth - 1, out);
            }
        } else if path.extension().is_some_and(|e| e == "jsonl") {
            if let Some((mtime, size)) = file_mtime_and_size(&path) {
                out.push((path, mtime, size));
            }
        }
    }
}

pub(crate) fn parse_json_timestamp(val: Option<&serde_json::Value>) -> Option<f64> {
    let v = val?;
    if let Some(n) = v.as_f64() {
        if !n.is_finite() || n <= 0.0 {
            return None;
        }
        return Some(if n > 1e12 { n / 1000.0 } else { n });
    }
    if let Some(s) = v.as_str() {
        if let Ok(dt) =
            time::OffsetDateTime::parse(s.trim(), &time::format_description::well_known::Rfc3339)
        {
            return Some(dt.unix_timestamp_nanos() as f64 / 1e9);
        }
    }
    None
}
