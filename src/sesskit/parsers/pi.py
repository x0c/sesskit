"""读取 Pi coding agent 的 JSONL 会话（默认位于 ``~/.pi/agent/sessions``）。"""

from __future__ import annotations

import hashlib
import json
import os
import re
import threading
import time
from collections import OrderedDict
from collections.abc import Mapping
from dataclasses import dataclass

from sesskit import titles
from sesskit.models import ConversationMessage, SessionInfo, effective_session_time, make_session_info
from sesskit.parsers.common import (
    MEMO_MISS,
    HostExtension,
    ListRecordMemo,
    ephemeral_prefixes_for,
    host_session_ident,
    is_ephemeral_agent_cwd,
    live_pid_snapshot,
    live_processes,
    make_ephemeral_checker,
    open_file_paths,
    parse_timestamp,
    persistable_host_tag,
    preprocess_excerpt,
    process_command_line,
    process_environs,
    process_start_time,
    process_start_times,
    resolve_scan_cache,
    stat_signature,
    terminal_error_evidence,
)

PI_HOME = os.path.expanduser("~/.pi/agent")
SESSIONS_DIR = os.path.join(PI_HOME, "sessions")
# Pi 官方环境变量，覆盖会话落盘目录；进程标题改写成「pi」后 cmdline 里看不到
# `--session-dir`，判活只能靠这份初始 environ（与宿主注入的会话标识同一条路）。
PI_SESSION_DIR_ENV = "PI_CODING_AGENT_SESSION_DIR"
# `{ISO时间戳把 :. 换成 -}_{sessionId}.jsonl`
_SESSION_BASENAME_RE = re.compile(
    r"^\d{4}-\d{2}-\d{2}T\d{2}-\d{2}-\d{2}-\d{3}Z_(.+)\.jsonl$",
    re.IGNORECASE,
)

# 会话头时间戳在进程启动后一两秒才写入；只允许「创建时间 ≥ 启动时间 - 这个余量」。
_CREATE_AFTER_START_SLACK = 2.0
_NON_TUI_SUBCOMMANDS = frozenset(
    ("install", "remove", "uninstall", "update", "list", "config", "auth")
)
_NON_TUI_FLAGS = frozenset({
    "-p", "--print", "--export", "--list-models", "--help", "-h", "--version", "-v",
})
_VALUE_FLAGS = frozenset(
    {
        "--session", "--session-id", "--fork", "--session-dir",
        "--provider", "--model", "--api-key", "--system-prompt",
        "--append-system-prompt", "--name", "-n", "--mode", "--models",
    }
)


def message_text(content: object) -> str:
    """只取 Pi message content 中可展示的 text 分片，忽略 thinking 和工具调用。"""
    if isinstance(content, str):
        return content.strip()
    if not isinstance(content, list):
        return ""
    parts: list[str] = []
    for part in content:
        if not isinstance(part, dict) or part.get("type") != "text":
            continue
        value = part.get("text")
        if isinstance(value, str) and value.strip():
            parts.append(value.strip())
    return "\n\n".join(parts)


_PI_SKILL_LINE_PREFIX_RE = re.compile(
    r'\A<skill name="(?P<name>[a-z0-9]+(?:-[a-z0-9]+)*)" location="(?P<location>[^"\r\n]+)">'
    r'(?P<instructions>[\s\S]*?)\r?\n</skill>(?P<rest>(?:\r?\n[\s\S]*)?)\Z'
)
_PI_SKILL_PREFIX_RE = re.compile(
    r'\A<skill name="(?P<name>[a-z0-9]+(?:-[a-z0-9]+)*)" location="(?P<location>[^"\r\n]+)">'
    r'(?P<instructions>[\s\S]*?)</skill>(?P<rest>[\s\S]*)\Z'
)


def parse_pi_skill_blocks(content: object) -> tuple[list[tuple[str, str]], str] | None:
    """Parse one or more leading Pi ``<skill name=… location=…>`` blocks.

    Returns ``([(name, location), ...], trailing_arguments)`` when the user
    message starts with one or more valid native skill blocks, else ``None``.
    Uses non-greedy inner matching (aligned with Pi's ``parseSkillBlock``) so
    skill bodies or multiple blocks are never mis-split.
    """
    text = message_text(content)
    if not text.startswith("<skill name="):
        return None
    blocks: list[tuple[str, str]] = []
    remaining = text
    while remaining.startswith("<skill name="):
        match = _PI_SKILL_LINE_PREFIX_RE.fullmatch(remaining) or _PI_SKILL_PREFIX_RE.fullmatch(remaining)
        if match is None:
            if not blocks:
                return None
            break
        name = match.group("name")
        if len(name) > 64:
            if not blocks:
                return None
            break
        blocks.append((name, match.group("location").strip()))
        remaining = match.group("rest").lstrip()
    if not blocks:
        return None
    return blocks, remaining.strip()


def user_message_text(content: object) -> str:
    """Human request from a Pi user turn, excluding native skill instructions.

    Pi persists an explicit ``/skill:name arguments`` command as one complete
    ``<skill …>…</skill>`` block followed by its arguments. Only that exact
    native shape is unwrapped; assistant examples and malformed lookalikes
    remain verbatim. A no-argument call retains its concise invocation marker.
    """
    parsed = parse_pi_skill_blocks(content)
    if parsed is None:
        return message_text(content)
    blocks, arguments = parsed
    if arguments:
        return arguments
    return " ".join(f"/skill:{name}" for name, _location in blocks)


def read_entries(path: str) -> list[dict]:
    entries: list[dict] = []
    try:
        with open(path, encoding="utf-8", errors="replace") as file:
            for line in file:
                try:
                    item = json.loads(line)
                except (json.JSONDecodeError, ValueError):
                    continue
                if isinstance(item, dict):
                    entries.append(item)
    except OSError:
        pass
    return entries


# Full Pi entries are large dicts (tool results, tool arguments, thinking
# blocks, skill instructions, inline images), but the list builder only reads
# tree links, timestamps, status fields, user/assistant text and whether an
# assistant turn produced output. Project only those fields so cached entries
# never retain raw content payloads.
_ENTRY_FIELDS = ("type", "id", "parentId", "timestamp", "name", "cwd")
_MESSAGE_FIELDS = ("role", "stopReason", "errorMessage", "timestamp")
_ENTRY_HEAD_BYTES = 4096
_ENTRY_CACHE_MAX_BYTES = 8 * 1024 * 1024
_ENTRY_CACHE_MAX_FILES = 16
# During broad scan_sessions() passes, only recently active files are admitted
# into _ENTRY_CACHE; cold historical files stream compact entries once and rely
# on _LIST_MEMO while refresh_session() continues caching hot polled files.
_ENTRY_CACHE_SCAN_FRESH_SECONDS = 900.0


def _compact_entry(item: dict) -> dict:
    """Minimal projection used by the list builder and branch walk."""
    compact = {key: item[key] for key in _ENTRY_FIELDS if key in item}
    message = item.get("message")
    if isinstance(message, dict):
        compact_msg: dict[str, object] = {
            key: message[key] for key in _MESSAGE_FIELDS if key in message
        }
        role = message.get("role")
        content = message.get("content")
        if role == "user":
            compact_msg["_user_text"] = user_message_text(content)
        elif role == "assistant":
            compact_msg["_assistant_text"] = message_text(content)
            compact_msg["_has_output"] = _has_assistant_output(content)
        compact["message"] = compact_msg
    return compact


def _read_compact_entries(path: str) -> list[dict]:
    """Stream-read and compact Pi JSONL entries without retaining raw payloads."""
    entries: list[dict] = []
    try:
        with open(path, encoding="utf-8", errors="replace") as file:
            for line in file:
                try:
                    item = json.loads(line)
                except (json.JSONDecodeError, ValueError):
                    continue
                if isinstance(item, dict):
                    entries.append(_compact_entry(item))
    except OSError:
        pass
    return entries


def _parse_entry_lines(lines: list[bytes]) -> tuple[dict, ...]:
    parsed: list[dict] = []
    for raw in lines:
        try:
            item = json.loads(raw.decode("utf-8", errors="replace"))
        except (json.JSONDecodeError, ValueError):
            continue
        if isinstance(item, dict):
            parsed.append(_compact_entry(item))
    return tuple(parsed)


def _parse_entry_tail(raw: bytes) -> dict | None:
    if not raw:
        return None
    items = _parse_entry_lines([raw])
    return items[0] if items else None


@dataclass(frozen=True)
class _PiEntryCache:
    """Committed JSONL prefix plus the uncommitted trailing line, if any."""

    dev: int
    ino: int
    size: int
    mtime_ns: int
    ctime_ns: int
    committed: int
    last_line_start: int
    head_len: int
    head_digest: bytes
    boundary: bytes
    entries: tuple[dict, ...]
    tail: dict | None
    source_bytes: int


