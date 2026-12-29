"""Tests for the event-driven wait path, targeted lookup, stdin paste and
incremental transcript reads (see PERF_REVIEW.md O1-O6)."""

import json
import os
import queue
import sys
import tempfile
import threading
import time
import unittest
from pathlib import Path
from unittest import mock

sys.path.insert(0, os.path.join(os.path.dirname(__file__), ".."))

from cmux_bridge import acp_server, config, control, discovery, events, transcript  # noqa: E402

SID = "11111111-2222-3333-4444-555555555555"
SFACE = "AAAAAAAA-BBBB-CCCC-DDDD-EEEEEEEEEEEE"
SID2 = "22222222-2222-3333-4444-555555555555"
SFACE2 = "BBBBBBBB-BBBB-CCCC-DDDD-EEEEEEEEEEEE"

_FAKE = r'''#!{python}
import json, os, sys, time
d = os.environ["FAKE_CMUX_DIR"]
argv = sys.argv[1:]
stdin = ""
if argv and argv[0] == "paste":
    stdin = sys.stdin.read()
with open(os.path.join(d, "log.jsonl"), "a", encoding="utf-8") as f:
    f.write(json.dumps({{"argv": argv, "stdin": stdin}}, ensure_ascii=False) + "\n")
cmd = argv[0] if argv else ""
if cmd == "sessions":
    sys.stdout.write(open(os.path.join(d, "sessions.json"), encoding="utf-8").read())
    sys.exit(0)
if cmd == "rpc":
    params = json.loads(argv[2]) if len(argv) > 2 else {{}}
    states = json.loads(open(os.path.join(d, "states.json"), encoding="utf-8").read())
    sid = params.get("surface_id")
    if sid not in states:
        sys.stderr.write("Error: not_found: 未找到表面\n")
        sys.exit(1)
    if states[sid].get("__error__"):
        sys.stderr.write("Error: rpc failed\n")
        sys.exit(2)
    sys.stdout.write(json.dumps(states[sid]))
    sys.exit(0)
if cmd == "paste":
    rc = int(os.environ.get("FAKE_PASTE_RC", "0"))
    if rc:
        sys.stderr.write(os.environ.get("FAKE_PASTE_ERR", "Error: paste failed\n"))
        sys.exit(rc)
    path = os.environ.get("FAKE_APPEND_PATH", "")
    if path:
        with open(path, "a", encoding="utf-8") as f:
            f.write(os.environ.get("FAKE_APPEND_LINE", "") + "\n")
    sys.exit(0)
if cmd == "events":
    sys.stdout.write(json.dumps({{"type": "ack", "resume": {{"next_seq": 100}}}}) + "\n")
    sys.stdout.flush()
    evs = os.environ.get("FAKE_EVENTS", "")
    if evs:
        sys.stdout.write(evs + "\n")
        sys.stdout.flush()
    time.sleep(float(os.environ.get("FAKE_EVENTS_SLEEP", "30")))
    sys.exit(0)
sys.exit(0)
'''


def _rec(sid=SID, sf=SFACE, pid=123, cwd="/Users/xuan/SEC/chat", hook="idle", tpath="/tmp/t.jsonl"):
    return {
        "agent": "claude",
        "active_for_surface": True,
        "session_id": sid,
        "surface_id": sf,
        "workspace_id": "W",
        "cwd": cwd,
        "pid": pid,
        "agent_lifecycle": hook,
        "updated_at_unix": 1798350000.0,
        "transcript_path": tpath,
    }


def _ist(sf=SFACE, state="empty", lifecycle="idle"):
    return {"surface_id": sf, "state": state, "lifecycle": lifecycle, "agent": lifecycle != "unknown"}


