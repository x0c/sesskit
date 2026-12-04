"""Black-box parity tests comparing the standalone Rust `sesskit` CLI against Python."""

from __future__ import annotations

import json
import subprocess
import sys
from pathlib import Path

import pytest

ROOT = Path(__file__).resolve().parents[1]
RUST_BIN = ROOT / "target" / "debug" / "sesskit"


def _ensure_rust_cli() -> Path:
    if not RUST_BIN.exists():
        pytest.skip(f"Rust CLI binary not built at {RUST_BIN}; run `cargo build -p sesskit-cli`")
    return RUST_BIN


def _run_py(*args: str) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        [sys.executable, "-m", "sesskit", *args],
        cwd=ROOT,
        capture_output=True,
        text=True,
        check=False,
    )


def _run_rs(*args: str) -> subprocess.CompletedProcess[str]:
    binary = _ensure_rust_cli()
    return subprocess.run(
        [str(binary), *args],
        cwd=ROOT,
        capture_output=True,
        text=True,
        check=False,
    )


def test_version_flag_parity() -> None:
    py = _run_py("--version")
    rs = _run_rs("--version")
    assert py.returncode == 0
    assert rs.returncode == 0
    assert rs.stdout.strip() == py.stdout.strip()


def test_version_subcommand_parity() -> None:
    for flags in ((), ("--compact",), ("--json",)):
        py = _run_py("version", *flags)
        rs = _run_rs("version", *flags)
        assert rs.returncode == py.returncode == 0
        assert json.loads(rs.stdout) == json.loads(py.stdout)
        if flags:
            assert len(rs.stdout.strip().splitlines()) == 1


def test_describe_catalog_exact_parity() -> None:
    py = _run_py("describe")
    rs = _run_rs("describe")
    assert rs.returncode == py.returncode == 0
    assert json.loads(rs.stdout) == json.loads(py.stdout)


def test_describe_unknown_command_parity() -> None:
    py = _run_py("describe", "definitely_not_a_command")
    rs = _run_rs("describe", "definitely_not_a_command")
    assert rs.returncode == py.returncode == 3
    assert json.loads(rs.stdout) == json.loads(py.stdout)


@pytest.mark.parametrize(
    "args",
    [
        ("stats", "--by", "bogus"),
        ("stats", "--detail", "records"),
        ("stats", "--limit", "5"),
        ("stats", "--cursor", "abc"),
        ("stats", "--top", "-1"),
        ("stats", "--since", "2026-11-10", "--until", "2026-11-01"),
    ],
)
def test_stats_usage_errors_parity(args: tuple[str, ...]) -> None:
    py = _run_py(*args)
    rs = _run_rs(*args)
    assert py.returncode == 2
    assert rs.returncode == 2
    py_body = json.loads(py.stdout)
    rs_body = json.loads(rs.stdout)
    assert rs_body["ok"] is False
    assert py_body["ok"] is False
    assert rs_body["error"]["code"] == py_body["error"]["code"] == "usage_error"
    assert rs_body["meta"] == py_body["meta"]


def test_stats_empty_home_contract(tmp_path: Path) -> None:
    rs = _run_rs("stats", "--since", "7d", "--home", str(tmp_path), "--compact")
    assert rs.returncode == 0
    payload = json.loads(rs.stdout)
    assert payload["ok"] is True
    data = payload["data"]
    assert data["schema"] == "sesskit.stats/v1"
    assert data["by"] == "session"
    assert data["sessions"] == []
    assert data["totals"] == {
        "session_count": 0,
        "active_seconds_sum": 0.0,
        "active_seconds_union": 0.0,
    }


def test_stats_project_mode_live_smoke() -> None:
    rs = _run_rs("stats", "--since", "7d", "--by", "project", "--top", "5", "--compact")
    assert rs.returncode == 0
    payload = json.loads(rs.stdout)
    assert payload["ok"] is True
    data = payload["data"]
    assert data["schema"] == "sesskit.stats/v1"
    assert data["by"] == "project"
    assert len(data["projects"]) <= 5
    assert data["params"] == {"active_gap": 300.0, "event_tail": 60.0}


def _write_jsonl(path: Path, rows: list[dict]) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text("".join(json.dumps(r) + "\n" for r in rows), encoding="utf-8")


