//! Local liveness requires process identity plus a specific history, presence lock, argv ref, or Pi claim.

use std::collections::{HashMap, HashSet};
use std::path::Path;
#[cfg(not(target_os = "macos"))]
use std::process::Command;
#[cfg(not(target_os = "macos"))]
use std::time::{SystemTime, UNIX_EPOCH};

use crate::models::SessionInfo;

#[derive(Debug, Clone)]
struct ProcInfo {
    runtime: &'static str,
    start_sec: u64,
    args: Vec<String>,
    cwd: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ArgvSessionHint {
    Id(String),
    Path(String),
}

#[cfg(any(test, not(target_os = "macos")))]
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
        "opencode" => Some("opencode"),
        "kimi" | "kimi-code" => Some("kimi"),
        _ => None,
    }
}

fn is_interpreter_name(command: &str) -> bool {
    let Some(base) = Path::new(command).file_name().and_then(|s| s.to_str()) else {
        return false;
    };
    base == "node"
        || base == "bun"
        || base == "deno"
        || base == "python"
        || base.starts_with("python3")
}

fn runtime_from_args(args: &[String]) -> Option<&'static str> {
    let first = args.first()?;
    if let Some(rt) = process_runtime(first) {
        return Some(rt);
    }
    if is_interpreter_name(first) {
        for arg in args.iter().skip(1).take(4) {
            if arg.starts_with('-') {
                continue;
            }
            if let Some(rt) = process_runtime(arg) {
                return Some(rt);
            }
            break;
        }
    }
    None
}

fn is_process_tracked_runtime(runtime: &str) -> bool {
    matches!(
        runtime,
        "pi" | "codex" | "claude" | "antigravity" | "cursor" | "opencode" | "kimi"
    )
}

/// Extract Antigravity session ID from an open presence lock path:
/// `.../<root>/presence/<session_id>.lock`.
fn antigravity_presence_session_id(path: &str) -> Option<&str> {
    let p = Path::new(path);
    if p.parent()
        .and_then(|d| d.file_name())
        .and_then(|s| s.to_str())
        != Some("presence")
    {
        return None;
    }
    let name = p.file_name()?.to_str()?;
    let stem = name.strip_suffix(".lock")?;
    (!stem.is_empty()).then_some(stem)
}

fn is_tracked_open_path(path: &str) -> bool {
    path.ends_with(".jsonl")
        || path.ends_with("/store.db")
        || antigravity_presence_session_id(path).is_some()
}

fn flag_value<'a>(args: &'a [String], names: &[&str]) -> Option<&'a str> {
    let mut iter = args.iter().skip(1);
    while let Some(arg) = iter.next() {
        for &name in names {
            if arg == name {
                return iter
                    .next()
                    .map(String::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty() && !s.starts_with('-'));
            }
            if let Some(rest) = arg.strip_prefix(name).and_then(|r| r.strip_prefix('=')) {
                let val = rest.trim();
                if !val.is_empty() {
                    return Some(val);
                }
            }
        }
    }
    None
}

fn argv_session_hint(runtime: &str, args: &[String]) -> Option<ArgvSessionHint> {
    match runtime {
        "antigravity" => {
            flag_value(args, &["--conversation"]).map(|v| ArgvSessionHint::Id(v.to_owned()))
        }
        "pi" => {
            if let Some(v) = flag_value(args, &["--session"]) {
                if v.contains('/') || v.ends_with(".jsonl") {
                    Some(ArgvSessionHint::Path(v.to_owned()))
                } else {
                    Some(ArgvSessionHint::Id(v.to_owned()))
                }
            } else {
                flag_value(args, &["--session-id"]).map(|v| ArgvSessionHint::Id(v.to_owned()))
            }
        }
        "claude" => flag_value(args, &["--resume", "--session-id"])
            .map(|v| ArgvSessionHint::Id(v.to_owned())),
        "codex" => {
            let mut iter = args.iter().skip(1);
            while let Some(arg) = iter.next() {
                if arg == "resume" {
                    return iter
                        .next()
                        .map(String::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty() && !s.starts_with('-'))
                        .map(|v| ArgvSessionHint::Id(v.to_owned()));
                }
            }
            None
        }
        "opencode" => {
            flag_value(args, &["--session", "-s"]).map(|v| ArgvSessionHint::Id(v.to_owned()))
        }
        _ => None,
    }
}

