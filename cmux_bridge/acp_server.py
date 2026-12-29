"""ACP (Agent Client Protocol) server over stdio NDJSON JSON-RPC 2.0.

cc-connect runs this as `type = "acp"` agent. It exposes live cmux Claude Code
sessions via session/list and drives an existing session via session/prompt,
session/cancel. session/new creates a new workspace in cmux running Claude Code;
the bridge never spawns claude directly outside cmux.
"""

from __future__ import annotations

import json
import os
import queue
import re
import stat
import subprocess
import sys
import threading

from . import __version__, config, control, discovery, messages
from .util import ensure_state_dir, log_event

_SENDER_PREFIX = re.compile(r"^\[cc-connect sender_id=[^\]]*\]\n")

# If spawning a new session fails, cc-connect would only show
# "启动 Agent 会话失败" in the chat. Return this placeholder id instead and keep
# the failure text for the next prompt, which is shown to the user.
UNBOUND_SID = "cmux-unbound"


def _binary_stamp(path: str | None):
    if not path:
        return None
    try:
        st = os.stat(path)
    except OSError:
        return None
    if not stat.S_ISREG(st.st_mode):
        return None
    return (st.st_dev, st.st_ino, st.st_mtime_ns, st.st_size)


def _preflight_binary(path: str) -> tuple[bool, str | None]:
    try:
        cp = subprocess.run(
            [path, "version"],
            capture_output=True,
            text=True,
            timeout=5,
            shell=False,
            check=False,
        )
    except subprocess.TimeoutExpired:
        return False, "自检超时"
    except OSError as e:
        return False, str(e)
    if cp.returncode != 0:
        detail = (cp.stderr or cp.stdout or "").strip().splitlines()
        return False, f"退出码 {cp.returncode}: {detail[0][:120] if detail else ''}"
    if not (cp.stdout or "").strip():
        return False, "新版本没有输出版本号"
    return True, None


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
        self._tag_lock = threading.Lock()
        self._last_tagged_sid: str | None = None
        self._cfg_lock = threading.Lock()
        self._self_path = config.SELF_PATH
        self._bin_baseline = _binary_stamp(self._self_path)
        self._bin_failed = None
        self._refresh_config()

    # ---- config / reload -------------------------------------------------
    def _refresh_config(self) -> tuple[bool, str | None]:
        with self._cfg_lock:
            changed, err = config.refresh()
            if err:
                log_event("config_reload_failed", detail=err[:200])
            return changed, err

    def _binary_reload_ready(self) -> tuple[bool, str | None]:
        if not self._self_path:
            return False, None
        stamp = _binary_stamp(self._self_path)
        if stamp is None or stamp == self._bin_baseline or stamp == self._bin_failed:
            return False, None
        ok, err = _preflight_binary(self._self_path)
        if ok:
            return True, None
        self._bin_failed = stamp
        log_event("reload_preflight_failed", path=self._self_path, detail=(err or "")[:200])
        return False, err

    def _request_exit(self, reason: str) -> None:
        if not self._stop:
            self._stop = True
            log_event("acp_reload_exit", reason=reason, pid=os.getpid())

    def _maybe_auto_reload(self) -> None:
        with self._inflight_lock:
            if self._inflight:
                return
        _changed, err = self._refresh_config()
        if err:
            return
        ready, _ = self._binary_reload_ready()
        if ready:
            self._request_exit("binary_changed")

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

    def _decorate_reply(self, sid: str, hint, out) -> str:
        """Optionally append one session identity line to a successful reply."""
        live = out.live
        if live is not None:
            # control.submit already resolved (and revalidated) the session;
            # keep the hint fresh for the next prompt and for /read.
            self._hints[sid] = live
        if not out.ok:
            return out.text
        mode = config.REPLY_TAG
        if mode == "off":
            return out.text
        if mode != "always":
            with self._tag_lock:
                if self._last_tagged_sid == sid:
                    return out.text
        if live is None:
            # Legacy callers / tests whose Outcome carries no live session.
            try:
                lk = discovery.lookup(sid, hint=hint)
            except Exception:
                return out.text
            live = lk.live
            if live is None:
                return out.text
            self._hints[sid] = live
        tag = messages.reply_tag(live.name, live.state)
        if not tag:
            return out.text
        with self._tag_lock:
            self._last_tagged_sid = sid
        return f"{out.text}\n\n{tag}" if out.text else tag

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
            self._refresh_config()
            self._handle_list(mid)
            return
        if method in ("session/resume", "session/load"):
            self._refresh_config()
            self._handle_resume(mid, params)
            return
        if method == "session/new":
            self._refresh_config()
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
        cfg_changed, cfg_err = self._refresh_config()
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

        if text == "/reload":
            self._handle_reload(mid, sid, cfg_changed, cfg_err)
            return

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
            hint = self._hints.get(sid)
            out = control.read_recent(sid, n, hint=hint) if hint is not None else control.read_recent(sid, n)
            if out.live is not None:
                self._hints[sid] = out.live
            self._emit_text(sid, out.text if out.ok else f"⚠️ {out.text}")
            self._reply_result(mid, {"stopReason": "end_turn"})
            self._maybe_auto_reload()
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

        reply_text = self._decorate_reply(sid, hint, out)
        if out.ok:
            self._emit_text(sid, reply_text)
        elif out.code == "CANCELLED":
            self._emit_text(sid, reply_text)
        else:
            self._emit_text(sid, f"⚠️ {out.text}")
        self._reply_result(mid, {"stopReason": out.stop_reason if out.ok else "end_turn"})
        log_event("acp_prompt_done", session=sid[:8], ok=out.ok, code=out.code, reply_chars=len(reply_text))
        self._maybe_auto_reload()

    def _handle_reload(self, mid, sid, cfg_changed: bool, cfg_err: str | None) -> None:
        emit_sid = sid if isinstance(sid, str) and sid else UNBOUND_SID
        with self._inflight_lock:
            busy = bool(self._inflight)
        if busy:
            self._emit_text(emit_sid, "⚠️ 当前有回合进行中，请结束后再发 /reload。")
            self._reply_result(mid, {"stopReason": "end_turn"})
            return
        if cfg_err:
            self._emit_text(emit_sid, f"⚠️ 配置文件无效，已保留上一份有效配置：{cfg_err[:120]}")
            self._reply_result(mid, {"stopReason": "end_turn"})
            return
        bound = isinstance(sid, str) and discovery.valid_uuid(sid)
        if bound:
            bin_ready, bin_err = self._binary_reload_ready()
            if bin_err:
                self._emit_text(emit_sid, f"⚠️ 新版本自检失败，继续使用当前进程：{bin_err[:120]}")
                self._reply_result(mid, {"stopReason": "end_turn"})
                return
        else:
            bin_ready = False
        if bin_ready:
            msg = "已准备重载，下一条消息生效。"
        elif cfg_changed:
            msg = "配置已重载，下一条消息生效。"
        elif bound:
            msg = "没有需要重载的变更。"
        else:
            msg = "当前未绑定会话，暂不执行二进制重载。"
        self._emit_text(emit_sid, msg)
        self._reply_result(mid, {"stopReason": "end_turn"})
        if bin_ready:
            self._request_exit("manual_reload")


def main() -> int:
    ensure_state_dir()
    try:
        sys.stdin.reconfigure(encoding="utf-8", errors="replace")
        sys.stdout.reconfigure(encoding="utf-8", newline="\n")
    except (AttributeError, ValueError):
        pass
    server = AcpServer()
    log_event("acp_start", pid=os.getpid(), cmux=config.CMUX_BIN)
    q: queue.Queue = queue.Queue()

    def _reader() -> None:
        try:
            for raw in sys.stdin:
                q.put(raw)
        except OSError as e:
            q.put(("__error__", str(e)))
        finally:
            q.put(None)

    threading.Thread(target=_reader, daemon=True).start()
    try:
        while True:
            try:
                item = q.get(timeout=0.05)
            except queue.Empty:
                if server._stop:
                    break
                continue
            if item is None:
                break
            if isinstance(item, tuple):
                log_event("acp_stdin_error", detail=item[1][:200])
                break
            server.feed_line(item)
            if server._stop:
                break
    except KeyboardInterrupt:
        pass
    finally:
        log_event("acp_exit")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
