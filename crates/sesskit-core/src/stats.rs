//! Windowed active-time ledger primitives and native stats builder.
//!
//! Pure math mirrors `src/sesskit/stats.py` and `crates/sesskit-stats/src/aggregate.rs`:
//! consecutive activity at most `ACTIVE_GAP` seconds apart merges into one interval,
//! each interval extends `EVENT_TAIL` seconds past its last record, and touching
//! intervals are not concurrent.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use serde::Serialize;
use sesskit_stats::{collect, Window};

use crate::timeutil::format_message_time;

pub const STATS_SCHEMA_ID: &str = "sesskit.stats/v1";
pub const ACTIVE_GAP: f64 = 300.0;
pub const EVENT_TAIL: f64 = 60.0;
pub const MISSING_CWD_KEY: &str = "__missing_cwd__";

#[derive(Debug, Clone, Serialize)]
pub struct SessionSummary {
    pub runtime: String,
    pub id: String,
    pub short_id: String,
    pub cwd: String,
    pub cwd_display: String,
    pub activity_count: usize,
    pub interval_count: usize,
    pub active_seconds: f64,
    pub first_at: Option<f64>,
    pub last_at: Option<f64>,
    pub excluded: Option<String>,
    pub coverage: String,
    pub live: bool,
    #[serde(skip_serializing)]
    pub intervals: Vec<(f64, f64)>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ProjectRollup {
    pub cwd: String,
    pub cwd_display: Option<String>,
    pub session_count: usize,
    pub runtimes: Vec<String>,
    pub active_seconds_sum: f64,
    pub active_seconds_union: f64,
    pub peak_concurrency: usize,
    pub peak_at: Option<f64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct StatsWindow {
    pub since: f64,
    pub until: f64,
    pub since_display: String,
    pub until_display: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct StatsParams {
    pub active_gap: f64,
    pub event_tail: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct StatsTotals {
    pub session_count: usize,
    pub active_seconds_sum: f64,
    pub active_seconds_union: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatsGroupBy {
    Session,
    Project,
}

impl StatsGroupBy {
    pub fn as_str(self) -> &'static str {
        match self {
            StatsGroupBy::Session => "session",
            StatsGroupBy::Project => "project",
        }
    }
}

#[derive(Debug, Clone)]
pub struct StatsQuery<'a> {
    pub home: &'a Path,
    pub since: f64,
    pub until: f64,
    pub by: StatsGroupBy,
    pub top: Option<usize>,
    pub cwd_filter: Option<&'a str>,
    pub include_missing_cwd: bool,
}

/// Merge activity timestamps into active intervals.
pub fn active_intervals(times: &[f64]) -> Vec<(f64, f64)> {
    let mut ordered: Vec<f64> = times.iter().copied().filter(|t| t.is_finite()).collect();
    ordered.sort_by(f64::total_cmp);
    let mut merged: Vec<(f64, f64)> = Vec::new();
    for t in ordered {
        if let Some(last) = merged.last_mut() {
            if t - last.1 <= ACTIVE_GAP {
                last.1 = t;
                continue;
            }
        }
        merged.push((t, t));
    }
    merged
        .into_iter()
        .map(|(s, e)| (s, e + EVENT_TAIL))
        .collect()
}

/// Clip an interval to `[start, end]`; returns `None` when disjoint or touching at a single point.
pub fn clip_interval_to_window(iv: (f64, f64), start: f64, end: f64) -> Option<(f64, f64)> {
    let lo = iv.0.max(start);
    let hi = iv.1.min(end);
    if hi > lo {
        Some((lo, hi))
    } else {
        None
    }
}

/// Total time covered by at least one interval (touching merges freely).
pub fn union_seconds(intervals: &[(f64, f64)]) -> f64 {
    let mut ordered: Vec<(f64, f64)> = intervals.iter().copied().filter(|(a, b)| b > a).collect();
    ordered.sort_by(|x, y| x.0.total_cmp(&y.0).then_with(|| x.1.total_cmp(&y.1)));
    let mut total = 0.0;
    let mut cur: Option<(f64, f64)> = None;
    for (a, b) in ordered {
        match cur {
            None => cur = Some((a, b)),
            Some((cs, ce)) if a <= ce => cur = Some((cs, ce.max(b))),
            Some((cs, ce)) => {
                total += ce - cs;
                cur = Some((a, b));
            }
        }
    }
    if let Some((cs, ce)) = cur {
        total += ce - cs;
    }
    total
}

/// Maximum intervals open at one instant and its first instant (touching is not concurrent).
pub fn peak_concurrency(intervals: &[(f64, f64)]) -> (usize, Option<f64>) {
    let mut points: Vec<(f64, i32)> = Vec::with_capacity(intervals.len() * 2);
    for &(a, b) in intervals {
        if b > a {
            points.push((a, 1));
            points.push((b, -1));
        }
    }
    points.sort_by(|x, y| x.0.total_cmp(&y.0).then_with(|| x.1.cmp(&y.1)));
    let mut cur: i32 = 0;
    let mut peak: usize = 0;
    let mut at: Option<f64> = None;
    for (t, delta) in points {
        cur += delta;
        if cur > 0 && (cur as usize) > peak {
            peak = cur as usize;
            at = Some(t);
        }
    }
    (peak, at)
}

#[allow(clippy::too_many_arguments)]
pub fn summarize_session(
    runtime: &str,
    id: &str,
    short_id: &str,
    cwd: &str,
    cwd_display: &str,
    activity: &[f64],
    start: f64,
    end: f64,
    excluded: Option<String>,
    coverage: &str,
) -> SessionSummary {
    let in_window: Vec<f64> = activity
        .iter()
        .copied()
        .filter(|&t| t.is_finite() && t >= start && t <= end)
        .collect();
    let intervals = active_intervals(&in_window);
    let clipped: Vec<(f64, f64)> = intervals
        .iter()
        .filter_map(|&iv| clip_interval_to_window(iv, start, end))
        .collect();
    let active_seconds: f64 = clipped.iter().map(|(lo, hi)| hi - lo).sum();
    let first_at = in_window.iter().copied().reduce(f64::min);
    let last_at = in_window.iter().copied().reduce(f64::max);
    SessionSummary {
        runtime: runtime.to_string(),
        id: id.to_string(),
        short_id: short_id.to_string(),
        cwd: cwd.to_string(),
        cwd_display: cwd_display.to_string(),
        activity_count: in_window.len(),
        interval_count: intervals.len(),
        active_seconds,
        first_at,
        last_at,
        excluded,
        coverage: coverage.to_string(),
        live: false,
        intervals: clipped,
    }
}

pub fn rollup_projects(sessions: &[SessionSummary]) -> Vec<ProjectRollup> {
    struct Acc {
        cwd_display: Option<String>,
        session_count: usize,
        runtimes: BTreeSet<String>,
        active_seconds_sum: f64,
        intervals: Vec<(f64, f64)>,
    }

    let mut groups: BTreeMap<String, Acc> = BTreeMap::new();
    for s in sessions {
        let key = if s.cwd.is_empty() {
            MISSING_CWD_KEY.to_string()
        } else {
            s.cwd.clone()
        };
        let entry = groups.entry(key).or_insert_with(|| Acc {
            cwd_display: if s.cwd_display.is_empty() {
                None
            } else {
                Some(s.cwd_display.clone())
            },
            session_count: 0,
            runtimes: BTreeSet::new(),
            active_seconds_sum: 0.0,
            intervals: Vec::new(),
        });
        entry.session_count += 1;
        if !s.runtime.is_empty() {
            entry.runtimes.insert(s.runtime.clone());
        }
        entry.active_seconds_sum += s.active_seconds;
        for &(a, b) in &s.intervals {
            if b > a {
                entry.intervals.push((a, b));
            }
        }
    }

    groups
        .into_iter()
        .map(|(cwd, acc)| {
            let (peak, at) = peak_concurrency(&acc.intervals);
            ProjectRollup {
                cwd,
                cwd_display: acc.cwd_display,
                session_count: acc.session_count,
                runtimes: acc.runtimes.into_iter().collect(),
                active_seconds_sum: acc.active_seconds_sum,
                active_seconds_union: union_seconds(&acc.intervals),
                peak_concurrency: peak,
                peak_at: at,
            }
        })
        .collect()
}

fn short_id_for(id: &str) -> String {
    id.chars().take(8).collect()
}

fn cwd_display_for(cwd: &str, home: &Path) -> String {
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

/// Build the `sesskit.stats/v1` ledger payload natively using `sesskit_stats::collect`.
pub fn build_stats_ledger(query: &StatsQuery<'_>) -> serde_json::Value {
    let window = Window {
        start: query.since,
        end: query.until,
        full: false,
    };
    let raw_sessions = collect(query.home, &window);
    let cwd_needle = query.cwd_filter.map(|s| s.to_lowercase());

    let mut summaries: Vec<SessionSummary> = Vec::new();
    let mut clipped_all: Vec<(f64, f64)> = Vec::new();

    for raw in raw_sessions {
        if let Some(reason) = raw.excluded {
            if !(query.include_missing_cwd && reason == "missing_cwd") {
                continue;
            }
        }
        let cwd = raw.cwd.unwrap_or_default();
        if let Some(ref needle) = cwd_needle {
            if !cwd.to_lowercase().contains(needle) {
                continue;
            }
        }
        let cwd_display = cwd_display_for(&cwd, query.home);
        let short_id = short_id_for(&raw.id);
        let summary = summarize_session(
            raw.runtime.id(),
            &raw.id,
            &short_id,
            &cwd,
            &cwd_display,
            &raw.activity,
            query.since,
            query.until,
            raw.excluded.map(str::to_string),
            "complete",
        );
        if summary.activity_count == 0 || summary.intervals.is_empty() {
            continue;
        }
        clipped_all.extend_from_slice(&summary.intervals);
        summaries.push(summary);
    }

    summaries.sort_by(|a, b| {
        b.active_seconds
            .total_cmp(&a.active_seconds)
            .then_with(|| a.id.cmp(&b.id))
    });

    let totals = StatsTotals {
        session_count: summaries.len(),
        active_seconds_sum: summaries.iter().map(|s| s.active_seconds).sum(),
        active_seconds_union: union_seconds(&clipped_all),
    };

    let (rows_key, rows_val) = match query.by {
        StatsGroupBy::Session => {
            let mut rows = summaries;
            if let Some(n) = query.top {
                rows.truncate(n);
            }
            ("sessions", serde_json::to_value(rows).unwrap_or_default())
        }
        StatsGroupBy::Project => {
            let mut rows = rollup_projects(&summaries);
            rows.sort_by(|a, b| {
                b.active_seconds_sum
                    .total_cmp(&a.active_seconds_sum)
                    .then_with(|| a.cwd.cmp(&b.cwd))
            });
            if let Some(n) = query.top {
                rows.truncate(n);
            }
            ("projects", serde_json::to_value(rows).unwrap_or_default())
        }
    };

    let mut out = serde_json::json!({
        "schema": STATS_SCHEMA_ID,
        "backend": "native",
        "window": StatsWindow {
            since: query.since,
            until: query.until,
            since_display: format_message_time(query.since),
            until_display: format_message_time(query.until),
        },
        "params": StatsParams {
            active_gap: ACTIVE_GAP,
            event_tail: EVENT_TAIL,
        },
        "by": query.by.as_str(),
        "totals": totals,
    });
    if let Some(map) = out.as_object_mut() {
        map.insert(rows_key.to_string(), rows_val);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn active_intervals_merges_within_gap_and_extends_tail() {
        let ivs = active_intervals(&[100.0, 200.0, 700.0]);
        assert_eq!(ivs, vec![(100.0, 260.0), (700.0, 760.0)]);
    }

    #[test]
    fn touching_intervals_are_not_concurrent() {
        let (peak, at) = peak_concurrency(&[(0.0, 10.0), (10.0, 20.0)]);
        assert_eq!(peak, 1);
        assert_eq!(at, Some(0.0));
        assert_eq!(union_seconds(&[(0.0, 10.0), (10.0, 20.0)]), 20.0);
    }

    #[test]
    fn rollup_projects_groups_missing_cwd() {
        let s1 = summarize_session(
            "claude",
            "a",
            "a",
            "",
            "",
            &[10.0],
            0.0,
            100.0,
            None,
            "complete",
        );
        let s2 = summarize_session(
            "codex",
            "b",
            "b",
            "",
            "",
            &[20.0],
            0.0,
            100.0,
            None,
            "complete",
        );
        let groups = rollup_projects(&[s1, s2]);
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].cwd, MISSING_CWD_KEY);
        assert_eq!(groups[0].session_count, 2);
        assert_eq!(groups[0].runtimes, vec!["claude", "codex"]);
        assert_eq!(groups[0].peak_concurrency, 2);
    }
}
