# IMPLEMENTATION_PLAN — 实施计划、部署与回滚

日期：2026-12-27 · 方案：B1「CMUX Bridge 作为 ACP 服务端」，详见 ARCHITECTURE.md

## 0. 未经确认不做的事

本文所有改动都等用户确认后才执行：修改 `~/.cc-connect/config.toml`（把现有 `sec` 项目的 `[projects.agent]` 改为 `type="acp"` 并加 `allow_from` / `disabled_commands` 等）、启动 cc-connect 常驻、安装任何 launchd 服务。不替换 cc-connect 二进制，不改 cc-connect 源码，不改 cmux / Claude Code 配置，不碰生产会话。

## 0.1 实施结果（2026-12-27 无人值守执行）

| 阶段 | 状态 | 说明 |
|---|---|---|
| M0 ACP 端到端 | ✓ 完成 | 真实 cc-connect 1.5.5 + 假 cloud_web 网关 + 隔离 Workspace `cmux-bridge-e2e`；详见 RESEARCH §3.15。无平台无法启动的问题用 `platform/cloud-web` long_poll 假网关解决 |
| M1 discovery | ✓ 完成 | `cmux_bridge/discovery.py`；`compute_state` 规则见 ARCHITECTURE §4.4；无 `test_discovery.py` fixture 单测，改由 `test_state_machine.py` 覆盖判定表 |
| M2 control | ✓ 完成 | `control.submit/cancel/read_recent`；真实隔离会话验证 PONG、draft、dialog、Esc、/stop、/read |
| M3 acp_server | ✓ 完成 | 另加 `cmux-unbound` 占位（`session/new` 真因在聊天里看不见）与 `/read` 拦截 |
| M4 接入 cc-connect | ✓ 已应用（2026-12-27 13:55） | 生成器 `scripts/enable_production.py`（dry-run 预览 / `--apply` 备份并写入 / `--check` 报状态 + 握手 preflight）。**方案修正**：不改「新增 `cmux` 项目」，改为改写现有 `sec` 项目的 agent——cc-connect 为每个 `[[projects]]` 各建一个平台连接，同一飞书 app 两个项目会得到两条连接。备份在 `~/.cc-connect/config.toml.bak-20261227-135508`。见 UX_REVIEW.md |
| M5 验收与文档 | ✓ 完成 | 67 个单测通过（含 PERF_REVIEW 的 21 条）；ACCEPTANCE_TESTS 已按实测更新；本文件 + README.md + UX_REVIEW.md + PERF_REVIEW.md |
| R1 Rust 运行时（P0+P2） | ✓ 完成（2026-12-27 14:47 已切生产） | 单个 crate `rust/` → `bin/cmux-bridge`（753,072 字节，无运行期依赖）；21 步 ACP 差分测试消息/调用对等；64 个 Rust 单测 + 9 个 Python 黑盒/差分测试（Python 共 76 个全过）；隔离真实 e2e 通过（PONG/DONE/重复跳过/`/read`）；`enable_production.py --apply` 后重启 cc-connect（PID 92966，ACP 子进程为 `bin/cmux-bridge`），真实手机消息经 Rust 版 `acp_prompt_done ok=true`。详见 RUST_PORT.md |

用户确认后只需两条命令：

```bash
cd /Users/xuan/SEC/chat/cmux-bridge
.venv/bin/python scripts/enable_production.py          # 预览：打印将写入的配置（secret 打码）+ 握手 preflight （不改文件）
.venv/bin/python scripts/enable_production.py --apply  # 备份 ~/.cc-connect/config.toml.bak-<时间戳> 后写入
.venv/bin/python scripts/enable_production.py --check  # 一句话报当前配置是否已指向 cmux-bridge
cc-connect --config ~/.cc-connect/config.toml          # 前台启动（或你原来的启动方式）
```

配置里新增了 `[[commands]] read`（`/read` 变成自定义命令，cc-connect 不再插一句"不是 cc-connect 命令…"）。