fn canonical_path_str(raw: &str) -> String {
    if raw.is_empty() {
        return String::new();
    }
    std::fs::canonicalize(raw)
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| raw.to_owned())
}

#[cfg(target_os = "macos")]
mod macos_proc {
    use std::collections::HashMap;
    use std::ffi::c_void;

    use super::ProcInfo;

    const PROC_PIDLISTFDS: i32 = 1;
    const PROC_PIDFDVNODEPATHINFO: i32 = 2;
    const PROC_PIDTBSDINFO: i32 = 3;
    const PROC_PIDVNODEPATHINFO: i32 = 9;
    const PROX_FDTYPE_VNODE: u32 = 1;
    const SZOMB: u32 = 5;

    const CTL_KERN: i32 = 1;
    const KERN_PROCARGS2: i32 = 49;

    const BSDINFO_SIZE: usize = 136;
    const BSDINFO_STATUS_OFF: usize = 4;
    const BSDINFO_COMM_OFF: usize = 48;
    const BSDINFO_COMM_LEN: usize = 16;
    const BSDINFO_NAME_OFF: usize = 64;
    const BSDINFO_NAME_LEN: usize = 32;
    const BSDINFO_START_SEC_OFF: usize = 120;

    const VNODE_PATHINFO_SIZE: usize = 1200;
    const VNODE_PATH_OFF: usize = 176;
    const VNODE_PATH_LEN: usize = 1024;

    const PROC_VNODEPATHINFO_SIZE: usize = 2352;
    const PROC_VNODE_CDIR_OFF: usize = 152;
    const PROC_VNODE_CDIR_LEN: usize = 1024;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct ProcFdInfo {
        proc_fd: i32,
        proc_fdtype: u32,
    }

    extern "C" {
        fn proc_listallpids(buffer: *mut c_void, buffersize: i32) -> i32;
        fn proc_pidinfo(
            pid: i32,
            flavor: i32,
            arg: u64,
            buffer: *mut c_void,
            buffersize: i32,
        ) -> i32;
        fn proc_pidfdinfo(
            pid: i32,
            fd: i32,
            flavor: i32,
            buffer: *mut c_void,
            buffersize: i32,
        ) -> i32;
        fn sysctl(
            name: *const i32,
            namelen: u32,
            oldp: *mut c_void,
            oldlenp: *mut usize,
            newp: *const c_void,
            newlen: usize,
        ) -> i32;
    }

    fn cstr_slice(buf: &[u8]) -> &str {
        let len = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
        std::str::from_utf8(&buf[..len]).unwrap_or("")
    }

    fn proc_args(pid: i32) -> Vec<String> {
        let mib = [CTL_KERN, KERN_PROCARGS2, pid];
        let mut size: usize = 0;
        // SAFETY: null `oldp` queries required buffer size.
        let rc = unsafe {
            sysctl(
                mib.as_ptr(),
                mib.len() as u32,
                std::ptr::null_mut(),
                &mut size,
                std::ptr::null(),
                0,
            )
        };
        if rc != 0 || !(4..=256 * 1024).contains(&size) {
            return Vec::new();
        }
        let mut buf = vec![0u8; size];
        // SAFETY: `buf` has `size` writable bytes.
        let rc = unsafe {
            sysctl(
                mib.as_ptr(),
                mib.len() as u32,
                buf.as_mut_ptr().cast::<c_void>(),
                &mut size,
                std::ptr::null(),
                0,
            )
        };
        if rc != 0 || size < 4 {
            return Vec::new();
        }
        let slice = &buf[..size];
        let argc = i32::from_ne_bytes(slice[..4].try_into().unwrap_or([0; 4]));
        if argc <= 0 {
            return Vec::new();
        }
        let mut pos = 4usize;
        // Skip exec_path (NUL-terminated) and trailing NUL padding.
        while pos < slice.len() && slice[pos] != 0 {
            pos += 1;
        }
        while pos < slice.len() && slice[pos] == 0 {
            pos += 1;
        }
        let mut args = Vec::with_capacity((argc as usize).min(32));
        for _ in 0..(argc as usize).min(64) {
            if pos >= slice.len() {
                break;
            }
            let start = pos;
            while pos < slice.len() && slice[pos] != 0 {
                pos += 1;
            }
            let s = std::str::from_utf8(&slice[start..pos]).unwrap_or("");
            if !s.is_empty() || args.is_empty() {
                args.push(s.to_owned());
            }
            pos += 1;
        }
        args
    }

