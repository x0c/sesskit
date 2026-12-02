"""Lightweight extraction of latest native model and reasoning effort per session."""

from __future__ import annotations

import json
import os
import sqlite3
from typing import Any

from sesskit.activity import load_activity
from sesskit.models import SessionModelInfo

_SYNTHETIC_MODELS = frozenset({"<synthetic>", "synthetic"})


def _clean_str(value: Any) -> str | None:
    if not isinstance(value, str):
        return None
    text = value.strip()
    if not text or text.lower() in _SYNTHETIC_MODELS:
        return None
    return text


def _load_claude(path: str) -> SessionModelInfo:
    model: str | None = None
    effort: str | None = None
    try:
        with open(path, encoding="utf-8", errors="replace") as fh:
            for line in fh:
                if '"model"' not in line and '"effort"' not in line and '"thinking' not in line:
                    continue
                try:
                    entry = json.loads(line)
                except ValueError:
                    continue
                if not isinstance(entry, dict):
                    continue
                if entry.get("isApiErrorMessage"):
                    continue
                msg = entry.get("message")
                if isinstance(msg, dict):
                    m = _clean_str(msg.get("model"))
                    if m is not None:
                        model = m
                m_top = _clean_str(entry.get("model"))
                if m_top is not None:
                    model = m_top
                for key in ("effort", "reasoning_effort", "thinkingLevel", "thinking_level"):
                    ev = _clean_str(entry.get(key))
                    if ev is not None:
                        effort = ev
    except OSError:
        return SessionModelInfo()
    return SessionModelInfo(model=model, reasoning_level=effort)


def _load_codex(path: str) -> SessionModelInfo:
    model: str | None = None
    effort: str | None = None
    try:
        with open(path, encoding="utf-8", errors="replace") as fh:
            for line in fh:
                if '"turn_context"' not in line:
                    continue
                try:
                    entry = json.loads(line)
                except ValueError:
                    continue
                if not isinstance(entry, dict) or entry.get("type") != "turn_context":
                    continue
                payload = entry.get("payload")
                if not isinstance(payload, dict):
                    continue
                m = _clean_str(payload.get("model"))
                if m is not None:
                    model = m
                ev = _clean_str(payload.get("effort")) or _clean_str(payload.get("reasoning_effort"))
                if ev is not None:
                    effort = ev
    except OSError:
        return SessionModelInfo()
    return SessionModelInfo(model=model, reasoning_level=effort)


def _load_pi(path: str) -> SessionModelInfo:
    model: str | None = None
    effort: str | None = None
    try:
        with open(path, encoding="utf-8", errors="replace") as fh:
            for line in fh:
                if (
                    '"model_change"' not in line
                    and '"thinking_level_change"' not in line
                    and '"model"' not in line
                ):
                    continue
                try:
                    entry = json.loads(line)
                except ValueError:
                    continue
                if not isinstance(entry, dict):
                    continue
                etype = entry.get("type")
                if etype == "model_change":
                    m = _clean_str(entry.get("modelId")) or _clean_str(entry.get("model"))
                    if m is not None:
                        model = m
                elif etype == "thinking_level_change":
                    ev = _clean_str(entry.get("thinkingLevel")) or _clean_str(entry.get("level"))
                    if ev is not None:
                        effort = ev
                elif etype == "message":
                    msg = entry.get("message")
                    if isinstance(msg, dict) and msg.get("role") == "assistant":
                        m = _clean_str(msg.get("model"))
                        if m is not None:
                            model = m
    except OSError:
        return SessionModelInfo()
    return SessionModelInfo(model=model, reasoning_level=effort)


def _extract_opencode_msg_model(data: dict[str, Any]) -> tuple[str | None, str | None]:
    model = _clean_str(data.get("modelID")) or _clean_str(data.get("model_id"))
    if model is None and isinstance(data.get("model"), dict):
        model = _clean_str(data["model"].get("modelID")) or _clean_str(data["model"].get("id"))
    elif model is None:
        model = _clean_str(data.get("model"))
    effort = (
        _clean_str(data.get("variant"))
        or _clean_str(data.get("reasoning_level"))
        or _clean_str(data.get("reasoningEffort"))
        or _clean_str(data.get("thinkingLevel"))
    )
    if effort is None and isinstance(data.get("model"), dict):
        effort = _clean_str(data["model"].get("variant"))
    return model, effort


def _load_opencode(path: str, session_id: str) -> SessionModelInfo:
    if not path or not session_id or not os.path.isfile(path):
        return SessionModelInfo()
    model: str | None = None
    effort: str | None = None
    try:
        con = sqlite3.connect(f"file:{path}?mode=ro", uri=True, timeout=1.0)
    except sqlite3.Error:
        try:
            con = sqlite3.connect(path, timeout=1.0)
        except sqlite3.Error:
            return SessionModelInfo()
    try:
        tables = {
            row[0]
            for row in con.execute("SELECT name FROM sqlite_master WHERE type='table'").fetchall()
        }
        rows: list[tuple[str]] = []
        if "session_message" in tables:
            rows = con.execute(
                "SELECT data FROM session_message WHERE session_id = ? "
                "ORDER BY seq DESC, time_created DESC LIMIT 40",
                (session_id,),
            ).fetchall()
        if not rows and "message" in tables:
            rows = con.execute(
                "SELECT data FROM message WHERE session_id = ? "
                "ORDER BY time_created DESC, id DESC LIMIT 40",
                (session_id,),
            ).fetchall()
        for (raw,) in rows:
            if not isinstance(raw, str):
                continue
            try:
                data = json.loads(raw)
            except ValueError:
                continue
            if not isinstance(data, dict):
                continue
            m, ev = _extract_opencode_msg_model(data)
            if model is None and m is not None:
                model = m
            if effort is None and ev is not None:
                effort = ev
            if model is not None and effort is not None:
                break
    except sqlite3.Error:
        return SessionModelInfo()
    finally:
        con.close()
    return SessionModelInfo(model=model, reasoning_level=effort)


def _load_via_activity(session: dict[str, Any]) -> SessionModelInfo:
    try:
        snap = load_activity(session)
    except (OSError, ValueError, KeyError, sqlite3.Error):
        return SessionModelInfo()
    model: str | None = None
    effort: str | None = None
    for event in snap.events:
        usage = event.usage
        if usage is None:
            continue
        m = _clean_str(usage.model)
        if m is not None:
            model = m
        ev = _clean_str(usage.reasoning_level)
        if ev is not None:
            effort = ev
    return SessionModelInfo(model=model, reasoning_level=effort)


def load_session_model(session: dict[str, Any]) -> SessionModelInfo:
    """Return latest native ``(model, reasoning_level)`` for one scanned session."""
    runtime = str(session.get("source") or "").strip().lower()
    path = str(session.get("path") or "")
    if runtime == "claude":
        return _load_claude(path) if path and os.path.isfile(path) else SessionModelInfo()
    if runtime == "codex":
        return _load_codex(path) if path and os.path.isfile(path) else SessionModelInfo()
    if runtime == "pi":
        return _load_pi(path) if path and os.path.isfile(path) else SessionModelInfo()
    if runtime == "opencode":
        return _load_opencode(path, str(session.get("id") or ""))
    if runtime in ("cursor", "antigravity"):
        return _load_via_activity(session)
    return _load_via_activity(session)