_ENTRY_CACHE: OrderedDict[str, _PiEntryCache] = OrderedDict()
_ENTRY_CACHE_BYTES = 0
_ENTRY_BYTES_READ = 0
_ENTRY_FULL_PARSES = 0
_ENTRY_APPEND_READS = 0
_ENTRY_CACHE_LOCK = threading.Lock()
_ENTRY_LOCK_STRIPES = 64
_ENTRY_LOCKS = tuple(threading.Lock() for _ in range(_ENTRY_LOCK_STRIPES))


def _entry_path_lock(path: str) -> threading.Lock:
    return _ENTRY_LOCKS[hash(path) % _ENTRY_LOCK_STRIPES]


def _entry_cache_get(path: str) -> _PiEntryCache | None:
    with _ENTRY_CACHE_LOCK:
        state = _ENTRY_CACHE.get(path)
        if state is not None:
            _ENTRY_CACHE.move_to_end(path)
        return state


def _entry_cache_drop(path: str) -> None:
    global _ENTRY_CACHE_BYTES
    with _ENTRY_CACHE_LOCK:
        state = _ENTRY_CACHE.pop(path, None)
        if state is not None:
            _ENTRY_CACHE_BYTES -= state.source_bytes


def _entry_cache_put(path: str, state: _PiEntryCache) -> None:
    global _ENTRY_CACHE_BYTES
    if state.source_bytes > _ENTRY_CACHE_MAX_BYTES:
        _entry_cache_drop(path)
        return
    with _ENTRY_CACHE_LOCK:
        previous = _ENTRY_CACHE.pop(path, None)
        if previous is not None:
            _ENTRY_CACHE_BYTES -= previous.source_bytes
        _ENTRY_CACHE[path] = state
        _ENTRY_CACHE_BYTES += state.source_bytes
        while (
            len(_ENTRY_CACHE) > _ENTRY_CACHE_MAX_FILES
            or _ENTRY_CACHE_BYTES > _ENTRY_CACHE_MAX_BYTES
        ):
            _old_path, old = _ENTRY_CACHE.popitem(last=False)
            _ENTRY_CACHE_BYTES -= old.source_bytes


def _entry_cache_stats() -> dict[str, int]:
    """Observable cache budget and read counters for tests and local benchmarks."""
    with _ENTRY_CACHE_LOCK:
        return {
            "files": len(_ENTRY_CACHE),
            "source_bytes": _ENTRY_CACHE_BYTES,
            "limit_bytes": _ENTRY_CACHE_MAX_BYTES,
            "limit_files": _ENTRY_CACHE_MAX_FILES,
            "bytes_read": _ENTRY_BYTES_READ,
            "full_parses": _ENTRY_FULL_PARSES,
            "append_reads": _ENTRY_APPEND_READS,
        }


def _entry_cache_clear() -> None:
    global _ENTRY_CACHE_BYTES, _ENTRY_BYTES_READ, _ENTRY_FULL_PARSES, _ENTRY_APPEND_READS
    with _ENTRY_CACHE_LOCK:
        _ENTRY_CACHE.clear()
        _ENTRY_CACHE_BYTES = 0
        _ENTRY_BYTES_READ = 0
        _ENTRY_FULL_PARSES = 0
        _ENTRY_APPEND_READS = 0


def _state_entries(state: _PiEntryCache) -> list[dict]:
    entries = list(state.entries)
    if state.tail is not None:
        entries.append(state.tail)
    return entries


def _entry_stamp(info: os.stat_result) -> tuple[int, int, int, int, int]:
    return (
        info.st_dev,
        info.st_ino,
        info.st_size,
        info.st_mtime_ns,
        info.st_ctime_ns,
    )


def _read_incremental_entries(path: str) -> tuple[_PiEntryCache | None, list[dict]]:
    """Stream-read one full state; return the projected entries for the builder."""
    global _ENTRY_BYTES_READ, _ENTRY_FULL_PARSES
    committed = 0
    last_line_start = 0
    last_committed_line = b""
    head_chunks: list[bytes] = []
    head_len = 0
    total_bytes = 0
    entries: list[dict] = []
    tail_raw = b""
    has_cr = False
    try:
        before = os.stat(path)
        with open(path, "rb") as handle:
            while True:
                line = handle.readline()
                if not line:
                    break
                line_len = len(line)
                if head_len < _ENTRY_HEAD_BYTES:
                    need = _ENTRY_HEAD_BYTES - head_len
                    chunk = line[:need]
                    head_chunks.append(chunk)
                    head_len += len(chunk)
                if b"\r" in line:
                    total_bytes += line_len
                    has_cr = True
                    break
                if line.endswith(b"\n"):
                    last_line_start = committed
                    last_committed_line = line
                    committed += line_len
                    total_bytes += line_len
                    raw_body = line[:-1]
                    if raw_body:
                        try:
                            item = json.loads(raw_body.decode("utf-8", errors="replace"))
                        except (json.JSONDecodeError, ValueError):
                            pass
                        else:
                            if isinstance(item, dict):
                                entries.append(_compact_entry(item))
                else:
                    tail_raw = line
                    total_bytes += line_len
                    break
        after = os.stat(path)
    except OSError:
        return None, _read_compact_entries(path)
    with _ENTRY_CACHE_LOCK:
        _ENTRY_BYTES_READ += total_bytes
        _ENTRY_FULL_PARSES += 1
    if has_cr or _entry_stamp(before) != _entry_stamp(after):
        # Text mode treats bare CR as a line break; the append cache only
        # commits LF boundaries. A racing rewrite is also not cacheable.
        return None, _read_compact_entries(path)
    head_bytes = b"".join(head_chunks)
    state = _PiEntryCache(
        dev=after.st_dev,
        ino=after.st_ino,
        size=total_bytes,
        mtime_ns=after.st_mtime_ns,
        ctime_ns=after.st_ctime_ns,
        committed=committed,
        last_line_start=last_line_start,
        head_len=len(head_bytes),
        head_digest=hashlib.sha256(head_bytes).digest(),
        boundary=hashlib.sha256(last_committed_line).digest(),
        entries=tuple(entries),
        tail=_parse_entry_tail(tail_raw),
        source_bytes=total_bytes,
    )
    return state, _state_entries(state)


def _append_entry_state(path: str, stat: os.stat_result, state: _PiEntryCache) -> _PiEntryCache | None:
    global _ENTRY_BYTES_READ, _ENTRY_APPEND_READS
    expected = stat.st_size - state.committed
    if expected < 0:
        return None
    try:
        with open(path, "rb") as handle:
            head = handle.read(state.head_len)
            length = state.committed - state.last_line_start
            handle.seek(state.last_line_start)
            boundary_line = handle.read(length)
            handle.seek(state.committed)
            chunk = handle.read(expected)
        after = os.stat(path)
    except OSError:
        return None
    with _ENTRY_CACHE_LOCK:
        _ENTRY_BYTES_READ += len(head) + len(boundary_line) + len(chunk)
    if _entry_stamp(after) != _entry_stamp(stat):
        return None
    if hashlib.sha256(head).digest() != state.head_digest:
        return None
    if hashlib.sha256(boundary_line).digest() != state.boundary:
        return None
    if len(chunk) != expected or b"\r" in chunk:
        return None
    with _ENTRY_CACHE_LOCK:
        _ENTRY_APPEND_READS += 1
    last_newline = chunk.rfind(b"\n")
    if last_newline < 0:
        committed = state.committed
        entries = state.entries
        last_line_start = state.last_line_start
        boundary = state.boundary
        tail_raw = chunk
    else:
        committed = state.committed + last_newline + 1
        lines = chunk[: last_newline + 1].split(b"\n")[:-1]
        entries = state.entries + _parse_entry_lines(lines)
        last_line_start = committed - len(lines[-1]) - 1
        boundary = hashlib.sha256(lines[-1] + b"\n").digest()
        tail_raw = chunk[last_newline + 1:]
    observed = committed + len(tail_raw)
    head_len = state.head_len
    head_digest = state.head_digest
    if head_len == 0 and observed:
        head_len = min(_ENTRY_HEAD_BYTES, observed)
        head_digest = hashlib.sha256(chunk[:head_len]).digest()
    return _PiEntryCache(
        dev=after.st_dev,
        ino=after.st_ino,
        size=observed,
        mtime_ns=after.st_mtime_ns,
        ctime_ns=after.st_ctime_ns,
        committed=committed,
        last_line_start=last_line_start,
        head_len=head_len,
        head_digest=head_digest,
        boundary=boundary,
        entries=entries,
        tail=_parse_entry_tail(tail_raw),
        source_bytes=observed,
    )


