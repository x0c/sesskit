//! Preserved native timing/rate performance engine (`sesskit.performance/v1`).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use rusqlite::{Connection, OpenFlags};
use serde::Serialize;
use serde_json::Value;
use sesskit_stats::jsonl;

use crate::commands::resolve_ref_projected;
use crate::envelope::ApiError;
use crate::models::SessionInfo;
use crate::parsers::ScanOptions;

pub const PERFORMANCE_SCHEMA_ID: &str = "sesskit.performance/v1";

#[derive(Debug, Clone)]
pub struct PerformanceQuery {
    pub home: PathBuf,
    pub session_ref: String,
    pub detail: String,
    pub limit: Option<i64>,
    pub cursor: Option<String>,
    pub turn_id: Option<String>,
    pub message_id: Option<String>,
    pub scan_limit: usize,
    pub include_missing_cwd: bool,
}

#[derive(Debug, Clone, Serialize)]
struct PerfEvidence {
    origin: &'static str,
    field: Option<String>,
    record: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
struct PerformanceRecord {
    performance_id: String,
    runtime: String,
    record: String,
    scope_kind: &'static str,
    scope_id: Option<String>,
    kind: &'static str,
    duration_ms: Option<f64>,
    output_tokens: Option<u64>,
    output_semantics: &'static str,
    tokens_per_second: Option<f64>,
    rate_basis: &'static str,
    clock: &'static str,
    started_at: Option<f64>,
    ended_at: Option<f64>,
    message_id: Option<String>,
    turn_id: Option<String>,
    response_id: Option<String>,
    model: Option<String>,
    provider: Option<String>,
    evidence: Vec<PerfEvidence>,
    diagnostics: Vec<String>,
}

fn extract_claude_perf(path: &Path) -> (usize, Vec<PerformanceRecord>) {
    let Ok(bytes) = std::fs::read(path) else {
        return (0, Vec::new());
    };
    let mut entries = 0usize;
    let mut records = Vec::new();
    for (idx, line) in jsonl::lines(&bytes, 0).enumerate() {
        entries += 1;
        let Some(entry) = jsonl::parse(line) else {
            continue;
        };
        if entry.get("type").and_then(Value::as_str) != Some("system") {
            continue;
        }
        if entry.get("subtype").and_then(Value::as_str) != Some("turn_duration") {
            continue;
        }
        let Some(dur_ms) = entry
            .get("durationMs")
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite() && *v > 0.0)
        else {
            continue;
        };
        let rec_loc = format!("line:{}", idx + 1);
        records.push(PerformanceRecord {
            performance_id: format!("claude:turn_elapsed:{rec_loc}"),
            runtime: "claude".to_string(),
            record: rec_loc.clone(),
            scope_kind: "turn",
            scope_id: entry
                .get("uuid")
                .and_then(Value::as_str)
                .map(str::to_string),
            kind: "turn_elapsed",
            duration_ms: Some(dur_ms),
            output_tokens: None,
            output_semantics: "unknown",
            tokens_per_second: None,
            rate_basis: "unavailable",
            clock: "unknown",
            started_at: None,
            ended_at: None,
            message_id: None,
            turn_id: entry
                .get("uuid")
                .and_then(Value::as_str)
                .map(str::to_string),
            response_id: None,
            model: None,
            provider: None,
            evidence: vec![PerfEvidence {
                origin: "native",
                field: Some("durationMs".to_string()),
                record: Some(rec_loc),
            }],
            diagnostics: Vec::new(),
        });
    }
    (entries, records)
}

fn extract_kimi_perf(path: &Path) -> (usize, Vec<PerformanceRecord>) {
    let Ok(bytes) = std::fs::read(path) else {
        return (0, Vec::new());
    };
    let mut entries = 0usize;
    let mut records = Vec::new();
    for (idx, line) in jsonl::lines(&bytes, 0).enumerate() {
        entries += 1;
        let Some(entry) = jsonl::parse(line) else {
            continue;
        };
        if entry.get("type").and_then(Value::as_str) != Some("turn.ended") {
            continue;
        }
        let Some(dur_ms) = entry
            .get("durationMs")
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite() && *v > 0.0)
        else {
            continue;
        };
        let rec_loc = format!("line:{}", idx + 1);
        let turn_id = entry
            .get("turnId")
            .and_then(Value::as_str)
            .map(str::to_string);
        records.push(PerformanceRecord {
            performance_id: format!("kimi:turn_elapsed:{rec_loc}"),
            runtime: "kimi".to_string(),
            record: rec_loc.clone(),
            scope_kind: "turn",
            scope_id: turn_id.clone(),
            kind: "turn_elapsed",
            duration_ms: Some(dur_ms),
            output_tokens: None,
            output_semantics: "unknown",
            tokens_per_second: None,
            rate_basis: "unavailable",
            clock: "unknown",
            started_at: None,
            ended_at: None,
            message_id: None,
            turn_id,
            response_id: None,
            model: None,
            provider: None,
            evidence: vec![PerfEvidence {
                origin: "native",
                field: Some("durationMs".to_string()),
                record: Some(rec_loc),
            }],
            diagnostics: Vec::new(),
        });
    }
    (entries, records)
}

