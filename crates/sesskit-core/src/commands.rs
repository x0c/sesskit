//! High-level CLI command engines (`list`, `search`, `show`) over `sesskit-core` parsers.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crate::envelope::{ok, ApiError, EXIT_AMBIGUOUS, EXIT_NOT_FOUND, EXIT_USAGE};
use crate::models::{
    apply_fields, status_label, ConversationMessage, SessionInfo, DEFAULT_LIST_FIELDS,
    DEFAULT_SEARCH_FIELDS, DEFAULT_SHOW_FIELDS,
};
use crate::parsers::{parser_by_id, registered_parsers, RuntimeParser, ScanOptions};
use crate::paths::{assert_safe_output, atomic_write_json};
use crate::timeutil::format_message_time;

#[derive(Debug, Clone)]
pub struct ExportQuery {
    pub home: PathBuf,
    pub runtime: Option<String>,
    pub since: Option<f64>,
    pub until: Option<f64>,
    pub status: Option<String>,
    pub cwd: Option<String>,
    pub limit: usize,
    pub include_errors: bool,
    pub include_missing_cwd: bool,
    pub compact: bool,
    pub out: Option<PathBuf>,
}

#[derive(Debug, Clone)]
pub struct ListQuery {
    pub home: PathBuf,
    pub runtime: Option<String>,
    pub status: Option<String>,
    pub cwd: Option<String>,
    pub live_only: bool,
    pub limit: usize,
    pub top: Option<usize>,
    pub include_missing_cwd: bool,
    pub compact: bool,
    pub fields: Option<String>,
}

#[derive(Debug, Clone)]
pub struct SearchQuery {
    pub home: PathBuf,
    pub keywords: Vec<String>,
    pub runtime: Option<String>,
    pub deep: bool,
    pub live_only: bool,
    pub limit: usize,
    pub top: Option<usize>,
    pub include_missing_cwd: bool,
    pub compact: bool,
    pub fields: Option<String>,
}

#[derive(Debug, Clone)]
pub struct ShowQuery {
    pub home: PathBuf,
    pub session_ref: String,
    pub limit: usize,
    pub messages: Option<usize>,
    pub full: bool,
    pub include_errors: bool,
    pub include_missing_cwd: bool,
    pub compact: bool,
    pub fields: Option<String>,
    pub out: Option<PathBuf>,
}

fn parse_fields(raw: Option<&str>, default: Option<&[&str]>) -> Option<Vec<String>> {
    if let Some(s) = raw {
        let parsed: Vec<String> = s
            .split(',')
            .map(str::trim)
            .filter(|f| !f.is_empty())
            .map(str::to_string)
            .collect();
        if !parsed.is_empty() {
            return Some(parsed);
        }
    }
    default.map(|d| d.iter().map(|s| (*s).to_string()).collect())
}

fn select_parsers(runtime: Option<&str>) -> Result<Vec<Box<dyn RuntimeParser>>, ApiError> {
    match runtime {
        Some(rt) => match parser_by_id(rt) {
            Some(p) => Ok(vec![p]),
            None => Err(ApiError::not_found(format!("unregistered runtime: {rt}"))),
        },
        None => Ok(registered_parsers()),
    }
}

fn scan_map(
    parsers: &[Box<dyn RuntimeParser>],
    opts: &ScanOptions,
    loop_count: bool,
) -> (Vec<SessionInfo>, BTreeMap<String, String>) {
    use rayon::prelude::*;
    let results: Vec<(String, Result<Vec<SessionInfo>, String>)> = if parsers.len() > 1 {
        parsers
            .par_iter()
            .map(|parser| {
                (
                    parser.id().to_string(),
                    parser.scan_projected(opts, loop_count),
                )
            })
            .collect()
    } else {
        parsers
            .iter()
            .map(|parser| {
                (
                    parser.id().to_string(),
                    parser.scan_projected(opts, loop_count),
                )
            })
            .collect()
    };
    let mut sessions = Vec::new();
    let mut scan_errors = BTreeMap::new();
    for (id, res) in results {
        match res {
            Ok(mut rows) => sessions.append(&mut rows),
            Err(e) => {
                scan_errors.insert(id, e);
            }
        }
    }
    (sessions, scan_errors)
}

fn includes_loop_count(fields: Option<&str>, compact: bool) -> bool {
    parse_fields(fields, compact.then_some(DEFAULT_LIST_FIELDS))
        .is_none_or(|fields| fields.iter().any(|name| name == "loop_count"))
}

