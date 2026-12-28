"""Discover live Claude Code sessions inside cmux.

Liveness is decided by cross-checking, never by a single field:
  - cmux sessions list record (agent == claude, active_for_surface)
  - OS: os.kill(pid, 0) and ps comm basename starts with "claude"
  - surface.input_state RPC: agent flag + state + lifecycle; a gone surface
    answers `not_found` (measured), which also proves the surface exists
"""

from __future__ import annotations

import datetime
import json
import os
import re
import subprocess
import time
from concurrent.futures import ThreadPoolExecutor
from dataclasses import dataclass, replace

from . import config, transcript
from .util import run

_UUID_RE = re.compile(r"^[0-9A-Fa-f]{8}-[0-9A-Fa-f]{4}-[0-9A-Fa-f]{4}-[0-9A-Fa-f]{4}-[0-9A-Fa-f]{12}$")

# A small badge in front of the state word, so the list is scannable on a phone.
_STATE_BADGE = {
    "正在运行": "⏳",
    "等待输入": "💤",
    "等待确认": "❗",
    "有草稿": "✏️",
    "未知": "❔",
}


def state_label(state: str) -> str:
    badge = _STATE_BADGE.get(state, "")
    return f"{badge} {state}" if badge else state


class CmuxError(RuntimeError):
    pass


@dataclass(frozen=True)
class LiveSession:
    session_id: str
    surface_id: str
    workspace_id: str
    cwd: str
    name: str
    state: str
    pid: int
    updated_at: float
    updated_at_iso: str
    transcript_path: str
    hook_lifecycle: str = ""

    def _with_recent(self, base: str, budget: int) -> str:
        # cc-connect renders session/list titles in Feishu list cards and
        # truncates them at 40 runes; keep the recent-task hint within that.
        remaining = budget - len(base) - 3
        if remaining < 4 or not self.transcript_path:
            return base
        rec = transcript.recent_task(self.transcript_path, remaining)
        return f"{base} · {rec}" if rec else base

    @property
    def title(self) -> str:
        return self._with_recent(f"{self.name} · {state_label(self.state)}", 40)

    @property
    def label(self) -> str:
        return self._with_recent(self.name, 32)


@dataclass(frozen=True)
class Lookup:
    """Result of looking up one session by id."""

    live: LiveSession | None
    ist: dict | None = None
    status: str = "ok"  # "ok" | "gone" | "error" (input_state unreadable)


def valid_uuid(v: str | None) -> bool:
    return bool(v) and bool(_UUID_RE.match(v))


def _cmux_json(args: list[str], timeout: float | None = None):
    try:
        cp = run([config.CMUX_BIN, *args], timeout=timeout or config.CS_TIMEOUT)
    except subprocess.TimeoutExpired as e:
        raise CmuxError(f"cmux {args[0]}: timed out after {e.timeout}s") from e
    except OSError as e:
        raise CmuxError(f"cmux {args[0]}: {e}") from e
    if cp.returncode != 0:
        err = (cp.stderr or cp.stdout or "").strip().splitlines()
        raise CmuxError(f"cmux {args[0]} rc={cp.returncode}: {err[0] if err else ''}")
    try:
        return json.loads(cp.stdout or "null")
    except json.JSONDecodeError as e:
        raise CmuxError(f"cmux {args[0]}: invalid JSON: {e}") from e


def pid_alive(pid: int) -> bool:
    if not isinstance(pid, int) or pid <= 0:
        return False
    try:
        os.kill(pid, 0)
    except ProcessLookupError:
        return False
    except PermissionError:
        return True  # exists, owned by someone else
    except OSError:
        return False
    return True


def _comm_is_claude(comm: str) -> bool:
    comm = (comm or "").strip()
    if not comm:
        return False
    return os.path.basename(comm.split()[0]).startswith("claude")


def process_comm(pid: int) -> str:
    try:
        cp = run(["ps", "-o", "comm=", "-p", str(pid)], timeout=5)
    except (subprocess.TimeoutExpired, OSError):
        return ""
    if cp.returncode != 0:
        return ""
    return (cp.stdout or "").strip()


def is_claude_process(pid: int) -> bool:
    return _comm_is_claude(process_comm(pid))


def claude_pids(pids: list[int]) -> set[int]:
    """Which of `pids` are claude processes.

    Measured on macOS (2026-12-27): `ps -p a,b,c` costs ~57 ms (it walks the
    whole process table) while `ps -p <pid>` costs ~2.5 ms, and `ps -p` with a
    missing pid fails the entire call — so ask per pid, in parallel.
    """
    if not pids:
        return set()
    if len(pids) == 1:
        return {pids[0]} if is_claude_process(pids[0]) else set()
    with ThreadPoolExecutor(max_workers=min(len(pids), 8)) as ex:
        oks = list(ex.map(is_claude_process, pids))
    return {p for p, ok in zip(pids, oks) if ok}


