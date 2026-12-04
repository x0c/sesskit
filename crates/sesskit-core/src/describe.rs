//! Machine-readable command and runtime capability descriptions (`sesskit describe`).

use serde::Serialize;

use crate::envelope::{ApiError, TOOL_VERSION};

#[derive(Debug, Clone, Serialize)]
pub struct CommandSummary {
    pub name: &'static str,
    pub help: &'static str,
    pub risk: &'static str,
}

#[derive(Debug, Clone, Serialize)]
pub struct RuntimeCapabilities {
    pub typed_activity: bool,
    pub activity_snapshot: bool,
    pub incremental_reading: bool,
    /// The CLI can observe changes to persisted history (including snapshot-based follow).
    pub history_follow: bool,
    pub structured_questions: bool,
    pub permission_records: bool,
    pub native_tool_result_status: bool,
    pub native_turn_boundaries: bool,
    pub subagent_linkage: bool,
    pub session_relations: bool,
    pub usage_data: bool,
    pub performance_data: bool,
    pub compaction_markers: bool,
    pub message_origin: bool,
    pub message_evidence: bool,
    pub conversation_include_errors: bool,
    pub skill_invocations: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message_model_attribution: Option<bool>,
}

#[derive(Debug, Clone, Serialize)]
pub struct RuntimeDescriptor {
    pub id: &'static str,
    pub display_name: &'static str,
    pub capabilities: RuntimeCapabilities,
}

pub const COMMANDS: &[CommandSummary] = &[
    CommandSummary {
        name: "list",
        help: "List recent local agent sessions as structured JSON",
        risk: "read",
    },
    CommandSummary {
        name: "search",
        help: "Search sessions by keywords in titles/previews (optional --deep full text)",
        risk: "read",
    },
    CommandSummary {
        name: "show",
        help: "Show one session plus plain-text conversation messages",
        risk: "write_local",
    },
    CommandSummary {
        name: "read-history",
        help: "Read plain conversation from a trusted --runtime, --id and --path without session discovery",
        risk: "read",
    },
    CommandSummary {
        name: "export",
        help: "Export full plain-text conversations in a time range",
        risk: "write_local",
    },
    CommandSummary {
        name: "usage",
        help: "Show preserved native token/cost usage for one session (bounded summary plus paged records/messages)",
        risk: "read",
    },
    CommandSummary {
        name: "performance",
        help: "Show preserved native timing/rate evidence for one session (bounded summary plus paged records)",
        risk: "read",
    },
    CommandSummary {
        name: "stats",
        help: "Show windowed active-time ledger per session or per project (read-only, 7-day default)",
        risk: "read",
    },
    CommandSummary {
        name: "skills",
        help: "Inspect or summarize normalized skill invocations (explicit active vs auto passive) across runtimes",
        risk: "read",
    },
    CommandSummary {
        name: "share",
        help: "Export unified transcript events (thinking + tool calls)",
        risk: "write_local",
    },
    CommandSummary {
        name: "stream",
        help: "Read-only JSONL message events with automatic history degradation. Default budget: 60s/1000 records/256KiB; --unbounded follows continuously. Example: sesskit stream pi:ID --once",
        risk: "read",
    },
    CommandSummary {
        name: "verify",
        help: "Run conformance + real-history parity checks over local sessions (counts/timings only)",
        risk: "read",
    },
    CommandSummary {
        name: "version",
        help: "Show the installed SessKit package version (offline; no history scan)",
        risk: "read",
    },
    CommandSummary {
        name: "upgrade",
        help: "Check or upgrade this SessKit installation; writes no session history",
        risk: "write_local",
    },
    CommandSummary {
        name: "describe",
        help: "Machine-readable command/argument descriptions",
        risk: "read",
    },
];

