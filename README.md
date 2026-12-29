# cmux-bridge

让 cc-connect 1.5.5+（已在 v1.5.8-beta.1 上核对，飞书 / 微信）控制 **cmux 里已经在运行的 Claude Code 交互式会话**；发 `/new` 时也可以通过 `cmux new-workspace` 新开一个运行 Claude Code 的 cmux 工作区并接管它（`session/new`）。不改 cmux / Claude Code 配置，是一个实现 ACP 协议（stdio JSON-RPC）的服务端，由 cc-connect 的 `type = "acp"` 拉起。默认运行时是单个 Rust 二进制 `bin/cmux-bridge`（`rust/`）；`cmux_bridge/` 保留冻结在 v1.5.5 语义的 Python 参考实现作为**差分测试 oracle / 应急回退**（`--runtime python`，见 `cmux_bridge/REFERENCE_ONLY.md`），不含下文的 1.5.8 `/cmux` 与进度显示；新的性能优化只在 Rust 版实现。

**cc-connect v1.5.8+ 会话归属：** cc-connect 只把「在它自己的 session store 里唯一归属当前用户」的 agent session ID 放进 `/list` `/switch` `/delete`。桥不修改 session store，而是提供自定义命令 `/cmux`：`/cmux list` 枚举 cmux 里全部活会话并标注「当前 / 已跟踪 / 可接管 / 归属未知」；`/cmux claim <短号>` 选定一个未跟踪且空闲的会话；随后 `/new` 并发送第一条消息时，cc-connect 自己调用 ACP `session/new`，桥消费这次一次性选择并把**已有的 cmux session UUID** 返回给它，cc-connect 便把它记成新对话的 agent session ID（真实归属，不是别名/假壳）。失败一律 fail-closed：不会新开 workspace，也不会向任何会话发消息。`/cmux` 由 `--apply` 注册为自定义命令（仅 Rust 运行时；Python 回退实现冻结在 v1.5.5 基线，没有 `/cmux` 与进度显示）。

设计、证据与验收见同目录 `RESEARCH.md`、`ARCHITECTURE.md`、`IMPLEMENTATION_PLAN.md`、`ACCEPTANCE_TESTS.md`；性能审查与实施结果见 `PERF_REVIEW.md`；Rust 重写的设计、对等验证与对抗式审查见 `RUST_PORT.md`；可选能力的对抗式审查与默认关闭规则见 `CAPABILITIES.md`。

## 启用（需要你确认后执行）

```bash
cd /Users/xuan/SEC/chat/cmux-bridge
# 单二进制路径（Rust 内置，无需 Python；预览 + 握手 preflight，不写文件）
bin/cmux-bridge check [--config PATH] [--project NAME]
bin/cmux-bridge preflight [--runtime rust|python]
bin/cmux-bridge install [--config PATH] [--sessions-dir PATH] [--project NAME] \
  [--work-dir PATH] [--spawn-cwd PATH] [--runtime rust|python] \
  [--enable CAPABILITY] [--list-capabilities] [--apply]
bin/cmux-bridge install --apply                         # 备份 ~/.cc-connect/config.toml.bak-<时间戳> 后原子写入

# 语义相同的 Python 参考脚本（仍保留）：
.venv/bin/python scripts/enable_production.py           # 预览：打印将写入的配置（app_secret 打码）+ 握手 preflight（不改文件）
.venv/bin/python scripts/enable_production.py --apply   # 备份 ~/.cc-connect/config.toml.bak-<时间戳> 后写入
.venv/bin/python scripts/enable_production.py --check   # 一句话：配置是否已指向 cmux-bridge，以及已开启哪些可选能力
.venv/bin/python scripts/enable_production.py --list-capabilities   # 列出默认关闭的可选能力
.venv/bin/python scripts/enable_production.py --enable lang --enable name   # 仅预览开启指定可选能力
cc-connect --config ~/.cc-connect/config.toml           # 前台启动（或你原来的启动方式）
```