fn extract_opencode_perf(path: &Path, session_id: &str) -> (usize, Vec<PerformanceRecord>) {
    let Ok(conn) = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    ) else {
        return (0, Vec::new());
    };
    let _ = conn.busy_timeout(Duration::from_millis(250));
    let Ok(mut stmt) = conn.prepare(
        "SELECT id, data FROM session_message WHERE session_id = ?1 AND type = 'assistant' ORDER BY seq ASC, id ASC",
    ) else {
        return (0, Vec::new());
    };
    let Ok(mut rows) = stmt.query([session_id]) else {
        return (0, Vec::new());
    };
    let mut entries = 0usize;
    let mut records = Vec::new();
    while let Ok(Some(row)) = rows.next() {
        let Ok(mid) = row.get::<_, String>(0) else {
            continue;
        };
        let Ok(raw) = row.get_ref(1) else {
            continue;
        };
        let data = match raw {
            rusqlite::types::ValueRef::Text(bytes) => bytes,
            rusqlite::types::ValueRef::Null => &[],
            _ => continue,
        };
        entries += 1;
        let Some(data) = sesskit_stats::projection::listing_value(data, "opencode_timing") else {
            continue;
        };
        let Some(t) = data.get("time").and_then(Value::as_object) else {
            continue;
        };
        let created = t.get("created").and_then(Value::as_f64);
        let first_token = t.get("firstToken").and_then(Value::as_f64);
        let completed = t.get("completed").and_then(Value::as_f64);
        let model = data
            .get("model")
            .and_then(|m| m.get("id"))
            .and_then(Value::as_str)
            .map(str::to_string);
        let provider = data
            .get("model")
            .and_then(|m| m.get("providerID"))
            .and_then(Value::as_str)
            .map(str::to_string);
        let output_tokens = data
            .get("tokens")
            .and_then(|tk| tk.get("output"))
            .and_then(Value::as_u64);

        if let (Some(c), Some(end)) = (created, completed) {
            let dur_ms = end - c;
            if dur_ms.is_finite() && dur_ms > 0.0 {
                let (tps, basis) = match output_tokens {
                    Some(out) if out > 0 => (Some(out as f64 / (dur_ms / 1000.0)), "derived"),
                    _ => (None, "unavailable"),
                };
                let rec_loc = format!("row:{mid}");
                records.push(PerformanceRecord {
                    performance_id: format!("opencode:response_elapsed:{mid}"),
                    runtime: "opencode".to_string(),
                    record: rec_loc.clone(),
                    scope_kind: "message",
                    scope_id: Some(mid.clone()),
                    kind: "response_elapsed",
                    duration_ms: Some(dur_ms),
                    output_tokens,
                    output_semantics: if output_tokens.is_some() {
                        "provider_output"
                    } else {
                        "unknown"
                    },
                    tokens_per_second: tps,
                    rate_basis: basis,
                    clock: "wall",
                    started_at: Some(c / 1000.0),
                    ended_at: Some(end / 1000.0),
                    message_id: Some(mid.clone()),
                    turn_id: None,
                    response_id: Some(mid.clone()),
                    model: model.clone(),
                    provider: provider.clone(),
                    evidence: vec![PerfEvidence {
                        origin: "native",
                        field: Some("time.created..time.completed".to_string()),
                        record: Some(rec_loc),
                    }],
                    diagnostics: Vec::new(),
                });
            }
        }
        if let (Some(c), Some(ft)) = (created, first_token) {
            let ttft_ms = ft - c;
            if ttft_ms.is_finite() && ttft_ms > 0.0 {
                let rec_loc = format!("row:{mid}");
                records.push(PerformanceRecord {
                    performance_id: format!("opencode:first_output_latency:{mid}"),
                    runtime: "opencode".to_string(),
                    record: rec_loc.clone(),
                    scope_kind: "message",
                    scope_id: Some(mid.clone()),
                    kind: "first_output_latency",
                    duration_ms: Some(ttft_ms),
                    output_tokens: None,
                    output_semantics: "unknown",
                    tokens_per_second: None,
                    rate_basis: "unavailable",
                    clock: "wall",
                    started_at: Some(c / 1000.0),
                    ended_at: Some(ft / 1000.0),
                    message_id: Some(mid.clone()),
                    turn_id: None,
                    response_id: Some(mid),
                    model,
                    provider,
                    evidence: vec![PerfEvidence {
                        origin: "native",
                        field: Some("time.created..time.firstToken".to_string()),
                        record: Some(rec_loc),
                    }],
                    diagnostics: Vec::new(),
                });
            }
        }
    }
    (entries, records)
}