def _read_session_entries(path: str, *, cache_entries: bool = True) -> list[dict]:
    """Entries for the list builder, reusing a verified appended prefix.

    The path lock serializes concurrent refresh/scan calls for one history.
    A state is reused only while the whole-file stamp matches; growth is
    accepted only after the frozen head and last committed line still match.
    Any uncertainty drops the cache and rebuilds from the file.

    When ``cache_entries`` is False (cold historical files during
    ``scan_sessions``), an already-cached state is still reused if present,
    while cache misses stream compact entries without admitting the file into
    ``_ENTRY_CACHE``.
    """
    with _entry_path_lock(path):
        try:
            stat = os.stat(path)
        except OSError:
            _entry_cache_drop(path)
            return _read_compact_entries(path)
        state = _entry_cache_get(path)
        if (
            state is not None
            and state.dev == stat.st_dev
            and state.ino == stat.st_ino
        ):
            if (
                stat.st_size == state.size
                and stat.st_mtime_ns == state.mtime_ns
                and stat.st_ctime_ns == state.ctime_ns
            ):
                return _state_entries(state)
            if stat.st_size > state.size:
                appended = _append_entry_state(path, stat, state)
                if appended is not None:
                    _entry_cache_put(path, appended)
                    return _state_entries(appended)
        if (not cache_entries and state is None) or stat.st_size > _ENTRY_CACHE_MAX_BYTES:
            if state is not None:
                _entry_cache_drop(path)
            return _read_compact_entries(path)
        state, entries = _read_incremental_entries(path)
        if state is None or not cache_entries:
            _entry_cache_drop(path)
        else:
            _entry_cache_put(path, state)
        return entries


def active_entries(entries: list[dict]) -> list[dict]:
    """Return all entries on the current Pi branch, including model transitions.

    Pi v1 messages without tree identifiers fall back to file order.
    """
    messages = [item for item in entries if item.get("type") == "message" and isinstance(item.get("message"), dict)]
    if any(not isinstance(item.get("id"), str) for item in messages):
        return entries
    by_id = {str(item["id"]): item for item in entries if isinstance(item.get("id"), str)}
    leaf = next((item for item in reversed(entries) if isinstance(item.get("id"), str)), None)
    if leaf is None:
        return entries
    path: list[dict] = []
    seen: set[str] = set()
    while isinstance(leaf, dict):
        identifier = str(leaf.get("id") or "")
        if identifier in seen:
            break
        seen.add(identifier)
        path.append(leaf)
        parent_id = leaf.get("parentId")
        leaf = by_id.get(parent_id) if isinstance(parent_id, str) else None
    path.reverse()
    return path


def active_messages(entries: list[dict]) -> list[dict]:
    """从当前叶子沿 parentId 回溯，避免预览已分叉出去的旧分支。

    Pi v1 jsonl 的 message 没有 ``id`` / ``parentId``（官方加载时才 migrate 成
    v2 树）。只读扫描不能等那次迁移落盘：没有 id 的 message 按文件顺序平铺，
    否则整段历史会被当成「没有活动分支」丢掉。

    官方 SessionManager 从磁盘恢复时，未指定 leafId 就取文件**最后一条**记录再
    沿 parentId 回溯（见 pi-mono ``buildSessionPath``：``leaf ??= entries.at(-1)``）。
    不能用 timestamp 挑叶子：时钟回拨时会错进旧分支。
    """
    return [
        item for item in active_entries(entries)
        if item.get("type") == "message" and isinstance(item.get("message"), dict)
    ]


def _has_assistant_output(content: object) -> bool:
    if isinstance(content, str):
        return bool(content.strip())
    if not isinstance(content, list):
        return False
    for part in content:
        if not isinstance(part, dict):
            continue
        part_type = part.get("type")
        if not isinstance(part_type, str) or not part_type.strip():
            continue
        ptype = part_type.strip()
        if ptype in ("text", "thinking"):
            if str(part.get("text") or part.get("thinking") or "").strip():
                return True
        else:
            return True
    return False


def count_loops_from_branch(branch: list[dict]) -> int:
    """Count assistant model-decision iterations on a reconstructed Pi branch."""
    count = 0
    for item in branch:
        message = item.get("message")
        if isinstance(message, dict) and message.get("role") == "assistant":
            if "_has_output" in message and "content" not in message:
                has_output = bool(message["_has_output"])
            else:
                has_output = _has_assistant_output(message.get("content"))
            if has_output:
                count += 1
    return count


def count_loops_from_path(path: str) -> int | None:
    """Count Pi assistant model-decision iterations from a JSONL file."""
    entries = _read_compact_entries(path)
    if not entries or entries[0].get("type") != "session" or not str(entries[0].get("id") or ""):
        return None
    return count_loops_from_branch(active_messages(entries))


# 以下旧私有名保留别名：transcript 等核心层已改用公共名，模块内部仍引用。
_text = message_text
_read_entries = read_entries
_active_messages = active_messages


def _build_session_info(
    path: str,
    host: HostExtension | None = None,
    *,
    cache_entries: bool = True,
) -> tuple[SessionInfo, float] | None:
    return _build_session_info_from_entries(
        path,
        _read_session_entries(path, cache_entries=cache_entries),
        host,
    )


def _build_session_info_from_entries(
    path: str,
    entries: list[dict],
    host: HostExtension | None = None,
) -> tuple[SessionInfo, float] | None:
    """Build one list record from an entry sequence.

    Exposed for parity tests: passing ``read_entries(path)`` exercises the
    uncached interpretation, while production scans pass the verified
    incremental sequence.
    """
    if not entries or entries[0].get("type") != "session":
        return None
    header = entries[0]
    session_id = str(header.get("id") or "")
    if not session_id:
        return None
    cwd = str(header.get("cwd") or "")
    branch = _active_messages(entries)
    first_user = last_user = last_agent = None
    last_role = None
    last_stop_reason: str | None = None
    last_error_text = ""
    leaf_id: str | None = None
    last_assistant_has_text = False
    # An empty-body failure (quota / abort) stands in for the turn's reply, but
    # only while it is still the newest thing in the branch. Once a later entry
    # appears (the user says "continue", the retry succeeds and the assistant
    # keeps running tools), that error is no longer the latest message and must
    # not keep owning the list preview: consumers would show a session that died
    # hours ago while it is actually working.
    error_placeholder: tuple[int, str] | None = None
    newest_content_pos = -1
    newest_assistant_pos = -1
    last_user_pos = -1
    last_text_agent_pos = -1
    event_time = parse_timestamp(header.get("timestamp"))
    for position, item in enumerate(branch):
        message = item["message"]
        role = message.get("role")
        if role == "user":
            if "_user_text" in message and "content" not in message:
                text = str(message["_user_text"] or "")
            else:
                text = user_message_text(message.get("content"))
        elif role == "assistant":
            if "_assistant_text" in message and "content" not in message:
                text = str(message["_assistant_text"] or "")
            else:
                text = _text(message.get("content"))
        else:
            text = ""
        timestamp = parse_timestamp(item.get("timestamp")) or parse_timestamp(message.get("timestamp"))
        if timestamp is not None:
            event_time = timestamp
        item_id = item.get("id")
        if isinstance(item_id, str) and item_id:
            leaf_id = item_id
        if role == "user" and text:
            first_user = first_user or text
            last_user = text
            last_role = "user"
            last_stop_reason = None
            last_error_text = ""
            newest_content_pos = position
            last_user_pos = position
        elif role == "assistant":
            stop_reason = str(message.get("stopReason") or "").strip() or None
            error_text = str(message.get("errorMessage") or "").strip()
            last_role = "assistant"
            last_assistant_has_text = bool(text)
            last_stop_reason = stop_reason
            last_error_text = error_text
            newest_assistant_pos = position
            if text:
                last_agent = text
                newest_content_pos = position
                last_text_agent_pos = position
            if stop_reason in {"error", "aborted"} or error_text:
                # Empty-body failures (rate limit / abort) still own the turn.
                last_stop_reason = stop_reason if stop_reason in {"error", "aborted"} else "error"
                if not text and error_text:
                    error_placeholder = (position, error_text)
    last_agent_pos = last_text_agent_pos
    if error_placeholder is not None:
        error_pos, error_text = error_placeholder
        # Newer content or a newer assistant entry supersedes the failure; fall
        # back to the last real reply (possibly empty, so clients show the
        # latest user prompt instead of a stale error).
        if error_pos == newest_assistant_pos and error_pos > newest_content_pos:
            last_agent = error_text
            last_agent_pos = error_pos
    last_msg_role = (
        "user"
        if last_user_pos > last_agent_pos
        else ("assistant" if last_agent_pos > last_user_pos else None)
    )
    if not first_user:
        return None
    try:
        stat = os.stat(path)
    except OSError:
        return None
    native_title = next(
        (str(item.get("name")) for item in entries if item.get("type") == "session_info" and item.get("name")),
        None,
    )
    mtime, time_source = effective_session_time(stat.st_mtime, event_time)
    if last_stop_reason in {"error", "aborted"}:
        status = titles.STATUS_ABORTED
    elif last_role == "user":
        status = titles.STATUS_PENDING
    elif last_role == "assistant" and last_stop_reason == "stop" and last_assistant_has_text:
        status = titles.STATUS_DONE
    else:
        status = titles.STATUS_NONE
    created = parse_timestamp(header.get("timestamp")) or 0.0
    from sesskit.models import completion_id_for

    terminal_error: dict[str, object] = {}
    if status == titles.STATUS_ABORTED:
        # With a native errorMessage, its text owns the classification: a
        # stopReason of "aborted" can also mean retries were exhausted, not a
        # user interrupt. Only a bare "aborted" (no message) is an interrupt.
        terminal_error = terminal_error_evidence(
            kind="" if last_error_text else (last_stop_reason or "error"),
            message=last_error_text,
        )

    # 尾指纹：分支叶子 id + stopReason。同一轮重扫不变，新一轮必变。
    tail_text = f"{leaf_id or ''}:{(last_stop_reason or '')}:{(last_agent or '')[:120]}"
    loop_count = count_loops_from_branch(branch)
    info = make_session_info(
        source="pi", id=session_id, short_id=session_id[:12], cwd=cwd, mtime=mtime,
        time_source=time_source, event_time=event_time, file_mtime=stat.st_mtime,
        size_bytes=stat.st_size, loop_count=loop_count, native_title=native_title,
        fallback_title=(native_title or first_user)[:60], status_tag=status, path=path,
        first_user_msg=preprocess_excerpt(first_user, host),
        last_user_msg=preprocess_excerpt(last_user, host),
        last_agent_msg=preprocess_excerpt(last_agent, host),
        last_msg_role=last_msg_role,
        completion_id=completion_id_for(
            status_tag=status,
            anchor=f"{leaf_id or ''}:{(last_stop_reason or '')}",
            tail_text=tail_text,
        ),
        **terminal_error,
    )
    return info, created


