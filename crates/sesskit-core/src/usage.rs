//! Preserved native token/cost usage engine (`sesskit.usage/v1`).

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde::Serialize;
use sesskit_stats::{antigravity, claude, codex, opencode, pi, SessionStats, Window};

use crate::commands::resolve_ref;
use crate::envelope::ApiError;
use crate::models::SessionInfo;
use crate::parsers::ScanOptions;

pub const USAGE_SCHEMA_ID: &str = "sesskit.usage/v1";

#[derive(Debug, Clone)]
pub struct UsageQuery {
    pub home: PathBuf,
    pub session_ref: String,
    pub detail: String,
    pub limit: Option<i64>,
    pub cursor: Option<String>,
    pub turn_id: Option<String>,
    pub message_id: Option<String>,
    pub models: Vec<String>,
    pub scan_limit: usize,
    pub include_missing_cwd: bool,
}

#[derive(Debug, Clone, Serialize)]
struct MetricSummary {
    known_total: Option<i64>,
    detail_total: Option<i64>,
    interval_total: Option<i64>,
    complete_total: Option<i64>,
    reported_total: Option<i64>,
    total_to_report: Option<i64>,
    unattributed: Option<i64>,
    coverage: &'static str,
    contributing: Vec<String>,
}

impl MetricSummary {
    fn from_total(val: Option<i64>, coverage: &'static str) -> Self {
        Self {
            known_total: val,
            detail_total: val,
            interval_total: None,
            complete_total: if coverage == "complete" { val } else { None },
            reported_total: val,
            total_to_report: val,
            unattributed: None,
            coverage,
            contributing: Vec::new(),
        }
    }

    fn not_recorded(coverage: &'static str) -> Self {
        Self::from_total(None, coverage)
    }
}

fn read_native_session_stats(session: &SessionInfo) -> Option<SessionStats> {
    let window = Window {
        start: 0.0,
        end: f64::MAX,
        full: true,
    };
    let path = Path::new(&session.path);
    match session.source.as_str() {
        "claude" => claude::read(path, &window),
        "codex" => codex::read(path, &window),
        "pi" => pi::read(path, &window),
        "antigravity" => antigravity::read(path, &window),
        "opencode" => opencode::read(path, &window)
            .into_iter()
            .find(|s| s.id == session.id),
        _ => None,
    }
}

