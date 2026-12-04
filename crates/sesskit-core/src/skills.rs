//! Normalized cross-runtime skill invocation extractor (`sesskit.skills/v1`).

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde::Serialize;
use serde_json::Value;

use crate::commands::resolve_ref_projected;
use crate::envelope::{ApiError, EXIT_USAGE};
use crate::models::SessionInfo;
use crate::parsers::{parser_by_id, registered_parsers, ScanOptions};
use crate::transcript::{load_event_summary, TranscriptEvent};

pub const SKILLS_SCHEMA_ID: &str = "sesskit.skills/v1";

#[derive(Debug, Clone, Serialize)]
pub struct Evidence {
    pub origin: &'static str,
    pub field: Option<String>,
    pub record: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SkillInvocation {
    pub name: String,
    pub bare_name: String,
    pub trigger: &'static str,
    pub detection: &'static str,
    pub evidence: Evidence,
    pub arguments: Option<String>,
    pub path: Option<String>,
    pub call_id: Option<String>,
    pub seq: Option<usize>,
    pub ts: Option<f64>,
    pub turn_id: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SkillSummaryRow {
    pub name: String,
    pub bare_name: String,
    pub total: usize,
    pub explicit_count: usize,
    pub auto_count: usize,
    pub unknown_count: usize,
    pub detections: BTreeMap<String, usize>,
    pub last_ts: Option<f64>,
    pub session_count: usize,
    pub runtimes: Vec<String>,
}

pub fn bare_skill_name(name: &str) -> String {
    let trimmed = name.trim().trim_start_matches('/');
    trimmed
        .rsplit_once(':')
        .map_or(trimmed, |(_, rhs)| rhs)
        .to_string()
}

fn extract_skill_md_name(path_str: &str) -> Option<String> {
    let p = Path::new(path_str.trim());
    let fname = p.file_name()?.to_str()?;
    if fname != "SKILL.md" {
        return None;
    }
    let dir_name = p.parent()?.file_name()?.to_str()?.trim();
    if dir_name.is_empty() {
        None
    } else {
        Some(dir_name.to_string())
    }
}

fn extract_path_from_input(input: &Value) -> Option<String> {
    if let Some(obj) = input.as_object() {
        for key in ["path", "file_path", "Path", "AbsolutePath", "target_file"] {
            if let Some(s) = obj.get(key).and_then(Value::as_str) {
                return Some(s.to_string());
            }
        }
    } else if let Some(s) = input.as_str() {
        if let Ok(v) = serde_json::from_str::<Value>(s) {
            return extract_path_from_input(&v);
        }
    }
    None
}

fn extract_skill_attr(tag: &str, attr: &str) -> Option<String> {
    let needle = format!("{attr}=\"");
    let start = tag.find(&needle)? + needle.len();
    let end = tag[start..].find('"')? + start;
    let val = tag[start..end].trim();
    if val.is_empty() {
        None
    } else {
        Some(val.to_string())
    }
}

/// Extract normalized skill invocations from a session's transcript events.
pub fn extract_skills_from_events(events: &[TranscriptEvent]) -> Vec<SkillInvocation> {
    let mut out = Vec::new();
    for ev in events {
        match ev.event_type {
            "user_message" => {
                let Some(ref text) = ev.text else { continue };
                // Pi `<skill name="..." location="...">` attached blocks
                let mut rest = text.as_str();
                while let Some(idx) = rest.find("<skill ") {
                    let after = &rest[idx..];
                    let Some(gt) = after.find('>') else { break };
                    let tag = &after[..=gt];
                    if let Some(name) = extract_skill_attr(tag, "name") {
                        let path = extract_skill_attr(tag, "location");
                        out.push(SkillInvocation {
                            bare_name: bare_skill_name(&name),
                            name,
                            trigger: "explicit",
                            detection: "attached",
                            evidence: Evidence {
                                origin: "native",
                                field: Some("content.<skill>".to_string()),
                                record: None,
                            },
                            arguments: None,
                            path,
                            call_id: None,
                            seq: Some(ev.seq),
                            ts: ev.ts,
                            turn_id: None,
                        });
                    }
                    rest = &after[gt + 1..];
                }
            }
            "tool_call" => {
                let Some(ref tool_name) = ev.name else {
                    continue;
                };
                let low = tool_name.to_lowercase();
                if low == "skill" || low.ends_with("_skill") {
                    if let Some(ref input) = ev.input {
                        let skill_name = input
                            .get("skill")
                            .or_else(|| input.get("name"))
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty());
                        if let Some(name) = skill_name {
                            let args = input
                                .get("args")
                                .or_else(|| input.get("arguments"))
                                .and_then(Value::as_str)
                                .map(str::to_string);
                            out.push(SkillInvocation {
                                bare_name: bare_skill_name(name),
                                name: name.to_string(),
                                trigger: "auto",
                                detection: "skill_tool",
                                evidence: Evidence {
                                    origin: "native",
                                    field: Some("tool_call.name".to_string()),
                                    record: ev.id.clone(),
                                },
                                arguments: args,
                                path: None,
                                call_id: ev.id.clone(),
                                seq: Some(ev.seq),
                                ts: ev.ts,
                                turn_id: None,
                            });
                        }
                    }
                } else if ev.kind.as_deref() == Some("read") {
                    if let Some(ref input) = ev.input {
                        if let Some(path_str) = extract_path_from_input(input) {
                            if let Some(name) = extract_skill_md_name(&path_str) {
                                out.push(SkillInvocation {
                                    bare_name: bare_skill_name(&name),
                                    name,
                                    trigger: "auto",
                                    detection: "file_read",
                                    evidence: Evidence {
                                        origin: "inferred",
                                        field: Some("tool_call.input.path".to_string()),
                                        record: ev.id.clone(),
                                    },
                                    arguments: None,
                                    path: Some(path_str),
                                    call_id: ev.id.clone(),
                                    seq: Some(ev.seq),
                                    ts: ev.ts,
                                    turn_id: None,
                                });
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }
    out
}

pub fn summarize_skills(items: &[(String, String, SkillInvocation)]) -> Vec<SkillSummaryRow> {
    struct Acc {
        bare_name: String,
        total: usize,
        explicit_count: usize,
        auto_count: usize,
        unknown_count: usize,
        detections: BTreeMap<String, usize>,
        last_ts: Option<f64>,
        sessions: BTreeSet<String>,
        runtimes: BTreeSet<String>,
    }

    let mut groups: BTreeMap<String, Acc> = BTreeMap::new();
    for (session_key, runtime, inv) in items {
        let acc = groups.entry(inv.name.clone()).or_insert_with(|| Acc {
            bare_name: inv.bare_name.clone(),
            total: 0,
            explicit_count: 0,
            auto_count: 0,
            unknown_count: 0,
            detections: BTreeMap::new(),
            last_ts: None,
            sessions: BTreeSet::new(),
            runtimes: BTreeSet::new(),
        });
        acc.total += 1;
        match inv.trigger {
            "explicit" => acc.explicit_count += 1,
            "auto" => acc.auto_count += 1,
            _ => acc.unknown_count += 1,
        }
        *acc.detections.entry(inv.detection.to_string()).or_insert(0) += 1;
        if let Some(ts) = inv.ts {
            acc.last_ts = Some(acc.last_ts.map_or(ts, |c| c.max(ts)));
        }
        acc.sessions.insert(session_key.clone());
        acc.runtimes.insert(runtime.clone());
    }

    let mut rows: Vec<SkillSummaryRow> = groups
        .into_iter()
        .map(|(name, acc)| SkillSummaryRow {
            name,
            bare_name: acc.bare_name,
            total: acc.total,
            explicit_count: acc.explicit_count,
            auto_count: acc.auto_count,
            unknown_count: acc.unknown_count,
            detections: acc.detections,
            last_ts: acc.last_ts,
            session_count: acc.sessions.len(),
            runtimes: acc.runtimes.into_iter().collect(),
        })
        .collect();
    rows.sort_by(|a, b| b.total.cmp(&a.total).then_with(|| a.name.cmp(&b.name)));
    rows
}

#[derive(Debug, Clone)]
pub struct SkillsQuery {
    pub home: PathBuf,
    pub session_ref: Option<String>,
    pub runtime: Option<String>,
    pub trigger: Option<String>,
    pub detail: String,
    pub since: Option<f64>,
    pub until: Option<f64>,
    pub limit: usize,
    pub include_missing_cwd: bool,
}

pub fn run_skills(q: &SkillsQuery) -> Result<serde_json::Value, ApiError> {
    if let Some(ref trig) = q.trigger {
        if !matches!(trig.as_str(), "explicit" | "auto" | "unknown") {
            return Err(ApiError::usage(
                "--trigger must be explicit, auto, or unknown",
            ));
        }
    }
    if !matches!(q.detail.as_str(), "summary" | "invocations") {
        return Err(ApiError::usage("--detail must be summary or invocations"));
    }

    if let Some(ref sref) = q.session_ref {
        let opts = ScanOptions {
            limit: 200,
            include_missing_cwd: q.include_missing_cwd,
            home: q.home.clone(),
        };
        let session = resolve_ref_projected(sref, &opts, false)?;
        let events = load_event_summary(&session)?;
        let mut invs = extract_skills_from_events(&events);
        if let Some(ref trig) = q.trigger {
            invs.retain(|i| i.trigger == trig.as_str());
        }
        let state = if invs.is_empty() {
            "empty"
        } else {
            "available"
        };
        let paired: Vec<(String, String, SkillInvocation)> = invs
            .iter()
            .cloned()
            .map(|i| (session.key(), session.source.clone(), i))
            .collect();
        let summary = summarize_skills(&paired);
        return Ok(serde_json::json!({
            "schema": SKILLS_SCHEMA_ID,
            "state": state,
            "runtime": session.source,
            "session_id": session.id,
            "invocations": invs,
            "summary": summary,
        }));
    }

    let opts = ScanOptions {
        limit: q.limit.max(1),
        include_missing_cwd: q.include_missing_cwd,
        home: q.home.clone(),
    };
    let sessions: Vec<SessionInfo> = match &q.runtime {
        Some(rt) => {
            let Some(parser) = parser_by_id(rt) else {
                return Err(ApiError::new(
                    "usage_error",
                    format!("unknown runtime: {rt}"),
                    EXIT_USAGE,
                ));
            };
            parser.scan_projected(&opts, false).unwrap_or_default()
        }
        None => registered_parsers()
            .into_iter()
            .flat_map(|p| p.scan_projected(&opts, false).unwrap_or_default())
            .collect(),
    };

    let filtered_sessions: Vec<SessionInfo> = sessions
        .into_iter()
        .filter(|s| {
            if let Some(since) = q.since {
                if s.mtime < since {
                    return false;
                }
            }
            if let Some(until) = q.until {
                if s.mtime > until {
                    return false;
                }
            }
            true
        })
        .collect();

    let mut paired = Vec::new();
    let mut flat_invocations = Vec::new();
    let mut sessions_with_skills = BTreeSet::new();

    let batches = crate::parsers::map_sessions(&filtered_sessions, |session| {
        let Ok(events) = load_event_summary(session) else {
            return Vec::new();
        };
        let mut invocations = extract_skills_from_events(&events);
        if let Some(ref trigger) = q.trigger {
            invocations.retain(|i| i.trigger == trigger.as_str());
        }
        invocations
    });
    for (session, invocations) in filtered_sessions.iter().zip(batches) {
        if invocations.is_empty() {
            continue;
        }
        let key = session.key();
        sessions_with_skills.insert(key.clone());
        for invocation in invocations {
            if q.detail == "invocations" {
                let mut row = serde_json::to_value(&invocation).unwrap_or_default();
                row["session"] = serde_json::json!(key);
                row["runtime"] = serde_json::json!(session.source);
                flat_invocations.push(row);
            }
            paired.push((key.clone(), session.source.clone(), invocation));
        }
    }

    let summary = summarize_skills(&paired);
    let mut payload = serde_json::json!({
        "schema": SKILLS_SCHEMA_ID,
        "mode": "summary",
        "scanned_sessions": filtered_sessions.len(),
        "sessions_with_skills": sessions_with_skills.len(),
        "total_invocations": paired.len(),
        "summary": summary,
    });
    if q.detail == "invocations" {
        if let Some(obj) = payload.as_object_mut() {
            obj.insert(
                "invocations".to_string(),
                serde_json::Value::Array(flat_invocations),
            );
        }
    }
    Ok(payload)
}