def test_list_search_show_isolated_fixtures(tmp_path: Path) -> None:
    proj = tmp_path / "proj"
    proj.mkdir()
    missing_proj = tmp_path / "deleted_proj"

    # Pi success + abnormal sessions
    _write_jsonl(
        tmp_path / ".pi" / "agent" / "sessions" / "proj" / "2026-12-04_pi-ok.jsonl",
        [
            {"type": "session", "id": "pi-ok-11111111", "cwd": str(proj), "timestamp": "2026-12-04T01:00:00Z"},
            {"type": "session_info", "name": "Pi Alpha Title"},
            {
                "type": "message",
                "id": "m1",
                "parentId": None,
                "timestamp": "2026-12-04T01:00:01Z",
                "message": {"role": "user", "content": [{"type": "text", "text": "hello pi alpha"}]},
            },
            {
                "type": "message",
                "id": "m2",
                "parentId": "m1",
                "timestamp": "2026-12-04T01:00:02Z",
                "message": {
                    "role": "assistant",
                    "stopReason": "stop",
                    "content": [{"type": "text", "text": "deep-needle-token reply"}],
                },
            },
        ],
    )
    _write_jsonl(
        tmp_path / ".pi" / "agent" / "sessions" / "proj" / "2026-12-04_pi-err.jsonl",
        [
            {"type": "session", "id": "pi-err-22222222", "cwd": str(proj), "timestamp": "2026-12-04T01:01:00Z"},
            {
                "type": "message",
                "id": "e1",
                "parentId": None,
                "timestamp": "2026-12-04T01:01:01Z",
                "message": {"role": "user", "content": "trigger quota"},
            },
            {
                "type": "message",
                "id": "e2",
                "parentId": "e1",
                "timestamp": "2026-12-04T01:01:02Z",
                "message": {"role": "assistant", "stopReason": "error", "errorMessage": "429 quota exceeded", "content": []},
            },
        ],
    )

    # Claude session with missing cwd (dropped by default, kept with --include-missing-cwd)
    _write_jsonl(
        tmp_path / ".claude" / "projects" / "slug" / "claude-missing-3333.jsonl",
        [
            {
                "type": "user",
                "sessionId": "claude-missing-3333",
                "cwd": str(missing_proj),
                "timestamp": "2026-12-04T01:02:00Z",
                "message": {"role": "user", "content": "archived claude prompt"},
            },
            {
                "type": "assistant",
                "sessionId": "claude-missing-3333",
                "cwd": str(missing_proj),
                "timestamp": "2026-12-04T01:02:05Z",
                "message": {
                    "role": "assistant",
                    "stop_reason": "end_turn",
                    "content": [{"type": "text", "text": "archived claude answer"}],
                },
            },
        ],
    )

    # Codex session with task_complete error
    _write_jsonl(
        tmp_path / ".codex" / "sessions" / "2026" / "12" / "04" / "rollout-2026-12-04T01-03-00-codex-err-4444.jsonl",
        [
            {"type": "session_meta", "timestamp": "2026-12-04T01:03:00Z", "payload": {"id": "codex-err-4444", "cwd": str(proj)}},
            {"type": "event_msg", "timestamp": "2026-12-04T01:03:01Z", "payload": {"type": "user_message", "message": "run codex"}},
            {"type": "event_msg", "timestamp": "2026-12-04T01:03:02Z", "payload": {"type": "task_complete", "error": {"message": "rate limit reached"}}},
        ],
    )

    # Default list drops missing-cwd Claude session, keeps 2 Pi + 1 Codex
    rs_list = _run_rs("list", "--home", str(tmp_path), "--compact")
    assert rs_list.returncode == 0
    sessions = json.loads(rs_list.stdout)["data"]["sessions"]
    by_id = {s["id"]: s for s in sessions}
    assert set(by_id) == {"pi-ok-11111111", "pi-err-22222222", "codex-err-4444"}
    assert by_id["pi-ok-11111111"]["status"] == "done"
    assert by_id["pi-err-22222222"]["status"] == "aborted"
    assert by_id["codex-err-4444"]["status"] == "aborted"

    # --include-missing-cwd restores the archived Claude session
    rs_all = _run_rs("list", "--home", str(tmp_path), "--include-missing-cwd", "--compact")
    assert rs_all.returncode == 0
    all_ids = {s["id"] for s in json.loads(rs_all.stdout)["data"]["sessions"]}
    assert "claude-missing-3333" in all_ids

    # Deep search finds token in assistant reply
    rs_search = _run_rs("search", "deep-needle-token", "--deep", "--home", str(tmp_path), "--compact")
    assert rs_search.returncode == 0
    hits = json.loads(rs_search.stdout)["data"]["sessions"]
    assert len(hits) == 1
    assert hits[0]["id"] == "pi-ok-11111111"

    # Show --include-errors surfaces error-only turns; default hides them
    rs_show_no = _run_rs("show", "codex:codex-err-4444", "--full", "--home", str(tmp_path))
    rs_show_err = _run_rs("show", "codex:codex-err-4444", "--full", "--include-errors", "--home", str(tmp_path))
    assert len(json.loads(rs_show_no.stdout)["data"]["messages"]) == 1
    assert len(json.loads(rs_show_err.stdout)["data"]["messages"]) == 2

    # Show --out writes atomically and refuses overwriting live history
    out_file = tmp_path / "exported.json"
    rs_out = _run_rs("show", "pi:pi-ok-11111111", "--full", "--out", str(out_file), "--home", str(tmp_path))
    assert rs_out.returncode == 0
    assert out_file.is_file()
    hist_path = tmp_path / ".pi" / "agent" / "sessions" / "proj" / "2026-12-04_pi-ok.jsonl"
    rs_clobber = _run_rs("show", "pi:pi-ok-11111111", "--out", str(hist_path), "--home", str(tmp_path))
    assert rs_clobber.returncode == 2
    assert json.loads(rs_clobber.stdout)["error"]["code"] == "usage_error"

    # Export command: chronological order, --out atomic write, inverted range usage_error
    exp_bad = _run_rs("export", "--since", "2026-12-10", "--until", "2026-12-01", "--home", str(tmp_path))
    assert exp_bad.returncode == 2
    assert json.loads(exp_bad.stdout)["error"]["code"] == "usage_error"

    exp_file = tmp_path / "batch_export.json"
    exp_ok = _run_rs("export", "--runtime", "pi", "--out", str(exp_file), "--home", str(tmp_path), "--compact")
    assert exp_ok.returncode == 0
    exp_summary = json.loads(exp_ok.stdout)["data"]
    assert exp_summary["session_count"] == 2
    assert exp_summary["sessions_omitted"] is True
    written = json.loads(exp_file.read_text(encoding="utf-8"))
    assert written["ok"] is True
    assert written["data"]["count"] == 2

    # Kimi v1.5 isolated fixture
    kimi_sdir = tmp_path / ".kimi-code" / "sessions" / "wd_proj" / "session_kimi_5555"
    kimi_sdir.mkdir(parents=True)
    (kimi_sdir / "state.json").write_text(
        json.dumps({"id": "session_kimi_5555", "cwd": str(proj), "lastTurnReason": "completed"}),
        encoding="utf-8",
    )
    _write_jsonl(
        kimi_sdir / "agents" / "main" / "wire.jsonl",
        [
            {"type": "turn.prompt", "input": "hello kimi v1.5", "time": 1796360000000},
            {"type": "context.append_message", "message": {"role": "assistant", "content": "kimi reply ok"}, "time": 1796360005000},
            {"type": "turn.ended", "reason": "completed", "time": 1796360006000},
        ],
    )
    rs_kimi = _run_rs("list", "--runtime", "kimi", "--home", str(tmp_path), "--compact")
    assert rs_kimi.returncode == 0
    kimi_rows = json.loads(rs_kimi.stdout)["data"]["sessions"]
    assert len(kimi_rows) == 1
    assert kimi_rows[0]["id"] == "session_kimi_5555"
    assert kimi_rows[0]["status"] == "done"