    fn proc_cwd(pid: i32) -> Option<String> {
        let mut buf = [0u8; PROC_VNODEPATHINFO_SIZE];
        // SAFETY: `buf` is 2352 bytes matching `struct proc_vnodepathinfo`.
        let ret = unsafe {
            proc_pidinfo(
                pid,
                PROC_PIDVNODEPATHINFO,
                0,
                buf.as_mut_ptr().cast::<c_void>(),
                PROC_VNODEPATHINFO_SIZE as i32,
            )
        };
        if ret != PROC_VNODEPATHINFO_SIZE as i32 {
            return None;
        }
        let path = cstr_slice(&buf[PROC_VNODE_CDIR_OFF..PROC_VNODE_CDIR_OFF + PROC_VNODE_CDIR_LEN]);
        (!path.is_empty()).then(|| path.to_owned())
    }

    pub(super) fn process_snapshot() -> HashMap<u32, ProcInfo> {
        let mut map = HashMap::new();
        // SAFETY: passing null buffer queries the required number of PIDs.
        let count = unsafe { proc_listallpids(std::ptr::null_mut(), 0) };
        if count <= 0 {
            return map;
        }
        let capacity = (count as usize).saturating_add(64);
        let mut pids = vec![0i32; capacity];
        // SAFETY: `pids` has `capacity * 4` writable bytes.
        let n = unsafe {
            proc_listallpids(
                pids.as_mut_ptr().cast::<c_void>(),
                (capacity * std::mem::size_of::<i32>()) as i32,
            )
        };
        if n <= 0 {
            return map;
        }
        let mut bsd = [0u8; BSDINFO_SIZE];
        for &pid in &pids[..(n as usize).min(capacity)] {
            if pid <= 0 {
                continue;
            }
            // SAFETY: `bsd` is a 136-byte buffer matching `struct proc_bsdinfo`.
            let ret = unsafe {
                proc_pidinfo(
                    pid,
                    PROC_PIDTBSDINFO,
                    0,
                    bsd.as_mut_ptr().cast::<c_void>(),
                    BSDINFO_SIZE as i32,
                )
            };
            if ret != BSDINFO_SIZE as i32 {
                continue;
            }
            let status = u32::from_ne_bytes(
                bsd[BSDINFO_STATUS_OFF..BSDINFO_STATUS_OFF + 4]
                    .try_into()
                    .unwrap_or([0; 4]),
            );
            if status == SZOMB {
                continue;
            }
            let name = cstr_slice(&bsd[BSDINFO_NAME_OFF..BSDINFO_NAME_OFF + BSDINFO_NAME_LEN]);
            let comm = cstr_slice(&bsd[BSDINFO_COMM_OFF..BSDINFO_COMM_OFF + BSDINFO_COMM_LEN]);
            let mut args: Option<Vec<String>> = None;
            let runtime = super::process_runtime(if !name.is_empty() { name } else { comm })
                .or_else(|| super::process_runtime(comm))
                .or_else(|| {
                    if super::is_interpreter_name(name) || super::is_interpreter_name(comm) {
                        let fetched = proc_args(pid);
                        let rt = super::runtime_from_args(&fetched);
                        args = Some(fetched);
                        rt
                    } else {
                        None
                    }
                });
            let Some(runtime) = runtime else {
                continue;
            };
            let start_sec = u64::from_ne_bytes(
                bsd[BSDINFO_START_SEC_OFF..BSDINFO_START_SEC_OFF + 8]
                    .try_into()
                    .unwrap_or([0; 8]),
            );
            let args = args.unwrap_or_else(|| proc_args(pid));
            let cwd = if runtime == "pi" { proc_cwd(pid) } else { None };
            map.insert(
                pid as u32,
                ProcInfo {
                    runtime,
                    start_sec,
                    args,
                    cwd,
                },
            );
        }
        map
    }

