"""Bridge-owned config file (hot-read) tests: precedence, validation, last-good."""

import os
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, os.path.join(os.path.dirname(__file__), ".."))

from cmux_bridge import config  # noqa: E402


class ConfigFileTests(unittest.TestCase):
    def setUp(self):
        self._old_file = config.CONFIG_FILE
        self._old_base = dict(config._BASE)
        self._old_attrs = {k: getattr(config, k) for k in config._ATTRS}
        self._old_stamp = config._last_stamp
        self._old_error = config._last_error
        self.tmp = Path(tempfile.mkdtemp(prefix="cmux-bridge-cfg-"))
        self.cfg = self.tmp / "config.toml"
        config.CONFIG_FILE = self.cfg
        config._BASE = {
            "SPAWN_CWD": None,
            "SPAWN_NAME": "新会话",
            "SPAWN_COMMAND": "claude --dangerously-skip-permissions",
            "SPAWN_TIMEOUT": 25.0,
            "SPAWN_POLL": 0.25,
            "CS_TIMEOUT": 20.0,
            "ACK_TIMEOUT": 15.0,
            "TURN_TIMEOUT": 1800.0,
            "HOOKLESS_POLL": 2.0,
            "DEDUP_WINDOW": 30.0,
            "READ_DEFAULT": 5,
            "REPLY_TAG": "changed",
        }
        for k, v in config._BASE.items():
            setattr(config, k, v)
        config._last_stamp = None
        config._last_error = None

    def tearDown(self):
        config.CONFIG_FILE = self._old_file
        config._BASE = self._old_base
        for k, v in self._old_attrs.items():
            setattr(config, k, v)
        config._last_stamp = self._old_stamp
        config._last_error = self._old_error

    def _replace(self, text: str):
        tmp = self.tmp / f"config.{os.getpid()}.{id(text)}.tmp"
        tmp.write_text(text, encoding="utf-8")
        os.replace(tmp, self.cfg)

    def test_valid_file_overrides_env_and_clears_spawn_cwd(self):
        self._replace(
            f'spawn_cwd = "{self.tmp}"\n'
            'spawn_name = "新名字"\n'
            "read_default = 7\n"
            "spawn_timeout = 12.5\n"
            'reply_tag = "always"\n'
        )
        changed, err = config.refresh()
        self.assertTrue(changed)
        self.assertIsNone(err)
        self.assertEqual(config.SPAWN_CWD, str(self.tmp))
        self.assertEqual(config.SPAWN_NAME, "新名字")
        self.assertEqual(config.READ_DEFAULT, 7)
        self.assertEqual(config.SPAWN_TIMEOUT, 12.5)
        self.assertEqual(config.REPLY_TAG, "always")

        # explicit empty string clears spawn_cwd and falls back to params.cwd
        self._replace('spawn_cwd = ""\n')
        changed, err = config.refresh()
        self.assertTrue(changed)
        self.assertIsNone(err)
        self.assertIsNone(config.SPAWN_CWD)
        self.assertEqual(config.SPAWN_NAME, "新会话")

    def test_invalid_file_keeps_last_good_and_dedupes_error(self):
        self._replace('spawn_name = "good"\n')
        self.assertEqual(config.refresh(), (True, None))
        self._replace("unknown_key = 1\n")
        changed, err = config.refresh()
        self.assertFalse(changed)
        self.assertIsNotNone(err)
        self.assertEqual(config.SPAWN_NAME, "good")
        # same broken file does not spam the same error
        self.assertEqual(config.refresh(), (False, None))
        # valid file recovers
        self._replace('spawn_name = "fixed"\n')
        self.assertEqual(config.refresh(), (True, None))
        self.assertEqual(config.SPAWN_NAME, "fixed")

    def test_invalid_types_and_relative_cwd_are_rejected(self):
        self._replace('spawn_name = "good"\n')
        config.refresh()
        for bad in (
            'spawn_cwd = "relative/path"\n',
            'spawn_name = ""\n',
            "spawn_timeout = -1\n",
            "read_default = 0\n",
            'spawn_command = 123\n',
            'reply_tag = "sometimes"\n',
            "[section]\nspawn_name = \"x\"\n",
        ):
            self._replace(bad)
            changed, err = config.refresh()
            self.assertFalse(changed, bad)
            self.assertIsNotNone(err, bad)
            self.assertEqual(config.SPAWN_NAME, "good", bad)

    def test_missing_file_is_not_an_error(self):
        changed, err = config.refresh()
        self.assertFalse(changed)
        self.assertIsNone(err)


if __name__ == "__main__":
    unittest.main()
