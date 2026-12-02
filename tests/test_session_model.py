"""Tests for sesskit.load_session_model across runtimes."""

from __future__ import annotations

import json
import sqlite3
import tempfile
import unittest
from pathlib import Path

from sesskit import SessionModelInfo, load_session_model


class SessionModelTests(unittest.TestCase):
    def test_codex_reads_latest_turn_context(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            path = Path(td) / "codex.jsonl"
            rows = [
                {"type": "turn_context", "payload": {"model": "gpt-6.1-terra", "effort": "medium"}},
                {"type": "turn_context", "payload": {"model": "gpt-6.2-sol", "effort": "xhigh"}},
            ]
            path.write_text("\n".join(json.dumps(r) for r in rows), encoding="utf-8")
            info = load_session_model({"source": "codex", "path": str(path)})
            self.assertEqual(info, SessionModelInfo(model="gpt-6.2-sol", reasoning_level="xhigh"))

    def test_claude_ignores_synthetic_api_error_model(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            path = Path(td) / "claude.jsonl"
            rows = [
                {"type": "assistant", "message": {"model": "claude-opus-4-6"}, "effort": "high"},
                {"type": "assistant", "isApiErrorMessage": True, "message": {"model": "<synthetic>"}},
            ]
            path.write_text("\n".join(json.dumps(r) for r in rows), encoding="utf-8")
            info = load_session_model({"source": "claude", "path": str(path)})
            self.assertEqual(info, SessionModelInfo(model="claude-opus-4-6", reasoning_level="high"))

    def test_pi_reads_model_and_thinking_level_changes(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            path = Path(td) / "pi.jsonl"
            rows = [
                {"type": "model_change", "modelId": "gpt-6.1-terra"},
                {"type": "thinking_level_change", "thinkingLevel": "max"},
                {"type": "message", "message": {"role": "assistant", "model": "gpt-6.2-sol"}},
            ]
            path.write_text("\n".join(json.dumps(r) for r in rows), encoding="utf-8")
            info = load_session_model({"source": "pi", "path": str(path)})
            self.assertEqual(info, SessionModelInfo(model="gpt-6.2-sol", reasoning_level="max"))

    def test_opencode_reads_model_id_and_variant(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            db = Path(td) / "opencode.db"
            con = sqlite3.connect(db)
            con.execute("CREATE TABLE message (id TEXT, session_id TEXT, time_created REAL, data TEXT)")
            con.execute(
                "INSERT INTO message VALUES (?, ?, ?, ?)",
                ("m1", "ses_1", 100.0, json.dumps({"role": "assistant", "modelID": "claude-opus-4-6", "variant": "high"})),
            )
            con.commit()
            con.close()
            info = load_session_model({"source": "opencode", "id": "ses_1", "path": str(db)})
            self.assertEqual(info, SessionModelInfo(model="claude-opus-4-6", reasoning_level="high"))

    def test_missing_file_returns_empty(self) -> None:
        info = load_session_model({"source": "codex", "path": "/nonexistent/file.jsonl"})
        self.assertEqual(info, SessionModelInfo(model=None, reasoning_level=None))


if __name__ == "__main__":
    unittest.main()
