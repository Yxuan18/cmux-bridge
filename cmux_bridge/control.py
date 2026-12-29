"""Submit prompts to existing cmux Claude Code surfaces, wait for the turn, cancel."""

from __future__ import annotations

import queue
import subprocess
import threading
import time
from dataclasses import dataclass, replace

from . import config, discovery, events, messages, state, transcript
from .discovery import LiveSession
from .state import LockBusy, SessionLock
from .util import log_event, run

_EV_FILE = "__file_changed__"
_EV_CANCEL = "__cancel__"


@dataclass
class Outcome:
    ok: bool
    code: str
    text: str
    stop_reason: str = "end_turn"
    live: LiveSession | None = None


def _with_live(out: Outcome, live: LiveSession | None) -> Outcome:
    """Attach the resolved LiveSession to an Outcome so callers (reply tag,
    /read hint refresh) do not need a second discovery.lookup."""
    if live is None or out.live is not None:
        return out
    return replace(out, live=live)


def _paste(surface_id: str, text: str) -> subprocess.CompletedProcess:
    # argv list, shell=False. "--submit -" makes cmux read the prompt from
    # stdin: the text stays out of the process table (ps) and is not bounded
    # by ARG_MAX.
    return run(
        [config.CMUX_BIN, "paste", "--surface", surface_id, "--submit", "-"],
        timeout=config.CS_TIMEOUT,
        input_text=text,
    )


def _first_line(s: str) -> str:
    lines = [ln.strip() for ln in (s or "").splitlines() if ln.strip()]
    return lines[0][:300] if lines else ""


def _guard_reason(detail: str) -> str | None:
    """cmux's own draft/dialog guard refused the write. Observed stderr text:
    '... is waiting on a question or dialog, so nothing was sent ...'"""
    d = (detail or "").lower()
    if "draft" in d:
        return "DRAFT_PRESENT"
    if "dialog" in d or "question" in d or "waiting on" in d:
        return "DIALOG_OPEN"
    return None


def _open_stream() -> events.EventStream | None:
    """Subscribe to cmux events BEFORE the paste so no event can be missed.

    Preferred: subscribe from "now" — the ack frame carries next_seq (~15 ms,
    no separate `events --snapshot` call). Fallback when the ack does not
    arrive: the old snapshot + --after path.
    """
    try:
        s = events.EventStream()
        s.__enter__()
    except OSError:
        return None
    if s.wait_ack(1.5):
        return s
    s.__exit__(None, None, None)
    try:
        seq = events.snapshot_latest_seq()
    except (OSError, subprocess.TimeoutExpired):
        seq = None
    if seq is None:
        return None
    try:
        s = events.EventStream(after_seq=seq)
        s.__enter__()
        return s
    except OSError:
        return None


def submit(
    session_id: str,
    text: str,
    cancel_event: threading.Event | None = None,
    hint: LiveSession | None = None,
) -> Outcome:
    text = (text or "").strip()
    if not text:
        return Outcome(False, "EMPTY", messages.empty())
    try:
        lock = SessionLock(session_id)
        lock.__enter__()
    except LockBusy:
        try:
            live = discovery.find_live(session_id)
        except discovery.CmuxError:
            live = None
        return Outcome(False, "BUSY", messages.busy_lock(live.name if live else ""), live=live)
    try:
        return _submit_locked(session_id, text, cancel_event, hint)
    except subprocess.TimeoutExpired:
        return Outcome(False, "CMUX_TIMEOUT", messages.cmux_timeout())
    except OSError:
        return Outcome(False, "CMUX_SOCKET_DOWN", messages.cmux_down())
    finally:
        lock.__exit__(None, None, None)