pub fn run_list(q: &ListQuery) -> Result<serde_json::Value, ApiError> {
    let parsers = select_parsers(q.runtime.as_deref())?;
    let opts = ScanOptions {
        limit: q.limit,
        include_missing_cwd: q.include_missing_cwd,
        home: q.home.clone(),
    };
    let (mut all_sessions, scan_errors) = scan_map(
        &parsers,
        &opts,
        includes_loop_count(q.fields.as_deref(), q.compact),
    );
    crate::liveness::apply(&mut all_sessions, &q.home);
    let cwd_needle = q.cwd.as_deref().map(str::to_lowercase);

    let mut candidates: Vec<SessionInfo> = all_sessions
        .into_iter()
        .filter(|s| {
            if let Some(ref st) = q.status {
                if status_label(&s.status_tag) != st.as_str() {
                    return false;
                }
            }
            if let Some(ref needle) = cwd_needle {
                if !s.cwd.to_lowercase().contains(needle) {
                    return false;
                }
            }
            !q.live_only || s.live
        })
        .collect();

    candidates.sort_by(|a, b| b.mtime.total_cmp(&a.mtime));
    if let Some(n) = q.top {
        candidates.truncate(n);
    }

    let fields = parse_fields(
        q.fields.as_deref(),
        if q.compact {
            Some(DEFAULT_LIST_FIELDS)
        } else {
            None
        },
    );
    let rendered: Vec<serde_json::Value> = candidates
        .iter()
        .map(|s| s.to_cli_payload(fields.as_deref()))
        .collect();

    let mut data = serde_json::json!({
        "count": rendered.len(),
        "scan_limit": q.limit,
        "include_missing_cwd": q.include_missing_cwd,
        "top": q.top,
        "sessions": rendered,
    });
    if !scan_errors.is_empty() {
        if let Some(obj) = data.as_object_mut() {
            obj.insert(
                "scan_errors".to_string(),
                serde_json::to_value(scan_errors).unwrap_or_default(),
            );
        }
    }
    Ok(data)
}

fn score_quick_match(
    session: &SessionInfo,
    title: &str,
    keywords: &[String],
) -> (usize, Vec<String>) {
    let sources: [(&str, &str, usize); 7] = [
        ("title", title, 100),
        ("fallback_title", &session.fallback_title, 80),
        ("first_user_msg", &session.first_user_msg, 60),
        ("last_user_msg", &session.last_user_msg, 60),
        ("last_agent_msg", &session.last_agent_msg, 35),
        ("cwd", &session.cwd, 20),
        ("cwd_display", &session.cwd_display, 20),
    ];
    let mut score = 0usize;
    let mut matched = Vec::new();
    for (name, value, weight) in sources {
        if value.is_empty() {
            continue;
        }
        let low = value.to_lowercase();
        let hits = keywords
            .iter()
            .filter(|kw| low.contains(kw.as_str()))
            .count();
        if hits > 0 {
            score += weight * hits;
            matched.push(name.to_string());
        }
    }
    (score, matched)
}

fn find_snippet(messages: &[ConversationMessage], keywords: &[String]) -> Option<String> {
    for msg in messages {
        let low = msg.text.to_lowercase();
        for kw in keywords {
            if let Some(byte_idx) = low.find(kw.as_str()) {
                let char_idx = low[..byte_idx].chars().count();
                let chars: Vec<char> = msg.text.chars().collect();
                let start = char_idx.saturating_sub(40);
                let end = (char_idx + kw.chars().count() + 80).min(chars.len());
                let snippet: String = chars[start..end].iter().collect();
                return Some(snippet.trim().to_string());
            }
        }
    }
    None
}

fn conversation_matches(messages: &[ConversationMessage], keywords: &[String]) -> bool {
    if keywords.iter().any(|keyword| keyword.contains('\n')) {
        let full = messages
            .iter()
            .map(|m| m.text.as_str())
            .collect::<Vec<_>>()
            .join("\n")
            .to_lowercase();
        return keywords.iter().all(|keyword| full.contains(keyword));
    }
    let mut missing: Vec<_> = keywords
        .iter()
        .filter(|keyword| !keyword.is_empty())
        .collect();
    for message in messages {
        let text = message.text.to_lowercase();
        missing.retain(|keyword| !text.contains(keyword.as_str()));
        if missing.is_empty() {
            return true;
        }
    }
    missing.is_empty()
}