    pub(super) fn open_histories(pids: &[u32]) -> Vec<(u32, String)> {
        let mut out = Vec::new();
        let mut fd_buf: Vec<ProcFdInfo> = Vec::new();
        let mut vnode_buf = [0u8; VNODE_PATHINFO_SIZE];
        for &pid in pids {
            // SAFETY: null buffer queries required byte size for FD list.
            let bytes_needed =
                unsafe { proc_pidinfo(pid as i32, PROC_PIDLISTFDS, 0, std::ptr::null_mut(), 0) };
            if bytes_needed <= 0 {
                continue;
            }
            let fd_count =
                (bytes_needed as usize / std::mem::size_of::<ProcFdInfo>()).saturating_add(16);
            fd_buf.resize(
                fd_count,
                ProcFdInfo {
                    proc_fd: 0,
                    proc_fdtype: 0,
                },
            );
            // SAFETY: `fd_buf` has `fd_count * 8` writable bytes.
            let filled = unsafe {
                proc_pidinfo(
                    pid as i32,
                    PROC_PIDLISTFDS,
                    0,
                    fd_buf.as_mut_ptr().cast::<c_void>(),
                    (fd_count * std::mem::size_of::<ProcFdInfo>()) as i32,
                )
            };
            if filled <= 0 {
                continue;
            }
            let actual = (filled as usize / std::mem::size_of::<ProcFdInfo>()).min(fd_count);
            for fd in &fd_buf[..actual] {
                if fd.proc_fdtype != PROX_FDTYPE_VNODE {
                    continue;
                }
                // SAFETY: `vnode_buf` is 1200 bytes matching `struct vnode_fdinfowithpath`.
                let ret = unsafe {
                    proc_pidfdinfo(
                        pid as i32,
                        fd.proc_fd,
                        PROC_PIDFDVNODEPATHINFO,
                        vnode_buf.as_mut_ptr().cast::<c_void>(),
                        VNODE_PATHINFO_SIZE as i32,
                    )
                };
                if ret <= 0 {
                    continue;
                }
                let path = cstr_slice(&vnode_buf[VNODE_PATH_OFF..VNODE_PATH_OFF + VNODE_PATH_LEN]);
                if super::is_tracked_open_path(path) {
                    out.push((pid, path.to_owned()));
                }
            }
        }
        out
    }
}

#[cfg(target_os = "macos")]
fn process_snapshot() -> HashMap<u32, ProcInfo> {
    macos_proc::process_snapshot()
}

#[cfg(not(target_os = "macos"))]
fn process_snapshot() -> HashMap<u32, ProcInfo> {
    let Ok(output) = Command::new("ps")
        .args(["-axww", "-o", "pid=,etime=,stat=,args="])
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
            let pid: u32 = fields.next()?.parse().ok()?;
            let elapsed = elapsed_seconds(fields.next()?)?;
            if fields.next()?.starts_with('Z') {
                return None;
            }
            let args: Vec<String> = fields.map(str::to_owned).collect();
            let runtime = runtime_from_args(&args)?;
            let cwd = if runtime == "pi" {
                std::fs::read_link(format!("/proc/{pid}/cwd"))
                    .ok()
                    .map(|p| p.to_string_lossy().into_owned())
            } else {
                None
            };
            Some((
                pid,
                ProcInfo {
                    runtime,
                    start_sec: now.saturating_sub(elapsed),
                    args,
                    cwd,
                },
            ))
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
                    let path = std::fs::read_link(entry.path())
                        .ok()?
                        .to_string_lossy()
                        .into_owned();
                    is_tracked_open_path(&path).then_some((pid, path))
                })
        })
        .collect()
}