默认生成 Rust 配置：`cmd = /Users/xuan/SEC/chat/cmux-bridge/bin/cmux-bridge`、`args = []`，不再需要 `PYTHONPATH` / `.venv`；`[projects.agent.options.env]` 写入 `CMUX_BRIDGE_SPAWN_CWD`（默认 `<work-dir>/chat`，即 `/Users/xuan/SEC/chat`，避免 `/new` 新会话落在未信任目录停在 Claude 的信任确认框；可用 `--spawn-cwd` 覆盖）。要回退到 Python 版加 `--runtime python`（或从备份恢复）。本机生产配置已于 2026-12-27 14:47 切到 Rust 版（`--check` 报告 `Rust 二进制`）。

`--apply` 做的是：把 `~/.cc-connect/config.toml` 里现有 `sec` 项目的 agent 从 `claudecode` 改成 `acp`（默认 `cmd = bin/cmux-bridge`、`args = []`；`--runtime python` 时用 `cmd = .venv/bin/python`、`args = ["-m","cmux_bridge.acp_server"]`、`PYTHONPATH`），设 `inject_sender = false`、`history_bootstrap.enabled = false`、`disabled_commands`（按 cc-connect v1.5.8-beta.1 的 48 个内建 canonical ID 生成；基线只留 `/new /list /switch /current /status /stop /help /version`，新增的 `goal` `retry` `start` `bg` `fg` 也默认禁用；其余可选能力默认关闭，用 `--enable <能力>` 逐项开启，见 `CAPABILITIES.md`）、顶层 `[[commands]] read` 和 `reload`（`/read`、`/reload` 不经过 cc-connect 的"不是命令"提示；Rust 运行时额外注册 `cmux`，Python 回退不注册）、`[projects.agent.options.env] CMUX_BRIDGE_SPAWN_CWD`、飞书 `allow_from = 本人 open_id`、`allow_chat = DM chat id`。保留 `app_id` / `app_secret` 原值与飞书平台本身。**不新增 project**（cc-connect 每个 `[[projects]]` 各建一个平台连接，同 app 两个项目会打架）。手机端文案与交互审查见 `UX_REVIEW.md`。

回滚：`cp ~/.cc-connect/config.toml.bak-<时间戳> ~/.cc-connect/config.toml`。

## 手机上的用法（飞书）

| 发 | 结果 |
|---|---|
| `/new [名字]` | 清空机器人这边的对话记录；下一条消息触发 `session/new`，调 `cmux new-workspace --name 新会话 --cwd <spawn_cwd> --command "claude --dangerously-skip-permissions"` 新起一个 Claude Code 会话并直接接管它；等新会话进入"等待输入"后才返回。失败时下一条消息会提示"新会话没有起来"。若之前发过 `/cmux claim`，这里改为接管所选现有会话（不新开 workspace） |
| `/cmux` 或 `/cmux list` | 列出 cmux 里全部活着的 Claude Code 会话，带短号（UUID 前 8 位）与归属标签（当前 / 已跟踪 / 可接管 / 归属未知）；`cc-connect 1.5.8+` 未跟踪的会话只能在这里看到 |
| `/cmux claim <短号>` | 选定一个「可接管」且「等待输入」的会话（至少 6 位十六进制，可带 `#` 或 `-`）；随后发 `/new` 再发第一条消息即可接管。选择默认 300 秒内有效，一次消费；`/cmux cancel` 取消 |
| `/cmux cancel` | 取消待接管的会话选择 |
| `/list` | 列出 cmux 里活着的 Claude Code 会话，标题带状态徽章（⏳ 正在运行 / 💤 等待输入 / ❗ 等待确认 / ✏️ 有草稿 / ❔ 未知）和最近一条用户消息摘要，时间本地时区 |
| `/switch <编号>` | 选中会话（编号是当次 `/list` 的顺序，底层按 session UUID 校验；也可以按标题摘要关键词选） |
| 普通文本 | 提交到选中会话的输入框（`cmux paste --submit`），等回合结束把最终回复发回 |
| `/read [N]` | 最近 N 条对话摘要（默认 5 条，最多 50 条；读 transcript，不提交给 Claude），带 `📋 「会话名」 · 💤 等待输入 · 最近 N 条：` 标题（含当前实时状态）；默认条数打满时提示 `/read 20` 看更早 |
| `/stop` | 发 Esc 中断；对话框打开时不发 |
| `/current` `/status` `/help` | cc-connect 内建 |

首次启用后先发 `/list` 再 `/switch <编号>`；没选会话时发文本会收到内嵌会话列表的引导。每一条失败消息都会点名会话并给出下一步（如"发 /list 重新选一个"）。

