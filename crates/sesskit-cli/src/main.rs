//! Standalone Rust CLI for SessKit (`sesskit`).

use std::path::PathBuf;
use std::process::ExitCode;
use std::time::{SystemTime, UNIX_EPOCH};

use clap::error::ErrorKind;
use clap::{Args, Parser, Subcommand, ValueEnum};
use sesskit_core::activity::{read_activity, read_message_evidence, MESSAGE_EVIDENCE_SCHEMA};
use sesskit_core::commands::{
    read_history, run_export, run_list, run_search, run_show, ExportQuery, ListQuery, SearchQuery,
    ShowQuery,
};
use sesskit_core::describe::{describe_all, describe_command};
use sesskit_core::models::ConversationMessage;
use sesskit_core::performance::{run_performance, PerformanceQuery};
use sesskit_core::relations::{read_relations, RELATIONS_SCHEMA};
use sesskit_core::skills::{run_skills, SkillsQuery};
use sesskit_core::stream::{run_stream, stream_error_record, StreamQuery};
use sesskit_core::timeutil::parse_time_bound;
use sesskit_core::transcript::{
    load_events_at, run_share, ShareQuery, TranscriptEvent, TRANSCRIPT_SCHEMA_ID,
};
use sesskit_core::upgrade::{run_upgrade, UpgradeQuery};
use sesskit_core::verify::{run_verify, VerifyQuery};
use sesskit_core::{err, ok, write_json, ApiError, EXIT_ERROR, EXIT_OK, EXIT_USAGE, TOOL_VERSION};
use sesskit_stats::ledger::{build_stats_ledger, StatsGroupBy, StatsQuery};
use sesskit_stats::usage_report::{run_usage, UsageQuery};

const STATS_DEFAULT_SINCE_SECONDS: f64 = 7.0 * 86_400.0;

#[derive(Debug, Parser)]
#[command(
    name = "sesskit",
    version = TOOL_VERSION,
    about = "Read/parse/export local coding-agent sessions",
    disable_version_flag = false
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// List recent local agent sessions as structured JSON
    List(ListArgs),
    /// Search sessions by keywords in titles/previews (optional --deep full text)
    Search(SearchArgs),
    /// Show one session plus plain-text conversation messages
    Show(ShowArgs),
    /// Read plain conversation messages from an explicitly located native history
    ReadHistory(ReadHistoryArgs),
    /// Export full plain-text conversations in a time range
    Export(ExportArgs),
    /// Show preserved native token/cost usage for one session
    Usage(UsageArgs),
    /// Show preserved native timing/rate evidence for one session
    Performance(PerformanceArgs),
    /// Show windowed active-time ledger per session or per project (read-only, 7-day default)
    Stats(StatsArgs),
    /// Inspect or summarize normalized skill invocations across runtimes
    Skills(SkillsArgs),
    /// Export unified transcript events (thinking + tool calls)
    Share(ShareArgs),
    /// Read-only JSONL message events with automatic history degradation
    Stream(StreamArgs),
    /// Run conformance + real-history parity checks over local sessions
    Verify(VerifyArgs),
    /// Show the installed SessKit package version (offline; no history scan)
    Version(VersionArgs),
    /// Check or upgrade this SessKit installation; writes no session history
    Upgrade(UpgradeArgs),
    /// Machine-readable command/argument descriptions
    Describe(DescribeArgs),
}