#[cfg(target_os = "macos")]
fn open_histories(pids: &[u32]) -> Vec<(u32, String)> {
    macos_proc::open_histories(pids)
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

fn apply_with_snapshot(
    sessions: &mut [SessionInfo],
    processes: &HashMap<u32, ProcInfo>,
    open_paths: &[(u32, String)],
    claims: &HashMap<String, String>,
) {
    let mut files: HashMap<(&str, String), Vec<u32>> = HashMap::new();
    let mut by_id: HashMap<(&str, String), Vec<u32>> = HashMap::new();

    for (pid, path) in open_paths {
        let Some(proc_info) = processes.get(pid) else {
            continue;
        };
        if path.ends_with(".jsonl") || path.ends_with("/store.db") {
            files
                .entry((proc_info.runtime, path.clone()))
                .or_default()
                .push(*pid);
        } else if proc_info.runtime == "antigravity" {
            if let Some(session_id) = antigravity_presence_session_id(path) {
                by_id
                    .entry(("antigravity", session_id.to_owned()))
                    .or_default()
                    .push(*pid);
            }
        }
    }

    let mut explicit_pi_pids: HashSet<u32> = HashSet::new();
    for (&pid, proc_info) in processes {
        if let Some(hint) = argv_session_hint(proc_info.runtime, &proc_info.args) {
            if proc_info.runtime == "pi" {
                explicit_pi_pids.insert(pid);
            }
            match hint {
                ArgvSessionHint::Id(id) => {
                    by_id.entry((proc_info.runtime, id)).or_default().push(pid);
                }
                ArgvSessionHint::Path(path) => {
                    files
                        .entry((proc_info.runtime, path))
                        .or_default()
                        .push(pid);
                }
            }
        }
    }

    let mut claimed_pids: HashSet<u32> = HashSet::new();
    let mut claimed_sessions: HashSet<usize> = HashSet::new();

    for (idx, session) in sessions.iter_mut().enumerate() {
        let from_file = files
            .get(&(session.source.as_str(), session.path.clone()))
            .and_then(|pids| pids.iter().copied().min());
        let from_id = by_id
            .get(&(session.source.as_str(), session.id.clone()))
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
                    let proc_info = processes.get(&pid)?;
                    (proc_info.runtime == "pi"
                        && proc_info.start_sec.abs_diff(started) <= 2
                        && session.file_mtime >= started as f64)
                        .then_some(pid)
                })
                .min()
        } else {
            None
        };
        session.pid = from_file.or(from_id).or(from_claim);
        session.live = session.pid.is_some();
        if let Some(pid) = session.pid {
            claimed_pids.insert(pid);
            claimed_sessions.insert(idx);
        }
    }

    // Bare Pi TUI processes do not keep `.jsonl` open (`appendFileSync`) and overwrite argv with
    // `process.title = "pi"`. Claim 1-to-1 within the same canonical CWD for sessions written at
    // or after process start, newest first.
    let mut bare_pi_procs: Vec<(u32, u64, String)> = processes
        .iter()
        .filter(|(&pid, p)| {
            p.runtime == "pi" && !claimed_pids.contains(&pid) && !explicit_pi_pids.contains(&pid)
        })
        .filter_map(|(&pid, p)| {
            let cwd = p.cwd.as_deref().map(canonical_path_str)?;
            (!cwd.is_empty()).then_some((pid, p.start_sec, cwd))
        })
        .collect();
    if bare_pi_procs.is_empty() {
        return;
    }
    bare_pi_procs.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

    let mut pi_candidates: Vec<(usize, String, f64)> = sessions
        .iter()
        .enumerate()
        .filter(|(idx, s)| s.source == "pi" && !claimed_sessions.contains(idx) && !s.cwd.is_empty())
        .map(|(idx, s)| (idx, canonical_path_str(&s.cwd), s.file_mtime))
        .collect();
    pi_candidates.sort_by(|a, b| b.2.total_cmp(&a.2));

    for (pid, start_sec, proc_cwd) in bare_pi_procs {
        if let Some(&(idx, _, _)) = pi_candidates.iter().find(|(idx, s_cwd, mtime)| {
            !claimed_sessions.contains(idx)
                && *s_cwd == proc_cwd
                && *mtime + 2.0 >= start_sec as f64
        }) {
            sessions[idx].pid = Some(pid);
            sessions[idx].live = true;
            claimed_sessions.insert(idx);
        }
    }
}

