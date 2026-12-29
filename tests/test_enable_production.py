"""Optional capability switches in scripts/enable_production.py."""

import contextlib
import importlib.util
import io
import json
import os
import sys
import tempfile
import tomllib
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
SCRIPT = ROOT / "scripts" / "enable_production.py"

_spec = importlib.util.spec_from_file_location("enable_production", SCRIPT)
ep = importlib.util.module_from_spec(_spec)
assert _spec and _spec.loader
_spec.loader.exec_module(ep)


class OptionalCapabilityTests(unittest.TestCase):
    def setUp(self):
        self.tmp = Path(tempfile.mkdtemp(prefix="cmux-bridge-caps-"))
        self.cfg = self.tmp / "config.toml"
        self.sessions = self.tmp / "sessions"
        self.sessions.mkdir()
        self.work = self.tmp / "work"
        self.work.mkdir()
        self.cfg.write_text(
            'language = "zh"\n'
            "[log]\n"
            'level = "info"\n'
            "[[projects]]\n"
            'name = "sec"\n'
            "[projects.agent]\n"
            'type = "claudecode"\n'
            "[projects.agent.options]\n"
            'cmd = "claude"\n'
            "[[projects.platforms]]\n"
            'type = "feishu"\n'
            "[projects.platforms.options]\n"
            'app_id = "cli_test"\n'
            'app_secret = "secret_test"\n'
            'allow_from = "ou_test"\n',
            encoding="utf-8",
        )
        (self.sessions / "sec_test.json").write_text(
            json.dumps(
                {
                    "user_meta": {
                        "feishu:ou_test": {"user_name": "ou_test", "chat_name": "oc_test"}
                    }
                }
            ),
            encoding="utf-8",
        )

    def _build(self, enabled=None):
        text, info = ep.build_config(
            self.cfg,
            self.sessions,
            "sec",
            self.work,
            "rust",
            spawn_cwd=self.work,
            enabled_capabilities=enabled or [],
        )
        return text, info, tomllib.loads(text)

    def test_default_disables_all_optional_capabilities(self):
        text, info, data = self._build()
        proj = data["projects"][0]
        disabled = set(proj["disabled_commands"])
        self.assertEqual(info["capabilities"], [])
        self.assertIn("# optional capabilities enabled: none (all default-off)", text)
        for base in ep.BASE_COMMANDS:
            self.assertNotIn(base, disabled)
        for name, meta in ep.OPTIONAL_CAPABILITIES.items():
            for cmd in meta["commands"]:
                self.assertIn(cmd, disabled, f"{name} must be off by default")

    def test_enable_only_requested_capabilities(self):
        text, info, data = self._build(["lang", "name"])
        disabled = set(data["projects"][0]["disabled_commands"])
        self.assertEqual(info["capabilities"], ["lang", "name"])
        self.assertIn("# optional capabilities enabled: lang, name", text)
        self.assertNotIn("lang", disabled)
        self.assertNotIn("name", disabled)
        for other in ("quiet", "whoami", "skills"):
            self.assertIn(other, disabled)
        self.assertNotIn("list", disabled)

    def test_enable_accepts_repeat_and_comma_and_dedupes(self):
        self.assertEqual(ep._normalize_enabled(["lang,name", "name"]), ["lang", "name"])

    def test_unknown_capability_is_refused(self):
        with self.assertRaises(ep.Refuse):
            ep.build_config(self.cfg, self.sessions, "sec", self.work, "rust", self.work, ["nope"])
        with self.assertRaises(ep.Refuse):
            ep._normalize_enabled(["lang,nope"])

    def test_main_enable_unknown_refuses(self):
        out, err = io.StringIO(), io.StringIO()
        with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
            rc = ep.main(
                [
                    "--config",
                    str(self.cfg),
                    "--sessions-dir",
                    str(self.sessions),
                    "--work-dir",
                    str(self.work),
                    "--enable",
                    "bogus",
                ]
            )
        self.assertEqual(rc, 1)
        self.assertIn("unknown capability", err.getvalue())

    def test_config_keeps_spawn_env_and_enabled_header(self):
        text, _, _ = self._build(["lang"])
        self.assertIn('CMUX_BRIDGE_SPAWN_CWD = "', text)
        self.assertIn("# optional capabilities enabled: lang", text)

    def test_config_registers_reload_command(self):
        _, _, data = self._build()
        commands = {c["name"]: c for c in data.get("commands", [])}
        self.assertIn("read", commands)
        self.assertIn("reload", commands)
        self.assertEqual(commands["reload"]["prompt"], "/reload {{args}}")

    def test_config_registers_cmux_command_for_rust_only(self):
        _, _, data = self._build()
        commands = {c["name"]: c for c in data.get("commands", [])}
        self.assertIn("cmux", commands)
        self.assertEqual(commands["cmux"]["prompt"], "/cmux {{args}}")

        # Python fallback has no /cmux handler.
        text, _ = ep.build_config(
            self.cfg,
            self.sessions,
            "sec",
            self.work,
            "python",
            spawn_cwd=self.work,
            enabled_capabilities=[],
        )
        data_py = tomllib.loads(text)
        names = {c["name"] for c in data_py.get("commands", [])}
        self.assertNotIn("cmux", names)
        self.assertIn("read", names)

    def test_new_cc_connect_158_builtins_disabled_by_default(self):
        _, _, data = self._build()
        disabled = set(data["projects"][0]["disabled_commands"])
        for cid in ("goal", "retry", "start", "bg", "fg"):
            self.assertIn(cid, disabled)
        self.assertNotIn("background", disabled)
        self.assertNotIn("foreground", disabled)

    def test_user_ids_skip_cc_connect_158_auxiliary_files(self):
        (self.sessions / "sec_abc.json").write_text(
            json.dumps(
                {
                    "user_meta": {
                        "feishu:ou_test": {"user_name": "ou_test", "chat_name": "oc_test"}
                    }
                }
            ),
            encoding="utf-8",
        )
        (self.sessions / "sec_abc-task-status.json").write_text(
            json.dumps([{"session_key": "feishu:ou_test", "phase": "completed"}]),
            encoding="utf-8",
        )
        (self.sessions / "sec_abc-replay-claims.json").write_text(
            json.dumps({"k": {"scope": "s", "actor": "a"}}),
            encoding="utf-8",
        )
        self.assertEqual(ep._user_ids_from_store(self.sessions, "sec"), ("ou_test", "oc_test"))

    def test_check_wired_warns_on_old_baseline_and_missing_cmux(self):
        text, _, _ = self._build()
        self.cfg.write_text(text, encoding="utf-8")
        self.assertNotIn("⚠️", ep.check_wired(self.cfg, "sec"))

        old = text
        for cid in ("goal", "retry", "start", "bg", "fg"):
            old = old.replace(f'"{cid}"', '"__old__"')
        old = old.replace('name = "cmux"', 'name = "other"')
        self.cfg.write_text(old, encoding="utf-8")
        msg = ep.check_wired(self.cfg, "sec")
        self.assertIn("goal", msg)
        self.assertIn("fg", msg)
        self.assertIn("缺少自定义命令注册：cmux", msg)

    def test_check_wired_reports_optional_capabilities(self):
        text, _, _ = self._build(["whoami"])
        self.cfg.write_text(text, encoding="utf-8")
        self.assertIn("可选能力已开启：whoami", ep.check_wired(self.cfg, "sec"))
        text2, _, _ = self._build()
        self.cfg.write_text(text2, encoding="utf-8")
        self.assertIn("可选能力均未开启", ep.check_wired(self.cfg, "sec"))


if __name__ == "__main__":
    unittest.main()