#[derive(Debug, Args)]
struct ListArgs {
    /// Limit to one runtime (e.g. claude, codex, pi)
    #[arg(long)]
    runtime: Option<String>,
    /// Filter by status (done, pending, aborted, unknown)
    #[arg(long)]
    status: Option<String>,
    /// Substring filter on session cwd
    #[arg(long)]
    cwd: Option<String>,
    /// Only return live sessions
    #[arg(long)]
    live: bool,
    /// Per-runtime scan depth (default 50)
    #[arg(long, default_value_t = 50)]
    limit: usize,
    /// Return at most N sessions after sorting
    #[arg(long)]
    top: Option<usize>,
    /// Comma-separated field projection
    #[arg(long)]
    fields: Option<String>,
    /// Keep sessions whose project directory was deleted
    #[arg(long)]
    include_missing_cwd: bool,
    /// Override home directory for session discovery (testing/isolation)
    #[arg(long)]
    home: Option<PathBuf>,
    /// Single-line compact JSON output with default compact fields
    #[arg(long)]
    compact: bool,
    /// Single-line JSON output (same as --compact)
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Args)]
struct SearchArgs {
    /// One or more keywords to match (all must match)
    keywords: Vec<String>,
    /// Limit to one runtime
    #[arg(long)]
    runtime: Option<String>,
    /// Search full conversation text when title/preview does not match
    #[arg(long)]
    deep: bool,
    /// Only return live sessions
    #[arg(long)]
    live: bool,
    /// Per-runtime scan depth (default 100)
    #[arg(long, default_value_t = 100)]
    limit: usize,
    /// Return at most N results after sorting
    #[arg(long)]
    top: Option<usize>,
    /// Comma-separated field projection
    #[arg(long)]
    fields: Option<String>,
    /// Keep sessions whose project directory was deleted
    #[arg(long)]
    include_missing_cwd: bool,
    /// Override home directory for session discovery (testing/isolation)
    #[arg(long)]
    home: Option<PathBuf>,
    /// Single-line compact JSON output
    #[arg(long)]
    compact: bool,
    /// Single-line JSON output (same as --compact)
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum HistoryView {
    Conversation,
    Transcript,
    MessageEvidence,
    Relations,
    Activity,
}

#[derive(Debug, Args)]
struct ReadHistoryArgs {
    /// Runtime identifier, such as pi or opencode
    #[arg(long)]
    runtime: String,
    /// Full native session ID (used to select rows in shared databases)
    #[arg(long)]
    id: String,
    /// Trusted native history path, as returned by list
    #[arg(long)]
    path: String,
    /// Choose conversation, transcript, message evidence, session relations, or activity
    #[arg(long, value_enum, default_value = "conversation")]
    view: HistoryView,
    /// Return the first N transcript events
    #[arg(long)]
    limit_events: Option<usize>,
    /// Include error-only turns in conversation output
    #[arg(long)]
    include_errors: bool,
    /// Single-line JSON output
    #[arg(long, alias = "json")]
    compact: bool,
}

#[derive(Debug, Args)]
struct ShowArgs {
    /// Session reference (runtime:id, full id, or unique prefix)
    session: String,
    /// Number of trailing messages to show (default 20; ignored when --full)
    #[arg(long)]
    messages: Option<usize>,
    /// Return all conversation messages
    #[arg(long)]
    full: bool,
    /// Include error-only turns in conversation output
    #[arg(long)]
    include_errors: bool,
    /// Per-runtime scan depth for reference resolution (default 200)
    #[arg(long, default_value_t = 200)]
    limit: usize,
    /// Comma-separated field projection
    #[arg(long)]
    fields: Option<String>,
    /// Write full payload atomically to a JSON file
    #[arg(long)]
    out: Option<PathBuf>,
    /// Keep sessions whose project directory was deleted
    #[arg(long)]
    include_missing_cwd: bool,
    /// Override home directory for session discovery (testing/isolation)
    #[arg(long)]
    home: Option<PathBuf>,
    /// Single-line compact JSON output
    #[arg(long)]
    compact: bool,
    /// Single-line JSON output (same as --compact)
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Args)]
struct ExportArgs {
    /// Start time bound (YYYY-MM-DD, 'YYYY-MM-DD HH:MM', 7d/24h/30m, or unix timestamp)
    #[arg(long)]
    since: Option<String>,
    /// End time bound (same formats as --since)
    #[arg(long)]
    until: Option<String>,
    /// Limit to one runtime
    #[arg(long)]
    runtime: Option<String>,
    /// Filter by status (done, pending, aborted, unknown)
    #[arg(long)]
    status: Option<String>,
    /// Substring filter on session cwd
    #[arg(long)]
    cwd: Option<String>,
    /// Per-runtime scan depth (default 100)
    #[arg(long, default_value_t = 100)]
    limit: usize,
    /// Include error-only turns in exported conversations
    #[arg(long)]
    include_errors: bool,
    /// Keep sessions whose project directory was deleted
    #[arg(long)]
    include_missing_cwd: bool,
    /// Write exported JSON envelope atomically to a file
    #[arg(long)]
    out: Option<PathBuf>,
    /// Override home directory for session discovery (testing/isolation)
    #[arg(long)]
    home: Option<PathBuf>,
    /// Single-line compact JSON output
    #[arg(long)]
    compact: bool,
    /// Single-line JSON output (same as --compact)
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Args)]
struct ShareArgs {
    /// Session reference (runtime:id, full id, or unique prefix)
    session: String,
    /// Per-runtime scan depth for reference resolution (default 200)
    #[arg(long, default_value_t = 200)]
    limit: usize,
    /// Write unified transcript JSON atomically to a file
    #[arg(long)]
    out: Option<PathBuf>,
    /// Keep sessions whose project directory was deleted
    #[arg(long)]
    include_missing_cwd: bool,
    /// Override home directory for session discovery (testing/isolation)
    #[arg(long)]
    home: Option<PathBuf>,
    /// Single-line compact JSON output
    #[arg(long)]
    compact: bool,
    /// Single-line JSON output (same as --compact)
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Args)]
struct SkillsArgs {
    /// Optional session reference (omit to scan and summarize across sessions)
    session: Option<String>,
    /// Limit scan to one runtime
    #[arg(long)]
    runtime: Option<String>,
    /// Filter by trigger kind (explicit, auto, unknown)
    #[arg(long)]
    trigger: Option<String>,
    /// Summary or invocations detail mode
    #[arg(long, default_value = "summary")]
    detail: String,
    /// Start time bound
    #[arg(long)]
    since: Option<String>,
    /// End time bound
    #[arg(long)]
    until: Option<String>,
    /// Per-runtime scan depth (default 50)
    #[arg(long, default_value_t = 50)]
    limit: usize,
    /// Keep sessions whose project directory was deleted
    #[arg(long)]
    include_missing_cwd: bool,
    /// Override home directory for session discovery (testing/isolation)
    #[arg(long)]
    home: Option<PathBuf>,
    /// Single-line compact JSON output
    #[arg(long)]
    compact: bool,
    /// Single-line JSON output (same as --compact)
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Args)]
struct VerifyArgs {
    /// Limit verification to one or more runtimes
    #[arg(long)]
    runtime: Vec<String>,
    /// Max sessions to sample per runtime (default 200)
    #[arg(long, default_value_t = 200)]
    sample: i64,
    /// Keep sessions whose project directory was deleted
    #[arg(long)]
    include_missing_cwd: bool,
    /// Override home directory for session discovery (testing/isolation)
    #[arg(long)]
    home: Option<PathBuf>,
    /// Single-line compact JSON output
    #[arg(long)]
    compact: bool,
    /// Single-line JSON output (same as --compact)
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Args)]
struct UsageArgs {
    /// Session reference (runtime:id, full id, or unique prefix)
    session: String,
    /// Detail view: summary, records, observations, or messages
    #[arg(long, default_value = "summary")]
    detail: String,
    /// Page size (valid with non-summary --detail only)
    #[arg(long)]
    limit: Option<i64>,
    /// Opaque page cursor (valid with non-summary --detail only)
    #[arg(long)]
    cursor: Option<String>,
    /// Filter by turn id (mutually exclusive with --message-id)
    #[arg(long)]
    turn_id: Option<String>,
    /// Filter by message id (mutually exclusive with --turn-id)
    #[arg(long)]
    message_id: Option<String>,
    /// Filter by native model name (repeatable)
    #[arg(long = "model")]
    models: Vec<String>,
    /// Pi history view: all-branches or active-branch
    #[arg(long, value_parser = ["all-branches", "active-branch"], default_value = "all-branches")]
    view: String,
    /// Per-runtime scan depth for reference resolution (default 200)
    #[arg(long, default_value_t = 200)]
    scan_limit: usize,
    /// Keep sessions whose project directory was deleted
    #[arg(long)]
    include_missing_cwd: bool,
    /// Override home directory for session discovery (testing/isolation)
    #[arg(long)]
    home: Option<PathBuf>,
    /// Single-line compact JSON output
    #[arg(long)]
    compact: bool,
    /// Single-line JSON output (same as --compact)
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Args)]
struct PerformanceArgs {
    /// Session reference (runtime:id, full id, or unique prefix)
    session: String,
    /// Detail view: summary or records
    #[arg(long, default_value = "summary")]
    detail: String,
    /// Page size (valid with --detail records only)
    #[arg(long)]
    limit: Option<i64>,
    /// Opaque page cursor (valid with --detail records only)
    #[arg(long)]
    cursor: Option<String>,
    /// Filter by turn id (mutually exclusive with --message-id)
    #[arg(long)]
    turn_id: Option<String>,
    /// Filter by message id (mutually exclusive with --turn-id)
    #[arg(long)]
    message_id: Option<String>,
    /// Per-runtime scan depth for reference resolution (default 200)
    #[arg(long, default_value_t = 200)]
    scan_limit: usize,
    /// Keep sessions whose project directory was deleted
    #[arg(long)]
    include_missing_cwd: bool,
    /// Override home directory for session discovery (testing/isolation)
    #[arg(long)]
    home: Option<PathBuf>,
    /// Single-line compact JSON output
    #[arg(long)]
    compact: bool,
    /// Single-line JSON output (same as --compact)
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Args)]
struct StreamArgs {
    /// Session reference (runtime:id, full id, or unique prefix)
    session: String,
    /// Emit one bounded history snapshot and exit
    #[arg(long)]
    once: bool,
    /// Follow continuously without default 60s/1000-record/256KiB budgets
    #[arg(long)]
    unbounded: bool,
    /// Max follow seconds (default 60)
    #[arg(long, visible_alias = "duration", default_value_t = 60.0)]
    timeout: f64,
    /// Max event records to emit (default 1000)
    #[arg(long, default_value_t = 1000)]
    max_events: usize,
    /// Total output records, including the checkpoint and end record
    #[arg(long, default_value_t = 1000)]
    max_records: usize,
    /// Stop after this many polls
    #[arg(long, value_parser = clap::value_parser!(u32).range(1..))]
    polls: Option<u32>,
    /// Polling interval in seconds (legacy spelling)
    #[arg(long, conflicts_with = "poll_interval_ms")]
    interval: Option<f64>,
    /// Max JSONL bytes to emit (default 262144)
    #[arg(long, default_value_t = 262_144)]
    max_bytes: usize,
    /// Poll interval in milliseconds when following (default 250)
    #[arg(long, default_value_t = 250)]
    poll_interval_ms: u64,
    /// Resume cursor from a previous checkpoint
    #[arg(long)]
    cursor: Option<String>,
    /// Per-runtime scan depth for reference resolution (default 200)
    #[arg(long, default_value_t = 200)]
    limit: usize,
    /// Keep sessions whose project directory was deleted
    #[arg(long)]
    include_missing_cwd: bool,
    /// Override home directory for session discovery (testing/isolation)
    #[arg(long)]
    home: Option<PathBuf>,
}