def scan_signature() -> tuple | None:
    """逐 JSONL stat + pi pid 快照；隔离目录里的新文件也会出现在 walk 里。"""
    paths: list[str] = []
    if os.path.isdir(SESSIONS_DIR):
        for root, _dirs, names in os.walk(SESSIONS_DIR):
            for name in names:
                if name.endswith(".jsonl"):
                    paths.append(os.path.join(root, name))
    return (stat_signature(paths), live_pid_snapshot("pi"))


# Unchanged files keep their built record across scans: a long-lived scanner
# otherwise rereads every listed JSONL whenever one session appends.
_LIST_MEMO = ListRecordMemo()


def _file_stamp(info: os.stat_result) -> tuple[int, int, int, int]:
    return (info.st_ino, info.st_size, info.st_mtime_ns, info.st_ctime_ns)


def _memoized_session_info(
    path: str,
    stamp: tuple[int, int, int, int],
    host: HostExtension | None,
    *,
    cache_entries: bool = True,
) -> tuple[SessionInfo, float] | None:
    """``_build_session_info`` reused across L1 memory and L2 session cache.

    The stamp is taken before the build, so a write racing the parse only makes
    the next scan rebuild; it can never pin an older record to a newer file.
    """
    version = ("pi-list-v2", stamp, ListRecordMemo.host_key(host))
    cached = _LIST_MEMO.get(path, version)
    if cached is not MEMO_MISS:
        return cached  # type: ignore[return-value]

    host_tag = persistable_host_tag(host)
    session_cache = resolve_scan_cache(host) if host_tag is not None else None
    extra_version = ""
    if host_tag is not None and session_cache is not None:
        digest = hashlib.sha256(
            repr(("pi-list-v2", stamp[3], host_tag)).encode("utf-8", "surrogatepass")
        ).hexdigest()
        extra_version = f"pi-list-v2:{digest}"
        disk_cached = session_cache.get_session("pi", path, extra_version)
        if isinstance(disk_cached, dict):
            if disk_cached.get("_empty"):
                _LIST_MEMO.put(path, version, None)
                return None
            raw_info = disk_cached.get("info")
            if isinstance(raw_info, dict):
                restored_info = {**raw_info, "live": False, "pid": None}
                created = float(disk_cached.get("created") or 0.0)
                restored = (restored_info, created)
                _LIST_MEMO.put(path, version, restored)
                return restored  # type: ignore[return-value]

    built = _build_session_info(path, host, cache_entries=cache_entries)
    _LIST_MEMO.put(path, version, built)
    if session_cache is not None:
        disk_payload = (
            {"_empty": True}
            if built is None
            else {"info": {**built[0], "live": False, "pid": None}, "created": float(built[1])}
        )
        session_cache.put_session("pi", path, disk_payload, extra_version)
    return built


def scan_sessions(
    cwd_filter: str | None = None,
    limit: int = 50,
    keep_ids: set[str] | None = None,
    *,
    host: HostExtension | None = None,
) -> list[SessionInfo]:
    if not os.path.isdir(SESSIONS_DIR):
        return []
    keep_ids = {str(item) for item in (keep_ids or ()) if item}
    ephemeral_check = make_ephemeral_checker(ephemeral_prefixes_for(host), fn=is_ephemeral_agent_cwd)
    is_isolation_dir = (
        host.is_isolation_dir
        if (host is not None and host.is_isolation_dir is not None)
        else (lambda directory: False)
    )
    candidates: list[tuple[float, str, tuple[int, int, int, int]]] = []
    for root, _dirs, names in os.walk(SESSIONS_DIR):
        for name in names:
            if not name.endswith(".jsonl"):
                continue
            path = os.path.join(root, name)
            try:
                stat_info = os.stat(path)
            except OSError:
                continue
            candidates.append((stat_info.st_mtime, path, _file_stamp(stat_info)))
    results: list[SessionInfo] = []
    created_ts: dict[str, float] = {}
    heap_kept = 0
    isolated_kept = 0
    seen_ids: set[str] = set()
    now = time.time()
    for file_mtime, path, stamp in sorted(candidates, reverse=True):
        isolated = bool(is_isolation_dir(os.path.dirname(path)))
        over_quota = isolated_kept >= limit if isolated else heap_kept >= limit
        file_id = _session_id_from_path(path) or ""
        if over_quota and file_id not in keep_ids:
            if heap_kept >= limit and isolated_kept >= limit and not keep_ids:
                break
            continue
        cache_entries = (now - file_mtime) <= _ENTRY_CACHE_SCAN_FRESH_SECONDS
        built = _memoized_session_info(path, stamp, host, cache_entries=cache_entries)
        if built is None:
            continue
        info, created = built
        session_id = str(info["id"])
        if session_id in seen_ids:
            continue
        if over_quota and session_id not in keep_ids:
            continue
        if ephemeral_check(info["cwd"]):
            continue
        if cwd_filter and not info["cwd"].startswith(cwd_filter):
            continue
        if created > 0:
            created_ts[session_id] = created
        seen_ids.add(session_id)
        results.append(info)
        if over_quota:
            continue
        if isolated:
            isolated_kept += 1
        else:
            heap_kept += 1
        if heap_kept >= limit and isolated_kept >= limit and not keep_ids:
            break
    _apply_live_flags(results, created_ts, host)
    return results


def refresh_session(
    session: Mapping[str, object],
    *,
    host: HostExtension | None = None,
) -> SessionInfo | None:
    """Re-derive one already listed session from its native history.

    Same builder as ``scan_sessions``; list filters and liveness are
    skipped (the caller owns ``live``/``pid``). None when the history is gone
    or no longer yields a session.
    """
    path = str(session.get("path") or "")
    if not path.endswith(".jsonl") or not os.path.isfile(path):
        _entry_cache_drop(path)
        return None
    try:
        stat = os.stat(path)
    except OSError:
        _entry_cache_drop(path)
        return None
    built = _memoized_session_info(path, _file_stamp(stat), host)
    return built[0] if built is not None else None


def load_conversation(path: str, *, include_errors: bool = False) -> list[ConversationMessage]:
    """按时间顺序读取真实用户消息和 Pi 的助手文本回复。

    纯报错轮次（空正文 + errorMessage，如连接失败/超时重试）默认不进对话：
    它们是传输噪声，不是聊天内容。异常收尾照样经 ``status_tag``（已中断）与
    列表 ``last_agent_msg`` / ``load_events`` 保留，可查不进聊。工具调用本身
    无文本（thinking/toolCall），同样不占一条。``include_errors=True`` 则把
    每条纯报错也当作助手消息逐条保留，供需要看报错的人用。
    """
    result: list[ConversationMessage] = []
    for item in _active_messages(_read_entries(path)):
        message = item["message"]
        role = message.get("role")
        text = user_message_text(message.get("content")) if role == "user" else _text(message.get("content"))
        if role == "assistant" and not text and include_errors:
            stop_reason = str(message.get("stopReason") or "").strip()
            error_text = str(message.get("errorMessage") or "").strip()
            if error_text and (stop_reason in {"error", "aborted"} or error_text):
                text = error_text
        if role not in ("user", "assistant") or not text:
            continue
        timestamp = parse_timestamp(item.get("timestamp")) or parse_timestamp(message.get("timestamp"))
        result.append(ConversationMessage(role, text, timestamp))
    return result


def delete_session(path: str) -> None:
    """彻底删除一条 Pi 会话的独立 JSONL 历史。

    Pi 每条会话各自对应一个 JSONL 文件，不与其他会话共享存储；删除该文件不会
    连带删除同一工作目录下的其他会话。文件已不存在时视为操作已经完成。
    """
    try:
        os.unlink(path)
    except FileNotFoundError:
        pass