class FakeCmuxCase(unittest.TestCase):
    def setUp(self):
        self.tmp = Path(tempfile.mkdtemp(prefix="cmux-bridge-perf-"))
        self.script = self.tmp / "cmux"
        self.script.write_text(_FAKE.format(python=sys.executable), encoding="utf-8")
        os.chmod(self.script, 0o755)
        self.sessions = []
        self.states = {}
        self._write_json("sessions.json", {"sessions": self.sessions})
        self._write_json("states.json", self.states)
        self._old_state = config.STATE_DIR
        config.STATE_DIR = self.tmp / "state"
        self._patches = [
            mock.patch.object(config, "CMUX_BIN", str(self.script)),
            mock.patch.object(config, "CS_TIMEOUT", 5.0),
            mock.patch.object(discovery, "pid_alive", lambda pid: True),
            mock.patch.object(discovery, "is_claude_process", lambda pid: True),
        ]
        for p in self._patches:
            p.start()
        self.env = mock.patch.dict(os.environ, {"FAKE_CMUX_DIR": str(self.tmp), "FAKE_EVENTS_SLEEP": "30"})
        self.env.start()

    def tearDown(self):
        self.env.stop()
        for p in self._patches:
            p.stop()
        config.STATE_DIR = self._old_state

    def _write_json(self, name, obj):
        (self.tmp / name).write_text(json.dumps(obj, ensure_ascii=False), encoding="utf-8")

    def _calls(self):
        p = self.tmp / "log.jsonl"
        if not p.exists():
            return []
        return [json.loads(ln) for ln in p.read_text(encoding="utf-8").splitlines() if ln.strip()]

    def _cmds(self):
        return [c["argv"][0] for c in self._calls()]


class LookupTests(FakeCmuxCase):
    def setUp(self):
        super().setUp()
        self.sessions.append(_rec())
        self.states[SFACE] = _ist()
        self._write_json("sessions.json", {"sessions": self.sessions})
        self._write_json("states.json", self.states)

    def test_paste_goes_through_stdin_not_argv(self):
        control._paste(SFACE, "SECRET-PROMPT-TEXT")
        calls = self._calls()
        self.assertEqual(len(calls), 1)
        argv = calls[0]["argv"]
        self.assertEqual(argv[:3], ["paste", "--surface", SFACE])
        self.assertIn("--submit", argv)
        self.assertEqual(argv[-1], "-")
        self.assertNotIn("SECRET-PROMPT-TEXT", " ".join(argv))
        self.assertEqual(calls[0]["stdin"], "SECRET-PROMPT-TEXT")

    def test_lookup_is_one_list_one_rpc_no_tree(self):
        lk = discovery.lookup(SID)
        self.assertIsNotNone(lk.live)
        self.assertEqual(lk.live.state, "等待输入")
        self.assertEqual(lk.status, "ok")
        self.assertIsNotNone(lk.ist)
        cmds = self._cmds()
        self.assertEqual(cmds, ["sessions", "rpc"])
        self.assertNotIn("tree", cmds)

    def test_lookup_with_hint_skips_sessions_list(self):
        hint = discovery.LiveSession(
            session_id=SID, surface_id=SFACE, workspace_id="W", cwd="/Users/xuan/SEC/chat",
            name="chat", state="等待输入", pid=123, updated_at=0.0, updated_at_iso="",
            transcript_path="/tmp/t.jsonl", hook_lifecycle="idle",
        )
        lk = discovery.lookup(SID, hint=hint)
        self.assertIsNotNone(lk.live)
        self.assertEqual(self._cmds(), ["rpc"])

    def test_lookup_not_found_is_gone(self):
        bad_sf = "CCCCCCCC-BBBB-CCCC-DDDD-EEEEEEEEEEEE"
        self.sessions.clear()
        self.sessions.append(_rec(sf=bad_sf))
        self._write_json("sessions.json", {"sessions": self.sessions})
        lk = discovery.lookup(SID)
        self.assertIsNone(lk.live)
        self.assertEqual(lk.status, "gone")

    def test_lookup_stale_hint_falls_back_to_full_lookup(self):
        stale = discovery.LiveSession(
            session_id=SID, surface_id=SFACE, workspace_id="W", cwd="/x", name="chat", state="等待输入",
            pid=999, updated_at=0.0, updated_at_iso="", transcript_path="", hook_lifecycle="idle",
        )
        with mock.patch.object(discovery, "pid_alive", lambda pid: pid == 123):
            lk = discovery.lookup(SID, hint=stale)
        self.assertIsNotNone(lk.live)
        self.assertEqual(self._cmds(), ["sessions", "rpc"])

    def test_lookup_rpc_error_keeps_session_as_unknown(self):
        self.states[SFACE] = {"__error__": True}
        self._write_json("states.json", self.states)
        lk = discovery.lookup(SID)
        self.assertIsNotNone(lk.live)
        self.assertIsNone(lk.ist)
        self.assertEqual(lk.live.state, "未知")
        self.assertEqual(lk.status, "error")