def list_claude_records() -> list[dict]:
    data = _cmux_json(["sessions", "list", "--all", "--json"])
    if not isinstance(data, dict):
        raise CmuxError("sessions list: unexpected payload")
    sessions = data.get("sessions")
    if not isinstance(sessions, list):
        return []
    return [r for r in sessions if isinstance(r, dict) and r.get("agent") == "claude"]


def input_state_detail(surface_id: str) -> tuple[dict | None, str]:
    """`surface.input_state` RPC → (payload | None, status).

    status: "ok" | "not_found" (surface is gone) | "error" (timeout, bad JSON,
    socket problem). The parameter MUST be `surface_id`; passing `surface` is
    silently ignored and answers for the caller's own surface (measured
    2026-12-27).
    """
    if not valid_uuid(surface_id):
        return None, "error"
    try:
        data = _cmux_json(["rpc", "surface.input_state", json.dumps({"surface_id": surface_id})])
    except CmuxError as e:
        return None, ("not_found" if "not_found" in str(e) else "error")
    if isinstance(data, dict) and "state" in data and data.get("surface_id") == surface_id:
        return data, "ok"
    return None, "error"


def input_state(surface_id: str) -> dict | None:
    """surface.input_state RPC, or None when it cannot be read."""
    return input_state_detail(surface_id)[0]


def compute_state(hook_lifecycle: str, ist: dict | None) -> str:
    """State shown to the phone. Contradictions are 'unknown', never rounded off.

    `ist` is surface.input_state for the target surface:
      state: empty | draft | dialog | unknown (screen scan; a plain shell is unknown)
      lifecycle: running | idle | needsInput | unknown (agent lifecycle report)
    `hook_lifecycle` is agent_lifecycle from cmux sessions list (hook record).

    Measured quirks (2026-12-27):
      - after an Esc interrupt the hook record stays needsInput while
        input_state.lifecycle stays running and the screen is back at the prompt;
      - a claude launched outside the cmux wrapper has no lifecycle report:
        input_state.lifecycle=unknown, agent=false, hook record frozen at SessionStart.
    """
    if not isinstance(ist, dict):
        return "未知"
    st = ist.get("state")
    lc = ist.get("lifecycle")
    if st == "dialog" or lc == "needsInput":
        return "等待确认"
    if st == "draft":
        return "有草稿"
    if st != "empty":
        return "未知"
    if lc == "running":
        if hook_lifecycle == "needsInput":
            return "未知"  # post-Esc split-brain
        return "正在运行"
    if lc == "idle":
        if hook_lifecycle == "needsInput":
            return "未知"
        return "等待输入"
    if lc == "unknown":
        # no lifecycle report from cmux -> fall back to the hook record
        if hook_lifecycle == "idle":
            return "等待输入"
        if hook_lifecycle == "running":
            return "正在运行"
        return "未知"
    return "未知"


def _updated_unix(rec: dict) -> float:
    v = rec.get("updated_at_unix")
    if isinstance(v, (int, float)) and v > 0:
        return float(v)
    return time.time()


def _local_iso(ts: float) -> str:
    """Local time with offset. cc-connect formats this string as-is (Go Format),
    so sending UTC ("Z") showed 05:31 on a phone at 13:31 local time."""
    return datetime.datetime.fromtimestamp(ts).astimezone().isoformat(timespec="seconds")


def _record_to_live(rec: dict, ist: dict | None) -> LiveSession:
    cwd = rec.get("cwd") or rec.get("launch_working_directory") or ""
    hook_lifecycle = rec.get("agent_lifecycle") or ""
    updated = _updated_unix(rec)
    return LiveSession(
        session_id=rec.get("session_id") or "",
        surface_id=rec.get("surface_id") or "",
        workspace_id=rec.get("workspace_id") or "",
        cwd=cwd,
        name=os.path.basename(cwd.rstrip("/")) or cwd or "?",
        state=compute_state(hook_lifecycle, ist),
        pid=rec.get("pid") or 0,
        updated_at=updated,
        updated_at_iso=_local_iso(updated),
        transcript_path=rec.get("transcript_path") or "",
        hook_lifecycle=hook_lifecycle,
    )


def list_live_sessions(*, with_state: bool = True) -> list[LiveSession]:
    records = list_claude_records()
    cands: list[dict] = []
    for rec in records:
        if not rec.get("active_for_surface"):
            continue
        session_id = rec.get("session_id") or ""
        surface_id = rec.get("surface_id") or ""
        pid = rec.get("pid")
        if not valid_uuid(session_id) or not valid_uuid(surface_id):
            continue
        if not isinstance(pid, int) or not pid_alive(pid):
            continue
        cands.append(rec)
    if not cands:
        return []
    claude = claude_pids([r["pid"] for r in cands])
    cands = [r for r in cands if r["pid"] in claude]
    if not cands:
        return []
    if with_state:
        # each input_state is a ~20 ms CLI spawn; run them side by side
        with ThreadPoolExecutor(max_workers=min(len(cands), 8)) as ex:
            results = list(ex.map(lambda r: input_state_detail(r["surface_id"]), cands))
    else:
        results = [(None, "ok")] * len(cands)
    out: list[LiveSession] = []
    for rec, (ist, st) in zip(cands, results):
        if st == "not_found":
            continue  # surface is gone; the sessions record is stale
        out.append(_record_to_live(rec, ist))
    out.sort(key=lambda s: (s.cwd, s.surface_id))
    return out