### 可选能力（默认全部关闭）

基线之外的能力不默认开启；当前可逐项开启的 cc-connect 本地能力：`lang`（`/lang`）、`quiet`（`/quiet`）、`name`（`/name`）、`whoami`（`/whoami`）、`skills`（`/skills`）。用法：

```bash
.venv/bin/python scripts/enable_production.py --list-capabilities
.venv/bin/python scripts/enable_production.py --enable lang,name --apply
```

每个候选能力的第一性原理审查、拒绝/暂缓原因和新增能力的验收要求见 `CAPABILITIES.md`。拒绝开放的能力（权限模式、自动批准、宿主 shell/配置写入等）不提供开关。`/cmux` 是 cc-connect 1.5.8+ 归属兼容的基线命令，不属于可选能力。

#### 进度显示（桥内能力，默认关闭）

默认不把中间工具进度发到飞书；开启方式（文件优先于环境变量）：

```toml
# ~/.config/cmux-bridge/config.toml
progress = "tools"
```

或 `CMUX_BRIDGE_ENABLE_PROGRESS=1`。开启后，桥在 prompt 已确认后、最终回复前，把当前回合 transcript 里的 `tool_use` / 失败 `tool_result` 映射为 ACP `tool_call` / `tool_call_update`（`status: failed`），供 cc-connect 的进度卡片/narration 渲染。隐私边界：只发工具名和裁剪后的白名单输入（Bash `command` ≤600 字 + `description`、文件类只发 `file_path`、Grep/Glob 只发 `pattern/path/glob`、WebFetch/WebSearch 只发 `url/query`、Task 只发 `description/subagent_type`、TodoWrite 最多 30 条 `content/status`）；**绝不发** Write/Edit 内容、工具输出或最终文本；单轮最多 200 条事件。打开后 Bash 命令会出现在飞书进度里，介意时保持关闭。该能力目前仅 Rust 运行时实现（Python 参考实现冻结，不追平）。

### 热重载（不重启 cc-connect）

bridge 的可变配置也可以写在 `~/.config/cmux-bridge/config.toml`（可用 `CMUX_BRIDGE_CONFIG` 指定路径；显式置空则禁用文件），优先级 **文件 > 环境变量 > 默认值**，每次请求前按文件元数据重读。示例：

```toml
spawn_cwd = "/Users/xuan/SEC/chat"
spawn_name = "新会话"
spawn_command = "claude --dangerously-skip-permissions"
spawn_timeout = 25
spawn_poll = 0.25
read_default = 5
# changed（默认，切换/恢复会话后的首条回复带 `— 「会话名」 · 状态`）| always | off
reply_tag = "changed"
# 工具进度：tools（开启）| off（默认）；也可用 CMUX_BRIDGE_ENABLE_PROGRESS=1 开启
progress = "off"
# 会话位置缓存 TTL（秒；默认 120，0 关闭；每次使用前都复核 pid/启动时间/input_state）
location_ttl = 120
# `/cmux claim` 选择的有效期（秒；默认 300）
claim_ttl = 300
```

允许的顶层 key：`spawn_cwd`、`spawn_name`、`spawn_command`、`spawn_timeout`、`spawn_poll`、`cs_timeout`、`ack_timeout`、`turn_timeout`、`hookless_poll`、`dedup_window`、`read_default`、`reply_tag`、`progress`、`location_ttl`、`claim_ttl`。未知 key、类型错误、非法值（如相对路径/不存在目录）会整份拒绝并保留上一份有效值；`spawn_cwd = ""` 清除覆盖（回退到 `session/new` 的 `params.cwd` 或默认值）。