class ListTests(FakeCmuxCase):
    def test_list_no_tree_parallel_and_drops_not_found(self):
        self.sessions.extend([_rec(), _rec(sid=SID2, sf=SFACE2, pid=124, cwd="/Users/xuan/SEC/yixuan_skills")])
        self.states[SFACE] = _ist(SFACE, "empty", "running")
        self._write_json("sessions.json", {"sessions": self.sessions})
        self._write_json("states.json", self.states)  # SFACE2 missing -> not_found
        live = discovery.list_live_sessions()
        self.assertEqual(len(live), 1)
        self.assertEqual(live[0].name, "chat")
        self.assertEqual(live[0].state, "正在运行")
        cmds = self._cmds()
        self.assertNotIn("tree", cmds)
        self.assertEqual(cmds.count("sessions"), 1)
        self.assertEqual(cmds.count("rpc"), 2)

    def test_list_rpc_error_keeps_session_as_unknown(self):
        self.sessions.append(_rec())
        self.states[SFACE] = {"__error__": True}
        self._write_json("sessions.json", {"sessions": self.sessions})
        self._write_json("states.json", self.states)
        live = discovery.list_live_sessions()
        self.assertEqual(len(live), 1)
        self.assertEqual(live[0].state, "未知")


class TranscriptIncrementalTests(unittest.TestCase):
    def _path(self):
        fd, p = tempfile.mkstemp(suffix=".jsonl")
        os.close(fd)
        return p

    def test_read_from_waits_for_complete_line(self):
        p = self._path()
        try:
            a = {"type": "user", "uuid": "u1", "message": {"role": "user", "content": "hi"}}
            b = {"type": "assistant", "uuid": "a1", "message": {"role": "assistant", "stop_reason": "end_turn",
                                                                "content": [{"type": "text", "text": "PONG"}]}}
            base = transcript.size(p)
            line_b = json.dumps(b, ensure_ascii=False)
            with open(p, "a", encoding="utf-8") as f:
                f.write(json.dumps(a, ensure_ascii=False) + "\n" + line_b[:10])
            got, off = transcript.read_from(p, base)
            self.assertEqual([g["uuid"] for g in got], ["u1"])
            self.assertEqual(off, base + len((json.dumps(a, ensure_ascii=False) + "\n").encode()))
            with open(p, "a", encoding="utf-8") as f:
                f.write(line_b[10:] + "\n")
            got2, off2 = transcript.read_from(p, off)
            self.assertEqual([g["uuid"] for g in got2], ["a1"])
            self.assertEqual(off2, transcript.size(p))
            self.assertEqual(transcript.read_from(p, off2), ([], off2))
        finally:
            os.unlink(p)

    def test_read_from_restarts_after_truncation(self):
        p = self._path()
        try:
            with open(p, "w", encoding="utf-8") as f:
                f.write(json.dumps({"type": "user", "uuid": "u1", "pad": "x" * 50}) + "\n")
            _, off = transcript.read_from(p, 0)
            self.assertEqual(off, transcript.size(p))
            with open(p, "w", encoding="utf-8") as f:
                f.write(json.dumps({"type": "user", "uuid": "u2"}) + "\n")
            got, _ = transcript.read_from(p, off)
            self.assertEqual([g["uuid"] for g in got], ["u2"])
        finally:
            os.unlink(p)

    def test_reverse_scan_carries_lines_larger_than_chunk(self):
        p = self._path()
        try:
            big = {"type": "assistant", "uuid": "big", "message": {"role": "assistant", "stop_reason": "end_turn",
                                                                    "content": [{"type": "text", "text": "x" * 5000}]}}
            rows = [
                {"type": "user", "uuid": "u1", "message": {"role": "user", "content": "hi"}},
                big,
                {"type": "user", "uuid": "u2", "message": {"role": "user", "content": "bye"}},
            ]
            with open(p, "w", encoding="utf-8") as f:
                for r in rows:
                    f.write(json.dumps(r, ensure_ascii=False) + "\n")
            got = list(transcript._iter_records_reverse(p, chunk=37))
            self.assertEqual([g["uuid"] for g in got], ["u2", "big", "u1"])
            self.assertEqual(transcript.last_final_text(p)[0], "big")
            self.assertEqual(len(transcript.last_final_text(p)[1]), 5000)
        finally:
            os.unlink(p)

    def test_reverse_scan_empty_and_missing(self):
        p = self._path()
        try:
            self.assertEqual(list(transcript._iter_records_reverse(p)), [])
            self.assertEqual(list(transcript._iter_records_reverse("/nonexistent/x.jsonl")), [])
        finally:
            os.unlink(p)