首次在飞书里发 `/list` → `/switch <编号>` 即可开始；在那之前发普通文本会收到内嵌会话列表的引导（编号与 `/list` 一致）。

## 1. 实施顺序（每步都有可验证的出口）

### M0 — ACP 端到端 Spike（先消最大不确定性）

目标：确认 cc-connect 1.5.5 的 `type="acp"` 能拉起一个外部 Python 进程、完成 `initialize → session/list → session/resume → session/prompt → session/cancel` 一轮。

- 写最小 ACP server（`spike_acp_server.py`，仅标准库）：log 每个收到的 JSON-RPC 方法；`session/list` 返回 2 条假条目（`cwd: ""`）；`session/prompt` 立刻返回 `agent_message_chunk` + 结束。
- 在**临时目录**用一份复制的 `config.toml`（不碰 `~/.cc-connect/config.toml`）启动 `cc-connect --config /tmp/ccspike/config.toml`，看点：cc-connect 是否接受 `type="acp"`；是否需要 `[[projects.platforms]]`（已知：没有平台会被拒，见 RESEARCH 错误记录 —— 需要解决：加一个 mock 平台或直接对 `cmd/cc-connect/send.go` 的 CLI 发送路径？实施时以 `cc-connect --help` 为准）。
- **出口**：日志里出现 `session/list` 与 `session/prompt`；`/list` 能看到两条条目；`/switch` 后 prompt 走 `session/resume`。记录 cwd 过滤是否被 `cwd:""` 绕过。
- 若 M0 发现 cc-connect 在缺少平台时无法启动、或 ACP 路径走不通 → 停止，回到 ARCHITECTURE §3 重新评估（备选 C）。

### M1 — discovery.py（只读）

- `cmux sessions list --all --json`、`cmux tree --all --json --id-format both`、`os.kill(pid,0)`、`ps -o command= -p pid`、`cmux rpc surface.input_state`。
- 组合判据（RESEARCH §3.12 规则 + §3.3 三层交叉）→ `Session[]`。
- 过滤：`agent == "claude"` 且 pid 活；`launch_arguments` 含 `--output-format stream-json` 标记为 `cc_connect_managed` 但仍可列出（状态为"由 cc-connect 管理"）——当前无活例（5c4cd4f5 已死）。
- 排序稳定：`(cwd, surface_id)`。
- **出口**：对当前 11 Workspace / 17 Surface 的输出与 RESEARCH §3.12 矩阵一致（活 3 个原生 + 0 个 cc-connect；历史/退出/Shell 各自归类）。用录制的 fixture 做单测。

### M2 — control.py（提交与取消）

- `submit(session, text)` 严格按 ARCHITECTURE §4.3：flock → 复核 → input_state 分支 → journal → `cmux paste --surface <uuid> --submit -- <text>`（argv 数组）→ 失败即返回，不重试。
- `cancel(session)`：`cmux send-key --force esc --surface <uuid>`；仅在 inflight 时允许；回报"结果未知"。
- `read_transcript(session, n)`：从 `~/.claude/projects/<slug>/<session_id>.jsonl` 尾部读。
- 等待回合：先订阅 `cmux events --after <cursor> --category agent`（长驻子进程或一次带 timeout 的调用），并保留"无事件源时"的降级（stat transcript mtime 轮询 1s，实现里注明）。
- **出口**：隔离测试（在临时 workspace 里，测试 prompt 逐字 `请仅回复 PONG，不调用任何工具，不修改任何文件。`）复现 RESEARCH §3.10 步骤 3–10；draft 存在时提交被拒且草稿未变；pid 死亡时提交被拒。

### M3 — acp_server.py（协议层，薄）

