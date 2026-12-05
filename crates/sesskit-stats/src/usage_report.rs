//! Native observations and reconciled usage over one session.

use std::collections::{hash_map::DefaultHasher, BTreeMap, BTreeSet};
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};

use serde_json::{json, Value};
use sesskit_core::commands::resolve_ref_projected;
use sesskit_core::envelope::{ApiError, EXIT_ERROR};
use sesskit_core::models::SessionInfo;
use sesskit_core::parsers::ScanOptions;

use crate::usage::{self, Counter, Normalized, Observation, Record, Scope, Standing};
use crate::{antigravity, claude, codex, opencode, pi};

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
    pub active_branch: bool,
    pub scan_limit: usize,
    pub include_missing_cwd: bool,
}

fn observations(session: &SessionInfo, active: bool) -> Result<Option<Vec<Observation>>, ApiError> {
    let path = Path::new(&session.path);
    let usage = match session.source.as_str() {
        "claude" => claude::read_observations(path),
        "codex" => codex::read_observations(path),
        "pi" => pi::read_observations(path, active),
        "antigravity" => antigravity::read_observations(path),
        "opencode" => opencode::read_observations(path, &session.id).ok(),
        _ => return Ok(None),
    };
    usage.map(Some).ok_or_else(|| {
        ApiError::new(
            "load_failed",
            format!("cannot read usage history: {}", session.key()),
            EXIT_ERROR,
        )
    })
}

fn scope_name(scope: Scope) -> &'static str {
    match scope {
        Scope::Call => "call",
        Scope::Message => "message",
        Scope::Turn => "turn",
        Scope::Session => "session",
        Scope::Unknown => "unknown",
    }
}

fn counter_name(counter: Counter) -> &'static str {
    match counter {
        Counter::Absolute => "absolute",
        Counter::Cumulative => "cumulative",
        Counter::Unknown => "unknown",
    }
}

fn standing_name(standing: Standing) -> &'static str {
    match standing {
        Standing::Firm => "firm",
        Standing::Ambiguous => "ambiguous",
        Standing::Conflicted => "conflicted",
    }
}

fn record_id(runtime: &str, index: usize) -> String {
    format!("{runtime}:rec:{index:04}")
}

fn observation_id(session: &str, index: usize) -> String {
    format!("{session}:obs:{index:04}")
}

fn correlation(o: &Observation) -> Value {
    json!({"response_id":o.response_id,"turn_id":o.turn_id,"message_id":o.message_id})
}

fn normalized(n: &Normalized) -> Value {
    json!({"input_total":n.input_total,"input_uncached":n.input_uncached,"cache_read":n.cache_read,"cache_write":n.cache_write,
        "output_total":n.output_total,"reasoning":n.reasoning,"total":n.total,"reported_total":n.reported_total,"cost":n.cost,
        "currency":null,"cost_basis":"unknown","gaps":[],"derivation":[]})
}

fn operation(scope: Scope) -> &'static str {
    match scope {
        Scope::Call | Scope::Message => "model_call",
        _ => "unknown",
    }
}

fn item_observation(runtime: &str, session: &str, i: usize, o: &Observation) -> Value {
    let location = if o.record.is_empty() {
        format!("observation:{i}")
    } else {
        o.record.clone()
    };
    let n = &o.normalized;
    json!({"observation_id":observation_id(session,i),"runtime":runtime,"record":location,
        "scope":{"kind":scope_name(o.scope),"id":o.scope_id},"counter":{"kind":counter_name(o.counter),"name":o.counter_name},
        "operation":operation(o.scope),"correlation":correlation(o),"model":o.model,
        "usage":{"input":n.input_uncached.or(n.input_total),"output":n.output_total,"cache_read":n.cache_read,
                 "cache_write":n.cache_write,"reasoning":n.reasoning,"total":n.reported_total.or(n.total),"cost":n.cost},
        "cost_basis":"unknown","quality":"unknown","evidence":{"origin":"native","field":"usage","record":location}})
}

fn item_record(runtime: &str, session: &str, r: &Record, observations: &[Observation]) -> Value {
    let first = &observations[r.observation_indices[0]];
    let ids: Vec<_> = r
        .observation_indices
        .iter()
        .map(|&i| observation_id(session, i))
        .collect();
    json!({"usage_id":record_id(runtime,r.index),"runtime":runtime,"observation_ids":ids,
        "scope":{"kind":scope_name(r.scope),"id":first.scope_id},"counter":{"kind":counter_name(r.counter),"name":r.counter_name},
        "operation":operation(r.scope),"correlation":correlation(first),"model":r.model,"standing":standing_name(r.standing),
        "revision":if r.counter == Counter::Cumulative { ids.len().saturating_sub(1) } else { 0 },
        "normalized":normalized(&r.normalized),"diagnostics":[]})
}