class EventsTests(FakeCmuxCase):
    def test_ack_frame_carries_next_seq(self):
        with events.EventStream() as s:
            self.assertTrue(s.wait_ack(2.0))
            self.assertEqual(s.next_seq(), 100)

    def test_file_watch_wakes_on_append(self):
        fd, p = tempfile.mkstemp(suffix=".jsonl")
        os.close(fd)
        woke = threading.Event()
        w = events.FileWatch(p, woke.set)
        try:
            if not w.start():
                self.skipTest("kqueue unavailable")
            with open(p, "a", encoding="utf-8") as f:
                f.write("x\n")
            self.assertTrue(woke.wait(1.0))
        finally:
            w.stop()
            os.unlink(p)

    def test_wait_file_change(self):
        fd, p = tempfile.mkstemp(suffix=".jsonl")
        os.close(fd)
        try:
            threading.Timer(0.1, lambda: open(p, "a", encoding="utf-8").write("x\n")).start()
            self.assertTrue(events.wait_file_change(p, 1.0))
            self.assertFalse(events.wait_file_change(p, 0.05))
        finally:
            os.unlink(p)


class WaitTurnTests(FakeCmuxCase):
    def setUp(self):
        super().setUp()
        self.tpath = self.tmp / "transcript.jsonl"
        self.tpath.write_text("", encoding="utf-8")
        self.live = discovery.LiveSession(
            session_id=SID, surface_id=SFACE, workspace_id="W", cwd="/Users/xuan/SEC/chat",
            name="chat", state="等待输入", pid=123, updated_at=0.0, updated_at_iso="",
            transcript_path=str(self.tpath), hook_lifecycle="idle",
        )

    def _assistant(self, text="PONG"):
        return json.dumps({
            "type": "assistant", "uuid": "a1",
            "message": {"role": "assistant", "stop_reason": "end_turn", "content": [{"type": "text", "text": text}]},
        }, ensure_ascii=False)

    def _user(self, text):
        return json.dumps({"type": "user", "uuid": "u1", "message": {"role": "user", "content": text}}, ensure_ascii=False)

    def _run(self, ist, stream=None, cancel=None):
        out = []
        t = threading.Thread(target=lambda: out.append(control._wait_turn(
            self.live, transcript.size(self.live.transcript_path), ist, stream, cancel, "hello")))
        t.start()
        return t, out

    def test_hookless_file_append_ends_turn_without_probing(self):
        with mock.patch.object(config, "HOOKLESS_POLL", 10.0):
            t, out = self._run(_ist(lifecycle="unknown"))
            time.sleep(0.1)
            with open(self.tpath, "a", encoding="utf-8") as f:
                f.write(self._user("hello") + "\n" + self._assistant("PONG") + "\n")
            t.join(2.0)
        self.assertFalse(t.is_alive())
        self.assertTrue(out[0].ok)
        self.assertEqual(out[0].text, "PONG")
        self.assertEqual(self._cmds(), [])  # no cmux calls while waiting

    def test_stop_event_waits_for_transcript_flush(self):
        stream = type("S", (), {"q": queue.Queue()})()
        t, out = self._run(_ist(lifecycle="idle"), stream=stream)

        def flush_later():
            time.sleep(0.15)
            with open(self.tpath, "a", encoding="utf-8") as f:
                f.write(self._assistant("LATE-REPLY") + "\n")

        threading.Thread(target=flush_later, daemon=True).start()
        stream.q.put({"name": "agent.hook.Stop", "surface_id": SFACE})
        t.join(3.0)
        self.assertFalse(t.is_alive())
        self.assertTrue(out[0].ok)
        self.assertEqual(out[0].text, "LATE-REPLY")

    def test_stop_event_without_text_is_no_text(self):
        stream = type("S", (), {"q": queue.Queue()})()
        t, out = self._run(_ist(lifecycle="idle"), stream=stream)
        stream.q.put({"name": "agent.hook.Stop", "surface_id": SFACE})
        t.join(3.0)
        self.assertFalse(t.is_alive())
        self.assertFalse(out[0].ok)
        self.assertEqual(out[0].code, "NO_TEXT")

    def test_cancel_wakes_immediately(self):
        stream = type("S", (), {"q": queue.Queue()})()
        cancel = threading.Event()
        t, out = self._run(_ist(lifecycle="idle"), stream=stream, cancel=cancel)
        time.sleep(0.1)
        cancel.set()
        t.join(2.0)
        self.assertFalse(t.is_alive())
        self.assertEqual(out[0].code, "CANCELLED")
        self.assertLess(len(self._cmds()), 2)

    def test_hookless_dialog_detected_by_fallback_probe(self):
        self.states[SFACE] = _ist(SFACE, "dialog", "needsInput")
        self._write_json("states.json", self.states)
        with mock.patch.object(config, "HOOKLESS_POLL", 0.05):
            t, out = self._run(_ist(lifecycle="unknown"))
            t.join(2.0)
        self.assertFalse(t.is_alive())
        self.assertFalse(out[0].ok)
        self.assertEqual(out[0].code, "DIALOG_OPEN")
        self.assertIn("rpc", self._cmds())


