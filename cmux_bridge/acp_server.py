"""ACP (Agent Client Protocol) server over stdio NDJSON JSON-RPC 2.0.

cc-connect runs this as `type = "acp"` agent. It exposes live cmux Claude Code
sessions via session/list and drives an existing session via session/prompt,
session/cancel. session/new creates a new workspace in cmux running Claude Code;
the bridge never spawns claude directly outside cmux.
"""

from __future__ import annotations

import json
import re
import sys
import threading

from . import __version__, config, control, discovery, messages
from .util import ensure_state_dir, log_event

_SENDER_PREFIX = re.compile(r"^\[cc-connect sender_id=[^\]]*\]\n")

# If spawning a new session fails, cc-connect would only show
# "启动 Agent 会话失败" in the chat. Return this placeholder id instead and keep
# the failure text for the next prompt, which is shown to the user.
UNBOUND_SID = "cmux-unbound"


def _onboarding_text() -> str:
    try:
        live = discovery.list_live_sessions()
    except discovery.CmuxError as e:
        log_event("onboarding_list_error", detail=str(e)[:200])
        return messages.onboarding(None, error=str(e)[:120])
    return messages.onboarding([(s.label, s.state) for s in live])


class AcpServer:
    def __init__(self) -> None:
        self._out_lock = threading.Lock()
        self._session_id: str = ""
        self._inflight: dict[str, threading.Event] = {}
        self._inflight_lock = threading.Lock()
        self._hints: dict[str, discovery.LiveSession] = {}
        self._spawn_lock = threading.Lock()
        self._spawn_error: str | None = None
        self._stop = False

    # ---- transport -------------------------------------------------------
    def _send(self, obj: dict) -> None:
        line = json.dumps(obj, ensure_ascii=False)
        with self._out_lock:
            try:
                sys.stdout.write(line + "\n")
                sys.stdout.flush()
            except (BrokenPipeError, OSError):
                self._stop = True

    def _reply_result(self, mid, result: dict) -> None:
        self._send({"jsonrpc": "2.0", "id": mid, "result": result})

    def _reply_error(self, mid, code: int, message: str) -> None:
        self._send({"jsonrpc": "2.0", "id": mid, "error": {"code": code, "message": message}})

    def _notify(self, method: str, params: dict) -> None:
        self._send({"jsonrpc": "2.0", "method": method, "params": params})

    def _emit_text(self, session_id: str, text: str) -> None:
        self._notify(
            "session/update",
            {
                "sessionId": session_id,
                "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": {"type": "text", "text": text},
                },
            },
        )

    # ---- dispatch --------------------------------------------------------
    def feed_line(self, raw: str) -> None:
        raw = raw.strip()
        if not raw:
            return
        try:
            msg = json.loads(raw)
        except json.JSONDecodeError:
            log_event("acp_bad_json", bytes=len(raw))
            return
        if not isinstance(msg, dict):
            return
        method = msg.get("method")
        if not isinstance(method, str):
            return  # response to a server->client request; we send none
        mid = msg.get("id")
        params = msg.get("params") if isinstance(msg.get("params"), dict) else {}
        if mid is None:
            self._on_notification(method, params)
        else:
            self._on_request(mid, method, params)

    def _on_notification(self, method: str, params: dict) -> None:
        if method == "session/cancel":
            sid = params.get("sessionId") or self._session_id
            self._cancel(sid)
            return
        log_event("acp_notification", method=method)

    def _cancel(self, sid: str) -> None:
        if sid == UNBOUND_SID:
            return
        with self._inflight_lock:
            ev = self._inflight.get(sid)
        if ev is not None:
            ev.set()
        out = control.cancel(sid)
        log_event("acp_cancel", session=(sid or "")[:8], ok=out.ok, code=out.code)

    def _on_request(self, mid, method: str, params: dict) -> None:
        if method == "initialize":
            self._reply_result(
                mid,
                {
                    "protocolVersion": 1,
                    "agentCapabilities": {
                        "loadSession": True,
                        "sessionCapabilities": {"list": {}, "resume": {}},
                    },
                    "agentInfo": {"name": "cmux-bridge", "version": __version__},
                },
            )
            return
        if method == "session/list":
            self._handle_list(mid)
            return
        if method in ("session/resume", "session/load"):
            self._handle_resume(mid, params)
            return
        if method == "session/new":
            cwd = params.get("cwd") if isinstance(params.get("cwd"), str) else ""
            try:
                live = discovery.spawn_session(cwd)
            except discovery.CmuxError as e:
                log_event("acp_new_failed", detail=str(e)[:200])
                self._session_id = UNBOUND_SID
                with self._spawn_lock:
                    self._spawn_error = messages.new_session_failed()
                self._reply_result(mid, {"sessionId": UNBOUND_SID})
                return
            self._session_id = live.session_id
            self._hints[live.session_id] = live
            with self._spawn_lock:
                self._spawn_error = None
            log_event("acp_new_spawned", session=live.session_id[:8])
            self._reply_result(mid, {"sessionId": live.session_id})
            return
        if method == "session/prompt":
            t = threading.Thread(target=self._handle_prompt, args=(mid, params), daemon=True)
            t.start()
            return
        if method == "session/cancel":
            sid = params.get("sessionId") or self._session_id
            self._cancel(sid)
            self._reply_result(mid, {})
            return
        self._reply_error(mid, -32601, f"method not supported by cmux-bridge: {method}")

    # ---- handlers --------------------------------------------------------
    def _handle_list(self, mid) -> None:
        try:
            live = discovery.list_live_sessions()
        except discovery.CmuxError as e:
            log_event("acp_list_error", detail=str(e)[:200])
            self._reply_error(mid, -32000, messages.list_unavailable(str(e)))
            return
        sessions = [
            {
                "sessionId": s.session_id,
                "cwd": "",  # empty on purpose: cc-connect skips its work_dir equality filter
                "title": s.title,
                "updatedAt": s.updated_at_iso,
            }
            for s in live
        ]
        log_event("acp_list", count=len(sessions))
        self._reply_result(mid, {"sessions": sessions})

    def _handle_resume(self, mid, params: dict) -> None:
        sid = params.get("sessionId") or ""
        if sid == UNBOUND_SID:
            self._reply_result(mid, {"sessionId": UNBOUND_SID})
            return
        if not isinstance(sid, str) or not discovery.valid_uuid(sid):
            self._reply_error(mid, -32602, "sessionId 无效")
            return
        try:
            live = discovery.find_live(sid)
        except discovery.CmuxError as e:
            self._reply_error(mid, -32000, messages.list_unavailable(str(e)))
            return
        if live is None:
            self._reply_error(
                mid,
                -32001,
                messages.session_gone(""),
            )
            return
        self._session_id = sid
        # cc-connect sends resume and prompt in the same ACP process; keep the
        # resolved session so the prompt only has to re-validate it (fresh
        # pid + input_state) instead of listing every session again.
        self._hints[sid] = live
        log_event("acp_resume", session=sid[:8], surface=live.surface_id)
        self._reply_result(mid, {"sessionId": sid})

    def _handle_prompt(self, mid, params: dict) -> None:
        sid = params.get("sessionId") or self._session_id
        blocks = params.get("prompt")
        texts: list[str] = []
        if isinstance(blocks, list):
            for b in blocks:
                if isinstance(b, dict) and b.get("type") == "text" and isinstance(b.get("text"), str):
                    texts.append(b["text"])
                else:
                    self._reply_error(mid, -32002, messages.not_text())
                    return
        text = "\n".join(texts).strip()
        text = _SENDER_PREFIX.sub("", text).strip()

        if sid == UNBOUND_SID or not isinstance(sid, str) or not discovery.valid_uuid(sid):
            # Never falls through to control.submit: no session was chosen.
            with self._spawn_lock:
                spawn_err = self._spawn_error
                self._spawn_error = None
            self._emit_text(
                sid if isinstance(sid, str) and sid else UNBOUND_SID,
                spawn_err if spawn_err else _onboarding_text(),
            )
            self._reply_result(mid, {"stopReason": "end_turn"})
            return
        if text == "/read" or text.startswith("/read "):
            n = None
            rest = text[len("/read") :].strip()
            if rest.isdigit():
                n = max(1, min(50, int(rest)))
            out = control.read_recent(sid, n)
            self._emit_text(sid, out.text if out.ok else f"⚠️ {out.text}")
            self._reply_result(mid, {"stopReason": "end_turn"})
            return

        cancel_ev = threading.Event()
        with self._inflight_lock:
            self._inflight[sid] = cancel_ev
        hint = self._hints.get(sid)
        try:
            out = control.submit(sid, text, cancel_ev, hint=hint) if hint is not None else control.submit(sid, text, cancel_ev)
        except Exception as e:  # never leave the IM side without an answer
            log_event("acp_prompt_exception", error=type(e).__name__, detail=str(e)[:200])
            out = control.Outcome(False, "INTERNAL", messages.internal(f"{type(e).__name__}: {str(e)[:160]}"))
        finally:
            with self._inflight_lock:
                self._inflight.pop(sid, None)

        if out.ok:
            self._emit_text(sid, out.text)
        elif out.code == "CANCELLED":
            self._emit_text(sid, out.text)
        else:
            self._emit_text(sid, f"⚠️ {out.text}")
        self._reply_result(mid, {"stopReason": out.stop_reason if out.ok else "end_turn"})
        log_event("acp_prompt_done", session=sid[:8], ok=out.ok, code=out.code, reply_chars=len(out.text))


def main() -> int:
    ensure_state_dir()
    try:
        sys.stdin.reconfigure(encoding="utf-8", errors="replace")
        sys.stdout.reconfigure(encoding="utf-8", newline="\n")
    except (AttributeError, ValueError):
        pass
    server = AcpServer()
    log_event("acp_start", pid=__import__("os").getpid(), cmux=config.CMUX_BIN)
    try:
        for raw in sys.stdin:
            server.feed_line(raw)
            if server._stop:
                break
    except KeyboardInterrupt:
        pass
    except OSError as e:
        log_event("acp_stdin_error", detail=str(e)[:200])
    finally:
        log_event("acp_exit")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