- **自动**：每轮正常回复结束后，bridge 检查自身二进制是否被替换；先对新文件执行 `version` 自检，通过则旧进程静默退出（退出码 0，不发任何“正在重启”消息）。cc-connect 的飞书连接不断，下一条消息自动拉起新 bridge，新进程通过 ACP `session/load` 接回原来的 cmux Claude Code 会话。
- **手动**：飞书发精确的 `/reload`（不会被转发给 Claude；`enable_production.py` 会把它注册成 cc-connect 自定义命令，因此不会先出现“不是 cc-connect 命令，已转发…”；自动重载也没有这句）。无进行中回合、已绑定会话且新二进制自检通过时，回复“已准备重载，下一条消息生效。”并退出旧进程；只有配置变化时回复“配置已重载，下一条消息生效。”并保持进程；没有变化、有回合进行中、未绑定会话或新版本自检失败时只回复说明，不退出。
- 首次启用这个能力需要先用一次现有方式（重启 cc-connect 或 `/new`）把带热重载的二进制装入运行中的 bridge；之后更新二进制和 bridge 自有配置都不需要重启 cc-connect。
- cc-connect 自己的 `~/.cc-connect/config.toml`（平台凭据、`disabled_commands`、`admin_from` 等）不在此热重载范围，改动仍要重启 cc-connect。

## 行为边界（设计如此）

- 提交前每次实时校验：会话还在 cmux、pid 活且是 claude、surface 在、`input_state` 的 `surface_id` 对得上。进程名校验在 macOS 上走 `KERN_PROCARGS2`（与 `ps -o comm=` 等价，~0.005 ms vs ~2.7 ms），失败自动回退 `ps`。
- **原生 cmux Unix socket 优先（协议 v2）**：`surface.input_state`、`terminal.paste`、`surface.send_key`、`events.stream` 直接走本地 socket（不 spawn `cmux` CLI）；每次进程启动先用 `system.capabilities` 校验 `version == 2` 和所需方法，版本/协议/传输不匹配自动回退现有 CLI 路径。不读取、不记录、不打印 socket capability token。可用 `CMUX_BRIDGE_CMUX_SOCKET=""` 显式禁用原生传输（测试/应急）。原生 paste 前会再读一次 `input_state` 复核草稿/对话框（等价 CLI 自身 guard）；resume 之后的稳态 prompt 路径 cmux 子进程数为 0。`/list` 用 `cmux sessions list` 读本地 hook store，并把解析结果写入 `~/.local/state/cmux-bridge/locations.json`（0600，最多 128 条、保留 1 小时）；`session/resume` 在 TTL 内复用前先用 **pid 存活 + 进程名是 claude + macOS 内核启动时间（秒+微秒，防 PID 复用） + 该 surface 的 `input_state` + 缓存 hook 生命周期与当前 `input_state` 生命周期不矛盾** 全部复核，任一不符就回退完整 `cmux sessions list`。prompt 仍按原路径实时复核。
- **cc-connect 会话归属只读扫描**：`/cmux` 读取 `~/.cc-connect/sessions/*.json`（可用 `CMUX_BRIDGE_CC_SESSIONS_DIR` 覆盖）里的 `sessions.*.agent_session_id` / `past_agent_session_ids`，跳过 cc-connect 的 `*-task-status.json` / `*-replay-claims.json` 辅助文件；只提取 ID，不读取/记录消息或用户元数据。任一 session store 损坏或格式不认识就 fail-closed（显示「归属未知」并拒绝接管），不猜归属。
- **进度能力默认关闭**：见上文「进度显示」；开启后只发工具名和白名单裁剪输入，不发文件内容/工具输出。
- 事件流同样优先原生 `events.stream`；每回合在 paste 前订阅，保留「不丢事件」保证。不跨回合复用连接（spike 测得原生 ack ~1 ms，持久 hub 的生命周期/重连/陈旧事件风险大于收益；见 `PERF_REVIEW.md`）。
- 驱动已有会话时：输入框有草稿（Mac 端）→ 拒发；有确认对话框 → 拒发；普通 shell → 拒发。**从不用 `--force`**，不自动按键/不自动批准、不改已有会话的权限模式。
- `/new` 新起的会话由固定 argv 调用 `cmux new-workspace` 创建（默认命令 `claude --dangerously-skip-permissions`，与用户手动执行的命令一致）；工作目录必须是绝对路径且已存在，默认生产值 `CMUX_BRIDGE_SPAWN_CWD=/Users/xuan/SEC/chat`。可用环境变量调整（`CMUX_BRIDGE_SPAWN_CWD`、`CMUX_BRIDGE_SPAWN_NAME`、`CMUX_BRIDGE_SPAWN_COMMAND`、`CMUX_BRIDGE_SPAWN_TIMEOUT`（默认 25 秒）、`CMUX_BRIDGE_SPAWN_POLL`（默认 0.25 秒）），也可以放在 bridge 自己的 `~/.config/cmux-bridge/config.toml`（文件优先；见“热重载”）。
- 同一会话串行（flock）；30 秒内相同内容去重；失败不重试。
- 等待回合是事件驱动：`cmux events` 流 + kqueue 监听 transcript 追加（标准库），无 2 秒轮询；只有 hook-less 会话（`input_state.lifecycle=unknown`）保留 2 秒 `input_state` 复查用于发现对话框。
- prompt 经 stdin 传给 `cmux paste --submit -`，不进进程表，单条上限 15 MiB。
- 状态矛盾（Esc 之后 hook 与 `input_state` 不一致）显示"未知"，不猜。
- 只接文本；图片/附件被拒。日志 `~/.local/state/cmux-bridge/bridge.log` 不记正文，只记事件/长度/hash。

