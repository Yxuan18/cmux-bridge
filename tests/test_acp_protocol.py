"""ACP protocol conformance tests with a stubbed cmux layer.

Framing and method parsing follow cc-connect v1.5.5 agent/acp/{rpc.go,session.go,list_sessions.go}.
"""

import json
import os
import sys
import tempfile
import threading
import time
import unittest
from pathlib import Path
from unittest import mock

sys.path.insert(0, os.path.join(os.path.dirname(__file__), ".."))

from cmux_bridge import acp_server, config, control, discovery  # noqa: E402

SID = "11111111-2222-3333-4444-555555555555"
SFACE = "AAAAAAAA-BBBB-CCCC-DDDD-EEEEEEEEEEEE"
SID2 = "33333333-2222-3333-4444-555555555555"


def _live(sid=SID, name="chat", state_str="等待输入"):
    return discovery.LiveSession(
        session_id=sid,
        surface_id=SFACE,
        workspace_id="W",
        cwd="/Users/xuan/SEC/chat",
        name=name,
        state=state_str,
        pid=123,
        updated_at=1798340000.0,
        updated_at_iso="2026-12-27T00:00:00Z",
        transcript_path="/tmp/x.jsonl",
        hook_lifecycle="idle",
    )


class AcpTests(unittest.TestCase):
    def setUp(self):
        self._old_state = config.STATE_DIR
        self._old_cfg_file = config.CONFIG_FILE
        self._old_self_path = config.SELF_PATH
        self._old_base = dict(config._BASE)
        self._old_attrs = {k: getattr(config, k) for k in config._ATTRS}
        self._old_stamp = config._last_stamp
        self._old_error = config._last_error
        config.STATE_DIR = Path(tempfile.mkdtemp(prefix="cmux-bridge-test-"))
        config.CONFIG_FILE = None
        config.SELF_PATH = None
        config.REPLY_TAG = "off"
        config._last_stamp = None
        config._last_error = None
        self.srv = acp_server.AcpServer()
        self.sent = []
        self.srv._send = lambda obj: self.sent.append(obj)
        self.patches = []
        self._patch("cmux_bridge.acp_server.discovery.list_live_sessions", lambda: [_live()])
        self._patch("cmux_bridge.acp_server.discovery.find_live", lambda sid: _live() if sid == SID else None)

    def tearDown(self):
        # stop in reverse order: a test may patch the same target twice (setUp
        # + inside the test) and stopping FIFO would leave the first patch live
        for p in reversed(self.patches):
            p.stop()
        config.STATE_DIR = self._old_state
        config.CONFIG_FILE = self._old_cfg_file
        config.SELF_PATH = self._old_self_path
        config._BASE = self._old_base
        for k, v in self._old_attrs.items():
            setattr(config, k, v)
        config._last_stamp = self._old_stamp
        config._last_error = self._old_error

    def _patch(self, target, value):
        p = mock.patch(target, value)
        p.start()
        self.patches.append(p)

    def _req(self, mid, method, params=None):
        msg = {"jsonrpc": "2.0", "id": mid, "method": method}
        if params is not None:
            msg["params"] = params
        self.srv.feed_line(json.dumps(msg))

    def _notif(self, method, params=None):
        msg = {"jsonrpc": "2.0", "method": method}
        if params is not None:
            msg["params"] = params
        self.srv.feed_line(json.dumps(msg))

    def _response(self, mid, timeout=2.0):
        deadline = time.time() + timeout
        while time.time() < deadline:
            for m in list(self.sent):
                if m.get("id") == mid and ("result" in m or "error" in m):
                    return m
            time.sleep(0.01)
        self.fail(f"no response for id={mid}; sent={self.sent}")

    def test_initialize_advertises_list_and_resume(self):
        self._req(1, "initialize", {"protocolVersion": 1, "clientInfo": {"name": "cc-connect", "version": "1.0.0"}})
        r = self._response(1)
        caps = r["result"]["agentCapabilities"]
        self.assertTrue(caps["loadSession"])
        # cc-connect checks len(json.RawMessage) > 0 -> key must be present as an object
        self.assertIn("list", caps["sessionCapabilities"])
        self.assertIn("resume", caps["sessionCapabilities"])
        self.assertIsInstance(caps["sessionCapabilities"]["list"], dict)
        self.assertIsInstance(caps["sessionCapabilities"]["resume"], dict)
        self.assertEqual(r["result"]["protocolVersion"], 1)

    def test_session_list_returns_empty_cwd_to_bypass_filter(self):
        self._req(2, "session/list", {"cwd": "/Users/xuan/SEC"})
        r = self._response(2)
        sessions = r["result"]["sessions"]
        self.assertEqual(len(sessions), 1)
        e = sessions[0]
        self.assertEqual(e["sessionId"], SID)
        self.assertEqual(e["cwd"], "")
        self.assertIn("chat", e["title"])
        self.assertIn("等待输入", e["title"])
        self.assertRegex(e["updatedAt"], r"^\d{4}-\d{2}-\d{2}T")

    def test_session_list_cmux_error_is_reported(self):
        def boom():
            raise discovery.CmuxError("socket down")

        self._patch("cmux_bridge.acp_server.discovery.list_live_sessions", boom)
        self._req(3, "session/list", {})
        r = self._response(3)
        self.assertIn("error", r)

    def test_session_new_spawns_and_returns_new_session_id(self):
        called = []

        def fake_spawn(cwd):
            called.append(cwd)
            return _live(sid=SID2, name="new-chat")

        self._patch("cmux_bridge.acp_server.discovery.spawn_session", fake_spawn)
        self._req(4, "session/new", {"cwd": "/tmp", "mcpServers": []})
        r = self._response(4)
        self.assertNotIn("error", r)
        self.assertEqual(r["result"]["sessionId"], SID2)
        self.assertEqual(called, ["/tmp"])

    def test_session_new_failure_returns_unbound_placeholder(self):
        # cc-connect turns a session/new error into a bare "启动 Agent 会话失败";
        # a placeholder session lets the failure guidance reach the chat instead.
        def boom(cwd):
            raise discovery.CmuxError("cmux down")

        self._patch("cmux_bridge.acp_server.discovery.spawn_session", boom)
        self._req(4, "session/new", {"cwd": "/tmp", "mcpServers": []})
        r = self._response(4)
        self.assertNotIn("error", r)
        self.assertEqual(r["result"]["sessionId"], acp_server.UNBOUND_SID)
        self._req(5, "session/prompt", {"sessionId": acp_server.UNBOUND_SID, "prompt": [{"type": "text", "text": "hi"}]})
        r = self._response(5)
        self.assertEqual(r["result"]["stopReason"], "end_turn")
        chunks = [m for m in self.sent if m.get("method") == "session/update"]
        self.assertIn("新会话没有起来", chunks[-1]["params"]["update"]["content"]["text"])

    def test_prompt_on_unbound_returns_guidance_without_submit(self):
        called = []
        self._patch("cmux_bridge.acp_server.control.submit", lambda *a, **k: called.append(1))
        self._req(42, "session/prompt", {"sessionId": acp_server.UNBOUND_SID, "prompt": [{"type": "text", "text": "hi"}]})
        r = self._response(42)
        self.assertEqual(r["result"]["stopReason"], "end_turn")
        self.assertEqual(called, [])
        chunks = [m for m in self.sent if m.get("method") == "session/update"]
        self.assertIn("/switch", chunks[-1]["params"]["update"]["content"]["text"])
        self.assertIn("/new", chunks[-1]["params"]["update"]["content"]["text"])

    def test_resume_unbound_is_accepted(self):
        self._req(43, "session/resume", {"sessionId": acp_server.UNBOUND_SID, "cwd": "", "mcpServers": []})
        r = self._response(43)
        self.assertEqual(r["result"]["sessionId"], acp_server.UNBOUND_SID)

    def test_resume_ok_and_unknown(self):
        self._req(5, "session/resume", {"sessionId": SID, "cwd": "/Users/xuan/SEC", "mcpServers": []})
        r = self._response(5)
        self.assertEqual(r["result"]["sessionId"], SID)
        self._req(6, "session/resume", {"sessionId": "99999999-2222-3333-4444-555555555555", "cwd": "", "mcpServers": []})
        r = self._response(6)
        self.assertIn("error", r)
        self.assertEqual(r["error"]["code"], -32001)

    def test_prompt_text_roundtrip(self):
        calls = []

        def fake_submit(sid, text, cancel_event=None):
            calls.append((sid, text))
            return control.Outcome(True, "OK", "PONG")

        self._patch("cmux_bridge.acp_server.control.submit", fake_submit)
        self._req(7, "session/prompt", {"sessionId": SID, "prompt": [{"type": "text", "text": "hi"}]})
        r = self._response(7)
        self.assertEqual(r["result"]["stopReason"], "end_turn")
        self.assertEqual(calls, [(SID, "hi")])
        chunks = [m for m in self.sent if m.get("method") == "session/update"]
        self.assertEqual(len(chunks), 1)
        upd = chunks[0]["params"]["update"]
        self.assertEqual(upd["sessionUpdate"], "agent_message_chunk")
        self.assertEqual(upd["content"]["text"], "PONG")
        self.assertEqual(chunks[0]["params"]["sessionId"], SID)

    def test_prompt_error_becomes_visible_warning_text(self):
        self._patch(
            "cmux_bridge.acp_server.control.submit",
            lambda sid, text, cancel_event=None: control.Outcome(False, "DRAFT_PRESENT", "有草稿，未发送。"),
        )
        self._req(8, "session/prompt", {"sessionId": SID, "prompt": [{"type": "text", "text": "hi"}]})
        r = self._response(8)
        self.assertEqual(r["result"]["stopReason"], "end_turn")
        chunks = [m for m in self.sent if m.get("method") == "session/update"]
        self.assertTrue(chunks[0]["params"]["update"]["content"]["text"].startswith("⚠️"))

    def test_prompt_rejects_image_blocks(self):
        called = []
        self._patch("cmux_bridge.acp_server.control.submit", lambda *a, **k: called.append(1))
        self._req(
            9,
            "session/prompt",
            {"sessionId": SID, "prompt": [{"type": "text", "text": "hi"}, {"type": "image", "data": "xx"}]},
        )
        r = self._response(9)
        self.assertIn("error", r)
        self.assertEqual(r["error"]["code"], -32002)
        self.assertEqual(called, [])

    def test_sender_prefix_stripped(self):
        calls = []
        self._patch(
            "cmux_bridge.acp_server.control.submit",
            lambda sid, text, cancel_event=None: (calls.append(text), control.Outcome(True, "OK", "ok"))[1],
        )
        text = '[cc-connect sender_id=ou_1 sender_name="me" platform=cloud_web chat_id=c]\nhello'
        self._req(10, "session/prompt", {"sessionId": SID, "prompt": [{"type": "text", "text": text}]})
        self._response(10)
        self.assertEqual(calls, ["hello"])

    def test_read_intercept_does_not_submit(self):
        called = []
        self._patch("cmux_bridge.acp_server.control.submit", lambda *a, **k: called.append(1))
        self._patch(
            "cmux_bridge.acp_server.control.read_recent",
            lambda sid, n=None: control.Outcome(True, "OK", f"summary n={n}"),
        )
        self._req(11, "session/prompt", {"sessionId": SID, "prompt": [{"type": "text", "text": "/read 3"}]})
        r = self._response(11)
        self.assertEqual(r["result"]["stopReason"], "end_turn")
        self.assertEqual(called, [])
        chunks = [m for m in self.sent if m.get("method") == "session/update"]
        self.assertEqual(chunks[0]["params"]["update"]["content"]["text"], "summary n=3")

    def test_cancel_sets_event_and_cancels(self):
        started = threading.Event()
        finished = threading.Event()

        def fake_submit(sid, text, cancel_event=None):
            started.set()
            cancel_event.wait(2.0)
            finished.set()
            return control.Outcome(False, "CANCELLED", "⏹ 已发送中断（Esc）；回合结果未知，可用 /status 查看。", "cancelled")

        cancels = []

        def fake_cancel(sid):
            cancels.append(sid)
            return control.Outcome(True, "OK", "已发送中断（Esc）；回合结果未知。")

        self._patch("cmux_bridge.acp_server.control.submit", fake_submit)
        self._patch("cmux_bridge.acp_server.control.cancel", fake_cancel)
        self._req(12, "session/prompt", {"sessionId": SID, "prompt": [{"type": "text", "text": "long task"}]})
        self.assertTrue(started.wait(2.0))
        self._notif("session/cancel", {"sessionId": SID})
        r = self._response(12)
        self.assertTrue(finished.is_set())
        self.assertEqual(cancels, [SID])
        self.assertEqual(r["result"]["stopReason"], "end_turn")
        chunks = [m for m in self.sent if m.get("method") == "session/update"]
        self.assertIn("中断", chunks[0]["params"]["update"]["content"]["text"])

    def test_prompt_without_valid_session_returns_guidance_not_error(self):
        called = []
        self._patch("cmux_bridge.acp_server.control.submit", lambda *a, **k: called.append(1))
        self._req(1, "session/prompt", {"sessionId": "bad", "prompt": [{"type": "text", "text": "hi"}]})
        r = self._response(1)
        self.assertEqual(r["result"]["stopReason"], "end_turn")
        self.assertEqual(called, [])
        chunks = [m for m in self.sent if m.get("method") == "session/update"]
        self.assertIn("/list", chunks[-1]["params"]["update"]["content"]["text"])


    def test_reload_command_intercepted_without_submit(self):
        called = []
        self._patch("cmux_bridge.acp_server.control.submit", lambda *a, **k: called.append(1))
        self._req(60, "session/prompt", {"sessionId": SID, "prompt": [{"type": "text", "text": "/reload"}]})
        r = self._response(60)
        self.assertEqual(r["result"]["stopReason"], "end_turn")
        self.assertEqual(called, [])
        chunks = [m for m in self.sent if m.get("method") == "session/update"]
        self.assertIn("没有需要重载的变更", chunks[-1]["params"]["update"]["content"]["text"])
        self.assertFalse(self.srv._stop)

    def test_reload_config_only_does_not_exit(self):
        import os as _os

        d = Path(tempfile.mkdtemp(prefix="cmux-bridge-cfg-"))
        cfg_path = d / "config.toml"
        cfg_path.write_text('spawn_name = "config-new-name"\n', encoding="utf-8")
        config.CONFIG_FILE = cfg_path
        config._last_stamp = None
        config._last_error = None
        try:
            self._req(61, "session/prompt", {"sessionId": SID, "prompt": [{"type": "text", "text": "/reload"}]})
            r = self._response(61)
            self.assertEqual(r["result"]["stopReason"], "end_turn")
            chunks = [m for m in self.sent if m.get("method") == "session/update"]
            text = chunks[-1]["params"]["update"]["content"]["text"]
            self.assertIn("配置已重载", text)
            self.assertEqual(config.SPAWN_NAME, "config-new-name")
            self.assertFalse(self.srv._stop)
        finally:
            config.CONFIG_FILE = None

    def test_reload_new_binary_requests_exit(self):
        import os as _os
        import stat as _stat

        d = Path(tempfile.mkdtemp(prefix="cmux-bridge-bin-"))
        script = d / "bridge"
        script.write_text("#!/bin/sh\nif [ \"$1\" = version ]; then echo 0.1.0; fi\nexit 0\n", encoding="utf-8")
        _os.chmod(script, 0o755)
        config.SELF_PATH = str(script)
        srv = acp_server.AcpServer()
        sent = []
        srv._send = lambda obj: sent.append(obj)
        new = d / "bridge.new"
        new.write_text("#!/bin/sh\nif [ \"$1\" = version ]; then echo 0.1.0; fi\nexit 0\n", encoding="utf-8")
        _os.chmod(new, 0o755)
        _os.replace(new, script)
        srv.feed_line(json.dumps({
            "jsonrpc": "2.0", "id": 62, "method": "session/prompt",
            "params": {"sessionId": SID, "prompt": [{"type": "text", "text": "/reload"}]},
        }))
        deadline = time.time() + 2.0
        while time.time() < deadline and not any(m.get("id") == 62 for m in sent):
            time.sleep(0.01)
        self.assertTrue(any(m.get("id") == 62 for m in sent), sent)
        chunks = [m for m in sent if m.get("method") == "session/update"]
        self.assertIn("已准备重载", chunks[-1]["params"]["update"]["content"]["text"])
        self.assertTrue(srv._stop)

    def _fresh_server_with_lookup(self):
        srv = acp_server.AcpServer()
        sent = []
        srv._send = lambda obj: sent.append(obj)
        self._patch(
            "cmux_bridge.acp_server.discovery.lookup",
            lambda sid, hint=None, with_state=True: discovery.Lookup(
                _live() if sid == SID else None, {}, "ok"
            ),
        )
        return srv, sent

    def _prompt(self, srv, sent, mid, sid, text):
        srv.feed_line(json.dumps({
            "jsonrpc": "2.0", "id": mid, "method": "session/prompt",
            "params": {"sessionId": sid, "prompt": [{"type": "text", "text": text}]},
        }))
        deadline = time.time() + 2.0
        while time.time() < deadline and not any(m.get("id") == mid for m in sent):
            time.sleep(0.01)
        chunks = [m for m in sent if m.get("method") == "session/update"]
        return chunks[-1]["params"]["update"]["content"]["text"]

    def test_reply_tag_changed_appends_identity_once(self):
        config.REPLY_TAG = "changed"
        srv, sent = self._fresh_server_with_lookup()
        self._patch("cmux_bridge.acp_server.control.submit", lambda *a, **k: control.Outcome(True, "OK", "PONG"))
        t1 = self._prompt(srv, sent, 70, SID, "one")
        self.assertEqual(t1, "PONG\n\n— 「chat」 · 💤 等待输入")
        t2 = self._prompt(srv, sent, 71, SID, "two")
        self.assertEqual(t2, "PONG")

    def test_reply_tag_always_and_off(self):
        config.REPLY_TAG = "always"
        srv, sent = self._fresh_server_with_lookup()
        self._patch("cmux_bridge.acp_server.control.submit", lambda *a, **k: control.Outcome(True, "OK", "PONG"))
        self.assertIn("— 「chat」", self._prompt(srv, sent, 72, SID, "one"))
        self.assertIn("— 「chat」", self._prompt(srv, sent, 73, SID, "two"))
        config.REPLY_TAG = "off"
        srv2, sent2 = self._fresh_server_with_lookup()
        self.assertEqual(self._prompt(srv2, sent2, 74, SID, "one"), "PONG")

    def test_reply_tag_always_reuses_outcome_live_without_second_lookup(self):
        config.REPLY_TAG = "always"
        lookups = []

        def fake_lookup(sid, hint=None, with_state=True):
            lookups.append((sid, hint, with_state))
            return discovery.Lookup(_live(), {}, "ok")

        self._patch("cmux_bridge.acp_server.discovery.lookup", fake_lookup)
        srv = acp_server.AcpServer()
        sent = []
        srv._send = lambda obj: sent.append(obj)
        live = _live()
        self._patch(
            "cmux_bridge.acp_server.control.submit",
            lambda *a, **k: control.Outcome(True, "OK", "PONG", live=live),
        )
        t1 = self._prompt(srv, sent, 75, SID, "one")
        t2 = self._prompt(srv, sent, 76, SID, "two")
        self.assertIn("— 「chat」", t1)
        self.assertIn("— 「chat」", t2)
        self.assertEqual(lookups, [])
        self.assertIs(srv._hints[SID], live)

    def test_reply_tag_always_falls_back_to_lookup_when_live_missing(self):
        config.REPLY_TAG = "always"
        lookups = []

        def fake_lookup(sid, hint=None, with_state=True):
            lookups.append((sid, hint, with_state))
            return discovery.Lookup(_live(), {}, "ok")

        self._patch("cmux_bridge.acp_server.discovery.lookup", fake_lookup)
        srv = acp_server.AcpServer()
        sent = []
        srv._send = lambda obj: sent.append(obj)
        self._patch(
            "cmux_bridge.acp_server.control.submit",
            lambda *a, **k: control.Outcome(True, "OK", "PONG"),
        )
        t = self._prompt(srv, sent, 77, SID, "one")
        self.assertIn("— 「chat」", t)
        self.assertEqual(len(lookups), 1)
        self.assertEqual(lookups[0][0], SID)

    def test_read_passes_hint_and_refreshes_it(self):
        hint = _live(state_str="等待输入")
        fresh = _live(state_str="正在运行")
        seen = []

        def fake_lookup(sid, hint=None, with_state=True):
            seen.append((sid, hint, with_state))
            return discovery.Lookup(fresh, {}, "ok")

        self._patch("cmux_bridge.acp_server.discovery.lookup", fake_lookup)
        srv = acp_server.AcpServer()
        sent = []
        srv._send = lambda obj: sent.append(obj)
        srv._hints[SID] = hint
        srv.feed_line(json.dumps({
            "jsonrpc": "2.0", "id": 78, "method": "session/prompt",
            "params": {"sessionId": SID, "prompt": [{"type": "text", "text": "/read"}]},
        }))
        deadline = time.time() + 2.0
        while time.time() < deadline and not any(m.get("id") == 78 for m in sent):
            time.sleep(0.01)
        self.assertTrue(any(m.get("id") == 78 for m in sent), sent)
        self.assertEqual(seen, [(SID, hint, True)])
        self.assertIs(srv._hints[SID], fresh)
        chunks = [m for m in sent if m.get("method") == "session/update"]
        self.assertIn("正在运行", chunks[-1]["params"]["update"]["content"]["text"])

    def test_auto_reload_after_prompt_is_silent(self):
        import os as _os

        d = Path(tempfile.mkdtemp(prefix="cmux-bridge-bin-"))
        script = d / "bridge"
        script.write_text("#!/bin/sh\nif [ \"$1\" = version ]; then echo 0.1.0; fi\nexit 0\n", encoding="utf-8")
        _os.chmod(script, 0o755)
        config.SELF_PATH = str(script)
        srv = acp_server.AcpServer()
        sent = []
        srv._send = lambda obj: sent.append(obj)
        self._patch("cmux_bridge.acp_server.control.submit", lambda *a, **k: control.Outcome(True, "OK", "PONG"))
        new = d / "bridge.new"
        new.write_text("#!/bin/sh\nif [ \"$1\" = version ]; then echo 0.1.0; fi\nexit 0\n", encoding="utf-8")
        _os.chmod(new, 0o755)
        _os.replace(new, script)
        srv.feed_line(json.dumps({
            "jsonrpc": "2.0", "id": 63, "method": "session/prompt",
            "params": {"sessionId": SID, "prompt": [{"type": "text", "text": "hi"}]},
        }))
        deadline = time.time() + 2.0
        while time.time() < deadline and srv._stop is False:
            time.sleep(0.01)
        self.assertTrue(srv._stop)
        chunks = [m for m in sent if m.get("method") == "session/update"]
        self.assertEqual(chunks[-1]["params"]["update"]["content"]["text"], "PONG")


if __name__ == "__main__":
    unittest.main()
