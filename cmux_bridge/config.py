"""Paths, timeouts, and tunables. Everything overridable by environment for tests."""

from __future__ import annotations

import os
import shutil
from pathlib import Path


def _find_cmux() -> str:
    env = os.environ.get("CMUX_BRIDGE_CMUX_BIN", "").strip()
    if env:
        return env
    # cc-connect may spawn us with a minimal PATH (launchd), so prefer the
    # bundled app binary when present.
    bundled = "/Applications/cmux.app/Contents/Resources/bin/cmux"
    if os.path.exists(bundled):
        return bundled
    return shutil.which("cmux") or "cmux"


CMUX_BIN = _find_cmux()
STATE_DIR = Path(
    os.environ.get("CMUX_BRIDGE_STATE_DIR", os.path.expanduser("~/.local/state/cmux-bridge"))
)
# One cmux CLI call must answer within this; a hung socket should fail loudly.
CS_TIMEOUT = float(os.environ.get("CMUX_BRIDGE_CS_TIMEOUT", "20"))
# After paste, how long to wait for the UserPromptSubmit hook before calling it unconfirmed.
ACK_TIMEOUT = float(os.environ.get("CMUX_BRIDGE_ACK_TIMEOUT", "15"))
# Max wait for one turn to finish.
TURN_TIMEOUT = float(os.environ.get("CMUX_BRIDGE_TURN_TIMEOUT", "1800"))
# Re-check interval while waiting on a session that reports no hook lifecycle
# (launched outside the cmux wrapper): transcript appends still wake us via
# kqueue, but a pending confirmation dialog shows only in input_state.
HOOKLESS_POLL = float(os.environ.get("CMUX_BRIDGE_HOOKLESS_POLL", "2"))
# Same prompt to the same session inside this window is treated as a duplicate.
DEDUP_WINDOW = float(os.environ.get("CMUX_BRIDGE_DEDUP_WINDOW", "30"))
# How many recent transcript entries /read returns by default.
READ_DEFAULT = int(os.environ.get("CMUX_BRIDGE_READ_DEFAULT", "5"))
# Working directory for sessions created by ACP session/new (falls back to params.cwd).
SPAWN_CWD = os.environ.get("CMUX_BRIDGE_SPAWN_CWD", "").strip() or None
# Workspace name passed to `cmux new-workspace --name`.
SPAWN_NAME = os.environ.get("CMUX_BRIDGE_SPAWN_NAME", "").strip() or "新会话"
# Command passed to `cmux new-workspace --command`.
SPAWN_COMMAND = os.environ.get("CMUX_BRIDGE_SPAWN_COMMAND", "").strip() or "claude --dangerously-skip-permissions"
# How long to wait for the new Claude Code session to appear and become idle.
SPAWN_TIMEOUT = float(os.environ.get("CMUX_BRIDGE_SPAWN_TIMEOUT", "25"))
# Poll interval while waiting for the new session.
SPAWN_POLL = float(os.environ.get("CMUX_BRIDGE_SPAWN_POLL", "0.25"))