def _cmdline_parts_before_prompt(cmdline: str) -> list[str]:
    """第一个非旗标词起是提问；其后不能再当 argv 去取 ``--session`` / ``-c``。

    npm 包装后常见 ``node …/cli.js --approve --session <path>``：脚本路径是位置
    参数，但不是提问，必须跳过，否则恢复旗标会被裁掉。
    """
    parts = str(cmdline or "").split()
    if not parts:
        return []
    kept = [parts[0]]
    index = 1
    argv0 = os.path.basename(parts[0])
    if argv0 in {"node", "nodejs", "bun"} and index < len(parts) and not parts[index].startswith("-"):
        kept.append(parts[index])
        index += 1
    while index < len(parts):
        token = parts[index]
        if token.startswith(("--system-prompt=", "--append-system-prompt=")):
            kept.append(token)
            break
        if token in _VALUE_FLAGS:
            kept.append(token)
            if index + 1 < len(parts):
                kept.append(parts[index + 1])
                index += 2
            else:
                index += 1
            continue
        if token.startswith("-"):
            kept.append(token)
            index += 1
            continue
        break
    return kept


def _flag_value(cmdline: str, names: tuple[str, ...]) -> str | None:
    """取命令行里 ``--session <值>`` 这类「旗标 + 下一个非旗标参数」。"""
    parts = _cmdline_parts_before_prompt(cmdline)
    wanted = set(names)
    for index, part in enumerate(parts):
        if part not in wanted or index + 1 >= len(parts):
            continue
        value = parts[index + 1]
        if value.startswith("-"):
            return None
        return value
    return None


def encode_pi_session_cwd(cwd: str) -> str:
    """Pi 把 cwd 编成 ``~/.pi/agent/sessions/`` 下的子目录名。

    与官方 ``getDefaultSessionDirPath`` 一致：realpath 后去掉打头 ``/`` ``\\``，
    再把 ``/`` ``\\`` ``:`` 换成 ``-``，外包 ``--…--``。
    """
    resolved = os.path.realpath(os.path.expanduser(str(cwd or "")))
    stripped = resolved.lstrip("/\\")
    safe = re.sub(r"[/\\:]", "-", stripped)
    return f"--{safe}--"


def session_file_dir(path: str) -> str:
    """会话 jsonl 所在目录的 realpath；空路径返回空串。"""
    text = str(path or "")
    if not text:
        return ""
    try:
        return os.path.realpath(os.path.dirname(os.path.expanduser(text)))
    except OSError:
        return os.path.dirname(text)


def normalize_session_dir(path: str) -> str:
    """把 ``--session-dir`` / 环境变量里的目录收成 realpath。"""
    text = str(path or "").strip()
    if not text:
        return ""
    try:
        return os.path.realpath(os.path.expanduser(text))
    except OSError:
        return os.path.expanduser(text)


def _session_id_from_path(path: str) -> str | None:
    """从 Pi JSONL 文件名取出 session id；认不出返回 None。"""
    match = _SESSION_BASENAME_RE.match(os.path.basename(path.replace("\\", "/")))
    return match.group(1) if match else None


def _is_continue_cmdline(cmdline: str) -> bool:
    return bool(set(_cmdline_parts_before_prompt(cmdline)).intersection({"-c", "--continue"}))


# 命令行里把进程钉在某条会话上的旗标：宿主托管启动（--session-id / --session）
# 与用户手动恢复（-c / --resume / --fork）都算；裸 `pi` 一个都没有。
_SESSION_PIN_FLAGS = frozenset({
    "--session", "--session-id", "--session-dir", "--continue", "-c", "--resume", "-r", "--fork",
})


def _cmdline_pins_session(cmdline: str) -> bool:
    """该进程命令行是否钉住了会话（宿主托管或手动恢复都会带）。"""
    return bool(_SESSION_PIN_FLAGS.intersection(_cmdline_parts_before_prompt(cmdline)))


def is_pi_tui_cmdline(cmdline: str) -> bool:
    """交互 TUI 才算会话进程；``-p`` 打印模式与 ``auth`` / ``install`` 等子命令排除。

    跨助手接力把说明写在位置参数里，正文常有 ``list`` / ``install`` 等词；进程
    命令行是空格拼接的，第一个非旗标词若不是子命令，后面整段都是提示词，
    不能再拿去撞子命令表。
    """
    parts = str(cmdline or "").split()
    if not parts:
        return False
    index = 1
    while index < len(parts):
        token = parts[index]
        if token in _NON_TUI_FLAGS or token.startswith("--print="):
            return False
        if token.startswith(("--system-prompt=", "--append-system-prompt=")):
            return True
        if token in _NON_TUI_SUBCOMMANDS:
            return False
        if token in _VALUE_FLAGS:
            index += 2
            continue
        if token.startswith("-"):
            index += 1
            continue
        # 位置参数是初始提问，不再往后扫子命令。
        return True
    return True


def _mark_live(session: dict, pid: int) -> bool:
    if session.get("live"):
        return False
    session["live"] = True
    session["pid"] = pid
    return True


# 进程内 ``/new`` / ``/resume`` / ``/fork`` 会换一份 jsonl，但启动时的
# ``--session-id`` 与宿主注入的会话标识仍指向旧 ident。Pi 用
# ``appendFileSync`` 写完即关，扫描经常赶不上打开瞬间。记忆必须落到磁盘：
# 宿主一重启内存表是空的，否则侧栏标题停在旧卡、新历史被标成 Ended。
_pid_session_override: dict[int, str] = {}
_pid_override_started: dict[int, float] = {}
_prev_write_bytes: dict[int, int] = {}
_prev_cpu_ticks: dict[int, int] = {}
_prev_file_mtimes: dict[str, float] = {}
_LIVE_MAP_NAME = "pi-live-pids.json"
# 空闲进程认领 /new：新文件创建距旧 ident 最后活动不超过这个间隔。
_IDLE_NEW_MAX_GAP = 90 * 60
# CPU 仍在跑、但绑着的旧 ident 已明显比另一条未绑定历史更旧，才跟过去。
_STALE_NEWER_SLACK = 60.0


def _default_live_map_base() -> str:
    """Host-neutral live-map base dir: ``SESSKIT_CACHE_DIR``, XDG, or ``~/.cache/sesskit``."""
    override = os.environ.get("SESSKIT_CACHE_DIR", "").strip()
    if override:
        return os.path.expanduser(override)
    xdg = os.environ.get("XDG_CACHE_HOME", "").strip()
    root = os.path.expanduser(xdg) if xdg else os.path.expanduser(os.path.join("~", ".cache"))
    return os.path.join(root, "sesskit")


def _live_map_path(host: HostExtension | None = None) -> str:
    if host is not None and host.pi_live_map_dir:
        return os.path.join(str(host.pi_live_map_dir), _LIVE_MAP_NAME)
    return os.path.join(_default_live_map_base(), _LIVE_MAP_NAME)


def _read_live_map(live_map: str | None = None) -> dict[str, str]:
    path = live_map or _live_map_path()
    try:
        with open(path, encoding="utf-8") as file:
            data = json.load(file)
    except (OSError, json.JSONDecodeError, ValueError, TypeError):
        return {}
    if not isinstance(data, dict):
        return {}
    return {str(key): str(value) for key, value in data.items() if key and value}


def _write_live_map(data: dict[str, str], live_map: str | None = None) -> None:
    path = live_map or _live_map_path()
    directory = os.path.dirname(path)
    try:
        os.makedirs(directory, exist_ok=True)
        tmp = f"{path}.tmp.{os.getpid()}"
        with open(tmp, "w", encoding="utf-8") as file:
            json.dump(data, file, ensure_ascii=False, indent=0)
        os.replace(tmp, path)
    except OSError:
        try:
            os.unlink(tmp)
        except OSError:
            pass


def _persist_key(pid: int, started: float) -> str:
    return f"{pid}:{int(started)}"


def _switch_target_possible(
    pid: int, session_id: str, created_ts: dict[str, float], starts: dict[int, float],
) -> bool:
    """该 pid 是否可能「切换到」这条会话（/new、/fork 后的认领目标）。

    切换目标必然在进程启动之后才落盘：目标会话的创建时间早于进程启动，说明
    这条绑定是写错的记忆（真实事故：同目录两条分屏会话，扫描把 A 会话记到了
    B 进程名下，而 A 比 B 的进程早创建了十几分钟）。创建时间缺失时无法判定，
    保持旧行为信任它。
    """
    created = created_ts.get(str(session_id), 0.0)
    started = starts.get(pid)
    if created <= 0 or started is None:
        return True
    return created + _CREATE_AFTER_START_SLACK >= started


def _lookup_persisted_id(data: dict[str, str], pid: int, started: float) -> str | None:
    exact = data.get(_persist_key(pid, started))
    if exact:
        return exact
    prefix = f"{pid}:"
    best: str | None = None
    best_gap = 3.0
    for key, value in data.items():
        if not key.startswith(prefix):
            continue
        try:
            stored = int(key.split(":", 1)[1])
        except (ValueError, IndexError):
            continue
        gap = abs(float(stored) - started)
        if gap < best_gap:
            best_gap = gap
            best = value
    return best


