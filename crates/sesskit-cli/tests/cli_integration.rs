//! End-to-end integration tests for the standalone Rust `sesskit` CLI.

use std::collections::BTreeSet;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_sesskit")
}

fn run_cli(args: &[&str]) -> Output {
    Command::new(bin())
        .args(args)
        .output()
        .expect("failed to execute sesskit binary")
}

fn make_temp_home(tag: &str) -> PathBuf {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "sesskit-rs-test-{tag}-{}-{nonce}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn write_jsonl(path: &Path, rows: &[Value]) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    let mut body = String::new();
    for r in rows {
        body.push_str(&serde_json::to_string(r).unwrap());
        body.push('\n');
    }
    fs::write(path, body).unwrap();
}

#[test]
fn version_and_describe_contracts() {
    let vflag = run_cli(&["--version"]);
    assert_eq!(vflag.status.code(), Some(0));
    let vtext = String::from_utf8_lossy(&vflag.stdout);
    assert!(vtext.trim().starts_with("sesskit "));

    let vcmd = run_cli(&["version", "--compact"]);
    assert_eq!(vcmd.status.code(), Some(0));
    let vjson: Value = serde_json::from_slice(&vcmd.stdout).unwrap();
    assert_eq!(vjson["ok"], true);
    assert_eq!(vjson["data"]["name"], "sesskit");
    assert_eq!(vjson["meta"]["version"], 1);

    let dcmd = run_cli(&["describe"]);
    assert_eq!(dcmd.status.code(), Some(0));
    let djson: Value = serde_json::from_slice(&dcmd.stdout).unwrap();
    assert_eq!(djson["ok"], true);
    assert_eq!(djson["data"]["commands"].as_array().unwrap().len(), 15);
    let runtimes = djson["data"]["runtimes"].as_array().unwrap();
    assert_eq!(runtimes.len(), 7);
    for runtime in runtimes {
        let flags = &runtime["capabilities"];
        assert_eq!(flags["history_follow"], true);
        for flag in [
            "typed_activity",
            "incremental_reading",
            "message_origin",
            "structured_questions",
        ] {
            assert_eq!(flags[flag], false, "{} {flag}", runtime["id"]);
        }
    }
    let by_id = |id: &str| &runtimes.iter().find(|r| r["id"] == id).unwrap()["capabilities"];
    assert_eq!(by_id("codex")["native_turn_boundaries"], true);
    assert_eq!(by_id("pi")["performance_data"], false);
    assert_eq!(by_id("antigravity")["usage_data"], true);
    assert_eq!(by_id("pi")["message_evidence"], true);
    assert_eq!(by_id("opencode")["message_evidence"], true);
    assert_eq!(by_id("codex")["message_evidence"], true);
    assert_eq!(by_id("cursor")["message_evidence"], true);
    assert_eq!(by_id("claude")["message_evidence"], true);
    assert_eq!(by_id("kimi")["message_evidence"], false);
    for rt in ["claude", "codex", "opencode", "cursor", "pi", "antigravity"] {
        assert_eq!(
            by_id(rt)["activity_snapshot"],
            true,
            "{rt} activity_snapshot"
        );
    }
    assert_eq!(by_id("kimi")["activity_snapshot"], false);

    let dunknown = run_cli(&["describe", "does-not-exist"]);
    assert_eq!(dunknown.status.code(), Some(3));
    let ujson: Value = serde_json::from_slice(&dunknown.stdout).unwrap();
    assert_eq!(ujson["ok"], false);
    assert_eq!(ujson["error"]["code"], "not_found");
}