## 开发

```bash
cd /Users/xuan/SEC/chat/cmux-bridge
.venv/bin/python -m unittest discover -s tests      # 113 个 Python 测试（含 Rust 黑盒/差分）
.venv/bin/python -m cmux_bridge.cli list            # 只读：看当前能接管的会话（Python 版）
.venv/bin/python -m cmux_bridge.cli version
bin/cmux-bridge list                                # 只读：同一列表（Rust 版）
bin/cmux-bridge version

# Rust 运行时（默认生产二进制；设计/对等测试/测量见 RUST_PORT.md）
export PATH="$HOME/.cargo/bin:$PATH"
cargo fmt --manifest-path rust/Cargo.toml --check
cargo clippy --manifest-path rust/Cargo.toml --all-targets -- -D warnings
cargo test --manifest-path rust/Cargo.toml          # 168 单测 + 3 集成测试（rust/tests/blackbox.rs）
cargo build --release --manifest-path rust/Cargo.toml
# 不要直接 cp 覆盖正在运行的 bin/cmux-bridge（macOS 上后续执行可能被 SIGKILL/exit 137）；用新 inode 原子替换：
cp rust/target/release/cmux-bridge bin/cmux-bridge.new && mv -f bin/cmux-bridge.new bin/cmux-bridge
```

CI 配置在 `.github/workflows/ci.yml`（macOS runner）：`cargo fmt --check`、`cargo clippy --all-targets -- -D warnings`、`cargo test`、构建 release 二进制，再跑 `.venv/bin/python -m unittest discover -s tests`（Python 作为差分 oracle）。`rust/tests/blackbox.rs` 是 Rust 原生黑盒/回归测试；`tests/test_rust_acp.py` 保留为更广的 Python 差分 oracle。

Python 侧只依赖标准库（>=3.11），`.venv` 由 `uv sync` 创建；Rust 侧依赖 `serde_json`（`preserve_order`）、`libc`、`sha2`，无 async runtime。不要用 `uv run` 作为 cc-connect 的 `cmd`：`uv` 会再 fork 一个 python，cc-connect `Close()` 只杀直接子进程，会留孤儿并报 `acp: close timed out waiting for I/O loop`。Rust 二进制没有这个包装层问题。

## 排障

- 回复以 `⚠️ ` 开头 = 未发送或本轮未完成，文字说明原因（草稿 / 对话框 / 运行中 / 目标已退出 / cmux 不可用 / 超时 / 无确认 / 超时无文本）。
- cc-connect 日志里搜 `acp:` 看协议层错误；`bridge.log` 看详细事件。
- 状态目录 `~/.local/state/cmux-bridge/`（`locks/`、`recent.json`、`journal.jsonl`、`bridge.log`）可整个删除重置；桥配置文件在 `~/.config/cmux-bridge/config.toml`（`bridge.log` 的 `config_reload_failed` / `reload_preflight_failed` / `acp_reload_exit` 记录热重载结果）。
- 错误码清单见 `IMPLEMENTATION_PLAN.md` §5。
- `/new` 起不来：确认 Mac 上 cmux 在运行、`CMUX_BRIDGE_SPAWN_CWD` 是已存在的绝对路径且已信任（`~/.claude.json` 的 `hasTrustDialogAccepted`），并看新工作区有没有停在确认框；处理后重新发 `/new`。
