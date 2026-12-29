"""Black-box tests for the Rust binary (bin/cmux-bridge) and a differential
parity check against the Python ACP server (cmux_bridge.acp_server).

The Rust binary is driven only through its public interfaces (stdin/stdout
ACP JSON-RPC and the `list`/`version` CLI) with a fake cmux CLI on PATH and a
fake `claude` process (a symlink to /bin/sleep named claude) so discovery's
real pid + ps comm checks run for real.
"""

import json
import os
import shutil
import subprocess
import sys
import tempfile
import threading
import time
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
RUST_BIN = ROOT / "bin" / "cmux-bridge"
PY = str(ROOT / ".venv" / "bin" / "python")

SID = "11111111-2222-3333-4444-555555555555"
SFACE = "AAAAAAAA-BBBB-CCCC-DDDD-EEEEEEEEEEEE"
SID2 = "22222222-2222-3333-4444-555555555555"
SFACE2 = "BBBBBBBB-BBBB-CCCC-DDDD-EEEEEEEEEEEE"
SID3 = "33333333-2222-3333-4444-555555555555"
SFACE3 = "CCCCCCCC-BBBB-CCCC-DDDD-EEEEEEEEEEEE"

_FAKE_CMUX = r'''#!{python}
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
    sp = os.path.join(d, "sessions.json")
    if os.path.exists(sp):
        sys.stdout.write(open(sp, encoding="utf-8").read())
        sys.exit(0)
    sys.stderr.write("Error: cmux socket down\n")
    sys.exit(1)
if cmd == "new-workspace":
    args = argv[1:]
    def opt(name):
        i = args.index(name) if name in args else -1
        return args[i + 1] if i >= 0 and i + 1 < len(args) else ""
    cwd = opt("--cwd")
    command = opt("--command")
    if not cwd or not os.path.isdir(cwd) or not command:
        sys.stderr.write("Error: bad new-workspace args\n")
        sys.exit(2)
    sp = os.path.join(d, "sessions.json")
    data = json.loads(open(sp, encoding="utf-8").read())
    sessions = data.get("sessions") or []
    if not sessions:
        sys.stderr.write("Error: no seed session for new-workspace\n")
        sys.exit(3)
    pid = sessions[0].get("pid")
    transcript = sessions[0].get("transcript_path") or os.path.join(d, "transcript.jsonl")
    sessions = [s for s in sessions if s.get("session_id") != "{sid3}"]
    sessions.append({{"agent": "claude", "active_for_surface": True,
                      "session_id": "{sid3}", "surface_id": "{sface3}",
                      "workspace_id": "W2", "cwd": cwd, "pid": pid,
                      "agent_lifecycle": "idle", "updated_at_unix": 1798350001.0,
                      "transcript_path": transcript}})
    open(sp, "w", encoding="utf-8").write(json.dumps({{"sessions": sessions}}, ensure_ascii=False))
    states_p = os.path.join(d, "states.json")
    states = json.loads(open(states_p, encoding="utf-8").read())
    states["{sface3}"] = {{"surface_id": "{sface3}", "state": "empty", "lifecycle": "idle", "agent": True}}
    open(states_p, "w", encoding="utf-8").write(json.dumps(states, ensure_ascii=False))
    sys.stdout.write("OK workspace:1000020015\n")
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
    fp = os.path.join(d, "paste_fail.json")
    if os.path.exists(fp):
        info = json.loads(open(fp, encoding="utf-8").read())
        sys.stderr.write(info.get("err", "Error: paste failed\n"))
        sys.exit(int(info.get("rc", 1)))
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
if cmd == "send-key":
    sys.exit(0)
sys.exit(0)
'''


def _user(text):
    return json.dumps({"type": "user", "uuid": "u1", "message": {"role": "user", "content": text}}, ensure_ascii=False)


def _assistant(text):
    return json.dumps({
        "type": "assistant", "uuid": "a1",
        "message": {"role": "assistant", "stop_reason": "end_turn", "content": [{"type": "text", "text": text}]},
    }, ensure_ascii=False)