fn is_raw_prefilter_safe(keywords: &[String]) -> bool {
    !keywords.is_empty()
        && keywords.iter().all(|kw| {
            !kw.is_empty()
                && kw.len() <= 256
                && kw.bytes().all(|b| {
                    b.is_ascii() && !matches!(b, b'\\' | b'"' | b'\n' | b'\r' | b'\t')
                })
        })
}

fn find_ascii_ci(haystack: &[u8], needle_lower: &[u8]) -> bool {
    if needle_lower.is_empty() {
        return true;
    }
    if haystack.len() < needle_lower.len() {
        return false;
    }
    let first = needle_lower[0];
    let first_upper = first.to_ascii_uppercase();
    let end = haystack.len() - needle_lower.len();
    let mut pos = 0usize;
    while pos <= end {
        let Some(rel) = memchr::memchr2(first, first_upper, &haystack[pos..=end]) else {
            return false;
        };
        let idx = pos + rel;
        if haystack[idx..idx + needle_lower.len()].eq_ignore_ascii_case(needle_lower) {
            return true;
        }
        pos = idx + 1;
    }
    false
}

/// Streaming 64 KiB chunked case-insensitive ASCII prefilter for JSONL files.
/// Returns `true` if the file might contain all keywords (or cannot be prefiltered).
fn jsonl_might_contain_all(path: &str, keywords: &[String]) -> bool {
    use std::io::Read;
    let Ok(mut file) = std::fs::File::open(path) else {
        return true;
    };
    let max_kw = keywords.iter().map(String::len).max().unwrap_or(0);
    let overlap = max_kw.saturating_sub(1);
    let mut buf = vec![0u8; 64 * 1024 + overlap];
    let mut carry = 0usize;
    let mut remaining: Vec<&[u8]> = keywords.iter().map(String::as_bytes).collect();
    loop {
        let Ok(n) = file.read(&mut buf[carry..]) else {
            return true;
        };
        if n == 0 {
            break;
        }
        let total = carry + n;
        let slice = &buf[..total];
        remaining.retain(|kw| !find_ascii_ci(slice, kw));
        if remaining.is_empty() {
            return true;
        }
        if overlap > 0 && total > overlap {
            buf.copy_within(total - overlap..total, 0);
            carry = overlap;
        } else {
            carry = total.min(overlap);
        }
    }
    remaining.is_empty()
}

