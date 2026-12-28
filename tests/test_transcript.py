"""Transcript parsing tests. Fixtures mirror the real Claude Code JSONL shapes
observed in the isolated test session on 2026-12-26 (see RESEARCH.md 3.7)."""

import json
import os
import sys
import tempfile
import unittest

sys.path.insert(0, os.path.join(os.path.dirname(__file__), ".."))

from cmux_bridge import transcript  # noqa: E402


def _write(rows):
    fd, path = tempfile.mkstemp(suffix=".jsonl")
    with os.fdopen(fd, "w", encoding="utf-8") as f:
        for r in rows:
            f.write(json.dumps(r, ensure_ascii=False) + "\n")
    return path


USER1 = {"type": "user", "uuid": "u1", "message": {"role": "user", "content": "请仅回复 PONG，不调用任何工具，不修改任何文件。"}}
THINK = {
    "type": "assistant",
    "uuid": "a0",
    "message": {"role": "assistant", "stop_reason": "end_turn", "content": [{"type": "thinking", "thinking": "..."}]},
}
TEXT = {
    "type": "assistant",
    "uuid": "a1",
    "message": {"role": "assistant", "stop_reason": "end_turn", "content": [{"type": "text", "text": "PONG"}]},
}
TOOLUSE = {
    "type": "assistant",
    "uuid": "a2",
    "message": {"role": "assistant", "stop_reason": "tool_use", "content": [{"type": "text", "text": "让我问你"}, {"type": "tool_use", "id": "t1", "name": "AskUserQuestion", "input": {}}]},
}
TOOLRESULT = {
    "type": "user",
    "uuid": "u2",
    "message": {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t1", "content": "The user doesn't want to proceed"}]},
}
INTERRUPTED = {"type": "user", "uuid": "u3", "message": {"role": "user", "content": "[Request interrupted by user for tool use]"}}
HOOKFEEDBACK = {
    "type": "user",
    "uuid": "u4",
    "message": {"role": "user", "content": "<task-notification>\n<summary>Stop hook feedback</summary>\n</task-notification>"},
}
SIDECHAIN = {
    "type": "assistant",
    "uuid": "a9",
    "isSidechain": True,
    "message": {"role": "assistant", "stop_reason": "end_turn", "content": [{"type": "text", "text": "subagent answer"}]},
}


class TranscriptTests(unittest.TestCase):
    def test_last_final_skips_thinking_only_entry(self):
        p = _write([USER1, THINK, TEXT])
        try:
            uuid, text = transcript.last_final_text(p)
            self.assertEqual(uuid, "a1")
            self.assertEqual(text, "PONG")
        finally:
            os.unlink(p)

    def test_last_final_ignores_tool_use_and_sidechain(self):
        p = _write([USER1, TEXT, TOOLUSE, TOOLRESULT, INTERRUPTED, SIDECHAIN])
        try:
            uuid, text = transcript.last_final_text(p)
            self.assertEqual((uuid, text), ("a1", "PONG"))
        finally:
            os.unlink(p)

    def test_last_final_empty_when_no_end_turn_text(self):
        p = _write([USER1, TOOLUSE])
        try:
            self.assertEqual(transcript.last_final_text(p), ("", ""))
        finally:
            os.unlink(p)

    def test_missing_file(self):
        self.assertEqual(transcript.last_final_text("/nonexistent/x.jsonl"), ("", ""))

    def test_summary_skips_injected_and_tool_results(self):
        p = _write([USER1, TEXT, TOOLRESULT, INTERRUPTED, HOOKFEEDBACK, SIDECHAIN])
        try:
            s = transcript.summary(p, n=10)
            self.assertIn("你：请仅回复 PONG", s)
            self.assertIn("Claude：PONG", s)
            self.assertNotIn("Stop hook feedback", s)
            self.assertNotIn("Request interrupted", s)
            self.assertNotIn("subagent answer", s)
            self.assertNotIn("tool_result", s)
        finally:
            os.unlink(p)

    def test_summary_limit_n(self):
        p = _write([USER1, TEXT, TEXT])
        try:
            s = transcript.summary(p, n=1)
            self.assertEqual(s.count("Claude："), 1)
        finally:
            os.unlink(p)

    def test_summary_count_is_items_not_blank_lines(self):
        multi = {
            "type": "assistant",
            "uuid": "a2",
            "message": {"role": "assistant", "stop_reason": "end_turn",
                        "content": [{"type": "text", "text": "第一段\n\n第二段"}]},
        }
        p = _write([USER1, multi])
        try:
            count, s = transcript.summary_with_count(p, n=10)
            self.assertEqual(count, 2)
            self.assertIn("第一段", s)
        finally:
            os.unlink(p)

    def test_last_user_text_skips_injected(self):
        p = _write([USER1, TEXT, TOOLRESULT, INTERRUPTED, HOOKFEEDBACK])
        try:
            self.assertEqual(transcript.last_user_text(p), USER1["message"]["content"])
        finally:
            os.unlink(p)

    def test_last_user_text_empty_when_only_injected(self):
        p = _write([TEXT, TOOLRESULT, INTERRUPTED, HOOKFEEDBACK])
        try:
            self.assertEqual(transcript.last_user_text(p), "")
        finally:
            os.unlink(p)

    def test_recent_task_collapses_whitespace_and_truncates(self):
        long_user = {
            "type": "user",
            "uuid": "u5",
            "message": {"role": "user", "content": "  第一行\n\t第二行  第三行  "},
        }
        image = {
            "type": "user",
            "uuid": "u6",
            "message": {"role": "user", "content": "[Image: original 1080x1920]"},
        }
        p = _write([USER1, TEXT, TOOLRESULT, INTERRUPTED, HOOKFEEDBACK, long_user, image, TEXT])
        try:
            self.assertEqual(transcript.recent_task(p), "第一行 第二行 第三行")
            self.assertEqual(transcript.recent_task(p, 5), "第一行…")
            self.assertEqual(transcript.recent_task("/nonexistent/x.jsonl", 5), "")
        finally:
            os.unlink(p)

    def test_recent_task_empty_when_only_injected(self):
        p = _write([TEXT, TOOLRESULT, INTERRUPTED, HOOKFEEDBACK])
        try:
            self.assertEqual(transcript.recent_task(p), "")
        finally:
            os.unlink(p)


if __name__ == "__main__":
    unittest.main()