fn matches_observation(q: &UsageQuery, o: &Observation) -> bool {
    if let Some(id) = &q.turn_id {
        if o.turn_id.as_ref() != Some(id) {
            return false;
        }
    }
    if let Some(id) = &q.message_id {
        if o.message_id.as_ref() != Some(id) && o.response_id.as_ref() != Some(id) {
            return false;
        }
    }
    q.models.is_empty()
        || o.model
            .as_ref()
            .or(o.context_model.as_ref())
            .is_some_and(|m| q.models.contains(m))
}

type Metric = (&'static str, fn(&Normalized) -> Option<i64>);
const METRICS: &[Metric] = &[
    ("input_total", |n| n.input_total),
    ("cache_read", |n| n.cache_read),
    ("cache_write", |n| n.cache_write),
    ("output_total", |n| n.output_total),
    ("reasoning", |n| n.reasoning),
    ("total_tokens", Normalized::effective_total),
];

fn metric(
    runtime: &str,
    records: &[&Record],
    value: fn(&Normalized) -> Option<i64>,
    default: &str,
) -> Value {
    let projected: Vec<_> = records
        .iter()
        .map(|r| {
            let mut r = (*r).clone();
            // Use the same non-overlap rules for each metric, without substituting
            // native total tokens for an unknown component.
            r.normalized = Normalized {
                total: value(&r.normalized),
                ..Default::default()
            };
            r
        })
        .collect();
    let (total, parts) = usage::known_total(&projected.iter().collect::<Vec<_>>());
    let record_by_index: BTreeMap<_, _> = projected
        .iter()
        .map(|record| (record.index, record))
        .collect();
    let mut detail = None;
    let mut interval = None;
    let mut ids = BTreeSet::new();
    for part in parts {
        let target = if record_by_index[&part.index].counter == Counter::Cumulative {
            &mut interval
        } else {
            &mut detail
        };
        *target = Some(target.unwrap_or(0i64).saturating_add(part.tokens));
        ids.insert(record_id(runtime, part.index));
    }
    let coverage = if records
        .iter()
        .any(|r| r.standing == Standing::Conflicted && value(&r.normalized).is_some())
    {
        "conflicted"
    } else if total.is_some() {
        "partial"
    } else {
        default
    };
    json!({"known_total":total,"detail_total":detail,"interval_total":interval,"complete_total":null,
        "reported_total":null,"total_to_report":total,"unattributed":null,"coverage":coverage,"contributing":ids})
}

fn costs(runtime: &str, records: &[&Record], default: &str) -> Value {
    let mut total = None;
    let mut ids = Vec::new();
    for r in records {
        // No currency or billing basis is inferred for older collectors.
        // Only direct call/message evidence with no declared turn counter is additive here.
        if r.standing == Standing::Firm
            && r.counter == Counter::Absolute
            && r.turn_id.is_none()
            && matches!(r.scope, Scope::Call | Scope::Message)
        {
            if let Some(cost) = r.normalized.cost {
                total = Some(total.unwrap_or(0.0) + cost);
                ids.push(record_id(runtime, r.index));
            }
        }
    }
    let coverage = if total.is_some() { "partial" } else { default };
    let groups = if total.is_some() {
        vec![json!({"currency":null,"basis":"unknown","total":total,"records":ids})]
    } else {
        Vec::new()
    };
    json!({"known_total":total,"detail_total":total,"complete_total":null,"unattributed":null,"coverage":coverage,"groups":groups,"contributing":ids})
}

fn page(
    q: &UsageQuery,
    reference: &str,
    items: Vec<Value>,
    counts: (usize, usize),
    view: &str,
) -> Result<Value, ApiError> {
    let mut hash = DefaultHasher::new();
    (
        reference,
        &q.detail,
        &q.turn_id,
        &q.message_id,
        &q.models,
        view,
    )
        .hash(&mut hash);
    items.hash(&mut hash);
    let prefix = format!("v2:{:016x}:", hash.finish());
    let offset = if let Some(cursor) = &q.cursor {
        cursor
            .strip_prefix(&prefix)
            .and_then(|n| n.parse::<usize>().ok())
            .filter(|&n| n <= items.len())
            .ok_or_else(|| ApiError::usage("invalid or stale usage cursor"))?
    } else {
        0
    };
    let end = offset
        .saturating_add(q.limit.unwrap_or(100) as usize)
        .min(items.len());
    let cursor = (end < items.len()).then(|| format!("{prefix}{end}"));
    Ok(
        json!({"kind":q.detail,"items":items[offset..end],"returned":end-offset,"total":items.len(),
        "has_more":cursor.is_some(),"cursor":cursor,"next_cursor":cursor,
        "read_coverage":{"observed":counts.0,"records":counts.1},"scope":{"history_view":view},"omitted_native_subdivisions":0}),
    )
}

pub fn run_usage(q: &UsageQuery) -> Result<Value, ApiError> {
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
    if q.limit.is_some_and(|n| n <= 0) {
        return Err(ApiError::usage("--limit must be positive"));
    }
    if q.turn_id.is_some() && q.message_id.is_some() {
        return Err(ApiError::usage(
            "--turn-id and --message-id are mutually exclusive",
        ));
    }
    let opts = ScanOptions {
        home: q.home.clone(),
        limit: q.scan_limit,
        include_missing_cwd: q.include_missing_cwd,
    };
    let session = resolve_ref_projected(&q.session_ref, &opts, false)?;
    let runtime = session.source.as_str();
    let reference = session.key();
    let active = q.active_branch && runtime == "pi";
    let view = if active {
        "active_branch"
    } else {
        "all_branches"
    };
    let available = observations(&session, active)?;
    let supported = available.is_some();
    let observations = available.unwrap_or_default();
    let records = usage::reconcile(&observations);
    let selected: Vec<_> = records
        .iter()
        .filter(|r| {
            r.observation_indices
                .iter()
                .any(|&i| matches_observation(q, &observations[i]))
        })
        .collect();
    let selected_index: BTreeSet<_> = selected
        .iter()
        .flat_map(|r| r.observation_indices.iter().copied())
        .collect();
    let models: BTreeSet<_> = observations
        .iter()
        .filter_map(|o| o.model.as_ref().or(o.context_model.as_ref()))
        .collect();
    let default = if !supported {
        "unsupported"
    } else if selected.is_empty() {
        "not_recorded"
    } else {
        "unknown"
    };
    let metrics: BTreeMap<_, _> = METRICS
        .iter()
        .map(|&(name, value)| (name, metric(runtime, &selected, value, default)))
        .collect();
    let coverage = metrics["total_tokens"]["coverage"]
        .as_str()
        .unwrap_or(default);
    let mut by_model = Vec::new();
    for model in &models {
        let subset: Vec<_> = selected
            .iter()
            .copied()
            .filter(|r| r.model.as_ref() == Some(*model))
            .collect();
        if subset.is_empty() {
            continue;
        }
        by_model.push(json!({"model":model,"provider":null,"records":subset.len(),
            "input_total":metric(runtime,&subset,|n| n.input_total,default)["known_total"],
            "output_total":metric(runtime,&subset,|n| n.output_total,default)["known_total"],
            "total_tokens":metric(runtime,&subset,Normalized::effective_total,default)["known_total"]}));
    }
    let diagnostics = if q.active_branch && !active {
        vec!["active-branch usage is available only for Pi; read all branches"]
    } else {
        Vec::new()
    };
    let mut payload = json!({"schema":USAGE_SCHEMA_ID,"session_ref":reference,"runtime":runtime,"history_view":view,
        "state":if !supported { "unsupported" } else if observations.is_empty() { "empty" } else { "available" },
        "watermark":supported,"models":models,"matched_records":selected.len(),"unlinked_records":0,"diagnostics":diagnostics,
        "summary":{"session_ref":reference,"runtime":runtime,"history_view":view,"coverage":coverage,
            "metrics":metrics,"cost":costs(runtime,&selected,default),"by_model":by_model}});
    if q.turn_id.is_some() || q.message_id.is_some() || !q.models.is_empty() {
        let mut selectors = serde_json::Map::new();
        if let Some(id) = &q.turn_id {
            selectors.insert("turn_id".into(), json!(id));
        }
        if let Some(id) = &q.message_id {
            selectors.insert("message_id".into(), json!(id));
        }
        if !q.models.is_empty() {
            selectors.insert("models".into(), json!(q.models));
        }
        payload["selectors"] = Value::Object(selectors);
    }
    if q.detail != "summary" {
        let items = match q.detail.as_str() {
            "records" => selected
                .iter()
                .map(|r| item_record(runtime, &reference, r, &observations))
                .collect(),
            "observations" => selected_index
                .iter()
                .map(|&i| item_observation(runtime, &reference, i, &observations[i]))
                .collect(),
            _ => {
                let mut seen = BTreeSet::new();
                selected_index.iter().filter_map(|&i| {
                    let o = &observations[i];
                    let message = o.message_id.as_ref().or(o.response_id.as_ref())?;
                    if !matches!(o.scope,Scope::Message | Scope::Call) || !seen.insert(message) { return None; }
                    Some(json!({"seq":i+1,"message_id":message,"response_id":o.response_id,"turn_id":o.turn_id,
                        "model":o.model,"requested_model":null,"provider":null,"attribution":"message"}))
                }).collect()
            }
        };
        payload["detail"] = page(
            q,
            &reference,
            items,
            (observations.len(), records.len()),
            view,
        )?;
    }
    Ok(payload)
}
