"""Per-session cross-process lock and duplicate suppression."""

import os
import sys
import tempfile
import time
import unittest

sys.path.insert(0, os.path.join(os.path.dirname(__file__), ".."))

from cmux_bridge import config, state  # noqa: E402


class StateTests(unittest.TestCase):
    def setUp(self):
        self._old_dir = config.STATE_DIR
        self._old_win = config.DEDUP_WINDOW
        self.tmp = tempfile.mkdtemp(prefix="cmux-bridge-test-")
        config.STATE_DIR = type(self._old_dir)(self.tmp)
        config.DEDUP_WINDOW = 30.0

    def tearDown(self):
        config.STATE_DIR = self._old_dir
        config.DEDUP_WINDOW = self._old_win

    def test_dedup_window(self):
        h = state.prompt_hash("sid-1", "hello")
        self.assertFalse(state.is_duplicate(h))
        state.remember(h)
        self.assertTrue(state.is_duplicate(h))
        # a different prompt is not a duplicate
        self.assertFalse(state.is_duplicate(state.prompt_hash("sid-1", "other")))
        # same text to a different session is not a duplicate
        self.assertFalse(state.is_duplicate(state.prompt_hash("sid-2", "hello")))
        # expiry
        config.DEDUP_WINDOW = 0.0
        self.assertFalse(state.is_duplicate(h))

    def test_lock_busy_across_fds(self):
        with state.SessionLock("sess-abc"):
            with self.assertRaises(state.LockBusy):
                state.SessionLock("sess-abc").__enter__()
        # released after exit
        with state.SessionLock("sess-abc"):
            pass

    def test_lock_independent_sessions(self):
        with state.SessionLock("sess-a"):
            with state.SessionLock("sess-b"):
                pass


if __name__ == "__main__":
    unittest.main()