class SubmitTests(FakeCmuxCase):
    def setUp(self):
        super().setUp()
        self.tpath = self.tmp / "transcript.jsonl"
        self.tpath.write_text("", encoding="utf-8")
        self.sessions.append(_rec(tpath=str(self.tpath), hook="idle"))
        self.states[SFACE] = _ist(SFACE, "empty", "idle")  # lifecycle known -> hook source
        self._write_json("sessions.json", {"sessions": self.sessions})
        self._write_json("states.json", self.states)

    def test_submit_end_to_end_with_hint_is_event_driven(self):
        reply = json.dumps({
            "type": "assistant", "uuid": "a1",
            "message": {"role": "assistant", "stop_reason": "end_turn", "content": [{"type": "text", "text": "PONG"}]},
        }, ensure_ascii=False)
        hint = discovery.LiveSession(
            session_id=SID, surface_id=SFACE, workspace_id="W", cwd="/Users/xuan/SEC/chat",
            name="chat", state="等待输入", pid=123, updated_at=0.0, updated_at_iso="",
            transcript_path=str(self.tpath), hook_lifecycle="idle",
        )
        with mock.patch.dict(os.environ, {"FAKE_APPEND_PATH": str(self.tpath), "FAKE_APPEND_LINE": reply}):
            out = control.submit(SID, "hello", threading.Event(), hint=hint)
        self.assertTrue(out.ok, out)
        self.assertEqual(out.text, "PONG")
        self.assertIsNotNone(out.live)
        self.assertEqual(out.live.session_id, SID)
        self.assertEqual(out.live.surface_id, SFACE)
        cmds = self._cmds()
        self.assertNotIn("sessions", cmds)  # hint reused from resume
        self.assertNotIn("tree", cmds)
        self.assertNotIn("--snapshot", " ".join(" ".join(c["argv"]) for c in self._calls()))
        self.assertIn("paste", cmds)
        pasted = [c for c in self._calls() if c["argv"][0] == "paste"][0]
        self.assertEqual(pasted["stdin"], "hello")
        self.assertNotIn("hello", " ".join(pasted["argv"]))


