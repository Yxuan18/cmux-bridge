#!/usr/bin/env python3
"""Rewrite ~/.cc-connect/config.toml so project `sec` drives live cmux sessions.

Default is a dry run: prints the exact config that would be written (secrets
masked) and runs a handshake preflight against the ACP bridge. Pass --apply to
back up the current file and replace it.

Never prints app_secret. Refuses to run on surprises instead of guessing.
"""

from __future__ import annotations

import argparse
import datetime as _dt
import json
import os
import shutil
import subprocess
import sys
import tempfile
import tomllib
from pathlib import Path

PROJECT_ROOT = Path(__file__).resolve().parent.parent
VENV_PY = PROJECT_ROOT / ".venv" / "bin" / "python"
RUST_BIN = PROJECT_ROOT / "bin" / "cmux-bridge"
DEFAULT_CONFIG = Path.home() / ".cc-connect" / "config.toml"
DEFAULT_SESSIONS_DIR = Path.home() / ".cc-connect" / "sessions"
DEFAULT_WORK_DIR = Path.home() / "SEC"

# cc-connect builtin command ids (core/engine.go builtinCommands). Everything
# not in KEEP is disabled: the phone side only lists/switches/reads/stops.
KEEP = ["list", "switch", "current", "status", "stop", "help", "version"]
ALL_BUILTINS = [
    "new", "list", "switch", "name", "current", "status", "usage", "history",
    "allow", "model", "reasoning", "mode", "lang", "quiet", "provider", "memory",
    "cron", "timer", "heartbeat", "compress", "stop", "cancel", "help", "version",
    "commands", "skills", "config", "doctor", "upgrade", "restart", "alias",
    "delete", "bind", "search", "shell", "show", "dir", "tts", "workspace",
    "whoami", "web", "diff", "ps",
]
DISABLED = [c for c in ALL_BUILTINS if c not in KEEP]


class Refuse(Exception):
    pass


def _toml_str(s: str) -> str:
    # JSON string escaping is valid TOML basic-string escaping for our values.
    return json.dumps(s, ensure_ascii=False)


def _toml_array(items: list[str]) -> str:
    return "[" + ", ".join(_toml_str(i) for i in items) + "]"


def _user_ids_from_store(sessions_dir: Path, project: str) -> tuple[str, str]:
    """Return (feishu_open_id, chat_id) recorded by cc-connect for this project."""
    files = sorted(sessions_dir.glob(f"{project}_*.json"))
    if not files:
        raise Refuse(f"no session store {project}_*.json in {sessions_dir}")
    found: list[tuple[str, str]] = []
    for f in files:
        try:
            data = json.loads(f.read_text(encoding="utf-8"))
        except (OSError, json.JSONDecodeError) as e:
            raise Refuse(f"cannot read {f}: {e}") from e
        for key, meta in (data.get("user_meta") or {}).items():
            if not isinstance(meta, dict) or not key.startswith("feishu:"):
                continue
            uid = str(meta.get("user_name") or "")
            chat = str(meta.get("chat_name") or "")
            if uid.startswith("ou_"):
                found.append((uid, chat))
    found = sorted(set(found))
    if not found:
        raise Refuse("no feishu open_id (ou_...) in session store — send a message to the bot once first")
    if len({u for u, _ in found}) > 1:
        raise Refuse(f"session store has {len(found)} feishu users; refusing to pick one")
    return found[0]


def _load_current(config_path: Path) -> dict:
    try:
        with open(config_path, "rb") as f:
            data = tomllib.load(f)
    except OSError as e:
        raise Refuse(f"cannot read {config_path}: {e}") from e
    except tomllib.TOMLDecodeError as e:
        raise Refuse(f"current config is not valid TOML: {e}") from e
    return data