pub(crate) fn apply(sessions: &mut [SessionInfo], home: &Path) {
    if sessions.is_empty() {
        return;
    }
    let runtimes: HashSet<&str> = sessions
        .iter()
        .map(|s| s.source.as_str())
        .filter(|rt| is_process_tracked_runtime(rt))
        .collect();
    if runtimes.is_empty() {
        return;
    }
    let processes = process_snapshot();
    let pids: Vec<_> = processes
        .iter()
        .filter(|(_, p)| runtimes.contains(p.runtime))
        .map(|(&pid, _)| pid)
        .collect();
    if pids.is_empty() {
        return;
    }
    let open_paths = open_histories(&pids);
    let claims = if runtimes.contains("pi") {
        pi_claims(home)
    } else {
        HashMap::new()
    };
    apply_with_snapshot(sessions, &processes, &open_paths, &claims);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stub_session(source: &str, id: &str, path: &str, cwd: &str, mtime: f64) -> SessionInfo {
        SessionInfo {
            source: source.to_owned(),
            id: id.to_owned(),
            short_id: id.chars().take(8).collect(),
            cwd: cwd.to_owned(),
            cwd_display: cwd.to_owned(),
            mtime,
            display_time: String::new(),
            time_source: "file".to_owned(),
            event_time: Some(mtime),
            file_mtime: mtime,
            size_bytes: 0,
            size_kb: 0.0,
            native_title: None,
            fallback_title: String::new(),
            status_tag: "done".to_owned(),
            live: false,
            pid: None,
            first_user_msg: String::new(),
            last_user_msg: String::new(),
            last_agent_msg: String::new(),
            last_msg_role: None,
            path: path.to_owned(),
            loop_count: None,
        }
    }

    #[test]
    fn parse_ps_elapsed_fields() {
        assert_eq!(elapsed_seconds("08:13"), Some(493));
        assert_eq!(elapsed_seconds("3-01:00:00"), Some(262_800));
        assert_eq!(elapsed_seconds("1:2:3:4"), None);
    }

    #[test]
    fn detects_runtime_from_interpreter_argv() {
        assert_eq!(runtime_from_args(&["pi".into()]), Some("pi"));
        assert_eq!(
            runtime_from_args(&[
                "/opt/homebrew/bin/node".into(),
                "/opt/homebrew/bin/pi".into()
            ]),
            Some("pi")
        );
        assert_eq!(
            runtime_from_args(&[
                "node".into(),
                "/usr/local/bin/claude".into(),
                "--resume".into(),
                "abc".into()
            ]),
            Some("claude")
        );
        assert_eq!(
            runtime_from_args(&["node".into(), "server.js".into()]),
            None
        );
    }

    #[test]
    fn extracts_antigravity_presence_lock_and_argv_hints() {
        assert_eq!(
            antigravity_presence_session_id(
                "/Users/me/.gemini/antigravity-cli/presence/f82cfe5a-0403-47de-99e6-e31d7a31033d.lock"
            ),
            Some("f82cfe5a-0403-47de-99e6-e31d7a31033d")
        );
        assert_eq!(
            antigravity_presence_session_id("/Users/me/.gemini/antigravity-cli/other/foo.lock"),
            None
        );
        assert_eq!(
            argv_session_hint(
                "antigravity",
                &[
                    "agy".into(),
                    "--dangerously-skip-permissions".into(),
                    "--conversation".into(),
                    "d6cd5b8a-78c1-44c7-8943-62ebf68f67bd".into()
                ]
            ),
            Some(ArgvSessionHint::Id(
                "d6cd5b8a-78c1-44c7-8943-62ebf68f67bd".into()
            ))
        );
        assert_eq!(
            argv_session_hint(
                "codex",
                &["codex".into(), "resume".into(), "01a1ce57".into()]
            ),
            Some(ArgvSessionHint::Id("01a1ce57".into()))
        );
    }

    #[test]
    fn matches_antigravity_lock_and_bare_pi_tui_one_to_one() {
        let mut sessions = vec![
            stub_session(
                "antigravity",
                "f82cfe5a-0403-47de-99e6-e31d7a31033d",
                "/tmp/agy/conversations/f82cfe5a-0403-47de-99e6-e31d7a31033d.pb",
                "/tmp",
                2000.0,
            ),
            stub_session("pi", "0866f01d", "/tmp/pi/new.jsonl", "/tmp", 2100.0),
            stub_session("pi", "old00001", "/tmp/pi/old.jsonl", "/tmp", 1500.0),
        ];
        let mut procs = HashMap::new();
        procs.insert(
            58255,
            ProcInfo {
                runtime: "antigravity",
                start_sec: 1900,
                args: vec!["agy".into()],
                cwd: None,
            },
        );
        procs.insert(
            23515,
            ProcInfo {
                runtime: "pi",
                start_sec: 2000,
                args: vec!["pi".into()],
                cwd: Some("/tmp".into()),
            },
        );
        let open_paths = vec![(
            58255,
            "/tmp/agy/presence/f82cfe5a-0403-47de-99e6-e31d7a31033d.lock".into(),
        )];
        apply_with_snapshot(&mut sessions, &procs, &open_paths, &HashMap::new());

        assert!(sessions[0].live);
        assert_eq!(sessions[0].pid, Some(58255));
        assert!(sessions[1].live);
        assert_eq!(sessions[1].pid, Some(23515));
        assert!(!sessions[2].live);
        assert_eq!(sessions[2].pid, None);
    }
}