@pytest.mark.parametrize("runtime", ["pi", "codex"])
def test_live_list_and_show_parity(runtime: str) -> None:
    py_list = json.loads(_run_py("list", "--runtime", runtime, "--limit", "5").stdout)["data"]["sessions"]
    rs_list = json.loads(_run_rs("list", "--runtime", runtime, "--limit", "5").stdout)["data"]["sessions"]
    py_by_id = {s["id"]: s for s in py_list}
    rs_by_id = {s["id"]: s for s in rs_list}
    common = sorted(set(py_by_id) & set(rs_by_id))
    if not common:
        pytest.skip(f"no local {runtime} sessions available")
    for sid in common[:3]:
        for field in ("short_id", "cwd", "status", "status_tag", "loop_count", "last_msg_role"):
            assert rs_by_id[sid][field] == py_by_id[sid][field], f"{runtime}:{sid} {field}"
    target = f"{runtime}:{common[0]}"
    for extra in ((), ("--include-errors",)):
        py_msgs = json.loads(_run_py("show", target, "--full", *extra).stdout)["data"]["messages"]
        rs_msgs = json.loads(_run_rs("show", target, "--full", *extra).stdout)["data"]["messages"]
        assert [(m["role"], m["text"]) for m in rs_msgs] == [(m["role"], m["text"]) for m in py_msgs]