#[test]
fn read_history_uses_the_explicit_file_and_reports_missing_history() {
    let home = make_temp_home("read-history");
    let path = home.join("relocated.jsonl");
    write_jsonl(
        &path,
        &[
            json!({"type":"session","id":"native-id","cwd":home.join("deleted"),"timestamp":"2026-12-04T02:00:00Z"}),
            json!({"type":"message","id":"m1","parentId":null,"message":{"role":"user","content":"Hello"}}),
            json!({"type":"message","id":"m2","parentId":"m1","message":{"role":"assistant","stopReason":"error","errorMessage":"Provider rejected the request"}}),
        ],
    );
    let args = [
        "read-history",
        "--runtime",
        "pi",
        "--id",
        "native-id",
        "--path",
        path.to_str().unwrap(),
        "--include-errors",
        "--compact",
    ];
    let original = fs::read(&path).unwrap();
    let out = run_cli(&args);
    assert_eq!(out.status.code(), Some(0));
    let body: Value = serde_json::from_slice(&out.stdout).unwrap();
    let messages = body["data"]["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[0]["role"], "user");
    assert_eq!(messages[0]["text"], "Hello");
    assert_eq!(messages[1]["role"], "assistant");
    assert_eq!(messages[1]["text"], "Provider rejected the request");
    assert_eq!(fs::read(&path).unwrap(), original);

    fs::remove_file(&path).unwrap();
    let out = run_cli(&args);
    assert_eq!(out.status.code(), Some(3));
    let body: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(body["ok"], false);
    assert_eq!(body["error"]["code"], "not_found");
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn codex_follow_commits_terminal_evidence_only_at_a_record_boundary() {
    for (max_records, checkpoint_count) in [("100", 2), ("4", 1)] {
        let home = make_temp_home("codex-committed-outcome");
        let id = "12345678-aaaa-4000-8000-000000000001";
        let path = home.join(format!(
            ".codex/sessions/2026/12/rollout-2026-12-04T00-00-00-{id}.jsonl"
        ));
        write_jsonl(
            &path,
            &[
                json!({"type":"session_meta","payload":{"id":id,"cwd":home}}),
                json!({"type":"event_msg","payload":{"type":"user_message","message":"Question"}}),
                json!({"type":"event_msg","payload":{"type":"task_started","turn_id":"active"}}),
            ],
        );
        let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
        // This is valid JSON but has not reached the native line boundary.
        let terminal =
            json!({"type":"event_msg","payload":{"type":"task_complete","turn_id":"active"}});
        write!(file, "{terminal}").unwrap();
        let reference = format!("codex:{id}");
        let home_arg = home.to_str().unwrap();
        let mut child = Command::new(bin())
            .env_remove("CODEX_HOME")
            .args([
                "stream",
                &reference,
                "--home",
                home_arg,
                "--polls",
                "4",
                "--poll-interval-ms",
                "75",
                "--timeout",
                "2",
                "--max-records",
                max_records,
            ])
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut reader = BufReader::new(child.stdout.take().unwrap());
        let mut opening = String::new();
        reader.read_line(&mut opening).unwrap();
        let state: Value = serde_json::from_str(&opening).unwrap();
        // Finish the native write before asserting, so the child always exits.
        writeln!(file).unwrap();
        let records: Vec<Value> = reader
            .lines()
            .map(|line| serde_json::from_str(&line.unwrap()).unwrap())
            .collect();
        assert!(child.wait().unwrap().success());

        assert_eq!(state["type"], "state");
        assert_eq!(state["outcome"]["status"], "pending");
        assert_eq!(state["outcome"]["turn_id"], "active");
        assert_eq!(
            records.iter().filter(|r| r["type"] == "checkpoint").count(),
            checkpoint_count
        );
        let checkpoint = records.iter().find(|r| r["type"] == "checkpoint").unwrap();
        assert_eq!(checkpoint["outcome"]["status"], "done");
        assert_eq!(checkpoint["outcome"]["evidence"]["origin"], "native");
        // A terminal marker updates the checkpoint without inventing a chat row.
        assert_eq!(records.iter().filter(|r| r["type"] == "upsert").count(), 1);

        let resumed = Command::new(bin())
            .env_remove("CODEX_HOME")
            .args([
                "stream",
                &reference,
                "--home",
                home_arg,
                "--once",
                "--cursor",
                checkpoint["cursor"].as_str().unwrap(),
            ])
            .output()
            .unwrap();
        assert!(resumed.status.success());
        let resumed: Vec<Value> = String::from_utf8_lossy(&resumed.stdout)
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert!(!resumed
            .iter()
            .any(|r| r["type"] == "reset" || r["type"] == "upsert"));
        assert_eq!(resumed[1]["outcome"], checkpoint["outcome"]);

        let shown = Command::new(bin())
            .env_remove("CODEX_HOME")
            .args([
                "show",
                &reference,
                "--home",
                home_arg,
                "--fields",
                "status,history_path",
            ])
            .output()
            .unwrap();
        assert!(shown.status.success());
        let shown: Value = serde_json::from_slice(&shown.stdout).unwrap();
        assert_eq!(shown["data"]["status"], checkpoint["outcome"]["status"]);
        assert_eq!(shown["data"]["history_path"], path.to_str().unwrap());
        let _ = fs::remove_dir_all(&home);
    }
}

#[test]
fn codex_message_evidence_keeps_only_native_message_ids() {
    let dir = make_temp_home("codex-message-evidence");
    let path = dir.join("rollout.jsonl");
    write_jsonl(
        &path,
        &[
            json!({"type":"response_item","payload":{"type":"message","id":"input-id","role":"user","content":[{"type":"input_text","text":"Question"}]}}),
            json!({"type":"event_msg","payload":{"type":"user_message","message":"Question"}}),
            json!({"type":"event_msg","payload":{"type":"task_complete","turn_id":"turn-id","last_agent_message":"Reply"}}),
        ],
    );
    let out = run_cli(&[
        "read-history",
        "--runtime",
        "codex",
        "--id",
        "session-id",
        "--path",
        path.to_str().unwrap(),
        "--view",
        "message-evidence",
    ]);
    assert!(out.status.success());
    let body: Value = serde_json::from_slice(&out.stdout).unwrap();
    let messages = body["data"]["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[0]["native_message_id"], "input-id");
    assert_eq!(messages[0]["origin"], "human");
    assert_eq!(messages[1]["text"], "Reply");
    assert!(messages[1]["native_message_id"].is_null());
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn message_evidence_does_not_invent_origin_or_native_ids() {
    let home = make_temp_home("message-provenance");
    let claude = home.join("claude.jsonl");
    write_jsonl(
        &claude,
        &[
            json!({"type":"attachment","attachment":{"type":"queued_command","prompt":"Injected text"}}),
            json!({"type":"attachment","attachment":{"type":"queued_command","humanTurn":true,"prompt":"Steering"}}),
            json!({"type":"user","message":{"id":"user-id","content":"Question"}}),
            json!({"type":"assistant","message":{"id":"msg-native","content":"Reply"}}),
        ],
    );
    let cursor = home.join("cursor");
    fs::create_dir(&cursor).unwrap();
    fs::write(
        cursor.join("prompt_history.json"),
        r#"["Newest", "Oldest"]"#,
    )
    .unwrap();
    let read = |runtime: &str, path: &Path| {
        let output = run_cli(&[
            "read-history",
            "--runtime",
            runtime,
            "--id",
            "id",
            "--path",
            path.to_str().unwrap(),
            "--view",
            "message-evidence",
        ]);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stdout)
        );
        serde_json::from_slice::<Value>(&output.stdout).unwrap()
    };
    let payload = read("claude", &claude);
    let messages = payload["data"]["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 3);
    assert_eq!(messages[0]["text"], "Steering");
    assert_eq!(messages[0]["origin"], "human");
    assert_eq!(messages[1]["native_message_id"], "user-id");
    assert_eq!(messages[2]["native_message_id"], "msg-native");
    let payload = read("cursor", &cursor);
    let messages = payload["data"]["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[0]["source_family"], "cursor_prompt_history");
    assert_eq!(messages[0]["text"], "Oldest");
    assert!(messages[0]["native_message_id"].is_null());
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn read_relations_reports_direction_and_rejects_self_links() {
    let dir = make_temp_home("relations");
    let path = dir.join("history.jsonl");
    write_jsonl(
        &path,
        &[
            json!({"type":"custom","id":"c1","customType":"subagents:record","data":{"id":"child"}}),
            json!({"type":"custom","id":"c2","customType":"subagents:record","data":{"id":"self"}}),
            json!({"type":"custom","id":"c3","customType":"subagents:record","data":{"id":"child"}}),
        ],
    );
    let read = |runtime: &str| {
        let output = run_cli(&[
            "read-history",
            "--runtime",
            runtime,
            "--id",
            "self",
            "--path",
            path.to_str().unwrap(),
            "--view",
            "relations",
        ]);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stdout)
        );
        serde_json::from_slice::<Value>(&output.stdout).unwrap()
    };
    let data = read("pi");
    assert_eq!(data["data"]["schema"], "sesskit.session-relations/v1");
    assert_eq!(data["data"]["count"], 1);
    assert_eq!(data["data"]["relations"][0]["target"], "child");
    assert_eq!(data["data"]["relations"][0]["direction"], "child");
    assert_eq!(
        data["data"]["relations"][0]["evidence"]["record"],
        "entry:c1"
    );

    write_jsonl(
        &path,
        &[
            json!({"type":"assistant","message":{"content":[{"type":"tool_use","name":"Agent","input":{"text":"not a child ID"}}]}}),
            json!({"type":"continued-in","continuedInSessionId":"next"}),
        ],
    );
    let data = read("claude");
    assert_eq!(data["data"]["count"], 2);
    assert_eq!(data["data"]["relations"][0]["target"], "next");
    assert_eq!(data["data"]["relations"][0]["direction"], "successor");
    assert!(data["data"]["relations"][1]["target"].is_null());
    assert_eq!(data["data"]["relations"][1]["direction"], "child");

    write_jsonl(
        &path,
        &[json!({"type":"session_meta","payload":{"id":"self","source":{"subagent":{}}}})],
    );
    let data = read("codex");
    assert_eq!(data["data"]["count"], 1);
    assert_eq!(data["data"]["relations"][0]["direction"], "parent");
    assert!(data["data"]["relations"][0]["target"].is_null());
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn codex_activity_snapshot_keeps_native_terminal_and_turn_ownership() {
    let dir = make_temp_home("codex-activity");
    let path = dir.join("history.jsonl");
    let event = |payload: Value| json!({"type":"event_msg","payload":payload});
    write_jsonl(
        &path,
        &[
            event(json!({"type":"task_started","turn_id":"old"})),
            event(json!({"type":"user_message","message":"Repeated"})),
            event(
                json!({"type":"task_complete","turn_id":"old","last_agent_message":"Earlier answer"}),
            ),
            event(json!({"type":"task_started","turn_id":"new"})),
            event(json!({"type":"user_message","message":"Repeated"})),
            event(
                json!({"type":"task_complete","turn_id":"old","last_agent_message":"Do not attach to the new turn"}),
            ),
            json!({"type":"response_item","payload":{"type":"function_call","call_id":"call-1","name":"read","arguments":{"path":"fixture"}}}),
            json!({"type":"response_item","payload":{"type":"function_call_output","call_id":"call-1","output":"fixture result"}}),
            event(json!({"type":"task_complete","turn_id":"new","error":{"code":"provider"}})),
            event(json!({"type":"task_started","turn_id":"tail"})),
        ],
    );
    let last = event(json!({"type":"turn_aborted","turn_id":"tail","reason":"interrupted"}));
    let mut writer = fs::OpenOptions::new().append(true).open(&path).unwrap();
    write!(writer, "{last}").unwrap();
    let args = [
        "read-history",
        "--runtime",
        "codex",
        "--id",
        "session-id",
        "--path",
        path.to_str().unwrap(),
        "--view",
        "activity",
        "--compact",
    ];
    let read = || {
        let out = run_cli(&args);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stdout)
        );
        let envelope: Value = serde_json::from_slice(&out.stdout).unwrap();
        envelope["data"].clone()
    };
    let initial = read();
    assert_eq!(initial["schema"], "sesskit.activity/v1");
    assert_eq!(initial["turns"][0]["outcome"]["status"], "completed");
    assert_eq!(initial["turns"][1]["outcome"]["status"], "failed");
    assert_eq!(initial["turns"][1]["outcome"]["error"]["code"], "provider");
    assert_eq!(initial["turns"][2]["outcome"]["status"], "in_progress");
    let events = initial["events"].as_array().unwrap();
    let users: Vec<_> = events
        .iter()
        .filter(|e| e["type"] == "user_message")
        .collect();
    assert_eq!(users.len(), 2);
    assert_eq!(users[0]["turn_id"], "old");
    assert_eq!(users[1]["turn_id"], "new");
    assert!(events.iter().any(|e| e["type"] == "turn_end"
        && e["turn_id"] == "old"
        && e["turn_link"] == "unassigned"));
    assert!(!events
        .iter()
        .any(|e| e["text"] == "Do not attach to the new turn"));
    assert!(events
        .iter()
        .any(|e| e["type"] == "tool_result" && e["call_id"] == "call-1" && e["turn_id"] == "new"));
    assert_eq!(read(), initial);
    writeln!(writer).unwrap();
    let finished = read();
    assert_ne!(finished["revision"], initial["revision"]);
    assert_eq!(finished["turns"][2]["outcome"]["status"], "interrupted");
    assert_eq!(
        finished["turns"][2]["outcome"]["stop_reason"],
        "interrupted"
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn activity_snapshots_across_controlled_runtimes() {
    let dir = make_temp_home("multi-activity");
    let read_act = |runtime: &str, id: &str, path: &Path| -> Value {
        let out = run_cli(&[
            "read-history",
            "--runtime",
            runtime,
            "--id",
            id,
            "--path",
            path.to_str().unwrap(),
            "--view",
            "activity",
            "--compact",
        ]);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stdout)
        );
        serde_json::from_slice::<Value>(&out.stdout).unwrap()["data"].clone()
    };

    // Claude: question pending -> answered, usage, end_turn, then interrupted second turn
    let claude_path = dir.join("claude.jsonl");
    write_jsonl(
        &claude_path,
        &[
            json!({"type":"user","message":{"id":"u1","role":"user","content":"Check [session-control run=run_1111 message=initial]"}}),
            json!({"type":"assistant","message":{"id":"a1","model":"claude-sonnet-4-5","stop_reason":"tool_use","usage":{"input_tokens":80,"output_tokens":20,"cache_read_input_tokens":5},"content":[{"type":"tool_use","id":"q_1","name":"AskUserQuestion","input":{"questions":[]}}]}}),
        ],
    );
    let claude_wait = read_act("claude", "sess-claude", &claude_path);
    assert_eq!(
        claude_wait["turns"][0]["outcome"]["status"],
        "awaiting_input"
    );
    assert_eq!(
        claude_wait["events"][1]["interaction"]["resolution"],
        "pending"
    );
    assert_eq!(claude_wait["events"][1]["usage"]["input_tokens"], 80);

    write_jsonl(
        &claude_path,
        &[
            json!({"type":"user","message":{"id":"u1","role":"user","content":"Check [session-control run=run_1111 message=initial]"}}),
            json!({"type":"assistant","message":{"id":"a1","model":"claude-sonnet-4-5","stop_reason":"tool_use","usage":{"input_tokens":80,"output_tokens":20},"content":[{"type":"tool_use","id":"q_1","name":"AskUserQuestion","input":{"questions":[]}}]}}),
            json!({"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"q_1","content":"Option A"}]}}),
            json!({"type":"assistant","message":{"id":"a2","model":"claude-sonnet-4-5","stop_reason":"end_turn","usage":{"input_tokens":90,"output_tokens":15},"content":[{"type":"text","text":"Done A"}]}}),
            json!({"type":"user","message":{"id":"u2","role":"user","content":"Second turn"}}),
            json!({"type":"user","message":{"role":"user","content":"[Request interrupted by user]"}}),
        ],
    );
    let claude_done = read_act("claude", "sess-claude", &claude_path);
    assert_eq!(claude_done["turns"].as_array().unwrap().len(), 2);
    assert_eq!(claude_done["turns"][0]["outcome"]["status"], "completed");
    assert_eq!(
        claude_done["turns"][0]["outcome"]["stop_reason"],
        "end_turn"
    );
    assert_eq!(
        claude_done["turns"][0]["outcome"]["evidence"]["origin"],
        "native"
    );
    assert_eq!(
        claude_done["events"][1]["interaction"]["resolution"],
        "answered"
    );
    assert_eq!(claude_done["turns"][1]["outcome"]["status"], "interrupted");

    // Pi: active branch selection, usage, toolResult, native stopReason
    let pi_path = dir.join("pi.jsonl");
    write_jsonl(
        &pi_path,
        &[
            json!({"type":"session","id":"pi-1","cwd":"/tmp"}),
            json!({"type":"message","id":"m1","parentId":null,"message":{"role":"user","content":"Run pi"}}),
            json!({"type":"message","id":"m_dead","parentId":"m1","message":{"role":"assistant","stopReason":"error","errorMessage":"Dead branch"}}),
            json!({"type":"message","id":"m2","parentId":"m1","message":{"role":"assistant","model":"claude-opus-4-6","stopReason":"stop","usage":{"input":50,"output":12},"content":[{"type":"text","text":"Live branch reply"}]}}),
        ],
    );
    let pi_snap = read_act("pi", "pi-1", &pi_path);
    assert_eq!(pi_snap["turns"][0]["outcome"]["status"], "completed");
    assert_eq!(pi_snap["turns"][0]["outcome"]["stop_reason"], "stop");
    assert_eq!(pi_snap["events"][1]["text"], "Live branch reply");
    assert_eq!(pi_snap["events"][1]["usage"]["model"], "claude-opus-4-6");

    // Antigravity: mid-turn tool step -> final PLANNER_RESPONSE DONE
    let ag_path = dir.join("ag.jsonl");
    write_jsonl(
        &ag_path,
        &[
            json!({"step_index":1,"type":"USER_INPUT","content":"<USER_REQUEST>Build feature</USER_REQUEST>"}),
            json!({"step_index":2,"type":"PLANNER_RESPONSE","status":"DONE","tool_calls":[{"id":"tc1","name":"run_command","args":{"cmd":"echo hi"}}]}),
            json!({"step_index":3,"type":"RUN_COMMAND","status":"DONE","content":"hi"}),
            json!({"step_index":4,"type":"PLANNER_RESPONSE","status":"DONE","response":"Feature built"}),
        ],
    );
    let ag_snap = read_act("antigravity", "ag-1", &ag_path);
    assert_eq!(ag_snap["turns"][0]["outcome"]["status"], "completed");
    assert_eq!(
        ag_snap["turns"][0]["outcome"]["evidence"]["origin"],
        "native"
    );
    assert_eq!(ag_snap["events"][2]["result"]["status"], "ok");

    // Cursor prompt_history fallback: trailing user prompt stays in_progress (inferred)
    let cur_dir = dir.join("cursor_fallback");
    fs::create_dir_all(&cur_dir).unwrap();
    fs::write(
        cur_dir.join("prompt_history.json"),
        r#"["Second prompt", "First prompt"]"#,
    )
    .unwrap();
    let cur_snap = read_act("cursor", "cur-fb", &cur_dir);
    assert_eq!(cur_snap["turns"].as_array().unwrap().len(), 2);
    assert_eq!(cur_snap["turns"][0]["outcome"]["status"], "unknown");
    assert_eq!(cur_snap["turns"][1]["outcome"]["status"], "in_progress");

    // Kimi remains explicitly unsupported
    let kimi_out = run_cli(&[
        "read-history",
        "--runtime",
        "kimi",
        "--id",
        "k1",
        "--path",
        pi_path.to_str().unwrap(),
        "--view",
        "activity",
        "--compact",
    ]);
    assert_eq!(kimi_out.status.code(), Some(1));
    let kimi_err: Value = serde_json::from_slice(&kimi_out.stdout).unwrap();
    assert_eq!(kimi_err["error"]["code"], "unsupported");

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn stats_usage_errors_and_empty_home() {
    for bad in [
        &["stats", "--by", "bogus"][..],
        &["stats", "--detail", "records"][..],
        &["stats", "--limit", "5"][..],
        &["stats", "--cursor", "abc"][..],
        &["stats", "--top", "-1"][..],
        &["stats", "--since", "2026-11-10", "--until", "2026-11-01"][..],
    ] {
        let out = run_cli(bad);
        assert_eq!(out.status.code(), Some(2), "expected exit 2 for {bad:?}");
        let body: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(body["ok"], false);
        assert_eq!(body["error"]["code"], "usage_error");
    }

    let home = make_temp_home("stats-empty");
    let home_s = home.to_string_lossy().to_string();
    let out = run_cli(&["stats", "--since", "7d", "--home", &home_s, "--compact"]);
    assert_eq!(out.status.code(), Some(0));
    let body: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(body["data"]["schema"], "sesskit.stats/v1");
    assert_eq!(body["data"]["totals"]["session_count"], 0);
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn full_14_command_isolated_lifecycle() {
    let home = make_temp_home("full-lifecycle");
    let proj = home.join("proj");
    fs::create_dir_all(&proj).unwrap();
    let missing_proj = home.join("deleted_proj");
    let home_s = home.to_string_lossy().to_string();
    let proj_s = proj.to_string_lossy().to_string();
    let missing_s = missing_proj.to_string_lossy().to_string();

    // Pi rich session (skills, thinking, tool_call, tool_result, usage)
    let pi_file = home.join(".pi/agent/sessions/proj/2026-12-04_pi-rich.jsonl");
    write_jsonl(
        &pi_file,
        &[
            json!({"type":"session","id":"pi-rich-77777777","cwd":proj_s,"timestamp":"2026-12-04T02:00:00Z"}),
            json!({"type":"session_info","name":"Pi Alpha Title"}),
            json!({
                "type":"message","id":"m1","parentId":null,"timestamp":"2026-12-04T02:00:01Z",
                "message":{"role":"user","content":[{"type":"text","text":"<skill name=\"doc-update\" location=\"/skills/doc-update/SKILL.md\">body</skill>\nPlease update docs"}]}
            }),
            json!({
                "type":"message","id":"m2","parentId":"m1","timestamp":"2026-12-04T02:00:02Z",
                "message":{
                    "role":"assistant","stopReason":"toolUse","model":"claude-sonnet-4",
                    "usage":{"input":1000,"output":500,"totalTokens":1500},
                    "content":[
                        {"type":"thinking","thinking":"checking skill docs"},
                        {"type":"text","text":"Before tool"},
                        {"type":"toolCall","id":"call_1","name":"read_file","arguments":{"path":"/skills/auto-helper/SKILL.md"}},
                        {"type":"text","text":"After tool"}
                    ]
                }
            }),
            json!({
                "type":"message","id":"m3","parentId":"m2","timestamp":"2026-12-04T02:00:03Z",
                "message":{"role":"toolResult","toolCallId":"call_1","isError":false,"content":"skill instructions"}
            }),
            json!({
                "type":"message","id":"m4","parentId":"m3","timestamp":"2026-12-04T02:00:04Z",
                "message":{"role":"assistant","stopReason":"stop","content":[{"type":"text","text":"deep-needle-token reply"}]}
            }),
        ],
    );

    // Claude session with missing cwd
    write_jsonl(
        &home.join(".claude/projects/slug/claude-missing-3333.jsonl"),
        &[
            json!({"type":"user","sessionId":"claude-missing-3333","cwd":missing_s,"timestamp":"2026-12-04T01:02:00Z","message":{"role":"user","content":"archived claude"}}),
            json!({"type":"assistant","sessionId":"claude-missing-3333","cwd":missing_s,"timestamp":"2026-12-04T01:02:05Z","message":{"role":"assistant","stop_reason":"end_turn","content":[{"type":"text","text":"archived reply"}]}}),
        ],
    );

    // Codex session with task_complete error
    write_jsonl(
        &home.join(".codex/sessions/2026/12/04/rollout-2026-12-04T01-03-00-codex-err-4444.jsonl"),
        &[
            json!({"type":"session_meta","timestamp":"2026-12-04T01:03:00Z","payload":{"id":"codex-err-4444","cwd":proj_s}}),
            json!({"type":"event_msg","timestamp":"2026-12-04T01:03:01Z","payload":{"type":"user_message","message":"run codex"}}),
            json!({"type":"event_msg","timestamp":"2026-12-04T01:03:02Z","payload":{"type":"task_complete","error":{"message":"rate limit reached"}}}),
        ],
    );

    // Kimi v1.5 session with performance durationMs
    let kimi_dir = home.join(".kimi-code/sessions/wd_proj/session_kimi_perf");
    fs::create_dir_all(&kimi_dir).unwrap();
    fs::write(
        kimi_dir.join("state.json"),
        serde_json::to_string(
            &json!({"id":"session_kimi_perf","cwd":proj_s,"lastTurnReason":"completed"}),
        )
        .unwrap(),
    )
    .unwrap();
    write_jsonl(
        &kimi_dir.join("agents/main/wire.jsonl"),
        &[
            json!({"type":"turn.prompt","input":"measure perf","time":1796360000000i64}),
            json!({"type":"context.append_message","message":{"role":"assistant","content":"measured"},"time":1796360002450i64}),
            json!({"type":"turn.ended","turnId":"t1","reason":"completed","durationMs":2450,"time":1796360002450i64}),
        ],
    );

    // 1. list (default drops missing-cwd Claude, keeps Pi + Codex + Kimi)
    let out = run_cli(&["list", "--home", &home_s, "--compact"]);
    assert_eq!(out.status.code(), Some(0));
    let listed: Value = serde_json::from_slice(&out.stdout).unwrap();
    let ids: BTreeSet<&str> = listed["data"]["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["id"].as_str().unwrap())
        .collect();
    assert_eq!(
        ids,
        BTreeSet::from(["pi-rich-77777777", "codex-err-4444", "session_kimi_perf"])
    );

    // 2. list --include-missing-cwd includes Claude
    let out = run_cli(&[
        "list",
        "--home",
        &home_s,
        "--include-missing-cwd",
        "--compact",
    ]);
    assert_eq!(out.status.code(), Some(0));
    let listed_all: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(listed_all["data"]["count"], 4);

    // 3. search --deep
    let out = run_cli(&[
        "search",
        "deep-needle-token",
        "--deep",
        "--home",
        &home_s,
        "--compact",
    ]);
    assert_eq!(out.status.code(), Some(0));
    let found: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(found["data"]["count"], 1);
    assert_eq!(found["data"]["sessions"][0]["id"], "pi-rich-77777777");
    let raw = run_cli(&[
        "list",
        "--runtime",
        "pi",
        "--fields",
        "id,first_user,history_path",
        "--home",
        &home_s,
        "--compact",
    ]);
    let payload: Value = serde_json::from_slice(&raw.stdout).unwrap();
    assert_eq!(
        payload["data"]["sessions"][0]["first_user"],
        "Please update docs"
    );
    assert_eq!(
        payload["data"]["sessions"][0]["history_path"],
        pi_file.to_str().unwrap()
    );
    assert!(listed["data"]["sessions"][0].get("first_user").is_none());

    // 4. show --include-errors + --out + history overwrite refusal
    let show_no = run_cli(&["show", "codex:codex-err-4444", "--full", "--home", &home_s]);
    let show_err = run_cli(&[
        "show",
        "codex:codex-err-4444",
        "--full",
        "--include-errors",
        "--home",
        &home_s,
    ]);
    assert_eq!(
        serde_json::from_slice::<Value>(&show_no.stdout).unwrap()["data"]["messages"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        serde_json::from_slice::<Value>(&show_err.stdout).unwrap()["data"]["messages"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    let clobber = run_cli(&[
        "show",
        "pi:pi-rich-77777777",
        "--out",
        &pi_file.to_string_lossy(),
        "--home",
        &home_s,
    ]);
    assert_eq!(clobber.status.code(), Some(2));

    // 5. export --out
    let exp_file = home.join("export.json");
    let exp = run_cli(&[
        "export",
        "--runtime",
        "pi",
        "--out",
        &exp_file.to_string_lossy(),
        "--home",
        &home_s,
        "--compact",
    ]);
    assert_eq!(exp.status.code(), Some(0));
    assert!(exp_file.is_file());

    let original = fs::read(&pi_file).unwrap();
    let encoded_history = pi_file.to_str().unwrap();
    let filtered = run_cli(&[
        "export",
        "--runtime",
        "pi",
        "--since",
        "2099-01-01",
        "--out",
        encoded_history,
        "--home",
        &home_s,
    ]);
    assert_eq!(filtered.status.code(), Some(2));
    let other_runtime = run_cli(&[
        "show",
        "codex:codex-err-4444",
        "--out",
        encoded_history,
        "--home",
        &home_s,
    ]);
    assert_eq!(other_runtime.status.code(), Some(2));
    #[cfg(unix)]
    {
        let alias = home.join("history-alias");
        std::os::unix::fs::symlink(pi_file.parent().unwrap(), &alias).unwrap();
        let output = alias.join(pi_file.file_name().unwrap());
        let r = run_cli(&[
            "export",
            "--runtime",
            "codex",
            "--out",
            output.to_str().unwrap(),
            "--home",
            &home_s,
        ]);
        assert_eq!(r.status.code(), Some(2));
    }
    assert_eq!(fs::read(&pi_file).unwrap(), original);

    // 6. share
    let codex_share = run_cli(&[
        "share",
        "codex:codex-err-4444",
        "--home",
        &home_s,
        "--compact",
    ]);
    let codex_share: Value = serde_json::from_slice(&codex_share.stdout).unwrap();
    assert_eq!(
        codex_share["data"]["events"][1]["text"],
        "rate limit reached"
    );
    let sh = run_cli(&[
        "share",
        "pi:pi-rich-77777777",
        "--home",
        &home_s,
        "--compact",
    ]);
    assert_eq!(sh.status.code(), Some(0));
    let sh_json: Value = serde_json::from_slice(&sh.stdout).unwrap();
    assert_eq!(sh_json["data"]["schema"], "sesskit.transcript/v1");
    assert_eq!(sh_json["data"]["event_count"], 7);
    let events = sh_json["data"]["events"].as_array().unwrap();
    assert_eq!(events[2]["text"], "Before tool");
    assert_eq!(events[3]["type"], "tool_call");
    assert_eq!(events[3]["id"], "call_1");
    assert_eq!(events[4]["text"], "After tool");
    assert_eq!(events[5]["call_id"], "call_1");
    let direct = run_cli(&[
        "read-history",
        "--runtime",
        "pi",
        "--id",
        "pi-rich-77777777",
        "--path",
        pi_file.to_str().unwrap(),
        "--view",
        "transcript",
        "--limit-events",
        "4",
    ]);
    assert!(direct.status.success());
    let direct: Value = serde_json::from_slice(&direct.stdout).unwrap();
    assert_eq!(direct["data"]["schema"], "sesskit.transcript/v1");
    assert_eq!(direct["data"]["events"].as_array().unwrap(), &events[..4]);
    assert_eq!(direct["data"]["total"], 7);
    assert_eq!(direct["data"]["count"], 4);
    assert_eq!(direct["data"]["truncated"], true);
    let plain = run_cli(&[
        "read-history",
        "--runtime",
        "pi",
        "--id",
        "pi-rich-77777777",
        "--path",
        pi_file.to_str().unwrap(),
    ]);
    assert_eq!(plain.status.code(), Some(0));
    let plain_json: Value = serde_json::from_slice(&plain.stdout).unwrap();
    let texts: Vec<_> = plain_json["data"]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["text"].as_str().unwrap())
        .collect();
    assert_eq!(
        texts,
        [
            "Please update docs",
            "Before tool",
            "After tool",
            "deep-needle-token reply"
        ]
    );

    let evidence = run_cli(&[
        "read-history",
        "--runtime",
        "pi",
        "--id",
        "pi-rich-77777777",
        "--path",
        pi_file.to_str().unwrap(),
        "--view",
        "message-evidence",
        "--compact",
    ]);
    assert!(evidence.status.success());
    let evidence: Value = serde_json::from_slice(&evidence.stdout).unwrap();
    assert_eq!(evidence["data"]["schema"], "sesskit.message-evidence/v1");
    let messages = evidence["data"]["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 4);
    assert_eq!(messages[0]["origin"], "human");
    assert_eq!(messages[0]["native_message_id"], "m1");
    assert_eq!(messages[1]["native_message_id"], "m2");
    assert_eq!(messages[2]["native_message_id"], "m2");
    assert_eq!(messages[2]["seq"], 3);
    assert!(messages[2]["native_part_id"].is_null());
    let unsupported = run_cli(&[
        "read-history",
        "--runtime",
        "kimi",
        "--id",
        "any",
        "--path",
        pi_file.to_str().unwrap(),
        "--view",
        "message-evidence",
        "--compact",
    ]);
    assert_eq!(unsupported.status.code(), Some(1));
    let unsupported: Value = serde_json::from_slice(&unsupported.stdout).unwrap();
    assert_eq!(unsupported["error"]["code"], "unsupported");

    // 7. skills
    let sk = run_cli(&[
        "skills",
        "pi:pi-rich-77777777",
        "--home",
        &home_s,
        "--compact",
    ]);
    assert_eq!(sk.status.code(), Some(0));
    let sk_json: Value = serde_json::from_slice(&sk.stdout).unwrap();
    assert_eq!(sk_json["data"]["schema"], "sesskit.skills/v1");
    assert_eq!(sk_json["data"]["invocations"].as_array().unwrap().len(), 2);

    // 8. verify
    let vf = run_cli(&[
        "verify",
        "--runtime",
        "pi",
        "--runtime",
        "codex",
        "--runtime",
        "kimi",
        "--sample",
        "10",
        "--home",
        &home_s,
        "--compact",
    ]);
    assert_eq!(vf.status.code(), Some(0));
    let vf_json: Value = serde_json::from_slice(&vf.stdout).unwrap();
    assert_eq!(vf_json["data"]["passed"], true);
    assert_eq!(vf_json["data"]["totals"]["loaded"], 3);
    let empty = run_cli(&[
        "verify",
        "--sample",
        "0",
        "--runtime",
        "pi",
        "--home",
        &home_s,
    ]);
    assert_eq!(empty.status.code(), Some(1));
    let empty: Value = serde_json::from_slice(&empty.stdout).unwrap();
    assert_eq!(empty["data"]["verification_state"], "unverified");

    // 9. usage
    let us = run_cli(&[
        "usage",
        "pi:pi-rich-77777777",
        "--detail",
        "records",
        "--limit",
        "1",
        "--home",
        &home_s,
        "--compact",
    ]);
    assert_eq!(us.status.code(), Some(0));
    let us_json: Value = serde_json::from_slice(&us.stdout).unwrap();
    assert_eq!(us_json["data"]["schema"], "sesskit.usage/v1");
    assert_eq!(
        us_json["data"]["summary"]["metrics"]["total_tokens"]["known_total"],
        1500
    );
    assert_eq!(
        us_json["data"]["summary"]["metrics"]["input_total"]["known_total"],
        1000
    );
    assert_eq!(
        us_json["data"]["detail"]["items"][0]["correlation"]["message_id"],
        "m2"
    );
    let missing = run_cli(&[
        "usage",
        "pi:pi-rich-77777777",
        "--detail",
        "records",
        "--message-id",
        "missing",
        "--home",
        &home_s,
    ]);
    assert_eq!(missing.status.code(), Some(0));
    let missing: Value = serde_json::from_slice(&missing.stdout).unwrap();
    assert!(missing["data"]["summary"]["metrics"]["total_tokens"]["known_total"].is_null());
    assert_eq!(missing["data"]["detail"]["returned"], 0);

    // 10. performance
    let pf = run_cli(&[
        "performance",
        "kimi:session_kimi_perf",
        "--detail",
        "records",
        "--home",
        &home_s,
        "--compact",
    ]);
    assert_eq!(pf.status.code(), Some(0));
    let pf_json: Value = serde_json::from_slice(&pf.stdout).unwrap();
    assert_eq!(pf_json["data"]["schema"], "sesskit.performance/v1");
    assert_eq!(pf_json["data"]["detail"]["items"][0]["duration_ms"], 2450.0);

    // 11. stream --once & --cursor resume
    let st = run_cli(&["stream", "pi:pi-rich-77777777", "--once", "--home", &home_s]);
    assert_eq!(st.status.code(), Some(0));
    let st_lines: Vec<Value> = String::from_utf8_lossy(&st.stdout)
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(st_lines.len(), 10); // state + 7 upserts + checkpoint + end
    let cursor = st_lines[8]["cursor"].as_str().unwrap().to_string();
    let st2 = run_cli(&[
        "stream",
        "pi:pi-rich-77777777",
        "--once",
        "--cursor",
        &cursor,
        "--home",
        &home_s,
    ]);
    assert_eq!(st2.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&st2.stdout).lines().count(), 3); // state + checkpoint + end

    let mut replacement: Vec<Value> = fs::read_to_string(&pi_file)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    replacement.last_mut().unwrap()["message"]["content"][0]["text"] = json!("r".repeat(32_000));
    write_jsonl(&pi_file, &replacement);
    let changed = run_cli(&[
        "stream",
        "pi:pi-rich-77777777",
        "--once",
        "--cursor",
        &cursor,
        "--max-bytes",
        "16384",
        "--home",
        &home_s,
    ]);
    assert_eq!(changed.status.code(), Some(0));
    assert!(changed.stdout.len() <= 16384);
    let changed: Vec<Value> = String::from_utf8_lossy(&changed.stdout)
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert!(changed.iter().any(|record| record["type"] == "reset"));
    assert_ne!(
        changed.last().unwrap()["generation"],
        st_lines.last().unwrap()["generation"]
    );
    assert_eq!(changed.last().unwrap()["reason"], "budget_reached");

    // 12. upgrade --dry-run --offline
    let up = run_cli(&["upgrade", "--dry-run", "--offline", "--compact"]);
    assert_eq!(up.status.code(), Some(0));
    let up_json: Value = serde_json::from_slice(&up.stdout).unwrap();
    assert_eq!(up_json["data"]["install_kind"], "native_binary");
    assert_eq!(up_json["data"]["dry_run"], true);

    let _ = fs::remove_dir_all(&home);
}
