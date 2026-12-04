//! Conformance and real-history verification over local sessions (`sesskit verify`).
//!
//! Emits counts and timings only — never private content or file paths.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime};

use crate::envelope::ApiError;
use crate::models::ConversationMessage;
use crate::parsers::{parser_by_id, registered_parsers, ScanOptions};
use crate::skills::extract_skills_from_events;
use crate::transcript::{load_event_summary, TranscriptEvent};

#[derive(Debug, Clone)]
pub struct VerifyQuery {
    pub home: PathBuf,
    pub runtimes: Vec<String>,
    pub sample: usize,
    pub include_missing_cwd: bool,
}

fn history_signature(path: &Path) -> Vec<Option<(u64, Option<SystemTime>)>> {
    let mut wal = path.as_os_str().to_os_string();
    wal.push("-wal");
    [
        path.to_path_buf(),
        PathBuf::from(wal),
        path.join("prompt_history.json"),
        path.join("store.db"),
        path.join("store.db-wal"),
    ]
    .iter()
    .map(|p| {
        std::fs::metadata(p)
            .ok()
            .map(|m| (m.len(), m.modified().ok()))
    })
    .collect()
}

fn normalize(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

// Some plain readers join multiple blocks. Match ordered text within each
// role run rather than treating a contiguous sequence number as proof of parity.
fn covers_conversation(
    runtime: &str,
    messages: &[ConversationMessage],
    events: &[TranscriptEvent],
) -> bool {
    let mut spans: Vec<(&str, String)> = Vec::new();
    for e in events {
        let role = match e.event_type {
            "user_message" => "user",
            "assistant_message" => "assistant",
            _ => continue,
        };
        let Some(text) = e.text.as_deref() else {
            continue;
        };
        let text = if runtime == "pi" && role == "user" {
            normalize(&crate::parsers::pi::unwrap_user_text(text))
        } else {
            normalize(text)
        };
        if text.is_empty() {
            continue;
        }
        if let Some((last_role, prior)) = spans.last_mut().filter(|(r, _)| *r == role) {
            let _ = last_role;
            prior.push(' ');
            prior.push_str(&text);
        } else {
            spans.push((role, text));
        }
    }
    let mut span_idx = 0;
    let mut offset = 0;
    messages.iter().all(|m| {
        let expected = normalize(&m.text);
        if expected.is_empty() {
            return false;
        }
        while let Some((role, body)) = spans.get(span_idx) {
            if *role == m.role {
                if let Some(i) = body[offset..].find(&expected) {
                    offset += i + expected.len();
                    return true;
                }
            }
            span_idx += 1;
            offset = 0;
        }
        false
    })
}

pub fn run_verify(q: &VerifyQuery) -> Result<(serde_json::Value, bool), ApiError> {
    let t0 = Instant::now();
    let parsers = if q.runtimes.is_empty() {
        registered_parsers()
    } else {
        let mut out = Vec::new();
        for rt in &q.runtimes {
            let Some(p) = parser_by_id(rt) else {
                return Err(ApiError::not_found(format!("unregistered runtime: {rt}")));
            };
            out.push(p);
        }
        out
    };

    let opts = ScanOptions {
        limit: q.sample,
        include_missing_cwd: q.include_missing_cwd,
        home: q.home.clone(),
    };

    let mut per_runtime: BTreeMap<String, serde_json::Value> = BTreeMap::new();
    let mut total_scanned = 0usize;
    let mut total_loaded = 0usize;
    let mut total_events = 0usize;
    let mut total_skills = 0usize;
    let mut total_failures = 0usize;
    let mut total_inconclusive = 0usize;
    let mut total_unverified = 0usize;

    for parser in &parsers {
        let rt_t0 = Instant::now();
        let rt_id = parser.id().to_string();
        let scanned = if q.sample == 0 {
            Ok(Vec::new())
        } else {
            parser.scan_projected(&opts, false)
        };
        let sessions = match scanned {
            Ok(s) => s,
            Err(_) => {
                total_failures += 1;
                per_runtime.insert(
                    rt_id,
                    serde_json::json!({
                        "passed": false,
                        "verification_state": "failed",
                        "scanned": 0,
                        "loaded": 0,
                        "failures": 1,
                        "elapsed_ms": rt_t0.elapsed().as_millis() as u64,
                    }),
                );
                continue;
            }
        };

        let mut loaded = 0usize;
        let mut rt_events = 0usize;
        let mut rt_skills = 0usize;
        let mut failures = 0usize;
        let mut inconclusive = 0usize;
        let mut projection_mismatches = 0usize;

        enum Check {
            Inconclusive,
            Unreadable,
            Loaded {
                events: usize,
                skills: usize,
                contiguous: bool,
                projection: bool,
            },
        }
        let checks = crate::parsers::map_sessions(&sessions, |session| {
            let path = Path::new(&session.path);
            let before = history_signature(path);
            let messages = parser.load_conversation(session, true);
            let events = load_event_summary(session);
            let activity = (session.source != "kimi")
                .then(|| crate::activity::read_activity(&session.source, &session.id, path));
            if before != history_signature(path)
                || activity.as_ref().is_some_and(|r| {
                    r.as_ref()
                        .err()
                        .is_some_and(|e| e.code == "history_changed")
                })
            {
                return Check::Inconclusive;
            }
            let activity_ok = activity.is_none_or(|r| r.is_ok_and(|snap| snap.invariants_hold()));
            if !activity_ok {
                return Check::Unreadable;
            }
            match (messages, events) {
                (Ok(messages), Ok(events)) => Check::Loaded {
                    events: events.len(),
                    skills: extract_skills_from_events(&events).len(),
                    contiguous: events
                        .iter()
                        .enumerate()
                        .all(|(i, event)| event.seq == i + 1),
                    projection: covers_conversation(&session.source, &messages, &events),
                },
                _ => Check::Unreadable,
            }
        });
        for check in checks {
            match check {
                Check::Inconclusive => inconclusive += 1,
                Check::Unreadable => failures += 1,
                Check::Loaded {
                    events,
                    skills,
                    contiguous,
                    projection,
                } => {
                    loaded += 1;
                    projection_mismatches += usize::from(!projection);
                    failures += usize::from(!contiguous || !projection);
                    rt_events += events;
                    rt_skills += skills;
                }
            }
        }
        total_inconclusive += inconclusive;
        total_unverified += usize::from(sessions.is_empty());
        let state = if failures > 0 {
            "failed"
        } else if inconclusive > 0 {
            "inconclusive"
        } else if sessions.is_empty() {
            "unverified"
        } else {
            "passed"
        };

        total_scanned += sessions.len();
        total_loaded += loaded;
        total_events += rt_events;
        total_skills += rt_skills;
        total_failures += failures;

        per_runtime.insert(
            rt_id,
            serde_json::json!({
                "passed": state == "passed",
                "verification_state": state,
                "inconclusive": inconclusive,
                "projection_mismatches": projection_mismatches,
                "scanned": sessions.len(),
                "loaded": loaded,
                "events": rt_events,
                "skills": rt_skills,
                "failures": failures,
                "elapsed_ms": rt_t0.elapsed().as_millis() as u64,
            }),
        );
    }

    let state = if total_failures > 0 {
        "failed"
    } else if total_inconclusive > 0 {
        "inconclusive"
    } else if total_unverified > 0 {
        "unverified"
    } else {
        "passed"
    };
    let passed = state == "passed";
    let report = serde_json::json!({
        "passed": passed,
        "verification_state": state,
        "sample": q.sample,
        "totals": {
            "scanned": total_scanned,
            "loaded": total_loaded,
            "events": total_events,
            "skills": total_skills,
            "failures": total_failures,
            "inconclusive": total_inconclusive,
            "unverified_runtimes": total_unverified,
            "elapsed_ms": t0.elapsed().as_millis() as u64,
        },
        "runtimes": per_runtime,
    });
    Ok((report, passed))
}