#[derive(Debug, Args)]
struct UpgradeArgs {
    /// Check for updates without modifying installation
    #[arg(long)]
    dry_run: bool,
    /// Skip network lookup (for offline/test verification)
    #[arg(long)]
    offline: bool,
    /// Single-line compact JSON output
    #[arg(long)]
    compact: bool,
    /// Single-line JSON output (same as --compact)
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Args)]
struct VersionArgs {
    /// Single-line JSON output
    #[arg(long)]
    compact: bool,
    /// Single-line JSON output (same as --compact)
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Args)]
struct DescribeArgs {
    /// Optional command name to describe in detail
    command: Option<String>,
}

#[derive(Debug, Args)]
struct StatsArgs {
    /// Window start (YYYY-MM-DD, 'YYYY-MM-DD HH:MM', 7d/24h/30m, or unix timestamp; default 7d ago)
    #[arg(long, default_value = "7d")]
    since: String,
    /// Window end (same formats as --since; default now)
    #[arg(long)]
    until: Option<String>,
    /// Ledger rows per session or grouped by full project cwd
    #[arg(long, default_value = "session")]
    by: String,
    /// Return at most N rows after sorting by active time
    #[arg(long)]
    top: Option<i64>,
    /// Substring filter on session cwd
    #[arg(long)]
    cwd: Option<String>,
    /// v1 supports summary only
    #[arg(long, default_value = "summary")]
    detail: String,
    /// Detail page size (detail mode only; v1 has no detail pages)
    #[arg(long)]
    limit: Option<i64>,
    /// Opaque page cursor (detail mode only; v1 has no detail pages)
    #[arg(long)]
    cursor: Option<String>,
    /// Keep sessions whose project directory was deleted
    #[arg(long)]
    include_missing_cwd: bool,
    /// Override home directory for session discovery (testing/isolation)
    #[arg(long)]
    home: Option<PathBuf>,
    /// Single-line JSON output
    #[arg(long)]
    compact: bool,
    /// Single-line JSON output (same as --compact)
    #[arg(long)]
    json: bool,
}