class Env:
    """One isolated fake cmux world + one ACP server subprocess."""

    def __init__(self, dir_, argv, extra_env=None):
        self.dir = Path(dir_)
        self.script = self.dir / "cmux"
        self.script.write_text(_FAKE_CMUX.format(python=PY, sid3=SID3, sface3=SFACE3), encoding="utf-8")
        os.chmod(self.script, 0o755)
        self.transcript = self.dir / "transcript.jsonl"
        self.transcript.write_text("", encoding="utf-8")
        self.sessions = []
        self.states = {}
        self._write_json("sessions.json", {"sessions": []})
        self._write_json("states.json", {})
        self.claude = None
        self.proc = None
        self.argv = argv
        self.extra_env = extra_env or {}
        self.sends = {}
        self.buf = b""

    def _write_json(self, name, obj):
        (self.dir / name).write_text(json.dumps(obj, ensure_ascii=False), encoding="utf-8")

    def add_session(self, sid=SID, sf=SFACE, cwd="/Users/xuan/SEC/chat", hook="idle", state="empty", lifecycle="idle"):
        link = self.dir / "claude"
        if not link.exists():
            os.symlink("/bin/sleep", link)
        if self.claude is None:
            self.claude = subprocess.Popen([str(link), "120"], stdin=subprocess.DEVNULL,
                                           stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        self.sessions.append({
            "agent": "claude", "active_for_surface": True,
            "session_id": sid, "surface_id": sf, "workspace_id": "W",
            "cwd": cwd, "pid": self.claude.pid, "agent_lifecycle": hook,
            "updated_at_unix": 1798350000.0, "transcript_path": str(self.transcript),
        })
        self.states[sf] = {"surface_id": sf, "state": state, "lifecycle": lifecycle,
                           "agent": lifecycle != "unknown"}
        self._write_json("sessions.json", {"sessions": self.sessions})
        self._write_json("states.json", self.states)

    def start(self, append_line=None):
        env = dict(os.environ)
        env["FAKE_CMUX_DIR"] = str(self.dir)
        env["FAKE_EVENTS_SLEEP"] = "30"
        env["CMUX_BRIDGE_CMUX_BIN"] = str(self.script)
        env["CMUX_BRIDGE_CMUX_SOCKET"] = ""
        env["CMUX_BRIDGE_STATE_DIR"] = str(self.dir / "state")
        env["CMUX_BRIDGE_CONFIG"] = ""
        env["CMUX_BRIDGE_REPLY_TAG"] = "off"
        env["PYTHONPATH"] = str(ROOT)
        if append_line:
            env["FAKE_APPEND_PATH"] = str(self.transcript)
            env["FAKE_APPEND_LINE"] = append_line
        env.update(self.extra_env)
        self.proc = subprocess.Popen(
            self.argv, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
            env=env, cwd=str(self.dir),
        )
        return self

    def send(self, obj):
        self.proc.stdin.write((json.dumps(obj, ensure_ascii=False) + "\n").encode("utf-8"))
        self.proc.stdin.flush()

    def send_raw(self, line):
        self.proc.stdin.write(line.encode("utf-8"))
        self.proc.stdin.flush()

    def _read_line(self, timeout):
        res = []

        def reader():
            res.append(self.proc.stdout.readline())

        t = threading.Thread(target=reader, daemon=True)
        t.start()
        t.join(timeout)
        if not res or not res[0]:
            return None
        return json.loads(res[0].decode("utf-8"))

    def msgs(self, count, timeout=5.0):
        out = []
        deadline = time.time() + timeout
        while len(out) < count and time.time() < deadline:
            m = self._read_line(max(0.05, deadline - time.time()))
            if m is None:
                if self.proc.poll() is not None:
                    break
                continue
            out.append(m)
        return out

    def request(self, mid, method, params=None, timeout=5.0):
        msg = {"jsonrpc": "2.0", "id": mid, "method": method}
        if params is not None:
            msg["params"] = params
        self.send(msg)
        deadline = time.time() + timeout
        seen = []
        while time.time() < deadline:
            m = self._read_line(max(0.05, deadline - time.time()))
            if m is None:
                if self.proc.poll() is not None:
                    break
                continue
            seen.append(m)
            if m.get("id") == mid and ("result" in m or "error" in m):
                return m, seen
        raise AssertionError(f"no response for id={mid}; seen={seen}")

    def notify(self, method, params=None):
        msg = {"jsonrpc": "2.0", "method": method}
        if params is not None:
            msg["params"] = params
        self.send(msg)

    def calls(self):
        p = self.dir / "log.jsonl"
        if not p.exists():
            return []
        return [json.loads(ln) for ln in p.read_text(encoding="utf-8").splitlines() if ln.strip()]

    def cmds(self):
        return [c["argv"][0] for c in self.calls()]

    def close(self):
        try:
            if self.proc and self.proc.stdin:
                self.proc.stdin.close()
        except OSError:
            pass
        if self.proc:
            try:
                self.proc.wait(timeout=5)
            except subprocess.TimeoutExpired:
                self.proc.kill()
                self.proc.wait()
            try:
                if self.proc.stdout:
                    self.proc.stdout.close()
            except OSError:
                pass
        if self.claude:
            self.claude.kill()
            self.claude.wait()


class RustBlackBox(unittest.TestCase):
    def setUp(self):
        if not RUST_BIN.exists():
            self.skipTest(f"missing {RUST_BIN}")
        self.tmp = tempfile.mkdtemp(prefix="cmux-bridge-rust-")
        self.env = Env(self.tmp, [str(RUST_BIN)])

    def tearDown(self):
        self.env.close()
        shutil.rmtree(self.tmp, ignore_errors=True)

    def _start(self, append_line=None, extra_env=None):
        if extra_env:
            self.env.extra_env.update(extra_env)
        self.env.start(append_line)
        return self.env

    def test_initialize_caps(self):
        e = self._start()
        r, _ = e.request(1, "initialize", {"protocolVersion": 1})
        caps = r["result"]["agentCapabilities"]
        self.assertTrue(caps["loadSession"])
        self.assertIsInstance(caps["sessionCapabilities"]["list"], dict)
        self.assertIsInstance(caps["sessionCapabilities"]["resume"], dict)
        self.assertEqual(r["result"]["protocolVersion"], 1)
        self.assertEqual(r["result"]["agentInfo"]["name"], "cmux-bridge")

    def test_session_list_and_resume_errors(self):
        self.env.add_session()
        e = self._start()
        r, _ = e.request(2, "session/list", {"cwd": "/Users/xuan/SEC"})
        s = r["result"]["sessions"]
        self.assertEqual(len(s), 1)
        self.assertEqual(s[0]["sessionId"], SID)
        self.assertEqual(s[0]["cwd"], "")
        self.assertIn("chat", s[0]["title"])
        self.assertIn("等待输入", s[0]["title"])
        self.assertRegex(s[0]["updatedAt"], r"^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}[+-]\d{2}:\d{2}$")

        r, _ = e.request(3, "session/resume", {"sessionId": SID, "cwd": ""})
        self.assertEqual(r["result"]["sessionId"], SID)
        r, _ = e.request(4, "session/resume", {"sessionId": "99999999-2222-3333-4444-555555555555"})
        self.assertEqual(r["error"]["code"], -32001)
        r, _ = e.request(5, "session/resume", {"sessionId": "bad"})
        self.assertEqual(r["error"]["code"], -32602)
        r, _ = e.request(6, "session/resume", {"sessionId": "cmux-unbound"})
        self.assertEqual(r["result"]["sessionId"], "cmux-unbound")

    def test_unbound_onboarding_never_submits(self):
        self.env.add_session()
        e = self._start()
        r, msgs = e.request(2, "session/prompt",
                            {"sessionId": "cmux-unbound", "prompt": [{"type": "text", "text": "hi"}]})
        self.assertEqual(r["result"]["stopReason"], "end_turn")
        chunks = [m["params"]["update"]["content"]["text"] for m in msgs if m.get("method") == "session/update"]
        self.assertIn("/switch", chunks[-1])
        self.assertIn("/new", chunks[-1])
        self.assertIn("1. chat", chunks[-1])
        self.assertNotIn("paste", e.cmds())

    def test_new_session_spawns_workspace_and_prompts_it(self):
        self.env.add_session()
        e = self._start(append_line=_assistant("PONG"))
        r, _ = e.request(1, "session/new", {"cwd": "/tmp"})
        self.assertEqual(r["result"]["sessionId"], SID3)
        spawn = [c for c in e.calls() if c["argv"][0] == "new-workspace"]
        self.assertEqual(len(spawn), 1)
        self.assertEqual(
            spawn[0]["argv"],
            ["new-workspace", "--name", "新会话", "--cwd", "/tmp",
             "--command", "claude --dangerously-skip-permissions"],
        )
        r, msgs = e.request(2, "session/prompt",
                            {"sessionId": SID3, "prompt": [{"type": "text", "text": "hi"}]})
        self.assertEqual(r["result"]["stopReason"], "end_turn")
        chunks = [m["params"]["update"]["content"]["text"] for m in msgs if m.get("method") == "session/update"]
        self.assertEqual(chunks, ["PONG"])
        self.assertEqual([c["stdin"] for c in e.calls() if c["argv"][0] == "paste"], ["hi"])

    def test_new_session_failure_reports_guidance_without_submit(self):
        self.env.add_session()
        e = self._start()
        r, _ = e.request(1, "session/new", {"cwd": "/nonexistent/cmux-bridge-no-such-dir"})
        self.assertEqual(r["result"]["sessionId"], "cmux-unbound")
        r, msgs = e.request(2, "session/prompt",
                            {"sessionId": "cmux-unbound", "prompt": [{"type": "text", "text": "hi"}]})
        self.assertEqual(r["result"]["stopReason"], "end_turn")
        chunks = [m["params"]["update"]["content"]["text"] for m in msgs if m.get("method") == "session/update"]
        self.assertIn("新会话没有起来", chunks[-1])
        self.assertNotIn("new-workspace", e.cmds())
        self.assertNotIn("paste", e.cmds())

    def test_prompt_roundtrip_sender_prefix_read_and_duplicate(self):
        self.env.add_session()
        self.env.transcript.write_text(_user("你好") + "\n" + _assistant("PREV") + "\n", encoding="utf-8")
        e = self._start(append_line=_assistant("PONG"))
        # /read intercepts: reads transcript, does not paste
        r, msgs = e.request(1, "session/prompt", {"sessionId": SID, "prompt": [{"type": "text", "text": "/read 2"}]})
        txt = [m["params"]["update"]["content"]["text"] for m in msgs if m.get("method") == "session/update"][0]
        self.assertTrue(txt.startswith("📋 「chat」 · 💤 等待输入 · 最近 2 条："), txt)
        self.assertIn("Claude：PREV", txt)
        self.assertNotIn("paste", e.cmds())

        # non-text block rejected
        r, _ = e.request(2, "session/prompt", {"sessionId": SID, "prompt": [{"type": "image", "data": "xx"}]})
        self.assertEqual(r["error"]["code"], -32002)

        # normal prompt with sender prefix: stripped before paste, response from transcript append
        text = '[cc-connect sender_id=ou_1 platform=cloud_web]\nhello'
        r, msgs = e.request(3, "session/prompt", {"sessionId": SID, "prompt": [{"type": "text", "text": text}]})
        self.assertEqual(r["result"]["stopReason"], "end_turn")
        chunks = [m["params"]["update"]["content"]["text"] for m in msgs if m.get("method") == "session/update"]
        self.assertEqual(chunks, ["PONG"])
        pastes = [c for c in e.calls() if c["argv"][0] == "paste"]
        self.assertEqual(len(pastes), 1)
        self.assertEqual(pastes[0]["stdin"], "hello")
        self.assertNotIn("hello", " ".join(pastes[0]["argv"]))
        self.assertEqual(pastes[0]["argv"][-1], "-")

        # duplicate within 30 s: refused before paste
        r, msgs = e.request(4, "session/prompt", {"sessionId": SID, "prompt": [{"type": "text", "text": "hello"}]})
        self.assertEqual(r["result"]["stopReason"], "end_turn")
        chunks = [m["params"]["update"]["content"]["text"] for m in msgs if m.get("method") == "session/update"]
        self.assertTrue(chunks[0].startswith("⚠️"), chunks)
        self.assertIn("跳过", chunks[0])
        self.assertEqual(len([c for c in e.calls() if c["argv"][0] == "paste"]), 1)

    def test_reply_tag_changed_appends_identity_once(self):
        self.env.add_session()
        e = self._start(append_line=_assistant("PONG"), extra_env={"CMUX_BRIDGE_REPLY_TAG": "changed"})
        r, msgs = e.request(1, "session/prompt", {"sessionId": SID, "prompt": [{"type": "text", "text": "one"}]})
        chunks = [m["params"]["update"]["content"]["text"] for m in msgs if m.get("method") == "session/update"]
        self.assertEqual(chunks[-1], "PONG\n\n— 「chat」 · 💤 等待输入")
        r, msgs = e.request(2, "session/prompt", {"sessionId": SID, "prompt": [{"type": "text", "text": "two"}]})
        chunks = [m["params"]["update"]["content"]["text"] for m in msgs if m.get("method") == "session/update"]
        self.assertEqual(chunks[-1], "PONG")

    def test_draft_and_dialog_refused_without_paste(self):
        self.env.add_session(state="draft", lifecycle="idle")
        e = self._start()
        r, msgs = e.request(1, "session/prompt", {"sessionId": SID, "prompt": [{"type": "text", "text": "hi"}]})
        chunks = [m["params"]["update"]["content"]["text"] for m in msgs if m.get("method") == "session/update"]
        self.assertTrue(chunks[0].startswith("⚠️"))
        self.assertIn("草稿", chunks[0])
        self.assertNotIn("paste", e.cmds())

        self.env.close()
        self.tmp = tempfile.mkdtemp(prefix="cmux-bridge-rust-")
        self.env = Env(self.tmp, [str(RUST_BIN)])
        self.env.add_session(state="dialog", lifecycle="needsInput")
        e = self._start()
        r, msgs = e.request(1, "session/prompt", {"sessionId": SID, "prompt": [{"type": "text", "text": "hi"}]})
        chunks = [m["params"]["update"]["content"]["text"] for m in msgs if m.get("method") == "session/update"]
        self.assertTrue(chunks[0].startswith("⚠️"))
        self.assertIn("确认框", chunks[0])
        self.assertNotIn("paste", e.cmds())

    def test_cancel_notification_wakes_prompt(self):
        self.env.add_session()
        e = self._start(append_line=None)  # paste appends nothing -> waits
        e.send({"jsonrpc": "2.0", "id": 1, "method": "session/prompt",
                "params": {"sessionId": SID, "prompt": [{"type": "text", "text": "long task"}]}})
        deadline = time.time() + 5
        while not any(c["argv"][0] == "paste" for c in e.calls()) and time.time() < deadline:
            time.sleep(0.02)
        self.assertTrue(any(c["argv"][0] == "paste" for c in e.calls()))
        e.notify("session/cancel", {"sessionId": SID})
        deadline = time.time() + 5
        got = []
        while time.time() < deadline:
            m = e._read_line(0.2)
            if m is None:
                continue
            got.append(m)
            if m.get("id") == 1:
                break
        resp = [m for m in got if m.get("id") == 1]
        self.assertTrue(resp, got)
        self.assertEqual(resp[0]["result"]["stopReason"], "end_turn")
        chunks = [m["params"]["update"]["content"]["text"] for m in got if m.get("method") == "session/update"]
        self.assertTrue(any("中断" in c for c in chunks), chunks)
        # cancel(session/cancel) wakes the prompt and separately sends Esc; the
        # prompt reply can win the race, so wait for the send-key call.
        deadline = time.time() + 3
        while "send-key" not in e.cmds() and time.time() < deadline:
            time.sleep(0.02)
        self.assertIn("send-key", e.cmds())

    def test_unknown_method_and_bad_json(self):
        e = self._start()
        e.send_raw("not json at all\n")
        r, _ = e.request(2, "session/bogus", {})
        self.assertEqual(r["error"]["code"], -32601)
        self.assertIn("session/bogus", r["error"]["message"])

    def test_cli_version_and_list(self):
        out = subprocess.run([str(RUST_BIN), "version"], capture_output=True, text=True, timeout=5)
        self.assertEqual(out.returncode, 0)
        self.assertEqual(out.stdout.strip(), "0.1.0")
        self.env.add_session()
        env = dict(os.environ, CMUX_BRIDGE_CMUX_BIN=str(self.env.script),
                   CMUX_BRIDGE_CMUX_SOCKET="",
                   CMUX_BRIDGE_STATE_DIR=str(self.env.dir / "state"), FAKE_CMUX_DIR=str(self.env.dir))
        out = subprocess.run([str(RUST_BIN), "list"], capture_output=True, text=True, timeout=10, env=env)
        self.assertEqual(out.returncode, 0, out.stderr)
        self.assertIn("01. chat · 等待输入", out.stdout)
        self.assertIn(f"session={SID[:8]}", out.stdout)
        out = subprocess.run([str(RUST_BIN), "nope"], capture_output=True, text=True, timeout=5)
        self.assertEqual(out.returncode, 2)


def _normalize_call(c):
    argv = []
    for a in c["argv"]:
        if a.startswith("{") and a.endswith("}"):
            try:
                argv.append(json.loads(a))
            except json.JSONDecodeError:
                argv.append(a)
        else:
            argv.append(a)
    return {"argv": argv, "stdin": c["stdin"]}


class DifferentialParity(unittest.TestCase):
    """Feed the same scripted ACP sequence to the Python server and the Rust
    binary; the JSON messages and the cmux CLI calls must match."""

    def _run(self, argv, dir_):
        D = Path(dir_)
        env = Env(dir_, argv)
        env.add_session()
        env.add_session(sid=SID2, sf=SFACE2, cwd="/Users/xuan/SEC/zzz",
                        hook="running", state="empty", lifecycle="running")
        env.transcript.write_text(_user("你好") + "\n" + _assistant("PREV") + "\n", encoding="utf-8")
        e = env.start(append_line=_assistant("PONG"))
        out = []

        def set_state(state, lifecycle=None):
            states = json.loads((D / "states.json").read_text(encoding="utf-8"))
            states[SFACE]["state"] = state
            if lifecycle is not None:
                states[SFACE]["lifecycle"] = lifecycle
            (D / "states.json").write_text(json.dumps(states), encoding="utf-8")

        def paste_fail(err=None, rc=1):
            fp = D / "paste_fail.json"
            if err is None:
                if fp.exists():
                    fp.unlink()
            else:
                fp.write_text(json.dumps({"rc": rc, "err": err}), encoding="utf-8")

        try:
            def req(mid, method, params=None):
                r, msgs = e.request(mid, method, params)
                out.extend(msgs)
                return r

            req(1, "initialize", {"protocolVersion": 1})
            req(2, "session/list", {"cwd": "/Users/xuan/SEC"})
            # P1-3 (Python reference only so far): /read reuses the cached
            # resume hint and skips `sessions list`. Keep /read before the
            # resume so this differential run compares the no-hint path until
            # the Rust port picks up P1-3.
            req(8, "session/prompt", {"sessionId": SID, "prompt": [{"type": "text", "text": "/read 3"}]})
            req(3, "session/resume", {"sessionId": SID, "cwd": ""})
            req(4, "session/resume", {"sessionId": "99999999-2222-3333-4444-555555555555"})
            req(5, "session/resume", {"sessionId": "bad"})
            req(6, "session/new", {"cwd": "/tmp"})
            req(7, "session/prompt", {"sessionId": "cmux-unbound", "prompt": [{"type": "text", "text": "hi"}]})
            req(9, "session/prompt", {"sessionId": SID, "prompt": [{"type": "image", "data": "x"}]})
            # unknown screen state -> STATE_UNKNOWN
            set_state("unknown", "unknown")
            req(10, "session/prompt", {"sessionId": SID, "prompt": [{"type": "text", "text": "q0"}]})
            # running turn reported by both hook record and input_state (no hint: SID2)
            req(11, "session/prompt", {"sessionId": SID2, "prompt": [{"type": "text", "text": "q1"}]})
            set_state("empty", "idle")
            # empty prompt
            req(12, "session/prompt", {"sessionId": SID, "prompt": [{"type": "text", "text": "   "}]})
            # paste guard failures
            paste_fail("Error: paste: X is waiting on a question or dialog, so nothing was sent.\n")
            req(13, "session/prompt", {"sessionId": SID, "prompt": [{"type": "text", "text": "q2"}]})
            paste_fail("Error: paste: Y holds text someone is typing (draft), so nothing was sent.\n")
            req(14, "session/prompt", {"sessionId": SID, "prompt": [{"type": "text", "text": "q3"}]})
            paste_fail("Error: boom\n", rc=2)
            req(15, "session/prompt", {"sessionId": SID, "prompt": [{"type": "text", "text": "q4"}]})
            paste_fail(None)
            # real roundtrip then duplicate
            req(16, "session/prompt", {"sessionId": SID, "prompt": [{"type": "text", "text": "hello"}]})
            req(17, "session/prompt", {"sessionId": SID, "prompt": [{"type": "text", "text": "hello"}]})
            req(18, "session/cancel", {"sessionId": SID})
            req(19, "session/bogus", {})
            # cmux unavailable: sessions.json missing -> deterministic error text
            (D / "sessions.json").unlink()
            req(20, "session/list", {})
            req(21, "session/resume", {"sessionId": SID})
        finally:
            env.close()
        return out, [_normalize_call(c) for c in env.calls()]

    @staticmethod
    def _canonical(calls):
        """Parallel per-session rpc calls have no defined order; sort runs of them."""
        out = []
        run = []
        for c in calls:
            is_rpc = bool(c["argv"]) and c["argv"][0] == "rpc"
            if is_rpc:
                run.append(c)
            else:
                if run:
                    out.extend(sorted(run, key=lambda x: json.dumps(x, sort_keys=True, ensure_ascii=False)))
                    run = []
                out.append(c)
        if run:
            out.extend(sorted(run, key=lambda x: json.dumps(x, sort_keys=True, ensure_ascii=False)))
        return out

    def test_python_and_rust_produce_same_messages_and_cmux_calls(self):
        if not RUST_BIN.exists():
            self.skipTest(f"missing {RUST_BIN}")
        d1 = tempfile.mkdtemp(prefix="cmux-bridge-par-py-")
        d2 = tempfile.mkdtemp(prefix="cmux-bridge-par-rs-")
        try:
            py_msgs, py_calls = self._run([PY, "-m", "cmux_bridge.acp_server"], d1)
            rs_msgs, rs_calls = self._run([str(RUST_BIN)], d2)
        finally:
            shutil.rmtree(d1, ignore_errors=True)
            shutil.rmtree(d2, ignore_errors=True)
        self.assertEqual(py_msgs, rs_msgs)
        self.assertEqual(self._canonical(py_calls), self._canonical(rs_calls))


if __name__ == "__main__":
    unittest.main()
