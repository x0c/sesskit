//! Conformance and real-history verification over local sessions (`sesskit verify`).
//!
//! Emits counts and timings only — never private content or file paths.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Instant;

use crate::envelope::ApiError;
use crate::parsers::{parser_by_id, registered_parsers, ScanOptions};
use crate::skills::extract_skills_from_events;
use crate::transcript::load_events;

#[derive(Debug, Clone)]
pub struct VerifyQuery {
    pub home: PathBuf,
    pub runtimes: Vec<String>,
    pub sample: usize,
    pub include_missing_cwd: bool,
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

    for parser in &parsers {
        let rt_t0 = Instant::now();
        let rt_id = parser.id().to_string();
        let sessions = match parser.scan_sessions(&opts) {
            Ok(s) => s,
            Err(_) => {
                total_failures += 1;
                per_runtime.insert(
                    rt_id,
                    serde_json::json!({
                        "passed": false,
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

        for session in &sessions {
            match parser.load_conversation(session, false) {
                Ok(_) => loaded += 1,
                Err(_) => {
                    failures += 1;
                    continue;
                }
            }
            match load_events(session) {
                Ok(events) => {
                    // Check seq monotonicity (1..=N)
                    let seq_ok = events.iter().enumerate().all(|(i, ev)| ev.seq == i + 1);
                    if !seq_ok {
                        failures += 1;
                    }
                    rt_events += events.len();
                    rt_skills += extract_skills_from_events(&events).len();
                }
                Err(_) => failures += 1,
            }
        }

        total_scanned += sessions.len();
        total_loaded += loaded;
        total_events += rt_events;
        total_skills += rt_skills;
        total_failures += failures;

        per_runtime.insert(
            rt_id,
            serde_json::json!({
                "passed": failures == 0,
                "scanned": sessions.len(),
                "loaded": loaded,
                "events": rt_events,
                "skills": rt_skills,
                "failures": failures,
                "elapsed_ms": rt_t0.elapsed().as_millis() as u64,
            }),
        );
    }

    let passed = total_failures == 0;
    let report = serde_json::json!({
        "passed": passed,
        "sample": q.sample,
        "totals": {
            "scanned": total_scanned,
            "loaded": total_loaded,
            "events": total_events,
            "skills": total_skills,
            "failures": total_failures,
            "elapsed_ms": t0.elapsed().as_millis() as u64,
        },
        "runtimes": per_runtime,
    });
    Ok((report, passed))
}