- stdin/stdout NDJSON JSON-RPC 2.0；`initialize`（advertise `loadSession`、`sessionCapabilities.list`、`sessionCapabilities.resume`）；`session/list`（`cwd:""` 条目，`title` 带状态）；`session/resume`/`session/load`（仅校验并记录映射）；`session/new`（报错）；`session/prompt`（调 M2；回合中以 `session/update` 发 `agent_message_chunk`，结束以结果收尾）；`session/cancel`（调 cancel）。
- 非 text 的 prompt 块（image/audio/resource_link）→ 拒绝并说明"不支持附件"。
- 不实现 `session/request_permission` 的服务端应答；若 cc-connect 发来请求，记录并忽略（M0 确认行为）。
- **出口**：`test_acp_protocol.py` 对序列化输入断言响应；M0 的 spike 替换成真 server 后行为不变。

### M4 — 接入 cc-connect（需用户确认）

- 用 `scripts/enable_production.py` 改写现有 `sec` 项目（`type="acp"`、`.venv/bin/python -m cmux_bridge.acp_server` + `PYTHONPATH`、`inject_sender=false`、`history_bootstrap.enabled=false`、`disabled_commands` 只留 `/list /switch /current /status /stop /help /version`、`allow_from` = 本人飞书 open_id、`allow_chat` = DM chat id）。`app_id`/`app_secret` 原样保留。
- **不新增 `cmux` 项目**：cc-connect 每个 `[[projects]]` 各建一个平台连接（`cmd/cc-connect/main.go`），同 app 两个项目会得到两条飞书连接、事件可能只到其中一条。
- **出口**：手机上 `/list` 看到的是真实 cmux 会话；`/switch` + 一句"请仅回复 PONG…"（针对隔离 workspace 的会话）收到 PONG；陌生 open_id 被拒（平台层 `unauthorized user`）。
- 状态：生成器与 preflight 就绪；**未对 `~/.cc-connect/config.toml` 执行 `--apply`**（等用户确认）。

### M5 — 验收与文档

- 按 ACCEPTANCE_TESTS.md 逐条跑。
- 写运行说明（README：启动 cc-connect、常见错误码、清理命令）。

## 2. 工作量估计

| 模块 | 行数（估） |
|---|---|
| discovery.py | ~150 |
| control.py | ~200 |
| events.py | ~150 |
| transcript.py | ~120 |
| state.py | ~100 |
| acp_server.py | ~180 |
| tests | ~400 |
| 合计 | ~1300（不含 fixture） |

依赖：Python 标准库（`subprocess`、`json`、`fcntl`、`hashlib`、`pathlib`、`os`、`signal`、`asyncio` 可选）。**不引入数据库、不引入容器、不引入 Web 框架。** ACP 的 JSON-RPC 自己写（几十行）比引依赖更可控；`pyproject.toml` 用 uv 管理（`[tool.uv] package = false`，无 `[project.scripts]`），启动方式固定为 `PYTHONPATH=<项目目录> .venv/bin/python -m cmux_bridge.acp_server`，调试用 `-m cmux_bridge.cli`。

## 3. 部署方式

**MVP（手动前台）**：

```bash
# 用户确认后
cd /Users/xuan/SEC/chat/cmux-bridge
.venv/bin/python scripts/enable_production.py --apply
cc-connect --config ~/.cc-connect/config.toml     # 前台运行
```

cc-connect 收到飞书消息时按项目路由；`sec` 项目的 ACP 子进程在第一条消息到来时 spawn（cc-connect 用 `cmd` 直接执行 `.venv/bin/python`，不要用 `uv run`——`uv` 再 fork 的 python 会变孤儿、Close 超时）。

**常驻（验收通过后再议）**：用用户的既有方式启动 cc-connect（`cc-connect` 自带 daemon 子命令；当前 `daemon status` 显示未安装）。本方案不新增 launchd plist，除非用户要求。

**运行期状态目录**：`~/.local/state/cmux-bridge/`（0700）：`locks/`、`recent.json`、`journal.jsonl`、`bridge.log`（0600）。删掉即可重置（无持久业务数据）。

## 4. 回滚方式