def build_config(config_path: Path, sessions_dir: Path, project: str, work_dir: Path, runtime: str = "rust") -> tuple[str, dict]:
    data = _load_current(config_path)
    projects = data.get("projects") or []
    if len(projects) != 1:
        raise Refuse(f"config has {len(projects)} [[projects]]; this script only rewrites a single-project file")
    proj = projects[0]
    if proj.get("name") != project:
        raise Refuse(f"project name is {proj.get('name')!r}, expected {project!r}")

    feishu_opts = None
    for plat in proj.get("platforms") or []:
        if plat.get("type") == "feishu":
            feishu_opts = plat.get("options") or {}
            break
    if not feishu_opts:
        raise Refuse("no feishu platform in project")
    app_id = str(feishu_opts.get("app_id") or "")
    app_secret = str(feishu_opts.get("app_secret") or "")
    if not app_id or not app_secret:
        raise Refuse("feishu app_id/app_secret missing")
    extra_opts = {
        k: v
        for k, v in feishu_opts.items()
        if k not in {"app_id", "app_secret", "allow_from", "allow_chat"}
    }
    if extra_opts:
        raise Refuse(f"unexpected feishu options {sorted(extra_opts)}; merge them by hand")

    open_id, chat_id = _user_ids_from_store(sessions_dir, project)

    lang = data.get("language") or "zh"
    log_level = (data.get("log") or {}).get("level") or "info"

    lines: list[str] = [
        "# cc-connect configuration — project sec drives existing cmux Claude Code sessions",
        "# via cmux-bridge (ACP), it does not start a new Claude Code process.",
        "# Generated by cmux-bridge/scripts/enable_production.py; the previous file is kept as",
        "# config.toml.bak-<timestamp> next to this one.",
        "",
        f"language = {_toml_str(lang)}",
        "",
        "[log]",
        f"level = {_toml_str(log_level)}",
        "",
        "# /read 是 cmux-bridge 的读取命令（读 transcript 摘要，不发给 Claude）。",
        "# 注册成自定义命令后，cc-connect 不会先回一句“不是 cc-connect 命令，已转发给 Agent 处理”。",
        "[[commands]]",
        'name = "read"',
        'description = "看这个会话最近的几条对话"',
        'prompt = "/read {{args}}"',
        "",
        "[[projects]]",
        f"name = {_toml_str(project)}",
        "inject_sender = false",
        f"disabled_commands = {_toml_array(DISABLED)}",
        "",
        "[projects.agent]",
        'type = "acp"',
        "",
        "[projects.agent.options]",
        f"cmd = {_toml_str(str(RUST_BIN if runtime == 'rust' else VENV_PY))}",
        "args = []" if runtime == "rust" else 'args = ["-m", "cmux_bridge.acp_server"]',
        f"work_dir = {_toml_str(str(work_dir))}",
        "",
    ]
    if runtime != "rust":
        lines += [
            "[projects.agent.options.env]",
            f"PYTHONPATH = {_toml_str(str(PROJECT_ROOT))}",
            "",
        ]
    lines += [
        "[projects.history_bootstrap]",
        "enabled = false",
        "",
        "[[projects.platforms]]",
        'type = "feishu"',
        "",
        "[projects.platforms.options]",
        f"app_id = {_toml_str(app_id)}",
        f"app_secret = {_toml_str(app_secret)}",
        f"allow_from = {_toml_str(open_id)}",
    ]
    if chat_id.startswith("oc_"):
        lines.append(f"allow_chat = {_toml_str(chat_id)}")
    lines.append("")
    text = "\n".join(lines)
    info = {"app_id": app_id, "open_id": open_id, "chat_id": chat_id}
    return text, info


def mask(text: str) -> str:
    out = []
    for line in text.splitlines():
        if line.strip().startswith("app_secret"):
            out.append('app_secret = "***MASKED***"')
        else:
            out.append(line)
    return "\n".join(out)


def preflight(runtime: str = "rust") -> str:
    """Handshake the ACP bridge exactly like cc-connect's probe: initialize + session/list."""
    env = dict(os.environ)
    if runtime == "rust":
        if not RUST_BIN.exists() or not os.access(RUST_BIN, os.X_OK):
            raise Refuse(
                f"missing Rust binary {RUST_BIN} (build with: cargo build --release --manifest-path {PROJECT_ROOT}/rust/Cargo.toml && cp {PROJECT_ROOT}/rust/target/release/cmux-bridge {RUST_BIN})"
            )
        cmd = [str(RUST_BIN)]
        label = "Rust 二进制"
    else:
        if not VENV_PY.exists():
            raise Refuse(f"missing venv python {VENV_PY} (run `uv sync` in {PROJECT_ROOT})")
        env["PYTHONPATH"] = str(PROJECT_ROOT)
        cmd = [str(VENV_PY), "-m", "cmux_bridge.acp_server"]
        label = "Python"
    init = {"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": 1, "clientInfo": {"name": "preflight", "version": "0"}}}
    lst = {"jsonrpc": "2.0", "id": 2, "method": "session/list", "params": {}}
    payload = json.dumps(init) + "\n" + json.dumps(lst) + "\n"
    try:
        cp = subprocess.run(
            cmd,
            input=payload,
            capture_output=True,
            text=True,
            timeout=30,
            env=env,
            cwd=str(PROJECT_ROOT),
        )
    except subprocess.TimeoutExpired as e:
        raise Refuse(f"preflight timed out after {e.timeout}s") from e
    responses = {}
    for line in cp.stdout.splitlines():
        line = line.strip()
        if not line:
            continue
        try:
            msg = json.loads(line)
        except json.JSONDecodeError:
            continue
        if isinstance(msg, dict) and "id" in msg:
            responses[msg["id"]] = msg
    if 1 not in responses or "result" not in responses[1]:
        raise Refuse(f"initialize failed: stdout={cp.stdout[:300]!r} stderr={cp.stderr[:300]!r}")
    caps = responses[1]["result"].get("agentCapabilities", {})
    sc = caps.get("sessionCapabilities", {})
    if "list" not in sc or "resume" not in sc:
        raise Refuse(f"bridge did not advertise list/resume capabilities: {caps}")
    if 2 not in responses or "result" not in responses[2]:
        detail = responses.get(2, {}).get("error", "no response")
        raise Refuse(f"session/list failed: {detail}")
    n = len(responses[2]["result"].get("sessions", []))
    return f"preflight 通过（{label}）：initialize + session/list → 现在有 {n} 个可接管的 cmux 会话"