pub fn run_usage(q: &UsageQuery) -> Result<serde_json::Value, ApiError> {
    if !matches!(
        q.detail.as_str(),
        "summary" | "records" | "observations" | "messages"
    ) {
        return Err(ApiError::usage(
            "--detail must be summary, records, observations or messages",
        ));
    }
    if q.detail == "summary" && (q.limit.is_some() || q.cursor.is_some()) {
        return Err(ApiError::usage(
            "--limit/--cursor are only valid with --detail",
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
            .map_err(|_| ApiError::usage("malformed usage page cursor"))?
    } else {
        0
    };

    let opts = ScanOptions {
        limit: q.scan_limit,
        include_missing_cwd: q.include_missing_cwd,
        home: q.home.clone(),
    };
    let session = resolve_ref(&q.session_ref, &opts)?;
    let history_view = if session.source == "pi" {
        "active_branch"
    } else {
        "all_branches"
    };

    if matches!(session.source.as_str(), "cursor") {
        let cov = "unsupported";
        return Ok(serde_json::json!({
            "schema": USAGE_SCHEMA_ID,
            "session_ref": session.key(),
            "runtime": session.source,
            "state": "unsupported",
            "history_view": history_view,
            "watermark": false,
            "entries_read": 0,
            "models": [],
            "summary": {
                "session_ref": session.key(),
                "runtime": session.source,
                "history_view": history_view,
                "coverage": cov,
                "metrics": {
                    "input_total": MetricSummary::not_recorded(cov),
                    "cache_read": MetricSummary::not_recorded(cov),
                    "cache_write": MetricSummary::not_recorded(cov),
                    "output_total": MetricSummary::not_recorded(cov),
                    "reasoning": MetricSummary::not_recorded(cov),
                    "total_tokens": MetricSummary::not_recorded(cov),
                },
                "cost": {
                    "known_total": serde_json::Value::Null,
                    "detail_total": serde_json::Value::Null,
                    "complete_total": serde_json::Value::Null,
                    "unattributed": serde_json::Value::Null,
                    "coverage": cov,
                    "groups": [],
                    "contributing": [],
                },
                "by_model": [],
            },
            "diagnostics": ["native usage data is not recorded by this runtime"],
        }));
    }

    let stats_opt = read_native_session_stats(&session);
    let Some(stats) = stats_opt else {
        let cov = "not_recorded";
        return Ok(serde_json::json!({
            "schema": USAGE_SCHEMA_ID,
            "session_ref": session.key(),
            "runtime": session.source,
            "state": "empty",
            "history_view": history_view,
            "watermark": true,
            "entries_read": 0,
            "models": [],
            "summary": {
                "session_ref": session.key(),
                "runtime": session.source,
                "history_view": history_view,
                "coverage": cov,
                "metrics": {
                    "input_total": MetricSummary::not_recorded(cov),
                    "cache_read": MetricSummary::not_recorded(cov),
                    "cache_write": MetricSummary::not_recorded(cov),
                    "output_total": MetricSummary::not_recorded(cov),
                    "reasoning": MetricSummary::not_recorded(cov),
                    "total_tokens": MetricSummary::not_recorded(cov),
                },
                "cost": {
                    "known_total": serde_json::Value::Null,
                    "detail_total": serde_json::Value::Null,
                    "complete_total": serde_json::Value::Null,
                    "unattributed": serde_json::Value::Null,
                    "coverage": cov,
                    "groups": [],
                    "contributing": [],
                },
                "by_model": [],
            },
            "diagnostics": [],
        }));
    };

    let allowed_models: BTreeSet<&str> = q.models.iter().map(String::as_str).collect();
    let mut by_model_rows: Vec<serde_json::Value> = Vec::new();
    let mut model_names: Vec<String> = Vec::new();
    let mut filtered_total: i64 = 0;

    for (model_opt, tokens) in &stats.window_models {
        if !allowed_models.is_empty() {
            match model_opt.as_deref() {
                Some(m) if allowed_models.contains(m) => {}
                _ => continue,
            }
        }
        filtered_total += *tokens;
        if let Some(m) = model_opt {
            model_names.push(m.clone());
        }
        by_model_rows.push(serde_json::json!({
            "model": model_opt,
            "total_tokens": tokens,
        }));
    }

    let known_total = if allowed_models.is_empty() {
        stats.known_total.or(if stats.window_tokens > 0 {
            Some(stats.window_tokens)
        } else {
            None
        })
    } else if filtered_total > 0 {
        Some(filtered_total)
    } else {
        None
    };

    let (state, cov) = if known_total.is_some() {
        ("available", "complete")
    } else {
        ("empty", "not_recorded")
    };

    let mut payload = serde_json::json!({
        "schema": USAGE_SCHEMA_ID,
        "session_ref": session.key(),
        "runtime": session.source,
        "state": state,
        "history_view": history_view,
        "watermark": true,
        "entries_read": stats.activity.len(),
        "models": model_names,
        "matched_records": by_model_rows.len(),
        "unlinked_records": 0,
        "summary": {
            "session_ref": session.key(),
            "runtime": session.source,
            "history_view": history_view,
            "coverage": cov,
            "metrics": {
                "input_total": MetricSummary::not_recorded("not_recorded"),
                "cache_read": MetricSummary::not_recorded("not_recorded"),
                "cache_write": MetricSummary::not_recorded("not_recorded"),
                "output_total": MetricSummary::not_recorded("not_recorded"),
                "reasoning": MetricSummary::not_recorded("not_recorded"),
                "total_tokens": MetricSummary::from_total(known_total, cov),
            },
            "cost": {
                "known_total": serde_json::Value::Null,
                "detail_total": serde_json::Value::Null,
                "complete_total": serde_json::Value::Null,
                "unattributed": serde_json::Value::Null,
                "coverage": "not_recorded",
                "groups": [],
                "contributing": [],
            },
            "by_model": by_model_rows,
        },
        "diagnostics": [],
    });

    let mut selectors: BTreeMap<&str, serde_json::Value> = BTreeMap::new();
    if let Some(ref tid) = q.turn_id {
        selectors.insert("turn_id", serde_json::json!(tid));
    }
    if let Some(ref mid) = q.message_id {
        selectors.insert("message_id", serde_json::json!(mid));
    }
    if !q.models.is_empty() {
        selectors.insert("models", serde_json::json!(q.models));
    }
    if !selectors.is_empty() {
        if let Some(obj) = payload.as_object_mut() {
            obj.insert(
                "selectors".to_string(),
                serde_json::to_value(selectors).unwrap_or_default(),
            );
        }
    }

    if q.detail != "summary" {
        let items = payload["summary"]["by_model"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        if offset > items.len() {
            return Err(ApiError::usage("cursor offset beyond available items"));
        }
        let page_size = q.limit.unwrap_or(50) as usize;
        let end = (offset + page_size).min(items.len());
        let page = items[offset..end].to_vec();
        let next_cursor = if end < items.len() {
            Some(end.to_string())
        } else {
            None
        };
        if let Some(obj) = payload.as_object_mut() {
            obj.insert(
                "detail".to_string(),
                serde_json::json!({
                    "kind": q.detail,
                    "items": page,
                    "returned": page.len(),
                    "total": items.len(),
                    "next_cursor": next_cursor,
                }),
            );
        }
    }

    Ok(payload)
}
