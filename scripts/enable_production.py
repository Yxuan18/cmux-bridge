#!/usr/bin/env python3
"""Rewrite ~/.cc-connect/config.toml so project `sec` drives live cmux sessions.

Default is a dry run: prints the exact config that would be written (secrets
masked) and runs a handshake preflight against the ACP bridge. Pass --apply to
back up the current file and replace it.

Optional capabilities beyond the baseline command set are default-off; pass
--enable <capability> (repeatable or comma-separated) to opt in one by one.
See CAPABILITIES.md for the adversarial review of each capability.

Never prints app_secret. Refuses to run on surprises instead of guessing.

This script remains as the Python reference; the same check/preflight/install
flow is built into the single binary as `bin/cmux-bridge check|preflight|install`.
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
# not in BASE_COMMANDS is disabled unless an optional capability below is
# explicitly enabled: the phone side baseline only lists/switches/reads/stops
# and starts a new session.
# /new resets the cc-connect conversation, then the first message triggers ACP
# session/new, which asks cmux-bridge to open a new cmux workspace running
# Claude Code (`cmux new-workspace`) and waits for it to become idle.
BASE_COMMANDS = ["new", "list", "switch", "current", "status", "stop", "help", "version"]
KEEP = BASE_COMMANDS  # backwards-compatible alias

# Optional capabilities are default-off and independently switchable. Each
# maps to one or more cc-connect builtin command ids; add entries only after
# the adversarial review in CAPABILITIES.md and a test for its failure path.
OPTIONAL_CAPABILITIES = {
    "lang": {
        "commands": ["lang"],
        "summary": "cc-connect 界面语言（/lang），本地切换，不改 Claude 会话",
    },
    "quiet": {
        "commands": ["quiet"],
        "summary": "cc-connect 回复详略（/quiet），只改本地显示配置",
    },
    "name": {
        "commands": ["name"],
        "summary": "给 cc-connect 会话改标签（/name），只改本地会话元数据",
    },
    "whoami": {
        "commands": ["whoami"],
        "summary": "查看自己的平台用户信息（/whoami），只读",
    },
    "skills": {
        "commands": ["skills"],
        "summary": "列出 cc-connect 可用 skills（/skills），只读",
    },
}

ALL_BUILTINS = [
    "new", "list", "switch", "name", "current", "status", "usage", "history",
    "allow", "model", "reasoning", "mode", "lang", "quiet", "provider", "memory",
    "cron", "timer", "heartbeat", "compress", "goal", "retry", "stop", "cancel",
    "help", "start", "version", "commands", "skills", "config", "doctor",
    "upgrade", "restart", "alias", "delete", "bind", "search", "shell", "show",
    "dir", "tts", "workspace", "whoami", "web", "diff", "ps",
    # cc-connect 1.5.8: canonical ids for /background,/bg and /foreground,/fg
    "bg", "fg",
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
    files = sorted(
        f
        for f in sessions_dir.glob(f"{project}_*.json")
        if not f.name.endswith(("-task-status.json", "-replay-claims.json"))
    )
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


def _normalize_enabled(enabled_capabilities) -> list[str]:
    if not enabled_capabilities:
        return []
    wanted: set[str] = set()
    for raw in enabled_capabilities:
        for part in str(raw).split(","):
            name = part.strip().lower()
            if name:
                wanted.add(name)
    unknown = sorted(c for c in wanted if c not in OPTIONAL_CAPABILITIES)
    if unknown:
        raise Refuse(
            f"unknown capability {', '.join(unknown)}; available: {', '.join(OPTIONAL_CAPABILITIES)}"
        )
    return [name for name in OPTIONAL_CAPABILITIES if name in wanted]


def build_config(
    config_path: Path,
    sessions_dir: Path,
    project: str,
    work_dir: Path,
    runtime: str = "rust",
    spawn_cwd: Path | None = None,
    enabled_capabilities=None,
) -> tuple[str, dict]:
    enabled = _normalize_enabled(enabled_capabilities)
    keep = set(BASE_COMMANDS)
    for cap in enabled:
        keep.update(OPTIONAL_CAPABILITIES[cap]["commands"])
    disabled = [c for c in ALL_BUILTINS if c not in keep]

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

    if spawn_cwd is None:
        default_spawn = work_dir / "chat"
        spawn_cwd = default_spawn if default_spawn.is_dir() else work_dir
    spawn_cwd = spawn_cwd.expanduser()
    if not spawn_cwd.is_absolute() or not spawn_cwd.is_dir():
        raise Refuse(f"spawn cwd must be an existing absolute directory: {spawn_cwd}")

    lines: list[str] = [
        "# cc-connect configuration — project sec drives existing cmux Claude Code sessions",
        "# via cmux-bridge (ACP), and starts a new Claude Code session in cmux on /new.",
        f"# optional capabilities enabled: {', '.join(enabled) if enabled else 'none (all default-off)'}",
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
        "# /reload 是 cmux-bridge 的热重载命令（不发给 Claude）。",
        "[[commands]]",
        'name = "reload"',
        'description = "重载桥配置或新版本（下一条消息生效）"',
        'prompt = "/reload {{args}}"',
        "",
    ]
    if runtime == "rust":
        lines += [
            "# /cmux 列出全部会话并接管 cc-connect 1.5.8+ 未跟踪的会话（不发给 Claude）。",
            "[[commands]]",
            'name = "cmux"',
            'description = "列出全部 cmux 会话并接管未跟踪的会话"',
            'prompt = "/cmux {{args}}"',
            "",
        ]
    lines += [
        "[[projects]]",
        f"name = {_toml_str(project)}",
        "inject_sender = false",
        f"disabled_commands = {_toml_array(disabled)}",
        "",
        "[projects.agent]",
        'type = "acp"',
        "",
        "[projects.agent.options]",
        f"cmd = {_toml_str(str(RUST_BIN if runtime == 'rust' else VENV_PY))}",
        "args = []" if runtime == "rust" else 'args = ["-m", "cmux_bridge.acp_server"]',
        f"work_dir = {_toml_str(str(work_dir))}",
        "",
        "[projects.agent.options.env]",
        f"CMUX_BRIDGE_SPAWN_CWD = {_toml_str(str(spawn_cwd))}",
    ]
    if runtime != "rust":
        lines.append(f"PYTHONPATH = {_toml_str(str(PROJECT_ROOT))}")
    lines.append("")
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
    info = {
        "app_id": app_id,
        "open_id": open_id,
        "chat_id": chat_id,
        "spawn_cwd": str(spawn_cwd),
        "capabilities": enabled,
    }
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


def _wired_warnings(data: dict, proj: dict) -> list[str]:
    warnings: list[str] = []
    disabled = set(proj.get("disabled_commands") or [])
    optional = {
        cmd
        for meta in OPTIONAL_CAPABILITIES.values()
        for cmd in meta["commands"]
    }
    unowned = [
        c
        for c in ALL_BUILTINS
        if c not in BASE_COMMANDS and c not in optional and c not in disabled
    ]
    if unowned:
        warnings.append(
            "未禁用/未归类的新内置命令："
            + ", ".join(unowned)
            + "（建议重新运行 --apply 并重启 cc-connect）"
        )
    agent = proj.get("agent") or {}
    opts = agent.get("options") or {}
    is_python = "cmux_bridge.acp_server" in [str(a) for a in (opts.get("args") or [])]
    has_cmux = any(
        isinstance(c, dict) and c.get("name") == "cmux"
        for c in (data.get("commands") or [])
    )
    if not has_cmux and not is_python:
        warnings.append(
            "缺少自定义命令注册：cmux（/cmux 仍可用，但 cc-connect 会先提示“不是 cc-connect 命令”；重新运行 --apply 可补上）"
        )
    return warnings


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
    disabled = set(proj.get("disabled_commands") or [])
    enabled_opts = [
        name
        for name, meta in OPTIONAL_CAPABILITIES.items()
        if meta["commands"] and all(c not in disabled for c in meta["commands"])
    ]
    caps = f"；可选能力已开启：{', '.join(enabled_opts)}" if enabled_opts else "；可选能力均未开启"
    warn = "".join(f"\n⚠️ {w}" for w in _wired_warnings(data, proj))
    if agent.get("type") == "acp" and (cmd == str(RUST_BIN) or (cmd and Path(cmd).name == "cmux-bridge")):
        return f"已指向 cmux-bridge（Rust 二进制，agent=acp，cmd={cmd}）{caps}{warn}"
    if agent.get("type") == "acp" and "cmux_bridge.acp_server" in args:
        return f"已指向 cmux-bridge（Python 版，agent=acp，cmd={cmd}）{caps}{warn}"
    return f"还没有指向 cmux-bridge（现在是 agent={agent.get('type')!r}）→ 运行 --apply{caps}{warn}"


def main(argv: list[str]) -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--config", default=str(DEFAULT_CONFIG))
    ap.add_argument("--sessions-dir", default=str(DEFAULT_SESSIONS_DIR))
    ap.add_argument("--project", default="sec")
    ap.add_argument("--work-dir", default=str(DEFAULT_WORK_DIR))
    ap.add_argument("--spawn-cwd", default=None, help="working directory for Claude Code started by /new (default: <work-dir>/chat if it exists, else <work-dir>)")
    ap.add_argument(
        "--enable",
        action="append",
        default=[],
        metavar="CAPABILITY",
        help="enable a default-off optional capability (repeatable or comma-separated): "
        + ", ".join(OPTIONAL_CAPABILITIES),
    )
    ap.add_argument("--list-capabilities", action="store_true", help="list default-off optional capabilities and exit")
    ap.add_argument("--runtime", choices=["rust", "python"], default="rust", help="which bridge runtime the project should run (default: rust)")
    ap.add_argument("--apply", action="store_true", help="back up and write the new config (default: dry run)")
    ap.add_argument("--check", action="store_true", help="only report whether the config is already wired to cmux-bridge")
    args = ap.parse_args(argv)

    config_path = Path(args.config).expanduser()
    if args.list_capabilities:
        for name, meta in OPTIONAL_CAPABILITIES.items():
            print(f"{name:10s} {meta['summary']}  [commands: {', '.join(meta['commands'])}]")
        return 0
    if args.check:
        try:
            print(check_wired(config_path, args.project))
            return 0
        except Refuse as e:
            print(f"REFUSED: {e}", file=sys.stderr)
            return 1

    try:
        spawn_cwd = Path(args.spawn_cwd).expanduser() if args.spawn_cwd else None
        text, info = build_config(
            config_path,
            Path(args.sessions_dir).expanduser(),
            args.project,
            Path(args.work_dir).expanduser(),
            args.runtime,
            spawn_cwd,
            args.enable,
        )
        print(mask(text))
        print(f"# feishu allow_from = {info['open_id']} (chat {info['chat_id'] or '-'})")
        print(f"# /new spawns Claude Code via cmux new-workspace in {info['spawn_cwd']}")
        print(f"# optional capabilities: {', '.join(info['capabilities']) if info['capabilities'] else 'none'}")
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
        + (
            f"# 可选能力：{', '.join(info['capabilities'])}\n"
            if info["capabilities"]
            else "# 可选能力：均未开启（默认）\n"
        )
        + "# 下一步：启动 cc-connect，然后在飞书发 /list；第一次用先 /switch <编号> 再发消息。",
        file=sys.stderr,
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