def test_share_skills_verify_isolated_fixtures(tmp_path: Path) -> None:
    proj = tmp_path / "proj"
    proj.mkdir()
    pi_file = tmp_path / ".pi" / "agent" / "sessions" / "proj" / "2026-12-04_pi-rich.jsonl"
    _write_jsonl(
        pi_file,
        [
            {"type": "session", "id": "pi-rich-77777777", "cwd": str(proj), "timestamp": "2026-12-04T02:00:00Z"},
            {
                "type": "message",
                "id": "m1",
                "parentId": None,
                "timestamp": "2026-12-04T02:00:01Z",
                "message": {
                    "role": "user",
                    "content": [
                        {
                            "type": "text",
                            "text": '<skill name="doc-update" location="/skills/doc-update/SKILL.md">body</skill>\nPlease update docs',
                        }
                    ],
                },
            },
            {
                "type": "message",
                "id": "m2",
                "parentId": "m1",
                "timestamp": "2026-12-04T02:00:02Z",
                "message": {
                    "role": "assistant",
                    "stopReason": "toolUse",
                    "content": [
                        {"type": "thinking", "thinking": "checking skill docs"},
                        {
                            "type": "toolCall",
                            "id": "call_1",
                            "name": "read_file",
                            "arguments": {"path": "/skills/auto-helper/SKILL.md"},
                        },
                    ],
                },
            },
            {
                "type": "message",
                "id": "m3",
                "parentId": "m2",
                "timestamp": "2026-12-04T02:00:03Z",
                "message": {
                    "role": "toolResult",
                    "toolCallId": "call_1",
                    "isError": False,
                    "content": "skill instructions",
                },
            },
            {
                "type": "message",
                "id": "m4",
                "parentId": "m3",
                "timestamp": "2026-12-04T02:00:04Z",
                "message": {
                    "role": "assistant",
                    "stopReason": "stop",
                    "content": [{"type": "text", "text": "Docs updated."}],
                },
            },
        ],
    )

    # share inline + --out + clobber refusal
    rs_share = _run_rs("share", "pi:pi-rich-77777777", "--home", str(tmp_path), "--compact")
    assert rs_share.returncode == 0
    sdata = json.loads(rs_share.stdout)["data"]
    assert sdata["schema"] == "sesskit.transcript/v1"
    assert sdata["counts"] == {
        "assistant_message": 1,
        "thinking": 1,
        "tool_call": 1,
        "tool_result": 1,
        "user_message": 1,
    }
    assert [e["seq"] for e in sdata["events"]] == [1, 2, 3, 4, 5]

    share_out = tmp_path / "share.json"
    rs_share_out = _run_rs("share", "pi:pi-rich-77777777", "--out", str(share_out), "--home", str(tmp_path))
    assert rs_share_out.returncode == 0
    assert json.loads(rs_share_out.stdout)["data"]["events_omitted"] is True
    assert share_out.is_file()
    rs_share_clobber = _run_rs("share", "pi:pi-rich-77777777", "--out", str(pi_file), "--home", str(tmp_path))
    assert rs_share_clobber.returncode == 2

    # skills single-session + scan summary + trigger filter
    rs_sk = _run_rs("skills", "pi:pi-rich-77777777", "--home", str(tmp_path), "--compact")
    assert rs_sk.returncode == 0
    sk_data = json.loads(rs_sk.stdout)["data"]
    assert sk_data["schema"] == "sesskit.skills/v1"
    assert sk_data["state"] == "available"
    by_name = {i["name"]: i for i in sk_data["invocations"]}
    assert by_name["doc-update"]["trigger"] == "explicit"
    assert by_name["doc-update"]["detection"] == "attached"
    assert by_name["auto-helper"]["trigger"] == "auto"
    assert by_name["auto-helper"]["detection"] == "file_read"

    rs_sk_auto = _run_rs("skills", "--trigger", "auto", "--detail", "invocations", "--home", str(tmp_path), "--compact")
    assert rs_sk_auto.returncode == 0
    auto_data = json.loads(rs_sk_auto.stdout)["data"]
    assert auto_data["total_invocations"] == 1
    assert auto_data["invocations"][0]["name"] == "auto-helper"

    # verify isolated + invalid sample usage error
    rs_v_bad = _run_rs("verify", "--sample", "-1", "--home", str(tmp_path))
    assert rs_v_bad.returncode == 2
    assert json.loads(rs_v_bad.stdout)["error"]["code"] == "usage_error"

    rs_v = _run_rs("verify", "--sample", "10", "--home", str(tmp_path), "--compact")
    assert rs_v.returncode == 0
    v_data = json.loads(rs_v.stdout)["data"]
    assert v_data["passed"] is True
    assert v_data["totals"]["loaded"] == 1
    assert v_data["totals"]["events"] == 5
    assert v_data["totals"]["skills"] == 2


def test_verify_live_all_runtimes_smoke() -> None:
    rs = _run_rs("verify", "--sample", "5", "--compact")
    assert rs.returncode == 0
    payload = json.loads(rs.stdout)
    assert payload["ok"] is True
    assert payload["data"]["passed"] is True
    assert payload["data"]["totals"]["failures"] == 0


