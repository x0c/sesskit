//! Standalone Rust CLI for SessKit (`sesskit`).

use std::path::PathBuf;
use std::process::ExitCode;
use std::time::{SystemTime, UNIX_EPOCH};

use clap::error::ErrorKind;
use clap::{Args, Parser, Subcommand};
use sesskit_core::describe::{describe_all, describe_command};
use sesskit_core::stats::{build_stats_ledger, StatsGroupBy, StatsQuery};
use sesskit_core::timeutil::parse_time_bound;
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
    List {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        _rest: Vec<String>,
    },
    /// Search sessions by keywords in titles/previews (optional --deep full text)
    Search {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        _rest: Vec<String>,
    },
    /// Show one session plus plain-text conversation messages
    Show {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        _rest: Vec<String>,
    },
    /// Export full plain-text conversations in a time range
    Export {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        _rest: Vec<String>,
    },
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
    Skills {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        _rest: Vec<String>,
    },
    /// Export unified transcript events (thinking + tool calls)
    Share {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        _rest: Vec<String>,
    },
    /// Read-only JSONL message events with automatic history degradation
    Stream {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        _rest: Vec<String>,
    },
    /// Run conformance + real-history parity checks over local sessions
    Verify {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        _rest: Vec<String>,
    },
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

    let Some(home) = args.home.clone().or_else(sesskit_stats::home_dir) else {
        return Err(ApiError::new(
            "environment_error",
            "cannot determine the home directory",
            EXIT_ERROR,
        ));
    };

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

    let result = match &cli.command {
        Commands::Version(args) => cmd_version(args),
        Commands::Describe(args) => cmd_describe(args),
        Commands::Stats(args) => cmd_stats(args),
        Commands::List { .. } => Err(not_migrated("list", "M2")),
        Commands::Search { .. } => Err(not_migrated("search", "M2")),
        Commands::Show { .. } => Err(not_migrated("show", "M2")),
        Commands::Export { .. } => Err(not_migrated("export", "M2")),
        Commands::Share { .. } => Err(not_migrated("share", "M3")),
        Commands::Skills { .. } => Err(not_migrated("skills", "M3")),
        Commands::Verify { .. } => Err(not_migrated("verify", "M3")),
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
