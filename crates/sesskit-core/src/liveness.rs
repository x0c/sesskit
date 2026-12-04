//! Local liveness requires process identity plus a specific history or Pi claim.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::models::SessionInfo;

fn elapsed_seconds(text: &str) -> Option<u64> {
    let (days, clock) = match text.split_once('-') {
        Some((days, clock)) => (days.parse::<u64>().ok()?, clock),
        None => (0, text),
    };
    let mut parts = clock.rsplit(':').map(str::parse::<u64>);
    let seconds = parts.next()?.ok()?;
    let minutes = parts.next()?.ok()?;
    let hours = parts.next().transpose().ok()?.unwrap_or(0);
    if parts.next().is_some() {
        return None;
    }
    Some(
        days.saturating_mul(86_400)
            .saturating_add(hours.saturating_mul(3600))
            .saturating_add(minutes.saturating_mul(60))
            .saturating_add(seconds),
    )
}

fn process_runtime(command: &str) -> Option<&'static str> {
    match Path::new(command).file_name()?.to_str()? {
        "pi" => Some("pi"),
        "codex" => Some("codex"),
        "claude" => Some("claude"),
        "agy" | "antigravity" => Some("antigravity"),
        "cursor-agent" => Some("cursor"),
        "kimi" | "kimi-code" => Some("kimi"),
        _ => None,
    }
}

fn process_snapshot() -> HashMap<u32, (&'static str, u64)> {
    let Ok(output) = Command::new("ps")
        .args(["-axww", "-o", "pid=,etime=,stat=,comm="])
        .output()
    else {
        return HashMap::new();
    };
    if !output.status.success() {
        return HashMap::new();
    }
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let pid = fields.next()?.parse().ok()?;
            let elapsed = elapsed_seconds(fields.next()?)?;
            if fields.next()?.starts_with('Z') {
                return None;
            }
            let command = fields.collect::<Vec<_>>().join(" ");
            let runtime = process_runtime(&command)?;
            Some((pid, (runtime, now.saturating_sub(elapsed))))
        })
        .collect()
}

#[cfg(target_os = "linux")]
fn open_histories(pids: &[u32]) -> Vec<(u32, String)> {
    pids.iter()
        .flat_map(|&pid| {
            std::fs::read_dir(format!("/proc/{pid}/fd"))
                .into_iter()
                .flatten()
                .flatten()
                .filter_map(move |entry| {
                    std::fs::read_link(entry.path())
                        .ok()
                        .map(|p| (pid, p.to_string_lossy().into_owned()))
                })
        })
        .collect()
}

#[cfg(target_os = "macos")]
fn open_histories(pids: &[u32]) -> Vec<(u32, String)> {
    let arg = pids
        .iter()
        .map(u32::to_string)
        .collect::<Vec<_>>()
        .join(",");
    let Ok(output) = Command::new("/usr/sbin/lsof")
        .args(["-nP", "-a", "-p", &arg, "-Fpn"])
        .output()
    else {
        return Vec::new();
    };
    let mut pid = None;
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| {
            if let Some(raw) = line.strip_prefix('p') {
                pid = raw.parse().ok();
                return None;
            }
            Some((pid?, line.strip_prefix('n')?.to_owned()))
        })
        .collect()
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn open_histories(_pids: &[u32]) -> Vec<(u32, String)> {
    Vec::new()
}

fn pi_claims(home: &Path) -> HashMap<String, String> {
    let root = crate::parsers::env_dir("SESSKIT_CACHE_DIR").unwrap_or_else(|| {
        crate::parsers::env_dir("XDG_CACHE_HOME")
            .unwrap_or_else(|| home.join(".cache"))
            .join("sesskit")
    });
    std::fs::read(root.join("pi-live-pids.json"))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

pub(crate) fn apply(sessions: &mut [SessionInfo], home: &Path) {
    if sessions.is_empty() {
        return;
    }
    let runtimes: HashSet<&str> = sessions.iter().map(|s| s.source.as_str()).collect();
    let processes = process_snapshot();
    let pids: Vec<_> = processes
        .iter()
        .filter(|(_, (r, _))| runtimes.contains(r))
        .map(|(&pid, _)| pid)
        .collect();
    if pids.is_empty() {
        return;
    }
    let mut files: HashMap<(&str, String), Vec<u32>> = HashMap::new();
    for (pid, path) in open_histories(&pids) {
        let Some(&(runtime, _)) = processes.get(&pid) else {
            continue;
        };
        if path.ends_with(".jsonl") || path.ends_with("/store.db") {
            files.entry((runtime, path)).or_default().push(pid);
        }
    }
    let claims = if runtimes.contains("pi") {
        pi_claims(home)
    } else {
        HashMap::new()
    };
    for session in sessions {
        let from_file = files
            .get(&(session.source.as_str(), session.path.clone()))
            .and_then(|pids| pids.iter().copied().min());
        let from_claim = if session.source == "pi" {
            claims
                .iter()
                .filter_map(|(key, id)| {
                    if *id != session.id {
                        return None;
                    }
                    let (pid, started) = key.split_once(':')?;
                    let pid = pid.parse::<u32>().ok()?;
                    let started = started.parse::<u64>().ok()?;
                    let (runtime, actual) = processes.get(&pid)?;
                    (*runtime == "pi"
                        && actual.abs_diff(started) <= 2
                        && session.file_mtime >= started as f64)
                        .then_some(pid)
                })
                .min()
        } else {
            None
        };
        session.pid = from_file.or(from_claim);
        session.live = session.pid.is_some();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn parse_ps_elapsed_fields() {
        assert_eq!(elapsed_seconds("08:13"), Some(493));
        assert_eq!(elapsed_seconds("3-01:00:00"), Some(262_800));
        assert_eq!(elapsed_seconds("1:2:3:4"), None);
    }
}
