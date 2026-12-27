"""Cross-process per-session locking and short-window duplicate suppression."""

from __future__ import annotations

import fcntl
import hashlib
import json
import os
import time
from pathlib import Path

from . import config
from .util import ensure_state_dir


class LockBusy(RuntimeError):
    pass


class SessionLock:
    """flock on <state>/locks/<session>.lock. Cross-process because cc-connect may
    hold several ACP child processes (one per session, plus list probes)."""

    def __init__(self, key: str):
        self.key = key
        self.fd: int | None = None

    def __enter__(self) -> "SessionLock":
        locks = ensure_state_dir() / "locks"
        locks.mkdir(parents=True, exist_ok=True, mode=0o700)
        safe = "".join(c for c in self.key if c.isalnum() or c in "-_")
        path = locks / f"{safe}.lock"
        fd = os.open(path, os.O_CREAT | os.O_RDWR, 0o600)
        try:
            fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            os.close(fd)
            raise LockBusy(self.key) from None
        self.fd = fd
        return self

    def __exit__(self, *exc) -> None:
        if self.fd is not None:
            try:
                fcntl.flock(self.fd, fcntl.LOCK_UN)
            finally:
                os.close(self.fd)
                self.fd = None


def prompt_hash(session_id: str, text: str) -> str:
    return hashlib.sha256(f"{session_id}\n{text}".encode("utf-8")).hexdigest()[:32]


def _recent_path() -> Path:
    return ensure_state_dir() / "recent.json"


def _with_dedup_lock(fn):
    fd = os.open(ensure_state_dir() / "dedup.lock", os.O_CREAT | os.O_RDWR, 0o600)
    try:
        fcntl.flock(fd, fcntl.LOCK_EX)
        return fn()
    finally:
        fcntl.flock(fd, fcntl.LOCK_UN)
        os.close(fd)


def _load_recent() -> list[dict]:
    try:
        with open(_recent_path(), "r", encoding="utf-8") as f:
            data = json.load(f)
        return [x for x in data if isinstance(x, dict)] if isinstance(data, list) else []
    except (OSError, json.JSONDecodeError):
        return []


def _save_recent(items: list[dict]) -> None:
    p = _recent_path()
    tmp = p.with_suffix(".tmp")
    with open(tmp, "w", encoding="utf-8") as f:
        json.dump(items, f)
    os.chmod(tmp, 0o600)
    os.replace(tmp, p)


def _pruned(items: list[dict], now: float) -> list[dict]:
    return [x for x in items if now - float(x.get("ts", 0)) <= config.DEDUP_WINDOW]


def is_duplicate(h: str) -> bool:
    def _check() -> bool:
        raw = _load_recent()
        items = _pruned(raw, time.time())
        if items != raw:
            _save_recent(items)
        return any(x.get("h") == h for x in items)

    return _with_dedup_lock(_check)


def remember(h: str) -> None:
    def _add() -> None:
        now = time.time()
        items = _pruned(_load_recent(), now)
        items.append({"h": h, "ts": now})
        _save_recent(items)

    _with_dedup_lock(_add)


def journal_write(rec: dict) -> None:
    """Append-only journal of control actions (no prompt text, only length/hash)."""
    try:
        with open(ensure_state_dir() / "journal.jsonl", "a", encoding="utf-8") as f:
            f.write(json.dumps({"ts": time.time(), **rec}, ensure_ascii=False) + "\n")
    except OSError:
        pass