fn compact_requested(argv: &[String]) -> bool {
    argv.iter().any(|a| a == "--compact" || a == "--json")
}

fn resolve_home(explicit: Option<PathBuf>) -> Result<PathBuf, ApiError> {
    explicit.or_else(sesskit_stats::home_dir).ok_or_else(|| {
        ApiError::new(
            "environment_error",
            "cannot determine the home directory",
            EXIT_ERROR,
        )
    })
}

fn emit_snapshot<T: serde::Serialize>(env: &T, compact: bool, code: i32) -> ExitCode {
    use std::io::Write;
    let mut stdout = std::io::BufWriter::with_capacity(64 * 1024, std::io::stdout().lock());
    match write_json(&mut stdout, env, compact).and_then(|()| stdout.flush()) {
        Ok(()) => ExitCode::from(code as u8),
        Err(e) => {
            eprintln!("sesskit: failed to write JSON: {e}");
            ExitCode::from(EXIT_ERROR as u8)
        }
    }
}

fn emit_ok(data: serde_json::Value, compact: bool) -> ExitCode {
    emit_snapshot(&ok(data), compact, EXIT_OK)
}

fn emit_err(exc: &ApiError, compact: bool) -> ExitCode {
    emit_snapshot(&err(exc), compact, exc.exit_code)
}