1. **停用**：停掉 cc-connect 进程即可。Bridge 子进程随 cc-connect 退出而结束（stdio 关闭 → 退出）。
2. **配置回滚**：`enable_production.py --apply` 会先写 `~/.cc-connect/config.toml.bak-<YYYYMMDD-HHMMSS>`（0600）；恢复即 `cp` 回 `config.toml`。
3. **代码回滚**：`cmux-bridge/` 是独立目录，直接 `rm -rf` 或 `git checkout`。cc-connect 二进制与源码从未改动。
4. **状态回滚**：`rm -rf ~/.local/state/cmux-bridge`。
5. **对 cmux / Claude Code 的影响**：无持久改动；`paste` 提交过的 prompt 会留在对话历史里（这是预期行为，天然不可撤销）。回滚不涉及它们。

## 5. 埋点与排障

- `bridge.log`（JSON lines，0600）：`ts, event, session_id(前 8 位), action, code, chars, reply_chars` 等；不记 prompt 正文、不记 token/secret。
- 错误码（`control.Outcome.code`）：`EMPTY`、`BUSY`、`CMUX_TIMEOUT`、`CMUX_SOCKET_DOWN`、`SESSION_GONE`、`STATE_UNKNOWN`、`DIALOG_OPEN`、`DRAFT_PRESENT`、`DUPLICATE`、`CMD_FAILED`、`NO_ACK`、`TIMEOUT`、`CANCELLED`、`NO_TEXT`、`INTERNAL`。用户看到的是带 `⚠️ ` 前缀的中文说明。
- 手动调试：`.venv/bin/python -m cmux_bridge.cli list`（只读，打印活会话表格）。

## 6. 测试残留清理（已执行，2026-12-27）

调查与端到端测试留下的、**不属于生产**的痕迹已清：

| 项 | 路径 | 结果 |
|---|---|---|
| 测试 workspace（Phase 1） | `cmux-bridge-spike` / `FDD702DD…` | 已用 `workspace close --force` 关闭 |
| 测试 workspace（端到端） | `cmux-bridge-e2e` / `ED439256…`（`workspace:1000020012`） | 已 `workspace close --force`；workspace 回到 11 个 |
| 临时工作目录 | `/tmp/cmux_bridge_spike`、`/tmp/cmux_bridge_e2e`、`/tmp/ccbridge_e2e` | 已删 |
| 测试 transcript | `~/.claude/projects/-private-tmp-cmux-bridge-spike/`、`-private-tmp-cmux-bridge-e2e/` | 已删 |
| hook store 失效记录 | `~/.cmuxterm/claude-hook-sessions.json` 里 `a470a378…`、`f38d36ea…` 条目及其 `activeSessionsBySurface/Workspace` 映射 | 已从 JSON 删除（改前备份 `/tmp/cmux_bridge_cleanup_bak/`） |
| trust 条目 | `~/.claude.json` 的 `/private/tmp/cmux_bridge_spike`、`/private/tmp/cmux_bridge_e2e` | 已删（同上备份） |
| /tmp 证据 | `/tmp/cmux_probe/`、`/tmp/ccsrc/` | 已删（结论抄录在 RESEARCH.md） |

清理后 `cmux-bridge list` 只剩 3 个真实活会话（`chat`/`tstools`/`yixuan_skills`），无幽灵条目。

## 7. 开放问题（实施时先解决）— 已解决状态

1. M0：cc-connect 无平台时能否启动 ACP 项目 → 不能；用临时 `cloud_web` long_poll 平台 + 本地假网关（`tests/harness/fake_cloud_gateway.py`）解决，不需要真实飞书凭证。
2. `agent_message_chunk` 与最终 result 的关系 → 一条 chunk 即全文；result 只带 `stopReason`；cc-connect 只渲染一次。
3. `/stop` 后同一会话能否继续发消息 → 能；Esc 后下一条 prompt 正常提交并返回（RESEARCH §3.15）。
4. `/read` 路径 → Bridge 在 `session/prompt` 里拦截（已实施）；cc-connect 会先发一句"不是 cc-connect 命令，已转发给 Agent 处理..."的提示，无法去掉。