def _pid_write_bytes(pid: int) -> int | None:
    try:
        with open(f"/proc/{pid}/io", encoding="utf-8") as file:
            for line in file:
                if line.startswith("write_bytes:"):
                    return int(line.split(":", 1)[1])
    except (OSError, ValueError):
        return None
    return None


def _pid_cpu_ticks(pid: int) -> int | None:
    try:
        with open(f"/proc/{pid}/stat", encoding="utf-8") as file:
            parts = file.read().split()
        return int(parts[13]) + int(parts[14])
    except (OSError, ValueError, IndexError):
        return None


def _session_last_ts(session: dict) -> float:
    for key in ("event_time", "file_mtime", "mtime"):
        value = session.get(key)
        if isinstance(value, (int, float)) and value > 0:
            return float(value)
    return 0.0


def _session_cwd(session: dict) -> str:
    cwd = str(session.get("cwd") or "")
    if not cwd:
        return ""
    try:
        return os.path.realpath(cwd)
    except OSError:
        return cwd


def _forget_live_session(pid: int, live_map: str | None = None) -> None:
    """彻底剔掉某进程的「正在写哪条会话」记忆（内存 + 磁盘两份）。

    只 pop 内存表的话，下一轮 `_load_persisted_overrides` 会把磁盘上的坏记忆
    灌回来，坏绑定每轮重演一次。
    """
    _pid_session_override.pop(pid, None)
    _pid_override_started.pop(pid, None)
    data = _read_live_map(live_map)
    prefix = f"{pid}:"
    if any(key.startswith(prefix) for key in data):
        data = {key: value for key, value in data.items() if not key.startswith(prefix)}
        _write_live_map(data, live_map)


def _remember_live_session(
    pid: int,
    session_id: str,
    started: float | None = None,
    live_map: str | None = None,
) -> None:
    if not session_id:
        return
    _pid_session_override[pid] = session_id
    if started is None:
        started = _pid_override_started.get(pid)
    if started is None:
        started = process_start_time(pid)
    if started is None:
        return
    _pid_override_started[pid] = started
    if live_map is None:
        live_map = _live_map_path()
    data = _read_live_map(live_map)
    prefix = f"{pid}:"
    data = {key: value for key, value in data.items() if not key.startswith(prefix)}
    data[_persist_key(pid, started)] = session_id
    _write_live_map(data, live_map)


def _load_persisted_overrides(
    pids: list[int],
    starts: dict[int, float],
    created_ts: dict[str, float],
    live_map: str | None = None,
) -> None:
    data = _read_live_map(live_map)
    if not data:
        return
    live = set(pids)
    keep: dict[str, str] = {}
    invalid_keys: list[str] = []
    for pid in pids:
        started = starts.get(pid)
        if started is None:
            continue
        session_id = _lookup_persisted_id(data, pid, started)
        if not session_id:
            continue
        if not _switch_target_possible(pid, session_id, created_ts, starts):
            # 目标会话比进程还早创建，不可能是 /new 切换结果：坏记忆直接剔掉。
            invalid_keys.append(_persist_key(pid, started))
            continue
        _pid_session_override.setdefault(pid, session_id)
        _pid_override_started[pid] = started
        keep[_persist_key(pid, started)] = session_id
    stale_keys = [
        key for key in data
        if key.split(":", 1)[0].isdigit() and int(key.split(":", 1)[0]) not in live
    ]
    if stale_keys or invalid_keys:
        for key in stale_keys:
            data.pop(key, None)
        for key in invalid_keys:
            data.pop(key, None)
        data.update(keep)
        _write_live_map(data, live_map)


def reset_live_session_overrides() -> None:
    """单测隔离：清掉进程内记住的 Pi 会话切换与跨轮 IO 快照。"""
    _pid_session_override.clear()
    _pid_override_started.clear()
    _prev_write_bytes.clear()
    _prev_cpu_ticks.clear()
    _prev_file_mtimes.clear()


def _pending_owner_exists(
    session: dict,
    tui_procs: list[tuple[int, str]],
    starts: dict[int, float],
    created_ts: dict[str, float],
    free_procs: set[int],
    live_pids: set[int],
) -> bool:
    """这条未绑定会话是否还有更可能的属主：一个没被任何启动证据钉住的裸 TUI 进程。

    真实事故：同目录先开了宿主托管的 Pi 会话 A（空闲），用户又在别的终端裸
    `pi` 开了会话 B。B 的文件一出现，「空闲认领 / 相关性认领」就把 B 当成 A 进程
    /new 的结果抢走，A 被摘掉 live、B 挂上 A 的 pid；随后宿主把 A 那格的
    托管名贴到 B 头上，右栏 A 格的提问小窗串台成 B 的提问。判定：一个
    存活 TUI 进程若命令行不带任何会话旗标、也没有宿主注入的环境 ident、还没被
    记成在写别的会话，且早于该会话落盘启动，这条会话大概率是它自己的新会话。
    """
    created = created_ts.get(str(session.get("id") or ""), 0.0)
    if created <= 0:
        return False
    cwd = _session_cwd(session)
    for pid, proc_cwd in tui_procs:
        if pid not in free_procs or pid in live_pids:
            continue
        started = starts.get(pid)
        if started is None:
            continue
        if proc_cwd == cwd and started <= created + _CREATE_AFTER_START_SLACK:
            return True
    return False


def _follow_switched_sessions(
    sessions: list[dict],
    tui_procs: list[tuple[int, str]],
    created_ts: dict[str, float],
    starts: dict[int, float],
    free_procs: set[int],
    rebind_to,
    session_dir_pids: set[int] | None = None,
    owned_dirs: set[str] | None = None,
) -> None:
    """启动 ident 绑上之后，把进程内 /new 换出来的新文件认领回来。

    appendFileSync 太短，单轮经常看不到打开的 jsonl；宿主重启后内存表也是
    空的。用三层不靠猜「同目录最新一条」的证据：跨轮写字节对上刚更新的文件、
    仍在跑 CPU 且旧 ident 已明显更旧、空闲进程在 90 分钟窗口内一对一认领。

    带宿主隔离目录的进程不走这里：它们的 /new 已经
    由「该目录最新 jsonl」钉死，再认领会把别人默认目录里的新文件抢走。
    """
    session_dir_pids = session_dir_pids or set()
    owned_dirs = owned_dirs or set()
    live_pids = {item.get("pid") for item in sessions if item.get("pid")}
    file_mtimes = {
        str(session.get("id") or ""): float(session.get("file_mtime") or session.get("mtime") or 0)
        for session in sessions
        if session.get("id")
    }
    write_now = {pid: _pid_write_bytes(pid) for pid, _cwd in tui_procs}
    cpu_now = {pid: _pid_cpu_ticks(pid) for pid, _cwd in tui_procs}

    grown_pids = [
        pid for pid, _cwd in tui_procs
        if write_now.get(pid) is not None
        and pid in _prev_write_bytes
        and int(write_now[pid] or 0) > _prev_write_bytes[pid]
    ]
    grown_sessions = [
        session for session in sessions
        if str(session.get("id") or "")
        and file_mtimes.get(str(session.get("id") or ""), 0)
        > _prev_file_mtimes.get(str(session.get("id") or ""), 0)
    ]
    if len(grown_pids) == 1 and len(grown_sessions) == 1:
        pid = grown_pids[0]
        session = grown_sessions[0]
        current = next((item for item in sessions if item.get("pid") == pid), None)
        target_id = str(session.get("id") or "")
        target_dir = session_file_dir(str(session.get("path") or ""))
        if (
            pid not in session_dir_pids
            and not (target_dir and target_dir in owned_dirs)
            and current is not session
            # 目标已绑在别的活进程上时不抢：写字节增长与文件 mtime 增长是两次
            # 独立采样，同目录多条会话同时活跃时可能错位对上（真实事故：同项目
            # 两条分屏，A 的文件增长被记到 B 进程名下）。
            and not (session.get("live") and session.get("pid") != pid)
            # 切换目标必须晚于进程启动才落盘，早于进程创建的会话不可能是 /new 结果。
            and _switch_target_possible(pid, target_id, created_ts, starts)
            # 同目录还有裸 pi 进程早于目标落盘时，目标是它的新会话，不是本进程的 /new。
            and not _pending_owner_exists(
                session, tui_procs, starts, created_ts, free_procs, live_pids,
            )
        ):
            rebind_to(pid, session)

    _prev_write_bytes.clear()
    _prev_write_bytes.update(
        {pid: value for pid, value in write_now.items() if value is not None}
    )
    _prev_file_mtimes.clear()
    _prev_file_mtimes.update(file_mtimes)

    live_by_pid = {item.get("pid"): item for item in sessions if item.get("pid")}
    cpu_active = [
        pid for pid, _cwd in tui_procs
        if cpu_now.get(pid) is not None
        and pid in _prev_cpu_ticks
        and int(cpu_now[pid] or 0) > _prev_cpu_ticks[pid]
    ]
    _prev_cpu_ticks.clear()
    _prev_cpu_ticks.update(
        {pid: value for pid, value in cpu_now.items() if value is not None}
    )

    def unbound_in_cwd(cwd: str) -> list[dict]:
        return [
            session for session in sessions
            if not session.get("live") and _session_cwd(session) == cwd
        ]

    for pid, cwd in tui_procs:
        if pid not in cpu_active or pid in session_dir_pids:
            continue
        current = live_by_pid.get(pid)
        if current is None:
            continue
        bound_last = _session_last_ts(current)
        started = starts.get(pid) or 0.0
        candidates = []
        for session in unbound_in_cwd(cwd):
            created = created_ts.get(str(session.get("id") or ""), 0.0)
            if created > 0 and started and created + _CREATE_AFTER_START_SLACK < started:
                continue
            target_dir = session_file_dir(str(session.get("path") or ""))
            if target_dir and target_dir in owned_dirs:
                continue
            if _pending_owner_exists(
                session, tui_procs, starts, created_ts, free_procs, live_pids,
            ):
                continue
            last_ts = _session_last_ts(session)
            if last_ts > bound_last + _STALE_NEWER_SLACK:
                candidates.append(session)
        if len(candidates) != 1 and candidates:
            candidates = [max(candidates, key=_session_last_ts)]
        if len(candidates) == 1:
            rebind_to(pid, candidates[0])
            live_by_pid[pid] = candidates[0]

    claimed: set[int] = set()
    newcomers = [
        session for session in sessions
        if not session.get("live")
    ]
    newcomers.sort(key=lambda item: created_ts.get(str(item.get("id") or ""), 0.0))
    for session in newcomers:
        created = created_ts.get(str(session.get("id") or ""), 0.0)
        if created <= 0:
            continue
        target_dir = session_file_dir(str(session.get("path") or ""))
        if target_dir and target_dir in owned_dirs:
            continue
        # 同目录有裸 pi 进程早于本会话落盘：它才是属主，不空闲认领。
        if _pending_owner_exists(
            session, tui_procs, starts, created_ts, free_procs, live_pids,
        ):
            continue
        cwd = _session_cwd(session)
        eligible: list[tuple[int, float]] = []
        for pid, proc_cwd in tui_procs:
            if pid in claimed or pid in session_dir_pids:
                continue
            if proc_cwd != cwd:
                continue
            started = starts.get(pid)
            if started is None or created + _CREATE_AFTER_START_SLACK < started:
                continue
            current = live_by_pid.get(pid)
            if current is None:
                continue
            bound_last = _session_last_ts(current)
            if bound_last <= 0 or created <= bound_last:
                continue
            gap = created - bound_last
            if gap > _IDLE_NEW_MAX_GAP:
                continue
            eligible.append((pid, gap))
        if not eligible:
            continue
        pid, _gap = min(eligible, key=lambda item: item[1])
        rebind_to(pid, session)
        live_by_pid[pid] = session
        claimed.add(pid)