fn cmd_list(args: &ListArgs) -> Result<(serde_json::Value, bool), ApiError> {
    let compact = args.compact || args.json;
    let query = ListQuery {
        home: resolve_home(args.home.clone())?,
        runtime: args.runtime.clone(),
        status: args.status.clone(),
        cwd: args.cwd.clone(),
        live_only: args.live,
        limit: args.limit,
        top: args.top,
        include_missing_cwd: args.include_missing_cwd,
        compact,
        fields: args.fields.clone(),
    };
    Ok((run_list(&query)?, compact))
}

fn cmd_search(args: &SearchArgs) -> Result<(serde_json::Value, bool), ApiError> {
    let compact = args.compact || args.json;
    let query = SearchQuery {
        home: resolve_home(args.home.clone())?,
        keywords: args.keywords.clone(),
        runtime: args.runtime.clone(),
        deep: args.deep,
        live_only: args.live,
        limit: args.limit,
        top: args.top,
        include_missing_cwd: args.include_missing_cwd,
        compact,
        fields: args.fields.clone(),
    };
    Ok((run_search(&query)?, compact))
}

fn cmd_read_history(args: &ReadHistoryArgs) -> Result<(serde_json::Value, bool), ApiError> {
    let data = match args.view {
        HistoryView::Conversation => {
            if args.limit_events.is_some() {
                return Err(ApiError::usage("--limit-events requires --view transcript"));
            }
            let messages = read_history(&args.runtime, &args.id, &args.path, args.include_errors)?
                .into_iter()
                .map(ConversationMessage::into_cli_json)
                .collect::<Vec<_>>();
            serde_json::json!({"messages": messages})
        }
        HistoryView::Activity => {
            if args.limit_events.is_some() || args.include_errors {
                return Err(ApiError::usage(
                    "--view activity does not accept --limit-events or --include-errors",
                ));
            }
            let snapshot =
                read_activity(&args.runtime, &args.id, std::path::Path::new(&args.path))?;
            serde_json::to_value(snapshot)
                .map_err(|e| ApiError::new("serialization_failed", e.to_string(), EXIT_ERROR))?
        }
        HistoryView::Relations => {
            if args.limit_events.is_some() || args.include_errors {
                return Err(ApiError::usage(
                    "--view relations does not accept --limit-events or --include-errors",
                ));
            }
            let relations = read_relations(&args.runtime, &args.id, &args.path)?;
            serde_json::json!({"schema": RELATIONS_SCHEMA, "runtime": args.runtime, "id": args.id,
                "count": relations.len(), "relations": relations})
        }
        HistoryView::MessageEvidence => {
            if args.limit_events.is_some() {
                return Err(ApiError::usage("--limit-events requires --view transcript"));
            }
            let messages =
                read_message_evidence(&args.runtime, &args.id, &args.path, args.include_errors)?;
            serde_json::json!({"schema": MESSAGE_EVIDENCE_SCHEMA, "runtime": args.runtime, "id": args.id,
                "count": messages.len(), "messages": messages})
        }
        HistoryView::Transcript => {
            if args.include_errors {
                return Err(ApiError::usage(
                    "--include-errors applies to message views; transcript preserves error events",
                ));
            }
            let events = load_events_at(&args.runtime, &args.id, &args.path, true)?;
            let total = events.len();
            let events = events
                .into_iter()
                .take(args.limit_events.unwrap_or(total))
                .map(TranscriptEvent::into_json)
                .collect::<Vec<_>>();
            serde_json::json!({
                "schema": TRANSCRIPT_SCHEMA_ID, "count": events.len(), "total": total,
                "truncated": events.len() < total, "events": events,
            })
        }
    };
    Ok((data, args.compact))
}

