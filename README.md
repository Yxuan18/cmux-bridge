# cmux-bridge

让 cc-connect 1.5.5（飞书 / 微信）控制 **cmux 里已经在运行的 Claude Code 交互式会话**。
它不新起 Claude 进程、不改 cmux / Claude Code 配置，是一个实现 ACP 协议（stdio JSON-RPC）的服务端，由 cc-connect 的 `type = "acp"` 拉起。默认运行时是单个 Rust 二进制 `bin/cmux-bridge`（`rust/`）；`cmux_bridge/` 保留语义对等的 Python 实现作为参考与回退（`--runtime python`）。

设计、证据与验收见同目录 `RESEARCH.md`、`ARCHITECTURE.md`、`IMPLEMENTATION_PLAN.md`、`ACCEPTANCE_TESTS.md`；性能审查与实施结果见 `PERF_REVIEW.md`；Rust 重写的设计、对等验证与对抗式审查见 `RUST_PORT.md`。

## 启用（需要你确认后执行）

```bash
cd /Users/xuan/SEC/chat/cmux-bridge
.venv/bin/python scripts/enable_production.py           # 预览：打印将写入的配置（app_secret 打码）+ 握手 preflight（不改文件）
.venv/bin/python scripts/enable_production.py --apply   # 备份 ~/.cc-connect/config.toml.bak-<时间戳> 后写入
.venv/bin/python scripts/enable_production.py --check   # 一句话：配置是否已指向 cmux-bridge
cc-connect --config ~/.cc-connect/config.toml           # 前台启动（或你原来的启动方式）
```

默认生成 Rust 配置：`cmd = /Users/xuan/SEC/chat/cmux-bridge/bin/cmux-bridge`、`args = []`，不再需要 `PYTHONPATH` / `.venv`。要回退到 Python 版加 `--runtime python`（或从备份恢复）。本机生产配置已于 2026-12-27 14:47 切到 Rust 版（`--check` 报告 `Rust 二进制`）。

`--apply` 做的是：把 `~/.cc-connect/config.toml` 里现有 `sec` 项目的 agent 从 `claudecode` 改成 `acp`（默认 `cmd = bin/cmux-bridge`、`args = []`；`--runtime python` 时用 `cmd = .venv/bin/python`、`args = ["-m","cmux_bridge.acp_server"]`、`PYTHONPATH`），设 `inject_sender = false`、`history_bootstrap.enabled = false`、`disabled_commands`（只留 `/list /switch /current /status /stop /help /version`）、顶层 `[[commands]] read`（`/read` 不经过 cc-connect 的"不是命令"提示）、飞书 `allow_from = 本人 open_id`、`allow_chat = DM chat id`。保留 `app_id` / `app_secret` 原值与飞书平台本身。**不新增 project**（cc-connect 每个 `[[projects]]` 各建一个平台连接，同 app 两个项目会打架）。手机端文案与交互审查见 `UX_REVIEW.md`。

回滚：`cp ~/.cc-connect/config.toml.bak-<时间戳> ~/.cc-connect/config.toml`。

## 手机上的用法（飞书）

| 发 | 结果 |
|---|---|
| `/list` | 列出 cmux 里活着的 Claude Code 会话，标题带状态徽章（⏳ 正在运行 / 💤 等待输入 / ❗ 等待确认 / ✏️ 有草稿 / ❔ 未知），时间本地时区 |
| `/switch <编号>` | 选中会话（编号是当次 `/list` 的顺序，底层按 session UUID 校验） |
| 普通文本 | 提交到选中会话的输入框（`cmux paste --submit`），等回合结束把最终回复发回 |
| `/read [N]` | 最近 N 条对话摘要（读 transcript，不提交给 Claude），带 `📋 「会话名」` 标题 |
| `/stop` | 发 Esc 中断；对话框打开时不发 |
| `/current` `/status` `/help` | cc-connect 内建 |

首次启用后先发 `/list` 再 `/switch <编号>`；没选会话时发文本会收到内嵌会话列表的引导。每一条失败消息都会点名会话并给出下一步（如"发 /list 重新选一个"）。

## 行为边界（设计如此）

- 提交前每次实时校验：会话还在 cmux、pid 活且是 claude、surface 在、`input_state` 的 `surface_id` 对得上。
- 输入框有草稿（Mac 端）→ 拒发；有确认对话框 → 拒发；普通 shell → 拒发。**从不用 `--force`**，不自动按键/不自动批准、不改权限模式。
- 同一会话串行（flock）；30 秒内相同内容去重；失败不重试。
- 等待回合是事件驱动：`cmux events` 流 + kqueue 监听 transcript 追加（标准库），无 2 秒轮询；只有 hook-less 会话（`input_state.lifecycle=unknown`）保留 2 秒 `input_state` 复查用于发现对话框。
- prompt 经 stdin 传给 `cmux paste --submit -`，不进进程表，单条上限 15 MiB。
- 状态矛盾（Esc 之后 hook 与 `input_state` 不一致）显示"未知"，不猜。
- 只接文本；图片/附件被拒。日志 `~/.local/state/cmux-bridge/bridge.log` 不记正文，只记事件/长度/hash。

## 开发

```bash
cd /Users/xuan/SEC/chat/cmux-bridge
.venv/bin/python -m unittest discover -s tests      # 76 个 Python 测试（含 Rust 黑盒/差分）
.venv/bin/python -m cmux_bridge.cli list            # 只读：看当前能接管的会话（Python 版）
.venv/bin/python -m cmux_bridge.cli version
bin/cmux-bridge list                                # 只读：同一列表（Rust 版）
bin/cmux-bridge version

# Rust 运行时（默认生产二进制；设计/对等测试/测量见 RUST_PORT.md）
export PATH="$HOME/.cargo/bin:$PATH"
cargo test --manifest-path rust/Cargo.toml          # 64 个单测
cargo build --release --manifest-path rust/Cargo.toml
cp rust/target/release/cmux-bridge bin/cmux-bridge
```

Python 侧只依赖标准库（>=3.11），`.venv` 由 `uv sync` 创建；Rust 侧依赖 `serde_json`（`preserve_order`）、`libc`、`sha2`，无 async runtime。不要用 `uv run` 作为 cc-connect 的 `cmd`：`uv` 会再 fork 一个 python，cc-connect `Close()` 只杀直接子进程，会留孤儿并报 `acp: close timed out waiting for I/O loop`。Rust 二进制没有这个包装层问题。

## 排障

- 回复以 `⚠️ ` 开头 = 未发送或本轮未完成，文字说明原因（草稿 / 对话框 / 运行中 / 目标已退出 / cmux 不可用 / 超时 / 无确认 / 超时无文本）。
- cc-connect 日志里搜 `acp:` 看协议层错误；`bridge.log` 看详细事件。
- 状态目录 `~/.local/state/cmux-bridge/`（`locks/`、`recent.json`、`journal.jsonl`、`bridge.log`）可整个删除重置。
- 错误码清单见 `IMPLEMENTATION_PLAN.md` §5。
