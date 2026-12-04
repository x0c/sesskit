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