def _submit_locked(
    session_id: str,
    text: str,
    cancel_event: threading.Event | None,
    hint: LiveSession | None,
) -> Outcome:
    try:
        lk = discovery.lookup(session_id, hint=hint)
    except discovery.CmuxError as e:
        log_event("submit_cmux_error", detail=str(e)[:200])
        return Outcome(False, "CMUX_SOCKET_DOWN", messages.cmux_down())
    if lk.live is None:
        return Outcome(False, "SESSION_GONE", messages.session_gone(""))
    live, ist = lk.live, lk.ist
    if ist is None:
        # input_state unreadable (timeout / bad JSON); never guess.
        return _with_live(Outcome(False, "STATE_UNKNOWN", messages.state_unknown(live.name)), live)

    st = ist.get("state")
    lc = ist.get("lifecycle")
    if st == "dialog" or lc == "needsInput":
        return _with_live(Outcome(False, "DIALOG_OPEN", messages.dialog_open(live.name)), live)
    if st == "draft":
        return _with_live(Outcome(False, "DRAFT_PRESENT", messages.draft_present(live.name)), live)
    if st != "empty":
        # Plain shells and unrecognised screens report state=unknown.
        return _with_live(Outcome(False, "STATE_UNKNOWN", messages.state_unknown(live.name)), live)
    if lc == "running" and live.hook_lifecycle == "running":
        return _with_live(Outcome(False, "BUSY", messages.busy_running(live.name)), live)

    h = state.prompt_hash(session_id, text)
    if state.is_duplicate(h):
        return _with_live(Outcome(False, "DUPLICATE", messages.duplicate(config.DEDUP_WINDOW)), live)

    baseline = transcript.size(live.transcript_path)
    stream = _open_stream()
    try:
        state.journal_write({"action": "submit", "session": session_id[:8], "surface": live.surface_id, "chars": len(text), "hash": h[:8]})
        cp = _paste(live.surface_id, text)
        if cp.returncode != 0:
            detail = _first_line(cp.stderr) or _first_line(cp.stdout) or f"cmux paste rc={cp.returncode}"
            log_event("submit_paste_failed", session=session_id[:8], rc=cp.returncode)
            gr = _guard_reason(detail)
            if gr == "DRAFT_PRESENT":
                return _with_live(Outcome(False, gr, messages.draft_present(live.name)), live)
            if gr == "DIALOG_OPEN":
                return _with_live(Outcome(False, gr, messages.dialog_open(live.name)), live)
            return _with_live(Outcome(False, "CMD_FAILED", messages.cmd_failed(detail)), live)
        state.remember(h)
        log_event("submit_pasted", session=session_id[:8], surface=live.surface_id, chars=len(text))
        return _with_live(_wait_turn(live, baseline, ist, stream, cancel_event, text), live)
    finally:
        if stream is not None:
            stream.__exit__(None, None, None)


def _final_text(entries: list[dict]) -> str | None:
    _, text = transcript.last_final(entries)
    return text or None


def _ack_in(entries: list[dict], text: str) -> bool:
    """Ack fallback: the prompt is recorded as the last real user entry in the
    appended records (for sessions whose hooks don't deliver UserPromptSubmit)."""
    t = (text or "").strip()
    if not t:
        return False
    last = transcript.last_user_text_in(entries).strip()
    return bool(last) and (last == t or last.endswith(t[-200:]))


def _has_hook_source(ist: dict | None) -> bool:
    """input_state.lifecycle is reported by the cmux wrapper from hook events.
    'unknown' means the session runs outside the wrapper: no hook events."""
    return bool(ist) and ist.get("lifecycle") in ("running", "idle", "needsInput")


def _wake_on_cancel(cancel_event: threading.Event, q: queue.Queue) -> None:
    cancel_event.wait()
    q.put({"name": _EV_CANCEL})


def _ev_surface(ev: dict) -> str:
    sid = ev.get("surface_id")
    if isinstance(sid, str) and sid:
        return sid
    payload = ev.get("payload")
    if isinstance(payload, dict):
        sid = payload.get("surface_id")
        if isinstance(sid, str):
            return sid
    return ""


def _wait_turn(
    live: LiveSession,
    baseline: int,
    ist: dict | None,
    stream: events.EventStream | None,
    cancel_event: threading.Event | None,
    text: str,
) -> Outcome:
    """Wait for the turn to end. Event-driven: the cmux events stream wakes on
    hook events; a kqueue file watch wakes on transcript appends (covers
    sessions whose hooks don't report, and gets the reply as soon as it is
    written). Only sessions without a lifecycle report — no hook events at all
    — fall back to a timed input_state re-check (dialog detection needs it).
    """
    start = time.time()
    ack_deadline = start + config.ACK_TIMEOUT
    deadline = start + config.TURN_TIMEOUT
    acked = False
    offset = baseline
    q: queue.Queue = stream.q if stream is not None else queue.Queue()
    hooked = stream is not None and _has_hook_source(ist)
    watch = events.FileWatch(live.transcript_path, lambda: q.put({"name": _EV_FILE}))
    watching = watch.start()
    if cancel_event is not None:
        threading.Thread(target=_wake_on_cancel, args=(cancel_event, q), daemon=True).start()

    def drain() -> list[dict]:
        nonlocal offset
        new, offset = transcript.read_from(live.transcript_path, offset)
        return new

    def check_entries(entries: list[dict]) -> Outcome | None:
        nonlocal acked
        if not acked and _ack_in(entries, text):
            acked = True
        fin = _final_text(entries)
        if fin is not None:
            return Outcome(True, "OK", fin)
        return None

    def probe() -> Outcome | None:
        ist2 = discovery.input_state(live.surface_id)
        if ist2 is not None and (ist2.get("state") == "dialog" or ist2.get("lifecycle") == "needsInput"):
            return Outcome(False, "DIALOG_OPEN", messages.dialog_during_turn(live.name))
        return check_entries(drain())

    try:
        p = check_entries(drain())
        if p is not None:
            return p
        while True:
            now = time.time()
            if cancel_event is not None and cancel_event.is_set():
                return Outcome(False, "CANCELLED", messages.cancelled(live.name), "cancelled")
            if now >= deadline:
                return Outcome(False, "TIMEOUT", messages.timeout(live.name, config.TURN_TIMEOUT))
            if not acked and now >= ack_deadline:
                return Outcome(False, "NO_ACK", messages.no_ack(live.name, config.ACK_TIMEOUT))
            wait = deadline - now
            if not acked:
                wait = min(wait, max(0.0, ack_deadline - now))
            if not hooked:
                # No hook events from this session: file appends wake us, but a
                # pending confirmation dialog shows only in input_state.
                wait = min(wait, config.HOOKLESS_POLL)
            try:
                ev = q.get(timeout=max(0.0, wait))
            except queue.Empty:
                if not hooked:
                    p = probe()
                    if p is not None:
                        return p
                continue
            if ev is None:
                # cmux events stream closed: keep waiting on file events + the
                # timed re-check.
                stream = None
                hooked = False
                continue
            if not isinstance(ev, dict):
                continue
            name = ev.get("name") or ""
            if name == _EV_CANCEL:
                return Outcome(False, "CANCELLED", messages.cancelled(live.name), "cancelled")
            if name == _EV_FILE:
                p = check_entries(drain())
                if p is not None:
                    return p
                continue
            if stream is None:
                continue
            if _ev_surface(ev) != live.surface_id:
                continue
            if name == "agent.hook.UserPromptSubmit":
                acked = True
            elif name == "agent.hook.Stop":
                acked = True
                # the Stop hook can fire a hair before the transcript line is flushed
                for attempt in range(3):
                    p = check_entries(drain())
                    if p is not None:
                        return p
                    if attempt < 2:
                        events.wait_file_change(live.transcript_path, 0.5)
                return Outcome(False, "NO_TEXT", messages.no_text(live.name))
            elif name in (
                "agent.hook.AskUserQuestion",
                "agent.hook.PermissionRequest",
                "agent.hook.Notification",
                "notification.created",
            ):
                p = probe()
                if p is not None and p.code == "DIALOG_OPEN":
                    return p
            elif name == "agent.hook.SessionEnd":
                return Outcome(False, "SESSION_GONE", messages.session_ended(live.name))
    finally:
        if watching:
            watch.stop()


