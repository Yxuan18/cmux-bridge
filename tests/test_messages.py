"""User-facing copy: one voice, names the session, no internal jargon."""

import datetime
import json
import os
import re
import sys
import tempfile
import unittest

sys.path.insert(0, os.path.join(os.path.dirname(__file__), ".."))

from cmux_bridge import discovery, messages  # noqa: E402

JARGON = [
    "acp",
    "cmux-bridge",
    "surface",
    "transcript",
    "socket",
    "Esc",
    "SessionEnd",
    "session id",
    "unbound",
]


class OnboardingTests(unittest.TestCase):
    def test_lists_sessions_with_numbers_matching_list_order(self):
        t = messages.onboarding([("chat", "等待输入"), ("tstools", "正在运行")])
        self.assertIn("1. chat — 💤 等待输入", t)
        self.assertIn("2. tstools — ⏳ 正在运行", t)
        self.assertIn("/switch 1", t)
        self.assertIn("/list", t)

    def test_no_sessions_points_to_list(self):
        t = messages.onboarding([])
        self.assertIn("/list", t)
        self.assertIn("/new", t)
        self.assertNotIn("/switch", t)

    def test_list_error_says_cmux_may_be_down(self):
        t = messages.onboarding(None, error="boom")
        self.assertIn("/list", t)
        self.assertIn("cmux", t)

    def test_every_failure_names_the_session_or_says_what_next(self):
        for fn in (
            messages.busy_lock,
            messages.busy_running,
            messages.session_gone,
            messages.state_unknown,
            messages.dialog_open,
            messages.draft_present,
            messages.no_ack,
            messages.timeout,
            messages.cancelled,
            messages.no_text,
            messages.session_ended,
            messages.dialog_during_turn,
        ):
            t = fn("chat")
            self.assertIn("「chat」", t, fn.__name__)
            self.assertTrue("/" in t or "再" in t, f"{fn.__name__} should point at a next step: {t}")

    def test_list_message_carries_no_jargon(self):
        blobs = [
            messages.onboarding([("chat", "等待输入")]),
            messages.onboarding([]),
            messages.onboarding(None, error="x"),
            messages.empty(),
            messages.busy_lock("chat"),
            messages.busy_running("chat"),
            messages.cmux_timeout(),
            messages.cmux_down(),
            messages.session_gone("chat"),
            messages.state_unknown("chat"),
            messages.dialog_open("chat"),
            messages.draft_present("chat"),
            messages.duplicate(),
            messages.cmd_failed("x"),
            messages.no_ack("chat"),
            messages.timeout("chat"),
            messages.cancelled("chat"),
            messages.no_text("chat"),
            messages.session_ended("chat"),
            messages.internal("x"),
            messages.dialog_during_turn("chat"),
            messages.read_header("chat", 3, "等待输入"),
            messages.read_empty("chat", "等待输入"),
            messages.reply_tag("chat", "等待输入"),
            messages.read_no_path("chat"),
            messages.read_more_hint(),
            messages.not_text(),
            messages.list_unavailable("x"),
            messages.new_session_failed(),
        ]
        for b in blobs:
            for word in JARGON:
                self.assertNotIn(word.lower(), b.lower(), f"{word!r} in {b!r}")


class TitleAndTimeTests(unittest.TestCase):
    def _sess(self, state="等待输入", transcript_path=""):
        return discovery.LiveSession(
            session_id="11111111-2222-3333-4444-555555555555",
            surface_id="AAAAAAAA-BBBB-CCCC-DDDD-EEEEEEEEEEEE",
            workspace_id="W",
            cwd="/Users/xuan/SEC/tstools",
            name="tstools",
            state=state,
            pid=1,
            updated_at=1.0,
            updated_at_iso="",
            transcript_path=transcript_path,
        )

    def test_title_has_state_badge(self):
        self.assertEqual(self._sess().title, "tstools · 💤 等待输入")
        self.assertEqual(self._sess("正在运行").title, "tstools · ⏳ 正在运行")
        self.assertEqual(self._sess("等待确认").title, "tstools · ❗ 等待确认")

    def test_title_and_label_include_recent_task(self):
        fd, path = tempfile.mkstemp(suffix=".jsonl")
        with os.fdopen(fd, "w", encoding="utf-8") as f:
            row = {"type": "user", "uuid": "u1", "message": {"role": "user", "content": "  帮我修\n这个 bug  "}}
            f.write(json.dumps(row, ensure_ascii=False) + "\n")
        try:
            s = self._sess(transcript_path=path)
            self.assertEqual(s.title, "tstools · 💤 等待输入 · 帮我修 这个 bug")
            self.assertEqual(s.label, "tstools · 帮我修 这个 bug")
        finally:
            os.unlink(path)

    def test_updated_at_is_local_with_offset(self):
        s = discovery._local_iso(1798340000.0)
        self.assertRegex(s, r"^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}[+-]\d{2}:\d{2}$")
        self.assertAlmostEqual(datetime.datetime.fromisoformat(s).timestamp(), 1798340000.0, delta=1)

    def test_state_label_unknown_state_is_plain(self):
        self.assertEqual(discovery.state_label("别的"), "别的")

    def test_read_header_carries_state_and_reply_tag(self):
        self.assertEqual(
            messages.read_header("chat", 5, "等待输入"),
            "📋 「chat」 · 💤 等待输入 · 最近 5 条：",
        )
        self.assertEqual(messages.read_header("chat", 5), "📋 「chat」最近 5 条：")
        self.assertEqual(messages.reply_tag("chat", "等待输入"), "— 「chat」 · 💤 等待输入")
        self.assertEqual(messages.reply_tag("chat"), "— 「chat」")

    def test_durations_follow_config_values(self):
        self.assertIn("30 秒内", messages.duplicate(30))
        self.assertIn("15 秒内", messages.no_ack("chat", 15))
        self.assertIn("等了 30 分钟", messages.timeout("chat", 1800))
        self.assertIn("等了 2 分钟还没有回复", messages.timeout("chat", 120))
        self.assertIn("1.5 分钟", messages.timeout("chat", 90))


if __name__ == "__main__":
    unittest.main()