fn cmd_show(args: &ShowArgs) -> Result<(serde_json::Value, bool), ApiError> {
    let compact = args.compact || args.json;
    let query = ShowQuery {
        home: resolve_home(args.home.clone())?,
        session_ref: args.session.clone(),
        limit: args.limit,
        messages: args.messages,
        full: args.full,
        include_errors: args.include_errors,
        include_missing_cwd: args.include_missing_cwd,
        compact,
        fields: args.fields.clone(),
        out: args.out.clone(),
    };
    Ok((run_show(&query)?, compact))
}

fn cmd_export(args: &ExportArgs) -> Result<(serde_json::Value, bool), ApiError> {
    let compact = args.compact || args.json;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0);
    let since = match &args.since {
        Some(raw) => Some(parse_time_bound(raw, false, now)?),
        None => None,
    };
    let until = match &args.until {
        Some(raw) => Some(parse_time_bound(raw, true, now)?),
        None => None,
    };
    let query = ExportQuery {
        home: resolve_home(args.home.clone())?,
        runtime: args.runtime.clone(),
        since,
        until,
        status: args.status.clone(),
        cwd: args.cwd.clone(),
        limit: args.limit,
        include_errors: args.include_errors,
        include_missing_cwd: args.include_missing_cwd,
        compact,
        out: args.out.clone(),
    };
    Ok((run_export(&query)?, compact))
}

fn cmd_share(args: &ShareArgs) -> Result<(serde_json::Value, bool), ApiError> {
    let compact = args.compact || args.json;
    let query = ShareQuery {
        home: resolve_home(args.home.clone())?,
        session_ref: args.session.clone(),
        limit: args.limit,
        include_missing_cwd: args.include_missing_cwd,
        compact,
        out: args.out.clone(),
    };
    Ok((run_share(&query)?, compact))
}