pub fn run_search(q: &SearchQuery) -> Result<serde_json::Value, ApiError> {
    if q.keywords.is_empty() {
        return Err(ApiError::usage("at least one search keyword is required"));
    }
    let keywords: Vec<String> = q.keywords.iter().map(|k| k.to_lowercase()).collect();
    let can_prefilter = is_raw_prefilter_safe(&keywords);
    let parsers = select_parsers(q.runtime.as_deref())?;
    let opts = ScanOptions {
        limit: q.limit,
        include_missing_cwd: q.include_missing_cwd,
        home: q.home.clone(),
    };
    let (mut all_sessions, scan_errors) = scan_map(
        &parsers,
        &opts,
        includes_loop_count(q.fields.as_deref(), q.compact),
    );
    crate::liveness::apply(&mut all_sessions, &q.home);

    struct Hit {
        score: usize,
        matched_via: &'static str,
        matched_fields: Vec<String>,
        session: SessionInfo,
        snippet: Option<String>,
    }

    let find_hit = |session: &SessionInfo| {
        if q.live_only && !session.live {
            return None;
        }
        let title = session.resolve_title();
        let haystack = [
            title.as_str(),
            session.fallback_title.as_str(),
            session.first_user_msg.as_str(),
            session.last_user_msg.as_str(),
            session.last_agent_msg.as_str(),
            session.cwd.as_str(),
            session.cwd_display.as_str(),
        ]
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase();

        if keywords.iter().all(|kw| haystack.contains(kw.as_str())) {
            let (score, matched_fields) = score_quick_match(session, &title, &keywords);
            Some(Hit {
                score,
                matched_via: "quick",
                matched_fields,
                session: session.clone(),
                snippet: None,
            })
        } else if q.deep {
            if can_prefilter && !session.path.is_empty() {
                let might_match = match session.source.as_str() {
                    "codex" | "claude" | "pi" | "kimi" => {
                        jsonl_might_contain_all(&session.path, &keywords)
                    }
                    "opencode" => crate::parsers::opencode::history::might_contain_all_ascii_ci(
                        Path::new(&session.path),
                        &session.id,
                        &keywords,
                    ),
                    "cursor" => crate::parsers::cursor::might_contain_all_ascii_ci(
                        &session.path,
                        &keywords,
                    ),
                    _ => true,
                };
                if !might_match {
                    return None;
                }
            }
            let parser = parser_by_id(&session.source)?;
            let messages = parser.load_conversation(session, false).ok()?;
            if conversation_matches(&messages, &keywords) {
                let (mut score, mut matched_fields) = score_quick_match(session, &title, &keywords);
                matched_fields.push("conversation".to_string());
                score += 10;
                let snippet = find_snippet(&messages, &keywords);
                Some(Hit {
                    score,
                    matched_via: "deep",
                    matched_fields,
                    session: session.clone(),
                    snippet,
                })
            } else {
                None
            }
        } else {
            None
        }
    };
    let mut hits: Vec<_> = if q.deep {
        crate::parsers::map_sessions(&all_sessions, find_hit)
            .into_iter()
            .flatten()
            .collect()
    } else {
        all_sessions.iter().filter_map(find_hit).collect()
    };

    hits.sort_by(|a, b| {
        b.score
            .cmp(&a.score)
            .then_with(|| b.session.mtime.total_cmp(&a.session.mtime))
    });
    if let Some(n) = q.top {
        hits.truncate(n);
    }

    let fields = parse_fields(
        q.fields.as_deref(),
        if q.compact {
            Some(DEFAULT_SEARCH_FIELDS)
        } else {
            None
        },
    );
    let rendered: Vec<serde_json::Value> = hits
        .into_iter()
        .map(|h| {
            let mut payload = h.session.to_cli_payload(None);
            if let Some(obj) = payload.as_object_mut() {
                obj.insert("score".to_string(), serde_json::json!(h.score));
                obj.insert("matched_via".to_string(), serde_json::json!(h.matched_via));
                obj.insert(
                    "matched_fields".to_string(),
                    serde_json::json!(h.matched_fields),
                );
                if let Some(snip) = h.snippet {
                    obj.insert("snippet".to_string(), serde_json::json!(snip));
                }
            }
            apply_fields(payload, fields.as_deref())
        })
        .collect();

    let mut data = serde_json::json!({
        "query": q.keywords,
        "deep": q.deep,
        "count": rendered.len(),
        "scan_limit": q.limit,
        "include_missing_cwd": q.include_missing_cwd,
        "top": q.top,
        "sessions": rendered,
    });
    if !scan_errors.is_empty() {
        if let Some(obj) = data.as_object_mut() {
            obj.insert(
                "scan_errors".to_string(),
                serde_json::to_value(scan_errors).unwrap_or_default(),
            );
        }
    }
    Ok(data)
}

fn match_sessions(sessions: Vec<SessionInfo>, ident: &str) -> Vec<SessionInfo> {
    sessions
        .into_iter()
        .filter(|s| s.id == ident || s.id.starts_with(ident) || s.short_id == ident)
        .collect()
}

pub fn resolve_ref(session_ref: &str, opts: &ScanOptions) -> Result<SessionInfo, ApiError> {
    resolve_ref_projected(session_ref, opts, true)
}

