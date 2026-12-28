"""Read Claude Code transcript JSONL (structured replies, no TUI parsing).

Two access patterns, both bounded by `_MAX_TAIL_BYTES`:
  - `read_from(path, offset)`: parse complete lines appended after a captured
    size (used while a turn is running; a turn only touches new bytes).
  - `_iter_records_reverse(path)`: yield records newest-first in 64 KB chunks
    (used for "last reply" / /read; stops at the first match instead of
    parsing the whole tail).
"""

from __future__ import annotations

import json
import os

_MAX_TAIL_BYTES = 2 * 1024 * 1024
_CHUNK = 64 * 1024
_RECENT_TASK_MAX_BYTES = 256 * 1024

EMPTY_SUMMARY = "（最近没有可显示的对话记录）"


def size(path: str) -> int:
    try:
        return os.path.getsize(path)
    except OSError:
        return 0


def read_from(path: str, offset: int) -> tuple[list[dict], int]:
    """Parse complete JSONL records appended after byte `offset`.

    Returns (entries, new_offset). A trailing partial line (the writer mid-flush)
    is left unconsumed so the next call sees it whole. A shrunk file (rotated or
    rewritten) restarts from 0.
    """
    try:
        st = os.path.getsize(path)
    except OSError:
        return [], offset
    if st < offset:
        offset = 0
    if st == offset:
        return [], offset
    try:
        with open(path, "rb") as f:
            f.seek(offset)
            data = f.read(st - offset)
    except OSError:
        return [], offset
    end = data.rfind(b"\n")
    if end < 0:
        return [], offset
    complete = data[: end + 1]
    new_offset = offset + len(complete)
    entries: list[dict] = []
    for line in complete.splitlines():
        line = line.strip()
        if not line:
            continue
        try:
            rec = json.loads(line)
        except json.JSONDecodeError:
            continue
        if isinstance(rec, dict):
            entries.append(rec)
    return entries, new_offset


def _iter_records_reverse(path: str, chunk: int = _CHUNK, max_bytes: int = _MAX_TAIL_BYTES):
    """Yield parsed JSON records from the end of the file backwards.

    Reads at most `max_bytes` from EOF. A record larger than `chunk` is carried
    across chunks until its start (a newline or byte 0) is reached.
    """
    try:
        f = open(path, "rb")
    except OSError:
        return
    with f:
        try:
            f.seek(0, 2)
            pos = f.tell()
        except OSError:
            return
        end = pos
        buf = b""
        while pos > 0:
            remaining = max_bytes - (end - pos)
            if remaining <= 0:
                return
            n = min(chunk, pos, remaining)
            pos -= n
            try:
                f.seek(pos)
                buf = f.read(n) + buf
            except OSError:
                return
            lines = buf.split(b"\n")
            # lines[0] is incomplete unless we reached byte 0 (or hit a newline later)
            complete = lines if pos == 0 else lines[1:]
            for ln in reversed(complete):
                ln = ln.strip()
                if not ln:
                    continue
                try:
                    rec = json.loads(ln)
                except json.JSONDecodeError:
                    continue
                if isinstance(rec, dict):
                    yield rec
            buf = b"" if pos == 0 else lines[0]


def _assistant_text(msg: dict) -> str:
    content = msg.get("content")
    if isinstance(content, str):
        return content.strip()
    if not isinstance(content, list):
        return ""
    parts: list[str] = []
    for block in content:
        if isinstance(block, dict) and block.get("type") == "text":
            t = (block.get("text") or "").strip()
            if t:
                parts.append(t)
    return "\n\n".join(parts)


def _user_text(entry: dict) -> str:
    msg = entry.get("message")
    if not isinstance(msg, dict):
        return ""
    content = msg.get("content")
    if isinstance(content, str):
        return content.strip()
    if isinstance(content, list):
        parts = []
        for block in content:
            if isinstance(block, dict) and block.get("type") == "text":
                t = (block.get("text") or "").strip()
                if t:
                    parts.append(t)
        return "\n".join(parts).strip()
    return ""