def check_wired(config_path: Path, project: str) -> str:
    """Tell whether the live config already points at cmux-bridge."""
    data = _load_current(config_path)
    projects = data.get("projects") or []
    proj = next((p for p in projects if p.get("name") == project), None)
    if proj is None:
        return f"找不到 project {project!r}"
    agent = proj.get("agent") or {}
    opts = agent.get("options") or {}
    cmd = str(opts.get("cmd") or "")
    args = " ".join(map(str, opts.get("args") or []))
    if agent.get("type") == "acp" and (cmd == str(RUST_BIN) or (cmd and Path(cmd).name == "cmux-bridge")):
        return f"已指向 cmux-bridge（Rust 二进制，agent=acp，cmd={cmd}）"
    if agent.get("type") == "acp" and "cmux_bridge.acp_server" in args:
        return f"已指向 cmux-bridge（Python 版，agent=acp，cmd={cmd}）"
    return f"还没有指向 cmux-bridge（现在是 agent={agent.get('type')!r}）→ 运行 --apply"


def main(argv: list[str]) -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--config", default=str(DEFAULT_CONFIG))
    ap.add_argument("--sessions-dir", default=str(DEFAULT_SESSIONS_DIR))
    ap.add_argument("--project", default="sec")
    ap.add_argument("--work-dir", default=str(DEFAULT_WORK_DIR))
    ap.add_argument("--runtime", choices=["rust", "python"], default="rust", help="which bridge runtime the project should run (default: rust)")
    ap.add_argument("--apply", action="store_true", help="back up and write the new config (default: dry run)")
    ap.add_argument("--check", action="store_true", help="only report whether the config is already wired to cmux-bridge")
    args = ap.parse_args(argv)

    config_path = Path(args.config).expanduser()
    if args.check:
        try:
            print(check_wired(config_path, args.project))
            return 0
        except Refuse as e:
            print(f"REFUSED: {e}", file=sys.stderr)
            return 1

    try:
        text, info = build_config(config_path, Path(args.sessions_dir).expanduser(), args.project, Path(args.work_dir).expanduser(), args.runtime)
        print(mask(text))
        print(f"# feishu allow_from = {info['open_id']} (chat {info['chat_id'] or '-'})")
        print("# " + preflight(args.runtime))
    except Refuse as e:
        print(f"REFUSED: {e}", file=sys.stderr)
        return 1

    if not args.apply:
        print(
            "# 这是预览：没有改动任何文件。要让配置生效，运行：\n"
            f"#   .venv/bin/python scripts/enable_production.py --apply\n"
            "# 然后启动 cc-connect，在飞书发 /list。",
            file=sys.stderr,
        )
        return 0

    stamp = _dt.datetime.now().strftime("%Y%m%d-%H%M%S")
    backup = config_path.with_name(config_path.name + f".bak-{stamp}")
    mode = config_path.stat().st_mode & 0o777
    shutil.copy2(config_path, backup)
    os.chmod(backup, 0o600)
    fd, tmp = tempfile.mkstemp(dir=str(config_path.parent), prefix=".config.", suffix=".tmp")
    try:
        with os.fdopen(fd, "w", encoding="utf-8") as f:
            f.write(text)
        os.chmod(tmp, mode or 0o600)
        os.replace(tmp, config_path)
    except BaseException:
        try:
            os.unlink(tmp)
        except OSError:
            pass
        raise
    print(
        f"# 已写入 {config_path}\n"
        f"# 旧配置备份在 {backup}\n"
        "# 下一步：启动 cc-connect，然后在飞书发 /list；第一次用先 /switch <编号> 再发消息。",
        file=sys.stderr,
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