pub(crate) fn resolve_ref_projected(
    session_ref: &str,
    opts: &ScanOptions,
    loop_count: bool,
) -> Result<SessionInfo, ApiError> {
    if session_ref.is_empty() {
        return Err(ApiError::usage("missing session reference"));
    }

    let matches = if let Some((rt_id, ident)) = session_ref.split_once(':') {
        let Some(parser) = parser_by_id(rt_id) else {
            return Err(ApiError::not_found(format!(
                "unregistered runtime: {rt_id}"
            )));
        };
        if !ident.is_empty() {
            if let Some(session) = parser.find_exact_projected(ident, opts, loop_count) {
                return Ok(session);
            }
        } else {
            return Err(ApiError::usage("missing session identifier"));
        }
        let rows = parser
            .scan_projected(opts, loop_count)
            .map_err(ApiError::not_found)?;
        match_sessions(rows, ident)
    } else {
        let parsers = registered_parsers();
        let (rows, _) = scan_map(&parsers, opts, loop_count);
        match_sessions(rows, session_ref)
    };

    if matches.is_empty() {
        return Err(ApiError::new(
            "not_found",
            format!("no session matches: {session_ref}"),
            EXIT_NOT_FOUND,
        )
        .with_hint("check the id/prefix; try sesskit search or sesskit list")
        .with_next_commands([
            format!("sesskit search {session_ref}"),
            "sesskit list".to_string(),
        ]));
    }

    let exact: Vec<&SessionInfo> = matches
        .iter()
        .filter(|s| s.id == session_ref || s.key() == session_ref)
        .collect();
    if exact.len() == 1 {
        return Ok(exact[0].clone());
    }
    if matches.len() > 1 {
        let next: Vec<String> = matches
            .iter()
            .take(10)
            .map(|s| format!("sesskit show {}", s.key()))
            .collect();
        return Err(ApiError::new(
            "ambiguous",
            format!("ambiguous session reference: {session_ref}"),
            EXIT_AMBIGUOUS,
        )
        .with_hint("use a longer prefix or full runtime:id")
        .with_next_commands(next));
    }
    Ok(matches.into_iter().next().unwrap())
}

/// Read the exact history locator supplied by a trusted local caller.
/// File-backed runtimes use the path; shared databases additionally use the ID.
pub fn read_history(
    runtime: &str,
    id: &str,
    path: &str,
    include_errors: bool,
) -> Result<Vec<ConversationMessage>, ApiError> {
    let parser = parser_by_id(runtime)
        .ok_or_else(|| ApiError::not_found(format!("unregistered runtime: {runtime}")))?;
    parser.load_history(id, path, include_errors)
}

pub fn run_show(q: &ShowQuery) -> Result<serde_json::Value, ApiError> {
    let opts = ScanOptions {
        limit: q.limit,
        include_missing_cwd: q.include_missing_cwd,
        home: q.home.clone(),
    };
    let session = resolve_ref_projected(
        &q.session_ref,
        &opts,
        q.out.is_some() || includes_loop_count(q.fields.as_deref(), q.compact),
    )?;
    let Some(parser) = parser_by_id(&session.source) else {
        return Err(ApiError::not_found(format!(
            "unregistered runtime: {}",
            session.source
        )));
    };

    let all_messages = parser.load_conversation(&session, q.include_errors)?;
    let total_messages = all_messages.len();
    let shown: Vec<ConversationMessage> = if q.full {
        all_messages
    } else {
        let n = q.messages.unwrap_or(20);
        let skip = total_messages.saturating_sub(n);
        all_messages.into_iter().skip(skip).collect()
    };

    let mut payload = session.to_cli_payload(None);
    let msg_json: Vec<_> = shown
        .into_iter()
        .map(ConversationMessage::into_cli_json)
        .collect();
    let shown_len = msg_json.len();
    if let Some(obj) = payload.as_object_mut() {
        obj.insert("messages".to_string(), serde_json::Value::Array(msg_json));
        obj.insert(
            "message_count_shown".to_string(),
            serde_json::json!(shown_len),
        );
        obj.insert(
            "message_count_total".to_string(),
            serde_json::json!(total_messages),
        );
    }

    if let Some(ref out_path) = q.out {
        assert_safe_output(out_path, &q.home, &[Path::new(&session.path)])
            .map_err(ApiError::usage)?;
        let env = ok(&payload);
        let written = atomic_write_json(out_path, &env, q.compact)
            .map_err(|e| ApiError::new("usage_error", e.to_string(), EXIT_USAGE))?;
        let output_bytes = std::fs::metadata(&written).map(|m| m.len()).unwrap_or(0);
        let list_fields = if q.compact {
            Some(
                DEFAULT_LIST_FIELDS
                    .iter()
                    .map(|s| (*s).to_string())
                    .collect::<Vec<_>>(),
            )
        } else {
            None
        };
        let mut summary = session.to_cli_payload(list_fields.as_deref());
        if let Some(obj) = summary.as_object_mut() {
            obj.insert(
                "output_path".to_string(),
                serde_json::json!(written.to_string_lossy()),
            );
            obj.insert("output_bytes".to_string(), serde_json::json!(output_bytes));
            obj.insert(
                "message_count_written".to_string(),
                serde_json::json!(shown_len),
            );
            obj.insert(
                "message_count_total".to_string(),
                serde_json::json!(total_messages),
            );
            obj.insert("messages_omitted".to_string(), serde_json::json!(true));
        }
        return Ok(summary);
    }

    let fields = parse_fields(
        q.fields.as_deref(),
        if q.compact {
            Some(DEFAULT_SHOW_FIELDS)
        } else {
            None
        },
    );
    Ok(apply_fields(payload, fields.as_deref()))
}