fn cmd_skills(args: &SkillsArgs) -> Result<(serde_json::Value, bool), ApiError> {
    let compact = args.compact || args.json;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0);
    let since = match &args.since {
        Some(raw) => Some(parse_time_bound(raw, false, now)?),
        None => None,
    };
    let until = match &args.until {
        Some(raw) => Some(parse_time_bound(raw, true, now)?),
        None => None,
    };
    let query = SkillsQuery {
        home: resolve_home(args.home.clone())?,
        session_ref: args.session.clone(),
        runtime: args.runtime.clone(),
        trigger: args.trigger.clone(),
        detail: args.detail.clone(),
        since,
        until,
        limit: args.limit,
        include_missing_cwd: args.include_missing_cwd,
    };
    Ok((run_skills(&query)?, compact))
}

fn cmd_verify(args: &VerifyArgs) -> Result<(serde_json::Value, bool, i32), ApiError> {
    if args.sample < 0 {
        return Err(ApiError::usage("--sample must be zero or greater"));
    }
    let compact = args.compact || args.json;
    let query = VerifyQuery {
        home: resolve_home(args.home.clone())?,
        runtimes: args.runtime.clone(),
        sample: args.sample as usize,
        include_missing_cwd: args.include_missing_cwd,
    };
    let (report, passed) = run_verify(&query)?;
    Ok((report, compact, if passed { EXIT_OK } else { EXIT_ERROR }))
}

fn cmd_usage(args: &UsageArgs) -> Result<(serde_json::Value, bool), ApiError> {
    let compact = args.compact || args.json;
    let query = UsageQuery {
        home: resolve_home(args.home.clone())?,
        session_ref: args.session.clone(),
        detail: args.detail.clone(),
        limit: args.limit,
        cursor: args.cursor.clone(),
        turn_id: args.turn_id.clone(),
        message_id: args.message_id.clone(),
        models: args.models.clone(),
        active_branch: args.view == "active-branch",
        scan_limit: args.scan_limit,
        include_missing_cwd: args.include_missing_cwd,
    };
    Ok((run_usage(&query)?, compact))
}

fn cmd_performance(args: &PerformanceArgs) -> Result<(serde_json::Value, bool), ApiError> {
    let compact = args.compact || args.json;
    let query = PerformanceQuery {
        home: resolve_home(args.home.clone())?,
        session_ref: args.session.clone(),
        detail: args.detail.clone(),
        limit: args.limit,
        cursor: args.cursor.clone(),
        turn_id: args.turn_id.clone(),
        message_id: args.message_id.clone(),
        scan_limit: args.scan_limit,
        include_missing_cwd: args.include_missing_cwd,
    };
    Ok((run_performance(&query)?, compact))
}

fn cmd_upgrade(args: &UpgradeArgs) -> Result<(serde_json::Value, bool), ApiError> {
    let compact = args.compact || args.json;
    let query = UpgradeQuery {
        dry_run: args.dry_run,
        offline: args.offline,
    };
    Ok((run_upgrade(&query)?, compact))
}

fn cmd_stream(args: &StreamArgs) -> ExitCode {
    let home = match resolve_home(args.home.clone()) {
        Ok(h) => h,
        Err(e) => {
            let rec = stream_error_record(&args.session, &e);
            if let Ok(line) = serde_json::to_string(&rec) {
                println!("{line}");
            }
            return ExitCode::from(e.exit_code as u8);
        }
    };
    let query = StreamQuery {
        home,
        session_ref: args.session.clone(),
        once: args.once,
        unbounded: args.unbounded,
        timeout_secs: args.timeout,
        max_events: args.max_events,
        max_records: args.max_records,
        max_bytes: args.max_bytes,
        poll_interval_ms: args
            .interval
            .map_or(args.poll_interval_ms, |s| (s * 1000.0) as u64),
        polls: args.polls.map(|n| n as usize),
        cursor: args.cursor.clone(),
        scan_limit: args.limit,
        include_missing_cwd: args.include_missing_cwd,
    };
    let mut stdout = std::io::stdout().lock();
    match run_stream(&query, &mut stdout) {
        Ok(()) => ExitCode::from(EXIT_OK as u8),
        Err(e) => {
            let rec = stream_error_record(&args.session, &e);
            if let Ok(line) = serde_json::to_string(&rec) {
                println!("{line}");
            }
            ExitCode::from(e.exit_code as u8)
        }
    }
}

