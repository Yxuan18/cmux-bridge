"""Paths, timeouts, and tunables. Everything overridable by environment for tests.

Mutable settings can also live in a bridge-owned TOML file (default
~/.config/cmux-bridge/config.toml, or CMUX_BRIDGE_CONFIG). That file is
re-read at request boundaries; precedence is file > environment > default.
An invalid file is rejected as a whole and the last valid values stay active.
"""

from __future__ import annotations

import math
import os
import shutil
import threading
import tomllib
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


def _config_file_from_env() -> Path | None:
    raw = os.environ.get("CMUX_BRIDGE_CONFIG")
    if raw is not None:
        raw = raw.strip()
        return Path(raw) if raw else None
    xdg = os.environ.get("XDG_CONFIG_HOME", "").strip()
    base = Path(xdg) if xdg else Path.home() / ".config"
    return base / "cmux-bridge" / "config.toml"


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
# When to append a one-line session identity to a successful reply:
# changed (after switch/resume) | always | off.
REPLY_TAG_DEFAULT = "changed"
_VALID_REPLY_TAG = ("changed", "always", "off")
_reply_tag_env = os.environ.get("CMUX_BRIDGE_REPLY_TAG", "").strip().lower()
REPLY_TAG = _reply_tag_env if _reply_tag_env in _VALID_REPLY_TAG else REPLY_TAG_DEFAULT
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

# Optional bridge-owned config file (hot-read; never contains secrets).
CONFIG_FILE: Path | None = _config_file_from_env()
# The executable to watch for a new build (Rust binary; None in Python tests).
SELF_PATH: str | None = os.environ.get("CMUX_BRIDGE_SELF_PATH", "").strip() or None

_STR_KEYS = {
    "spawn_name": "SPAWN_NAME",
    "spawn_command": "SPAWN_COMMAND",
}
_NUM_KEYS = {
    "spawn_timeout": "SPAWN_TIMEOUT",
    "spawn_poll": "SPAWN_POLL",
    "cs_timeout": "CS_TIMEOUT",
    "ack_timeout": "ACK_TIMEOUT",
    "turn_timeout": "TURN_TIMEOUT",
    "hookless_poll": "HOOKLESS_POLL",
    "dedup_window": "DEDUP_WINDOW",
}
_INT_KEYS = {"read_default": "READ_DEFAULT"}
_ENUM_KEYS = {"reply_tag": "REPLY_TAG"}
_ALLOWED_KEYS = {"spawn_cwd", *_STR_KEYS, *_NUM_KEYS, *_INT_KEYS, *_ENUM_KEYS}
_ATTRS = {"SPAWN_CWD", *_STR_KEYS.values(), *_NUM_KEYS.values(), *_INT_KEYS.values(), *_ENUM_KEYS.values()}
_BASE = {name: globals()[name] for name in _ATTRS}

_lock = threading.RLock()
_last_stamp: tuple | None = None
_last_error: str | None = None


def _apply_pairs(data: dict) -> dict:
    if not isinstance(data, dict):
        raise ValueError("配置文件顶层必须是 key = value")
    next_vals = dict(_BASE)
    for key, val in data.items():
        if key not in _ALLOWED_KEYS:
            raise ValueError(f"未知配置项: {key}")
        if key == "spawn_cwd":
            if not isinstance(val, str):
                raise ValueError("spawn_cwd 必须是字符串")
            t = val.strip()
            if not t:
                next_vals["SPAWN_CWD"] = None
            else:
                if not os.path.isabs(t):
                    raise ValueError(f"spawn_cwd 必须是绝对路径: {t}")
                if not os.path.isdir(t):
                    raise ValueError(f"spawn_cwd 不是已存在的目录: {t}")
                next_vals["SPAWN_CWD"] = t
        elif key in _STR_KEYS:
            if not isinstance(val, str) or not val.strip():
                raise ValueError(f"{key} 必须是非空字符串")
            next_vals[_STR_KEYS[key]] = val.strip()
        elif key in _INT_KEYS:
            if isinstance(val, bool) or not isinstance(val, int):
                raise ValueError(f"{key} 必须是整数")
            if not 1 <= val <= 50:
                raise ValueError(f"{key} 必须在 1..50 之间")
            next_vals[_INT_KEYS[key]] = val
        elif key in _ENUM_KEYS:
            if not isinstance(val, str) or val.strip().lower() not in _VALID_REPLY_TAG:
                raise ValueError(f"{key} 必须是 changed/always/off")
            next_vals[_ENUM_KEYS[key]] = val.strip().lower()
        else:
            if isinstance(val, bool) or not isinstance(val, (int, float)):
                raise ValueError(f"{key} 必须是数字")
            f = float(val)
            if not math.isfinite(f):
                raise ValueError(f"{key} 必须是有限数字")
            if key == "dedup_window":
                if f < 0:
                    raise ValueError("dedup_window 不能为负")
            elif f <= 0:
                raise ValueError(f"{key} 必须大于 0")
            next_vals[_NUM_KEYS[key]] = f
    return next_vals


def _set_values(values: dict) -> None:
    g = globals()
    for attr, val in values.items():
        g[attr] = val


def refresh() -> tuple[bool, str | None]:
    """Re-read CONFIG_FILE if its stamp changed.

    Returns (changed, error). On error the previous values stay active; the
    same error is only reported once until the file changes again.
    """
    global _last_stamp, _last_error
    with _lock:
        if CONFIG_FILE is None:
            return False, None
        try:
            st = os.stat(CONFIG_FILE)
        except OSError:
            # Missing/removed file: keep the last valid values (and env base).
            return False, None
        stamp = (st.st_dev, st.st_ino, st.st_mtime_ns, st.st_size)
        if stamp == _last_stamp:
            return False, None
        _last_stamp = stamp
        try:
            with open(CONFIG_FILE, "rb") as f:
                data = tomllib.loads(f.read().decode("utf-8"))
            next_vals = _apply_pairs(data)
        except Exception as e:
            err = str(e) or type(e).__name__
            if err != _last_error:
                _last_error = err
                return False, err
            return False, None
        current = {name: globals()[name] for name in _ATTRS}
        changed = any(current[k] != next_vals[k] for k in _ATTRS)
        _set_values(next_vals)
        _last_error = None
        return changed, None