class ReadHintTests(FakeCmuxCase):
    def setUp(self):
        super().setUp()
        for p in (
            mock.patch.object(config, "CONFIG_FILE", None),
            mock.patch.object(config, "SELF_PATH", None),
        ):
            p.start()
            self._patches.append(p)
        self.tpath = self.tmp / "transcript.jsonl"
        self.tpath.write_text(
            json.dumps(
                {"type": "user", "uuid": "u1", "message": {"role": "user", "content": "hi"}},
                ensure_ascii=False,
            )
            + "\n"
            + json.dumps(
                {
                    "type": "assistant",
                    "uuid": "a1",
                    "message": {
                        "role": "assistant",
                        "stop_reason": "end_turn",
                        "content": [{"type": "text", "text": "PONG"}],
                    },
                },
                ensure_ascii=False,
            )
            + "\n",
            encoding="utf-8",
        )
        self.sessions.append(_rec(tpath=str(self.tpath)))
        self.states[SFACE] = _ist(SFACE, "empty", "idle")
        self._write_json("sessions.json", {"sessions": self.sessions})
        self._write_json("states.json", self.states)
        self.hint = discovery.LiveSession(
            session_id=SID,
            surface_id=SFACE,
            workspace_id="W",
            cwd="/Users/xuan/SEC/chat",
            name="chat",
            state="等待输入",
            pid=123,
            updated_at=0.0,
            updated_at_iso="",
            transcript_path=str(self.tpath),
            hook_lifecycle="idle",
        )

    def _read(self, srv, mid=1, text="/read"):
        sent = []
        srv._send = lambda obj: sent.append(obj)
        srv.feed_line(
            json.dumps(
                {
                    "jsonrpc": "2.0",
                    "id": mid,
                    "method": "session/prompt",
                    "params": {"sessionId": SID, "prompt": [{"type": "text", "text": text}]},
                }
            )
        )
        deadline = time.time() + 2.0
        while time.time() < deadline:
            for m in sent:
                if m.get("id") == mid:
                    chunks = [x for x in sent if x.get("method") == "session/update"]
                    return chunks[-1]["params"]["update"]["content"]["text"]
            time.sleep(0.01)
        self.fail(f"no response; sent={sent}")

    def test_read_with_hint_skips_sessions_list_and_keeps_state_live(self):
        # The cached hint says idle, but the RPC now reports running: the
        # header must show the fresh state and the hint must be refreshed.
        self.states[SFACE] = _ist(SFACE, "empty", "running")
        self._write_json("states.json", self.states)
        srv = acp_server.AcpServer()
        srv._hints[SID] = self.hint
        txt = self._read(srv)
        cmds = self._cmds()
        self.assertNotIn("sessions", cmds)
        self.assertIn("rpc", cmds)
        self.assertIn("PONG", txt)
        self.assertIn("正在运行", txt)
        self.assertEqual(srv._hints[SID].state, "正在运行")

    def test_read_without_hint_falls_back_to_full_lookup(self):
        srv = acp_server.AcpServer()
        txt = self._read(srv)
        cmds = self._cmds()
        self.assertIn("sessions", cmds)
        self.assertIn("rpc", cmds)
        self.assertIn("PONG", txt)
        self.assertIn("等待输入", txt)
        self.assertEqual(srv._hints[SID].state, "等待输入")

    def test_read_with_stale_hint_falls_back_to_full_lookup(self):
        stale = discovery.LiveSession(
            session_id=SID,
            surface_id=SFACE2,  # not_found in states.json -> hint is stale
            workspace_id="W",
            cwd="/Users/xuan/SEC/chat",
            name="chat",
            state="等待输入",
            pid=123,
            updated_at=0.0,
            updated_at_iso="",
            transcript_path=str(self.tpath),
            hook_lifecycle="idle",
        )
        srv = acp_server.AcpServer()
        srv._hints[SID] = stale
        txt = self._read(srv)
        cmds = self._cmds()
        self.assertIn("sessions", cmds)
        self.assertIn("PONG", txt)
        self.assertEqual(srv._hints[SID].surface_id, SFACE)


if __name__ == "__main__":
    unittest.main()
