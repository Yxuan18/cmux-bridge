"""State machine: contradictions must surface as 未知, never rounded off.

Shapes follow the measured surface.input_state payload (correct `surface_id`
parameter) and the hook record's agent_lifecycle (2026-12-27):
  - idle session   : state=empty  lifecycle=idle     hook=idle
  - running turn   : state=empty  lifecycle=running  hook=running
  - dialog open    : state=dialog lifecycle=needsInput hook=needsInput
  - after Esc      : state=empty  lifecycle=running  hook=needsInput (stale)
  - hook-less bash : state=empty  lifecycle=unknown  hook=idle
  - plain shell    : state=unknown lifecycle=unknown hook=(none)
"""

import os
import sys
import unittest

sys.path.insert(0, os.path.join(os.path.dirname(__file__), ".."))

from cmux_bridge.control import _guard_reason  # noqa: E402
from cmux_bridge.discovery import compute_state  # noqa: E402

IDLE = {"state": "empty", "lifecycle": "idle", "agent": True}
RUN = {"state": "empty", "lifecycle": "running", "agent": True}
DIALOG = {"state": "dialog", "lifecycle": "needsInput", "agent": True}
DRAFT = {"state": "draft", "lifecycle": "idle", "agent": True}
NEEDS = {"state": "empty", "lifecycle": "needsInput", "agent": True}
NOLC = {"state": "empty", "lifecycle": "unknown", "agent": False}
SHELL = {"state": "unknown", "lifecycle": "unknown", "agent": False}


class ComputeStateTests(unittest.TestCase):
    def test_no_input_state(self):
        self.assertEqual(compute_state("running", None), "未知")

    def test_dialog_wins(self):
        self.assertEqual(compute_state("running", DIALOG), "等待确认")
        self.assertEqual(compute_state("idle", DIALOG), "等待确认")

    def test_draft(self):
        self.assertEqual(compute_state("idle", DRAFT), "有草稿")

    def test_idle(self):
        self.assertEqual(compute_state("idle", IDLE), "等待输入")

    def test_running(self):
        self.assertEqual(compute_state("running", RUN), "正在运行")

    def test_split_brain_after_esc(self):
        # hook record stays needsInput while input_state says running / empty
        self.assertEqual(compute_state("needsInput", RUN), "未知")

    def test_needs_input_lifecycle(self):
        self.assertEqual(compute_state("idle", NEEDS), "等待确认")

    def test_no_lifecycle_report_falls_back_to_hook_record(self):
        # claude launched outside the cmux wrapper: lifecycle=unknown
        self.assertEqual(compute_state("idle", NOLC), "等待输入")
        self.assertEqual(compute_state("running", NOLC), "正在运行")
        self.assertEqual(compute_state("unknown", NOLC), "未知")
        self.assertEqual(compute_state("needsInput", NOLC), "未知")

    def test_plain_shell_is_unknown(self):
        self.assertEqual(compute_state("idle", SHELL), "未知")
        self.assertEqual(compute_state("", SHELL), "未知")


class GuardReasonTests(unittest.TestCase):
    def test_dialog_message(self):
        msg = "Error: send-key: C6915418 is waiting on a question or dialog, so nothing was sent. Retry once it is answered, or pass --force to send anyway."
        self.assertEqual(_guard_reason(msg), "DIALOG_OPEN")

    def test_draft_message(self):
        msg = "Error: paste: ABC holds text someone is typing (draft), so nothing was sent."
        self.assertEqual(_guard_reason(msg), "DRAFT_PRESENT")

    def test_other_error(self):
        self.assertIsNone(_guard_reason("cmux: socket not found"))


if __name__ == "__main__":
    unittest.main()