def _claim_pid(claim: dict) -> int:
    try:
        return int(claim.get("pid") or 0)
    except (TypeError, ValueError):
        return 0


def _claim_session_ref(claim: dict) -> str:
    return str(claim.get("session") or claim.get("sessionId") or "").strip()


def _claim_session_path(claim: dict) -> str:
    return str(claim.get("session_path") or claim.get("sessionFile") or "").strip()


def _claim_sequence(claim: dict) -> int:
    try:
        return int(claim.get("sequence", claim.get("seq", 0)) or 0)
    except (TypeError, ValueError):
        return 0


def _claim_instance(claim: dict) -> str:
    return str(claim.get("instance") or claim.get("instanceId") or "").strip()


def _apply_live_flags(
    sessions: list[dict],
    created_ts: dict[str, float],
    host: HostExtension | None = None,
) -> None:
    """给 Pi 会话列表就地标注 live/pid。

    裸 ``pi`` 不长期持有 jsonl、命令行也不带会话参数，旧实现四条正向路径
    全部落空，侧边栏就把仍在跑的会话当成已结束历史。同目录又常会同时跑
    多个 TUI，禁止再按「cwd → 最新一条」猜测。

    绑定优先级（正向证据优先，禁止「同目录只留最新一条」）：

    0. 宿主身份 claim（由扩展提供，已是 live 过滤后的精确归属）：
       instance + 精确 session id，第一权威；宿主进程没有有效 claim 时
       保持 provisional，不猜；
    1. 进程正打开的 ``*.jsonl``（若该进程有 session-dir，打开的文件还须在该目录内）；
    2. 宿主隔离目录（``PI_CODING_AGENT_SESSION_DIR`` /
       ``--session-dir``，由扩展判定）：该目录里 mtime 最新的一条（托管 /new
       的属主，不再靠空闲认领）。指向 Pi 默认 cwd 堆的 session-dir 不算隔离，
       以免把 ``--session`` 恢复改绑到堆里别人的新文件；
    3. 本进程或磁盘记住的「该 pid 上次在写哪条」（目标须晚于进程启动才落盘）；
    4. ``--session <path|id>``（原生恢复）；
    5. ``--session-id <id>``（托管新建/分叉钉死的占位 ident）；
    6. 宿主注入的会话标识（由扩展提供）**精确**等于会话 id；
    7. 无 session-dir 的进程才用跨轮写字节/CPU 与空闲窗口跟 /new；
    8. ``-c`` / ``--continue`` → 该 cwd 尚未标记的最新一条；
    9. 其余裸 TUI：同一 cwd 里，按「进程启动 ≤ 会话创建」一对一认领。

    With no host extension there are no identity claims and no isolation
    directories: binding uses only native evidence (open files, session-dir,
    command line, generic session ident).
    """
    processes = list(live_processes("pi"))
    live_pid_set = {pid for pid, _cwd in processes}
    for stale in [pid for pid in _pid_session_override if pid not in live_pid_set]:
        _pid_session_override.pop(stale, None)
        _pid_override_started.pop(stale, None)
    if not sessions or not processes:
        return
    by_id = {str(session.get("id") or ""): session for session in sessions if session.get("id")}
    by_path: dict[str, dict] = {}
    for session in sessions:
        path = str(session.get("path") or "")
        if not path:
            continue
        try:
            by_path[os.path.realpath(path)] = session
        except OSError:
            by_path[path] = session
    cmdlines = {pid: process_command_line(pid) for pid, _cwd in processes}
    tui_procs: list[tuple[int, str]] = []
    for pid, cwd in processes:
        cmdline = cmdlines.get(pid) or ""
        if not is_pi_tui_cmdline(cmdline):
            continue
        tui_procs.append((pid, cwd))
    if not tui_procs:
        return
    starts = process_start_times([pid for pid, _cwd in tui_procs])
    live_map = _live_map_path(host)
    _load_persisted_overrides([pid for pid, _cwd in tui_procs], starts, created_ts, live_map)
    host_keys = tuple(host.env_keys) if host is not None else ()
    if host is not None and host.pi_instance_env_key:
        host_keys = (*host_keys, host.pi_instance_env_key)
    envs = process_environs([pid for pid, _cwd in tui_procs], extra_keys=host_keys)

    # Host identity claims: the provider returns live claims only; SessKit binds
    # by the exact session ref, then by the exact session path, newest first.
    # Without a host extension there are no claims (native evidence only).
    claims_by_pid: dict[int, list[dict]] = {}
    if host is not None and host.pi_claims_provider is not None:
        try:
            fetched = host.pi_claims_provider()
        except Exception:  # noqa: BLE001 — a host callback must never break a scan
            fetched = []
        if isinstance(fetched, list):
            for claim in fetched:
                if not isinstance(claim, dict):
                    continue
                claim_pid = _claim_pid(claim)
                if claim_pid <= 0:
                    continue
                if not _claim_session_ref(claim) and not _claim_session_path(claim):
                    continue
                claims_by_pid.setdefault(claim_pid, []).append(claim)

    instance_key = host.pi_instance_env_key if host is not None else ""

    def _matching_claim(pid: int) -> dict | None:
        env_instance = (
            str((envs.get(pid) or {}).get(instance_key) or "").strip() if instance_key else ""
        )
        candidates = claims_by_pid.get(pid) or []
        if env_instance:
            candidates = [
                claim for claim in candidates
                if _claim_instance(claim) == env_instance
            ]
        return max(candidates, key=_claim_sequence, default=None)

    unclaimed_pids = [pid for pid, _cwd in tui_procs if _matching_claim(pid) is None]
    open_paths = open_file_paths(unclaimed_pids) if unclaimed_pids else {}

    def _proc_session_dir(pid: int) -> str:
        env = envs.get(pid) or {}
        raw = env.get(PI_SESSION_DIR_ENV) or _flag_value(cmdlines.get(pid) or "", ("--session-dir",))
        return normalize_session_dir(raw or "")

    session_dirs = {
        pid: directory
        for pid, directory in ((_pid, _proc_session_dir(_pid)) for _pid, _cwd in tui_procs)
        if directory
    }
    # 只有宿主隔离目录是一对一属主（由扩展判定）；恢复旧文件时 --session-dir
    # 可能指向 Pi 默认 cwd 堆，那里挤着别人的 jsonl，不能按「目录最新一条」绑。
    def _is_exclusive_dir(directory: str) -> bool:
        if host is not None and host.is_isolation_dir is not None:
            try:
                return bool(host.is_isolation_dir(directory))
            except Exception:  # noqa: BLE001 — a host callback must never break a scan
                return False
        return False

    exclusive_dirs = {
        pid: directory
        for pid, directory in session_dirs.items()
        if _is_exclusive_dir(directory)
    }
    owned_dirs = set(exclusive_dirs.values())
    session_dir_pids = set(exclusive_dirs)

    bound_pids: set[int] = set()
    # 没被任何启动证据钉住的裸 TUI 进程：它们的新会话只能靠 cwd 配对（规则 7/8）
    # 绑定，是同目录新落盘会话的天然属主；相关性/空闲认领不得抢它们的目标。
    free_procs = {
        pid for pid, _cwd in tui_procs
        if pid not in _pid_session_override
        and pid not in session_dirs
        and not _cmdline_pins_session(cmdlines.get(pid) or "")
        and not host_session_ident(envs.get(pid) or {}, host)
    }

    def bind_by_id_or_path(pid: int, value: str) -> dict | None:
        text = str(value or "").strip()
        if not text:
            return None
        session = None
        if text in by_id:
            session = by_id[text]
        else:
            try:
                real = os.path.realpath(os.path.expanduser(text))
            except OSError:
                real = text
            session = by_path.get(real)
            if session is None:
                file_id = _session_id_from_path(text)
                if file_id and file_id in by_id:
                    session = by_id[file_id]
            if session is None:
                matches = [item for item_id, item in by_id.items() if item_id.startswith(text)]
                if len(matches) == 1:
                    session = matches[0]
        if session is None:
            return None
        if session.get("live") and session.get("pid") != pid:
            return None
        _mark_live(session, pid)
        return session

    def bind_and_stop(
        pid: int, session: dict | None, *, remember: bool = False, source: str = "",
    ) -> None:
        if remember and session is not None:
            _remember_live_session(pid, str(session.get("id") or ""), starts.get(pid), live_map)
        bound_pids.add(pid)

    def rebind_to(pid: int, session: dict) -> None:
        for item in sessions:
            if item.get("pid") == pid and item is not session:
                item["live"] = False
                item["pid"] = None
        session["live"] = True
        session["pid"] = pid
        bind_and_stop(pid, session, remember=True, source="follow")

    def bind_open_jsonl(pid: int) -> bool:
        directory = session_dirs.get(pid)
        for path in open_paths.get(pid) or []:
            if directory:
                opened_dir = session_file_dir(path)
                if opened_dir != directory:
                    continue
            session = bind_by_id_or_path(pid, path)
            if session is not None:
                bind_and_stop(pid, session, remember=True, source="open")
                return True
        return False

    def bind_session_dir(pid: int) -> bool:
        """宿主隔离目录：这个进程只能认该目录里的 jsonl，live 钉最新一条。"""
        directory = exclusive_dirs.get(pid)
        if not directory:
            return False
        candidates = [
            session for session in sessions
            if session_file_dir(str(session.get("path") or "")) == directory
            and not (session.get("live") and session.get("pid") not in (None, pid))
        ]
        bound_pids.add(pid)
        if not candidates:
            return True
        session = max(
            candidates,
            key=lambda item: float(item.get("file_mtime") or item.get("mtime") or 0),
        )
        for item in sessions:
            if item.get("pid") == pid and item is not session:
                item["live"] = False
                item["pid"] = None
        session["live"] = True
        session["pid"] = pid
        return True

    def bind_exact(pid: int) -> None:
        env_instance = (
            str((envs.get(pid) or {}).get(instance_key) or "").strip() if instance_key else ""
        )
        claim = _matching_claim(pid)
        if claim is not None:
            session = bind_by_id_or_path(pid, _claim_session_ref(claim))
            if session is None:
                # header id 与 claim 会话标识对不上时（占位 ident vs uuid），
                # 精确路径仍是正向证据，不能只查 by_id 然后把 pid 钉死不绑。
                session = bind_by_id_or_path(pid, _claim_session_path(claim))
            if session is not None:
                _remember_live_session(pid, str(session.get("id") or ""), starts.get(pid), live_map)
            # claim 指向的会话尚未落盘或不在扫描窗口：保持 provisional，
            # 绝不回落到 cwd/mtime 猜测。
            bound_pids.add(pid)
            return
        if bind_open_jsonl(pid):
            return
        if bind_session_dir(pid):
            return
        override_id = _pid_session_override.get(pid)
        if override_id and override_id in by_id:
            if not _switch_target_possible(pid, override_id, created_ts, starts):
                # 目标会话比进程还早创建，不可能是进程内切换：坏记忆剔除后走
                # 启动旗标 / 环境变量等更硬的证据。
                _pid_session_override.pop(pid, None)
            else:
                session = by_id[override_id]
                if session.get("live") and session.get("pid") != pid:
                    _pid_session_override.pop(pid, None)
                elif (
                    (_cmdline_pins_session(cmdlines.get(pid) or "")
                     or host_session_ident(envs.get(pid) or {}, host))
                    and _pending_owner_exists(
                        session, tui_procs, starts, created_ts, free_procs,
                        {item.get("pid") for item in sessions if item.get("pid")},
                    )
                ):
                    # 本进程带着 --session / --session-id / 宿主 env 硬证据，而记忆
                    # 指向的会话另有更可能的属主（还在跑、未被任何启动证据钉住的
                    # 裸 pi）：这份记忆多半是相关性/空闲认领抢来的，剔除（含磁盘）
                    # 后走硬证据。
                    _forget_live_session(pid, live_map)
                else:
                    _mark_live(session, pid)
                    bind_and_stop(pid, session, source="override")
                    return
        cmdline = cmdlines.get(pid) or ""
        session_arg = _flag_value(cmdline, ("--session",))
        if session_arg:
            bind_and_stop(pid, bind_by_id_or_path(pid, session_arg), source="session")
            return
        session_id_arg = _flag_value(cmdline, ("--session-id",))
        if session_id_arg:
            session = by_id.get(session_id_arg)
            if session is not None:
                _mark_live(session, pid)
            bind_and_stop(pid, session, source="session-id")
            return
        ident = host_session_ident(envs.get(pid) or {}, host)
        if ident in by_id:
            session = by_id[ident]
            _mark_live(session, pid)
            bind_and_stop(pid, session, source="env")
            return
        if ident or env_instance:
            # 宿主占位 ident 尚未落盘、不在本轮扫描窗口，或身份扩展没给出
            # 有效 claim：宁可未关联/provisional，不要回落到 cwd 配对。
            bound_pids.add(pid)

    for pid, _cwd in tui_procs:
        bind_exact(pid)

    _follow_switched_sessions(
        sessions, tui_procs, created_ts, starts, free_procs, rebind_to,
        session_dir_pids=session_dir_pids,
        owned_dirs=owned_dirs,
    )

    remaining = [(pid, cwd) for pid, cwd in tui_procs if pid not in bound_pids]
    if not remaining:
        return

    continue_by_cwd: dict[str, list[int]] = {}
    unmatched: list[tuple[int, str, float]] = []
    for pid, cwd in remaining:
        cmdline = cmdlines.get(pid) or ""
        if _is_continue_cmdline(cmdline):
            continue_by_cwd.setdefault(cwd, []).append(pid)
            continue
        started = starts.get(pid)
        if started is None:
            continue
        unmatched.append((pid, cwd, started))

    unbound_by_cwd: dict[str, list[dict]] = {}
    for session in sessions:
        if session.get("live"):
            continue
        cwd = session.get("cwd") or ""
        if not cwd:
            continue
        try:
            real = os.path.realpath(cwd)
        except OSError:
            real = cwd
        unbound_by_cwd.setdefault(real, []).append(session)

    for cwd, pids in continue_by_cwd.items():
        candidates = unbound_by_cwd.get(cwd) or []
        candidates.sort(key=lambda item: item.get("mtime") or 0, reverse=True)
        for pid, session in zip(pids, candidates, strict=False):
            if _mark_live(session, pid):
                bound_pids.add(pid)

    unbound_by_cwd = {
        cwd: [item for item in items if not item.get("live")]
        for cwd, items in unbound_by_cwd.items()
    }
    procs_by_cwd: dict[str, list[tuple[int, float]]] = {}
    for pid, cwd, started in unmatched:
        if pid in bound_pids:
            continue
        procs_by_cwd.setdefault(cwd, []).append((pid, started))

    for cwd, items in unbound_by_cwd.items():
        procs = procs_by_cwd.get(cwd) or []
        if not procs:
            continue
        used: set[int] = set()
        items.sort(key=lambda item: created_ts.get(str(item.get("id") or ""), 0.0))
        for session in items:
            created = created_ts.get(str(session.get("id") or ""), 0.0)
            if created <= 0:
                continue
            eligible = [
                (pid, started) for pid, started in procs
                if pid not in used and started <= created + _CREATE_AFTER_START_SLACK
            ]
            if not eligible:
                continue
            pid, _started = max(eligible, key=lambda item: item[1])
            if _mark_live(session, pid):
                used.add(pid)