// Flags describe the implemented Rust interfaces, not the archived adapter
// catalogue. History follow does not implement the typed activity reader.
const HISTORY_CAPABILITIES: RuntimeCapabilities = RuntimeCapabilities {
    typed_activity: false,
    activity_snapshot: false,
    incremental_reading: false,
    history_follow: true,
    structured_questions: false,
    permission_records: false,
    native_tool_result_status: false,
    native_turn_boundaries: false,
    subagent_linkage: false,
    session_relations: false,
    usage_data: false,
    performance_data: false,
    compaction_markers: false,
    message_origin: false,
    message_evidence: false,
    conversation_include_errors: false,
    skill_invocations: true,
    message_model_attribution: None,
};

pub const RUNTIMES: &[RuntimeDescriptor] = &[
    RuntimeDescriptor {
        id: "claude",
        display_name: "Claude Code",
        capabilities: RuntimeCapabilities {
            activity_snapshot: true,
            message_evidence: true,
            session_relations: true,
            native_tool_result_status: true,
            usage_data: true,
            performance_data: true,
            conversation_include_errors: true,
            ..HISTORY_CAPABILITIES
        },
    },
    RuntimeDescriptor {
        id: "codex",
        display_name: "Codex CLI",
        capabilities: RuntimeCapabilities {
            activity_snapshot: true,
            session_relations: true,
            message_evidence: true,
            native_turn_boundaries: true,
            usage_data: true,
            conversation_include_errors: true,
            ..HISTORY_CAPABILITIES
        },
    },
    RuntimeDescriptor {
        id: "opencode",
        display_name: "OpenCode",
        capabilities: RuntimeCapabilities {
            activity_snapshot: true,
            message_evidence: true,
            native_tool_result_status: true,
            usage_data: true,
            performance_data: true,
            conversation_include_errors: true,
            ..HISTORY_CAPABILITIES
        },
    },
    RuntimeDescriptor {
        id: "kimi",
        display_name: "Kimi Code",
        capabilities: RuntimeCapabilities {
            performance_data: true,
            ..HISTORY_CAPABILITIES
        },
    },
    RuntimeDescriptor {
        id: "cursor",
        display_name: "Cursor Agent",
        capabilities: RuntimeCapabilities {
            activity_snapshot: true,
            message_evidence: true,
            session_relations: true,
            ..HISTORY_CAPABILITIES
        },
    },
    RuntimeDescriptor {
        id: "pi",
        display_name: "Pi",
        capabilities: RuntimeCapabilities {
            activity_snapshot: true,
            session_relations: true,
            message_evidence: true,
            native_tool_result_status: true,
            usage_data: true,
            conversation_include_errors: true,
            ..HISTORY_CAPABILITIES
        },
    },
    RuntimeDescriptor {
        id: "antigravity",
        display_name: "Antigravity",
        capabilities: RuntimeCapabilities {
            activity_snapshot: true,
            usage_data: true,
            conversation_include_errors: true,
            ..HISTORY_CAPABILITIES
        },
    },
];

pub fn describe_all() -> serde_json::Value {
    serde_json::json!({
        "tool_version": TOOL_VERSION,
        "commands": COMMANDS,
        "runtimes": RUNTIMES,
    })
}

pub fn describe_command(name: &str) -> Result<serde_json::Value, ApiError> {
    let Some(cmd) = COMMANDS.iter().find(|c| c.name == name) else {
        return Err(ApiError::not_found(format!("unknown command: {name}")));
    };
    let args = if name == "read-history" {
        serde_json::json!([
            {"name": "--runtime", "required": true},
            {"name": "--id", "required": true},
            {"name": "--path", "required": true},
            {"name": "--view", "choices": ["conversation", "transcript", "message-evidence", "relations", "activity"]},
            {"name": "--limit-events", "requires_view": "transcript"},
        ])
    } else {
        serde_json::json!([])
    };
    Ok(serde_json::json!({
        "tool_version": TOOL_VERSION,
        "name": cmd.name,
        "help": cmd.help,
        "risk": cmd.risk,
        "args": args,
        "returns": serde_json::Value::Null,
    }))
}
