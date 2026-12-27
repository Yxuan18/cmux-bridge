"""Subprocess and logging helpers. No shell, ever: every call is an argv list."""

from __future__ import annotations

import json
import os
import subprocess
import threading
import time
from pathlib import Path

from . import config

_log_lock = threading.Lock()


def ensure_state_dir() -> Path:
    d = config.STATE_DIR
    d.mkdir(parents=True, exist_ok=True, mode=0o700)
    try:
        os.chmod(d, 0o700)
    except OSError:
        pass
    return d


def log_event(event: str, **fields) -> None:
    """Append one JSON line to bridge.log. Never raises: logging must not break control."""
    try:
        d = ensure_state_dir()
        rec = {"ts": time.strftime("%Y-%m-%dT%H:%M:%S%z"), "event": event, **fields}
        line = json.dumps(rec, ensure_ascii=False)
        with _log_lock:
            path = d / "bridge.log"
            created = not path.exists()
            with open(path, "a", encoding="utf-8") as f:
                f.write(line + "\n")
            if created:
                try:
                    os.chmod(path, 0o600)
                except OSError:
                    pass
    except OSError:
        pass


def run(argv: list[str], *, timeout: float | None = None, input_text: str | None = None) -> subprocess.CompletedProcess:
    """Run argv with shell=False. Caller handles TimeoutExpired / OSError."""
    return subprocess.run(
        argv,
        input=input_text,
        capture_output=True,
        text=True,
        timeout=timeout,
        shell=False,
        check=False,
    )