def cancel(session_id: str) -> Outcome:
    try:
        lk = discovery.lookup(session_id)
    except discovery.CmuxError:
        return Outcome(False, "CMUX_SOCKET_DOWN", messages.cmux_down())
    if lk.live is None:
        return Outcome(False, "SESSION_GONE", messages.session_gone(""))
    live, ist = lk.live, lk.ist
    if ist is None:
        return Outcome(False, "STATE_UNKNOWN", messages.state_unknown(live.name))
    lc = ist.get("lifecycle")
    if ist.get("state") == "dialog" or lc == "needsInput":
        return Outcome(False, "DIALOG_OPEN", messages.dialog_open(live.name))
    try:
        cp = run(
            [config.CMUX_BIN, "send-key", "--surface", live.surface_id, "esc"],
            timeout=config.CS_TIMEOUT,
        )
    except subprocess.TimeoutExpired:
        return Outcome(False, "CMUX_TIMEOUT", messages.cmux_timeout())
    if cp.returncode != 0:
        detail = _first_line(cp.stderr) or _first_line(cp.stdout) or f"cmux send-key rc={cp.returncode}"
        gr = _guard_reason(detail)
        if gr == "DIALOG_OPEN":
            return Outcome(False, "DIALOG_OPEN", messages.dialog_open(live.name))
        if gr == "DRAFT_PRESENT":
            return Outcome(False, "DRAFT_PRESENT", messages.draft_present(live.name))
        return Outcome(False, "CMD_FAILED", messages.cmd_failed(detail))
    state.journal_write({"action": "cancel", "session": session_id[:8], "surface": live.surface_id})
    log_event("cancel_sent", session=session_id[:8], surface=live.surface_id)
    return Outcome(True, "OK", messages.cancelled(live.name))


def read_recent(
    session_id: str,
    n: int | None = None,
    hint: LiveSession | None = None,
) -> Outcome:
    try:
        lk = discovery.lookup(session_id, hint=hint, with_state=True)
    except discovery.CmuxError:
        return Outcome(False, "CMUX_SOCKET_DOWN", messages.cmux_down())
    if lk.live is None:
        return Outcome(False, "SESSION_GONE", messages.session_gone(""))
    live = lk.live
    if not live.transcript_path:
        return Outcome(False, "STATE_UNKNOWN", messages.read_no_path(live.name), live=live)
    requested = n or config.READ_DEFAULT
    shown, txt = transcript.summary_with_count(live.transcript_path, requested)
    if not shown or txt == transcript.EMPTY_SUMMARY:
        return Outcome(True, "OK", messages.read_empty(live.name, live.state), live=live)
    out = messages.read_header(live.name, shown, live.state) + "\n" + txt
    if shown >= requested and requested <= config.READ_DEFAULT:
        out += "\n\n" + messages.read_more_hint()
    return Outcome(True, "OK", out, live=live)
