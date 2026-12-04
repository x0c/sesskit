//! Standalone Rust CLI for SessKit (`sesskit`).

use std::path::PathBuf;
use std::process::ExitCode;
use std::time::{SystemTime, UNIX_EPOCH};

use clap::error::ErrorKind;
use clap::{Args, Parser, Subcommand};
use sesskit_core::commands::{
    run_export, run_list, run_search, run_show, ExportQuery, ListQuery, SearchQuery, ShowQuery,
};
use sesskit_core::describe::{describe_all, describe_command};
use sesskit_core::skills::{run_skills, SkillsQuery};
use sesskit_core::stats::{build_stats_ledger, StatsGroupBy, StatsQuery};
use sesskit_core::timeutil::parse_time_bound;
use sesskit_core::transcript::{run_share, ShareQuery};
use sesskit_core::verify::{run_verify, VerifyQuery};
use sesskit_core::{err, ok, render_json, ApiError, EXIT_ERROR, EXIT_OK, EXIT_USAGE, TOOL_VERSION};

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
    /// Export full plain-text conversations in a time range
    Export(ExportArgs),
    /// Show preserved native token/cost usage for one session
    Usage {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        _rest: Vec<String>,
    },
    /// Show preserved native timing/rate evidence for one session
    Performance {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        _rest: Vec<String>,
    },
    /// Show windowed active-time ledger per session or per project (read-only, 7-day default)
    Stats(StatsArgs),
    /// Inspect or summarize normalized skill invocations across runtimes
    Skills(SkillsArgs),
    /// Export unified transcript events (thinking + tool calls)
    Share(ShareArgs),
    /// Read-only JSONL message events with automatic history degradation
    Stream {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        _rest: Vec<String>,
    },
    /// Run conformance + real-history parity checks over local sessions
    Verify(VerifyArgs),
    /// Show the installed SessKit package version (offline; no history scan)
    Version(VersionArgs),
    /// Check or upgrade this SessKit installation; writes no session history
    Upgrade {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        _rest: Vec<String>,
    },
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

fn emit_ok(data: serde_json::Value, compact: bool) -> ExitCode {
    let env = ok(data);
    match render_json(&env, compact) {
        Ok(text) => {
            println!("{text}");
            ExitCode::from(EXIT_OK as u8)
        }
        Err(e) => {
            eprintln!("sesskit: failed to serialize response: {e}");
            ExitCode::from(EXIT_ERROR as u8)
        }
    }
}

fn emit_err(exc: &ApiError, compact: bool) -> ExitCode {
    let env = err(exc);
    match render_json(&env, compact) {
        Ok(text) => println!("{text}"),
        Err(e) => eprintln!("sesskit: failed to serialize error: {e}"),
    }
    ExitCode::from(exc.exit_code as u8)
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

fn not_migrated(name: &str, milestone: &str) -> ApiError {
    ApiError::new(
        "not_implemented",
        format!(
            "command `{name}` is not yet migrated to the standalone Rust CLI (scheduled for {milestone})"
        ),
        EXIT_ERROR,
    )
    .with_hint("use the Python CLI during migration, or run `sesskit describe` for status")
    .with_next_commands(["sesskit describe"])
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
            Ok((data, compact, code)) => {
                let env = ok(data);
                match render_json(&env, compact) {
                    Ok(text) => {
                        println!("{text}");
                        ExitCode::from(code as u8)
                    }
                    Err(e) => {
                        eprintln!("sesskit: failed to serialize response: {e}");
                        ExitCode::from(EXIT_ERROR as u8)
                    }
                }
            }
            Err(e) => emit_err(&e, compact_fallback),
        };
    }

    let result = match &cli.command {
        Commands::List(args) => cmd_list(args),
        Commands::Search(args) => cmd_search(args),
        Commands::Show(args) => cmd_show(args),
        Commands::Version(args) => cmd_version(args),
        Commands::Describe(args) => cmd_describe(args),
        Commands::Stats(args) => cmd_stats(args),
        Commands::Export(args) => cmd_export(args),
        Commands::Share(args) => cmd_share(args),
        Commands::Skills(args) => cmd_skills(args),
        Commands::Verify(_) => unreachable!(),
        Commands::Usage { .. } => Err(not_migrated("usage", "M4")),
        Commands::Performance { .. } => Err(not_migrated("performance", "M4")),
        Commands::Stream { .. } => Err(not_migrated("stream", "M4")),
        Commands::Upgrade { .. } => Err(not_migrated("upgrade", "M4")),
    };

    match result {
        Ok((data, compact)) => emit_ok(data, compact),
        Err(e) => emit_err(&e, compact_fallback),
    }
}