pub fn run_export(q: &ExportQuery) -> Result<serde_json::Value, ApiError> {
    if let (Some(s), Some(u)) = (q.since, q.until) {
        if s > u {
            return Err(ApiError::usage("since is later than until"));
        }
    }
    let parsers = select_parsers(q.runtime.as_deref())?;
    let opts = ScanOptions {
        limit: q.limit,
        include_missing_cwd: q.include_missing_cwd,
        home: q.home.clone(),
    };
    let (all_sessions, scan_errors) = scan_map(&parsers, &opts, true);
    let cwd_needle = q.cwd.as_deref().map(str::to_lowercase);

    let mut candidates: Vec<SessionInfo> = all_sessions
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
            if let Some(ref st) = q.status {
                if status_label(&s.status_tag) != st.as_str() {
                    return false;
                }
            }
            if let Some(ref needle) = cwd_needle {
                if !s.cwd.to_lowercase().contains(needle) {
                    return false;
                }
            }
            true
        })
        .collect();

    // Export emits chronological (oldest-first) order matching Python cmd_export.
    candidates.sort_by(|a, b| a.mtime.total_cmp(&b.mtime));

    let mut sessions_out: Vec<serde_json::Value> = Vec::new();
    let mut load_errors: Vec<serde_json::Value> = Vec::new();
    let mut total_messages_written: usize = 0;

    let results = crate::parsers::map_sessions(&candidates, |session| {
        let parser = parser_by_id(&session.source)?;
        let messages = match parser.load_conversation(session, q.include_errors) {
            Ok(messages) => messages,
            Err(exc) => {
                return Some(Err(serde_json::json!({
                    "id": session.id, "runtime": session.source, "error": exc.message,
                })))
            }
        };
        let count = messages.len();
        let mut payload = session.to_cli_payload(None);
        let messages = messages
            .into_iter()
            .map(ConversationMessage::into_cli_json)
            .collect();
        payload["messages"] = serde_json::Value::Array(messages);
        payload["message_count_total"] = serde_json::json!(count);
        Some(Ok((payload, count)))
    });
    for result in results.into_iter().flatten() {
        match result {
            Ok((payload, count)) => {
                total_messages_written += count;
                sessions_out.push(payload);
            }
            Err(error) => load_errors.push(error),
        }
    }

    let range = serde_json::json!({
        "since": q.since,
        "until": q.until,
        "since_display": q.since.map(format_message_time),
        "until_display": q.until.map(format_message_time),
    });

    let mut data = serde_json::json!({
        "range": range,
        "count": sessions_out.len(),
        "scan_limit": q.limit,
        "include_missing_cwd": q.include_missing_cwd,
        "sessions": sessions_out,
    });
    if !load_errors.is_empty() {
        if let Some(obj) = data.as_object_mut() {
            obj.insert(
                "load_errors".to_string(),
                serde_json::Value::Array(load_errors.clone()),
            );
        }
    }
    if !scan_errors.is_empty() {
        if let Some(obj) = data.as_object_mut() {
            obj.insert(
                "scan_errors".to_string(),
                serde_json::to_value(scan_errors).unwrap_or_default(),
            );
        }
    }

    let Some(ref out_path) = q.out else {
        return Ok(data);
    };

    let protected: Vec<PathBuf> = candidates
        .iter()
        .filter(|s| !s.path.is_empty())
        .map(|s| PathBuf::from(&s.path))
        .collect();
    assert_safe_output(out_path, &q.home, &protected).map_err(ApiError::usage)?;
    let env = ok(&data);
    let written = atomic_write_json(out_path, &env, q.compact)
        .map_err(|e| ApiError::new("usage_error", e.to_string(), EXIT_USAGE))?;
    let output_bytes = std::fs::metadata(&written).map(|m| m.len()).unwrap_or(0);

    Ok(serde_json::json!({
        "output_path": written.to_string_lossy(),
        "output_bytes": output_bytes,
        "session_count": data["count"],
        "message_count_total": total_messages_written,
        "range": data["range"],
        "sessions_omitted": true,
        "load_error_count": load_errors.len(),
    }))
}