fn cmd_version(args: &VersionArgs) -> Result<(serde_json::Value, bool), ApiError> {
    Ok((
        serde_json::json!({
            "name": "sesskit",
            "version": TOOL_VERSION,
        }),
        args.compact || args.json,
    ))
}

fn cmd_describe(args: &DescribeArgs) -> Result<(serde_json::Value, bool), ApiError> {
    let data = match &args.command {
        Some(target) => describe_command(target)?,
        None => describe_all(),
    };
    Ok((data, false))
}

fn cmd_stats(args: &StatsArgs) -> Result<(serde_json::Value, bool), ApiError> {
    if args.detail != "summary" {
        return Err(ApiError::usage("--detail v1 supports summary only"));
    }
    if args.limit.is_some() || args.cursor.is_some() {
        return Err(ApiError::usage(
            "--limit/--cursor are only valid with --detail <kind>; v1 supports summary only",
        ));
    }
    let by = match args.by.as_str() {
        "session" => StatsGroupBy::Session,
        "project" => StatsGroupBy::Project,
        _ => return Err(ApiError::usage("--by must be session or project")),
    };
    let top = match args.top {
        Some(n) if n < 0 => return Err(ApiError::usage("--top must be zero or greater")),
        Some(n) => Some(n as usize),
        None => None,
    };

    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0);

    let since = if args.since.is_empty() {
        now - STATS_DEFAULT_SINCE_SECONDS
    } else {
        parse_time_bound(&args.since, false, now)?
    };
    let until = match &args.until {
        Some(raw) => parse_time_bound(raw, true, now)?,
        None => now,
    };
    if since > until {
        return Err(ApiError::usage("since is later than until"));
    }

    let home = resolve_home(args.home.clone())?;
    let query = StatsQuery {
        home: &home,
        since,
        until,
        by,
        top,
        cwd_filter: args.cwd.as_deref(),
        include_missing_cwd: args.include_missing_cwd,
    };
    let data = build_stats_ledger(&query);
    Ok((data, args.compact || args.json))
}

fn main() -> ExitCode {
    let argv: Vec<String> = std::env::args().collect();
    let compact_fallback = compact_requested(&argv);

    let cli = match Cli::try_parse_from(&argv) {
        Ok(cli) => cli,
        Err(e) => match e.kind() {
            ErrorKind::DisplayHelp | ErrorKind::DisplayVersion => {
                let _ = e.print();
                return ExitCode::from(EXIT_OK as u8);
            }
            _ => {
                let message = e
                    .to_string()
                    .lines()
                    .next()
                    .unwrap_or("invalid arguments")
                    .trim_start_matches("error: ")
                    .to_string();
                let api_err = ApiError::new("usage_error", message, EXIT_USAGE)
                    .with_hint("run sesskit describe or sesskit describe <command>")
                    .with_next_commands(["sesskit describe"]);
                return emit_err(&api_err, compact_fallback);
            }
        },
    };

    if let Commands::Verify(args) = &cli.command {
        return match cmd_verify(args) {
            Ok((data, compact, code)) => emit_snapshot(&ok(data), compact, code),
            Err(e) => emit_err(&e, compact_fallback),
        };
    }

    if let Commands::Stream(args) = &cli.command {
        return cmd_stream(args);
    }

    let result = match &cli.command {
        Commands::List(args) => cmd_list(args),
        Commands::Search(args) => cmd_search(args),
        Commands::Show(args) => cmd_show(args),
        Commands::ReadHistory(args) => cmd_read_history(args),
        Commands::Version(args) => cmd_version(args),
        Commands::Describe(args) => cmd_describe(args),
        Commands::Stats(args) => cmd_stats(args),
        Commands::Export(args) => cmd_export(args),
        Commands::Share(args) => cmd_share(args),
        Commands::Skills(args) => cmd_skills(args),
        Commands::Usage(args) => cmd_usage(args),
        Commands::Performance(args) => cmd_performance(args),
        Commands::Upgrade(args) => cmd_upgrade(args),
        Commands::Verify(_) | Commands::Stream(_) => unreachable!(),
    };

    match result {
        Ok((data, compact)) => emit_ok(data, compact),
        Err(e) => emit_err(&e, compact_fallback),
    }
}