def _is_injected(text: str) -> bool:
    """System-injected user-role text (not something a person typed)."""
    return text.startswith("<") or text.startswith("[Request interrupted")


def last_final(entries: list[dict]) -> tuple[str, str]:
    """(uuid, text) of the last completed assistant answer among `entries`."""
    for entry in reversed(entries):
        if entry.get("type") != "assistant" or entry.get("isSidechain"):
            continue
        msg = entry.get("message")
        if not isinstance(msg, dict) or msg.get("stop_reason") != "end_turn":
            continue
        text = _assistant_text(msg)
        if not text:
            continue  # e.g. thinking-only end_turn entry; keep looking back
        return str(entry.get("uuid") or ""), text
    return "", ""


def last_final_text(path: str) -> tuple[str, str]:
    for entry in _iter_records_reverse(path):
        if entry.get("type") != "assistant" or entry.get("isSidechain"):
            continue
        msg = entry.get("message")
        if not isinstance(msg, dict) or msg.get("stop_reason") != "end_turn":
            continue
        text = _assistant_text(msg)
        if not text:
            continue
        return str(entry.get("uuid") or ""), text
    return "", ""


def last_user_text_in(entries: list[dict]) -> str:
    """The last real user prompt in `entries` (skips injected text and tool_result)."""
    for entry in reversed(entries):
        if entry.get("type") != "user" or entry.get("isSidechain"):
            continue
        txt = _user_text(entry)
        if txt and not _is_injected(txt):
            return txt
    return ""


def last_user_text(path: str) -> str:
    for entry in _iter_records_reverse(path):
        if entry.get("type") != "user" or entry.get("isSidechain"):
            continue
        txt = _user_text(entry)
        if txt and not _is_injected(txt):
            return txt
    return ""


def recent_task(path: str, max_chars: int = 24) -> str:
    """Short one-line hint from the last real user prompt, for the session list.

    Bounded to the transcript tail (256 KiB) so /list stays cheap on long
    conversations. Returns "" when nothing suitable is found; callers must not
    invent a summary.
    """
    if not path or max_chars <= 0:
        return ""
    for entry in _iter_records_reverse(path, max_bytes=_RECENT_TASK_MAX_BYTES):
        if entry.get("type") != "user" or entry.get("isSidechain"):
            continue
        txt = _user_text(entry)
        if not txt or _is_injected(txt):
            continue
        if txt.startswith("[Image:") or txt.startswith("[File:"):
            continue
        txt = " ".join(txt.split())
        if not txt:
            continue
        if len(txt) > max_chars:
            if max_chars == 1:
                return "…"
            txt = txt[: max_chars - 1].rstrip() + "…"
        return txt
    return ""


def summary_with_count(path: str, n: int = 8, max_chars: int = 800) -> tuple[int, str]:
    """(item_count, text) — count drives the header, so it must not depend on
    how many blank lines the assistant text itself contains."""
    items: list[tuple[str, str]] = []
    for entry in _iter_records_reverse(path):
        if entry.get("isSidechain"):
            continue
        t = entry.get("type")
        if t == "assistant":
            msg = entry.get("message")
            if not isinstance(msg, dict):
                continue
            txt = _assistant_text(msg)
            if txt:
                items.append(("Claude", txt))
        elif t == "user":
            txt = _user_text(entry)
            if txt and not _is_injected(txt):
                items.append(("你", txt))
        if len(items) >= n:
            break
    items.reverse()
    if not items:
        return 0, EMPTY_SUMMARY
    lines: list[str] = []
    for who, txt in items:
        txt = txt.strip()
        if len(txt) > max_chars:
            txt = txt[:max_chars] + "…"
        lines.append(f"{who}：{txt}")
    return len(items), "\n\n".join(lines)


def summary(path: str, n: int = 8, max_chars: int = 800) -> str:
    """Recent human-visible exchange for /read. Reads the transcript, not the screen."""
    return summary_with_count(path, n, max_chars)[1]