def _resolve_spawn_cwd(params_cwd: str) -> str:
    raw = (config.SPAWN_CWD or params_cwd or "").strip()
    if not raw:
        raise CmuxError("new session: cwd is empty")
    if not os.path.isabs(raw):
        raise CmuxError(f"new session: cwd must be absolute: {raw}")
    if not os.path.isdir(raw):
        raise CmuxError(f"new session: cwd is not a directory: {raw}")
    return raw


def spawn_session(params_cwd: str = "") -> LiveSession:
    """Create a new cmux workspace running Claude Code and wait for its session
    to show up as a live, idle session. Used by ACP session/new (Feishu /new)."""
    config.refresh()
    cwd = _resolve_spawn_cwd(params_cwd)
    before = {s.session_id for s in list_live_sessions(with_state=False)}
    argv = [
        config.CMUX_BIN,
        "new-workspace",
        "--name",
        config.SPAWN_NAME,
        "--cwd",
        cwd,
        "--command",
        config.SPAWN_COMMAND,
    ]
    try:
        cp = run(argv, timeout=config.CS_TIMEOUT)
    except subprocess.TimeoutExpired as e:
        raise CmuxError(f"cmux new-workspace: timed out after {e.timeout}s") from e
    except OSError as e:
        raise CmuxError(f"cmux new-workspace: {e}") from e
    if cp.returncode != 0:
        err = (cp.stderr or cp.stdout or "").strip().splitlines()
        raise CmuxError(f"cmux new-workspace rc={cp.returncode}: {err[0] if err else ''}")
    deadline = time.monotonic() + max(0.0, config.SPAWN_TIMEOUT)
    poll = max(0.01, config.SPAWN_POLL)
    found: LiveSession | None = None
    last_err: str | None = None
    while True:
        try:
            live = list_live_sessions()
        except CmuxError as e:
            last_err = str(e)
        else:
            new = [s for s in live if s.session_id not in before]
            matches = [s for s in new if s.cwd == cwd]
            if matches:
                found = matches[0]
            elif new:
                found = new[0]
            if found is not None and found.state == "等待输入":
                return found
        if time.monotonic() >= deadline:
            break
        time.sleep(poll)
    if found is not None:
        return found
    if last_err is not None:
        raise CmuxError(last_err)
    raise CmuxError(f"new session did not appear within {config.SPAWN_TIMEOUT:g}s")


def _revalidate(live: LiveSession) -> Lookup | None:
    """Cheap re-check of an already resolved session. None means "hint stale,
    run the full lookup" (e.g. pid changed) or session gone."""
    if not pid_alive(live.pid) or not is_claude_process(live.pid):
        return None
    ist, st = input_state_detail(live.surface_id)
    if st == "not_found":
        return None
    if st != "ok":
        return Lookup(live, None, "error")
    fresh = replace(live, state=compute_state(live.hook_lifecycle, ist))
    return Lookup(fresh, ist, "ok")


def lookup(session_id: str, *, hint: LiveSession | None = None, with_state: bool = True) -> Lookup:
    """Find one live session by id: one `sessions list`, one `ps`, one RPC.

    `hint` is a recently resolved LiveSession for the same id (from
    session/resume in the same ACP process). It is re-validated with a fresh
    input_state; if that no longer holds the full lookup runs.
    """
    if not valid_uuid(session_id):
        return Lookup(None, None, "gone")
    if hint is not None and hint.session_id == session_id and with_state:
        res = _revalidate(hint)
        if res is not None:
            return res
    matches = [
        r
        for r in list_claude_records()
        if r.get("session_id") == session_id
        and r.get("active_for_surface")
        and valid_uuid(r.get("surface_id") or "")
    ]
    if not matches:
        return Lookup(None, None, "gone")
    matches.sort(key=lambda r: (r.get("cwd") or "", r.get("surface_id") or ""))
    rec = matches[0]
    pid = rec.get("pid")
    if not isinstance(pid, int) or not pid_alive(pid) or not is_claude_process(pid):
        return Lookup(None, None, "gone")
    if not with_state:
        return Lookup(_record_to_live(rec, None), None, "ok")
    ist, st = input_state_detail(rec["surface_id"])
    if st == "not_found":
        return Lookup(None, None, "gone")
    if st != "ok":
        return Lookup(_record_to_live(rec, None), None, "error")
    return Lookup(_record_to_live(rec, ist), ist, "ok")


def find_live(session_id: str) -> LiveSession | None:
    return lookup(session_id).live