fn collect_perf(session: &SessionInfo) -> (&'static str, usize, Vec<PerformanceRecord>) {
    let path = Path::new(&session.path);
    match session.source.as_str() {
        "claude" => {
            let (n, r) = extract_claude_perf(path);
            (if r.is_empty() { "empty" } else { "available" }, n, r)
        }
        "kimi" => {
            let (n, r) = extract_kimi_perf(path);
            (if r.is_empty() { "empty" } else { "available" }, n, r)
        }
        "opencode" => {
            let (n, r) = extract_opencode_perf(path, &session.id);
            (if r.is_empty() { "empty" } else { "available" }, n, r)
        }
        "pi" => ("empty", 0, Vec::new()),
        _ => ("unsupported", 0, Vec::new()),
    }
}

pub fn run_performance(q: &PerformanceQuery) -> Result<serde_json::Value, ApiError> {
    if !matches!(q.detail.as_str(), "summary" | "records") {
        return Err(ApiError::usage("--detail must be summary or records"));
    }
    if q.detail == "summary" && (q.limit.is_some() || q.cursor.is_some()) {
        return Err(ApiError::usage(
            "--limit/--cursor are only valid with --detail records",
        ));
    }
    if let Some(lim) = q.limit {
        if lim <= 0 {
            return Err(ApiError::usage("--limit must be positive"));
        }
    }
    if q.turn_id.is_some() && q.message_id.is_some() {
        return Err(ApiError::usage(
            "--turn-id and --message-id are mutually exclusive",
        ));
    }

    let offset: usize = if let Some(ref raw_cur) = q.cursor {
        raw_cur
            .parse::<usize>()
            .map_err(|_| ApiError::usage("malformed performance page cursor"))?
    } else {
        0
    };

    let opts = ScanOptions {
        limit: q.scan_limit,
        include_missing_cwd: q.include_missing_cwd,
        home: q.home.clone(),
    };
    let session = resolve_ref_projected(&q.session_ref, &opts, false)?;
    let history_view = if session.source == "pi" {
        "active_branch"
    } else {
        "all_branches"
    };

    let (state, entries_read, mut records) = collect_perf(&session);
    if let Some(ref tid) = q.turn_id {
        records.retain(|r| r.turn_id.as_deref() == Some(tid.as_str()));
    }
    if let Some(ref mid) = q.message_id {
        records.retain(|r| {
            r.message_id.as_deref() == Some(mid.as_str())
                || r.response_id.as_deref() == Some(mid.as_str())
        });
    }

    let rate_count = records
        .iter()
        .filter(|r| r.tokens_per_second.is_some())
        .count();
    let mut kinds: BTreeMap<&'static str, usize> = BTreeMap::new();
    for r in &records {
        *kinds.entry(r.kind).or_insert(0) += 1;
    }
    let latest = records.last().cloned();
    let coverage = match state {
        "unsupported" => "unsupported",
        "available" => "partial",
        _ => "not_recorded",
    };

    let mut payload = serde_json::json!({
        "schema": PERFORMANCE_SCHEMA_ID,
        "session_ref": session.key(),
        "runtime": session.source,
        "state": state,
        "history_view": history_view,
        "watermark": state != "unsupported",
        "entries_read": entries_read,
        "matched_records": records.len(),
        "unmatched_records": 0,
        "unlinked_records": 0,
        "summary": {
            "coverage": coverage,
            "record_count": records.len(),
            "rate_count": rate_count,
            "observed_operations": records.len(),
            "kinds": kinds,
            "latest": latest,
        },
        "diagnostics": [],
    });

    if q.detail == "records" {
        if offset > records.len() {
            return Err(ApiError::usage("cursor offset beyond available items"));
        }
        let page_size = q.limit.unwrap_or(50) as usize;
        let end = (offset + page_size).min(records.len());
        let page = &records[offset..end];
        let next_cursor = if end < records.len() {
            Some(end.to_string())
        } else {
            None
        };
        if let Some(obj) = payload.as_object_mut() {
            obj.insert(
                "detail".to_string(),
                serde_json::json!({
                    "kind": "records",
                    "items": page,
                    "returned": page.len(),
                    "total": records.len(),
                    "next_cursor": next_cursor,
                }),
            );
        }
    }

    Ok(payload)
}
