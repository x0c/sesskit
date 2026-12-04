//! Read-only JSONL message-stream observer (`sesskit.message-stream/v1`).
//!
//! Emits bare versioned JSONL records (never wrapped in the snapshot envelope)
//! matching `schemas/message-stream.v1.json`.

use std::io::Write;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use serde::Serialize;

use crate::commands::resolve_ref;
use crate::envelope::ApiError;
use crate::models::status_label;
use crate::parsers::ScanOptions;
use crate::transcript::load_events;

pub const STREAM_SCHEMA_ID: &str = "sesskit.message-stream/v1";

#[derive(Debug, Clone)]
pub struct StreamQuery {
    pub home: PathBuf,
    pub session_ref: String,
    pub once: bool,
    pub unbounded: bool,
    pub timeout_secs: f64,
    pub max_events: usize,
    pub max_bytes: usize,
    pub poll_interval_ms: u64,
    pub cursor: Option<String>,
    pub scan_limit: usize,
    pub include_missing_cwd: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct StreamRecord {
    pub schema: &'static str,
    pub session: String,
    pub seq: usize,
    pub generation: String,
    pub mode: &'static str,
    #[serde(rename = "type")]
    pub record_type: &'static str,
    pub state: &'static str,
    pub history_state: &'static str,
    pub key: Option<String>,
    pub event: Option<serde_json::Value>,
    pub complete: Option<bool>,
    pub reason: Option<String>,
    pub gap: bool,
    pub cursor: Option<String>,
    pub outcome: Option<serde_json::Value>,
    pub truncated: bool,
    pub error: Option<serde_json::Value>,
}

pub fn stream_error_record(session_ref: &str, exc: &ApiError) -> StreamRecord {
    StreamRecord {
        schema: STREAM_SCHEMA_ID,
        session: if session_ref.is_empty() {
            "unknown".to_string()
        } else {
            session_ref.to_string()
        },
        seq: 1,
        generation: "g1".to_string(),
        mode: "history",
        record_type: "end",
        state: "unavailable",
        history_state: "unavailable",
        key: None,
        event: None,
        complete: None,
        reason: Some("error".to_string()),
        gap: false,
        cursor: None,
        outcome: None,
        truncated: false,
        error: Some(serde_json::json!({
            "code": exc.code,
            "message": exc.message,
            "hint": exc.hint,
            "next_commands": exc.next_commands,
        })),
    }
}

fn emit_line<W: Write>(
    writer: &mut W,
    rec: &StreamRecord,
    bytes_written: &mut usize,
) -> std::io::Result<()> {
    let line = serde_json::to_string(rec)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    writer.write_all(line.as_bytes())?;
    writer.write_all(b"\n")?;
    writer.flush()?;
    *bytes_written += line.len() + 1;
    Ok(())
}

/// Stream read-only message observations as JSONL to `writer`.
pub fn run_stream<W: Write>(q: &StreamQuery, writer: &mut W) -> Result<(), ApiError> {
    let opts = ScanOptions {
        limit: q.scan_limit,
        include_missing_cwd: q.include_missing_cwd,
        home: q.home.clone(),
    };
    let session = resolve_ref(&q.session_ref, &opts)?;
    let session_key = session.key();
    let generation = "g1".to_string();
    let start_idx: usize = q
        .cursor
        .as_deref()
        .and_then(|c| c.strip_prefix("seq:"))
        .and_then(|n| n.parse::<usize>().ok())
        .unwrap_or(0);

    let outcome = serde_json::json!({
        "status": status_label(&session.status_tag),
        "evidence": { "origin": "native" },
    });

    let mut seq = 0usize;
    let mut emitted_events = 0usize;
    let mut bytes_written = 0usize;
    let mut last_sent_seq = start_idx;
    let started = Instant::now();

    let events = load_events(&session)?;
    let hist_state = if events.is_empty() {
        "empty"
    } else {
        "available"
    };

    // Initial state record
    seq += 1;
    let state_rec = StreamRecord {
        schema: STREAM_SCHEMA_ID,
        session: session_key.clone(),
        seq,
        generation: generation.clone(),
        mode: "history",
        record_type: "state",
        state: hist_state,
        history_state: hist_state,
        key: None,
        event: None,
        complete: None,
        reason: Some("history_snapshot".to_string()),
        gap: false,
        cursor: Some(format!("seq:{last_sent_seq}")),
        outcome: Some(outcome.clone()),
        truncated: false,
        error: None,
    };
    let _ = emit_line(writer, &state_rec, &mut bytes_written);

    let mut truncated = false;
    let mut end_reason = "complete".to_string();

    loop {
        let current_events = if seq == 1 {
            events.clone()
        } else {
            load_events(&session).unwrap_or_default()
        };

        let watermark = last_sent_seq;
        for ev in current_events.iter().filter(|e| e.seq > watermark) {
            if !q.unbounded && (emitted_events >= q.max_events || bytes_written >= q.max_bytes) {
                truncated = true;
                end_reason = "budget_reached".to_string();
                break;
            }
            seq += 1;
            emitted_events += 1;
            last_sent_seq = ev.seq;
            let rec = StreamRecord {
                schema: STREAM_SCHEMA_ID,
                session: session_key.clone(),
                seq,
                generation: generation.clone(),
                mode: "history",
                record_type: "upsert",
                state: "available",
                history_state: "available",
                key: Some(format!("ev:{}", ev.seq)),
                event: Some(serde_json::to_value(ev).unwrap_or_default()),
                complete: Some(true),
                reason: None,
                gap: false,
                cursor: Some(format!("seq:{last_sent_seq}")),
                outcome: None,
                truncated: false,
                error: None,
            };
            let _ = emit_line(writer, &rec, &mut bytes_written);
        }

        if truncated || q.once {
            break;
        }
        if !q.unbounded && started.elapsed().as_secs_f64() >= q.timeout_secs {
            end_reason = "timeout".to_string();
            break;
        }
        std::thread::sleep(Duration::from_millis(q.poll_interval_ms.max(50)));
    }

    // Checkpoint record
    seq += 1;
    let ckpt = StreamRecord {
        schema: STREAM_SCHEMA_ID,
        session: session_key.clone(),
        seq,
        generation: generation.clone(),
        mode: "history",
        record_type: "checkpoint",
        state: hist_state,
        history_state: hist_state,
        key: None,
        event: None,
        complete: None,
        reason: None,
        gap: false,
        cursor: Some(format!("seq:{last_sent_seq}")),
        outcome: Some(outcome.clone()),
        truncated,
        error: None,
    };
    let _ = emit_line(writer, &ckpt, &mut bytes_written);

    // Terminal end record
    seq += 1;
    let end_rec = StreamRecord {
        schema: STREAM_SCHEMA_ID,
        session: session_key,
        seq,
        generation,
        mode: "history",
        record_type: "end",
        state: hist_state,
        history_state: hist_state,
        key: None,
        event: None,
        complete: Some(!truncated),
        reason: Some(end_reason),
        gap: false,
        cursor: Some(format!("seq:{last_sent_seq}")),
        outcome: Some(outcome),
        truncated,
        error: None,
    };
    let _ = emit_line(writer, &end_rec, &mut bytes_written);
    Ok(())
}
