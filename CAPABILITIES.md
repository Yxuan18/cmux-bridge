# 可选能力（默认全部关闭）

日期：2026-12-27 · 范围：cc-connect 命令与 cmux-bridge ACP 能力

## 结论

基线只保留接管已有会话所需的最小集合：`/new /list /switch /current /status /stop /help /version`、桥内 `/read`，以及 cc-connect 1.5.8+ 会话归属兼容所需的桥内 `/cmux`（`/cmux list|claim|cancel`，基线命令，不是可选能力）。其他能力逐项评估、逐项开关，**默认全部关闭**；需要时用 `--enable <能力>` 显式开启，不提供"一键全开"。内建基线按 cc-connect v1.5.8-beta.1 的 48 个 canonical ID 生成（含 `goal` `retry` `start` `bg` `fg`，全部默认禁用）。

能力开关只改变 `~/.cc-connect/config.toml` 的 `disabled_commands`（以及未来的 `CMUX_BRIDGE_ENABLE_*` 环境变量），不修改 cc-connect 二进制、不修改 Claude Code 配置，也不改变现有会话。

## 第一性原理

手机侧控制一台有本地执行权限的电脑，风险来自两件事：

1. **能力面越大，误触发或被诱导触发的路径越多。** 基线必须只覆盖"看会话、切会话、发消息、读回复、中断、新起会话"。
2. **不是所有 cc-connect 能力都能在 ACP 桥下等价工作。** 有些命令依赖原生 agent 接口（model/mode/reasoning/usage/history），有些直接操作宿主 shell 或配置（shell/dir/show/diff/config/...），有些会改变 Claude Code 的权限或行为。不能因为 cc-connect 有该命令，就默认把它放出来。

因此采用**默认拒绝 + 单项显式开启**：

- 每一项能力单独定义、单独测试、单独文档化；
- 开启/关闭只影响对应的命令，不影响基线；
- 新增桥内能力必须用独立的 `CMUX_BRIDGE_ENABLE_*` 环境变量，默认 false，Rust/Python 两个运行时保持语义对等；
- 不满足验收线或没有可靠失败反馈的能力不发布。

## 已实现的第一批（默认关闭）

| 能力 | 开启命令 | 行为 | 风险与失败路径 | 验收 |
|---|---|---|---|---|
| `lang` | `--enable lang` | cc-connect `/lang`，切换机器人界面语言 | 只改进程内 i18n；不影响 Claude 会话；不持久化或按 cc-connect 原行为持久化。失败仍由 cc-connect 原命令返回 | 配置生成测试：默认禁用，开启后仅移除 `lang` |
| `quiet` | `--enable quiet` | cc-connect `/quiet`，调整机器人回复详略 | 会写 cc-connect 显示配置；不影响 Claude 或 cmux；可再用 `/quiet` 切回 | 配置生成测试 |
| `name` | `--enable name` | cc-connect `/name`，给会话改本地标签 | 只改 cc-connect 会话存储元数据，不改 cmux workspace 标题或 Claude session；编号参数依赖 `session/list` | 配置生成测试 |
| `whoami` | `--enable whoami` | cc-connect `/whoami`，显示自己的平台 ID/会话键 | 只读；仅白名单用户可用；输出包含 open_id/chat_id，不写日志 | 配置生成测试 |
| `skills` | `--enable skills` | cc-connect `/skills`，列出可用 skills | 只读列表；可能触发 cc-connect 的技能目录扫描；不执行 skill | 配置生成测试 |

开启方式：

```bash
.venv/bin/python scripts/enable_production.py --list-capabilities
.venv/bin/python scripts/enable_production.py --enable lang --enable name   # 预览
.venv/bin/python scripts/enable_production.py --enable lang,name --apply    # 备份后写入
```

写入后需要重启 cc-connect 才加载新的 `disabled_commands`；`--check` 会报告当前已开启的可选能力，并提醒旧配置缺失的新内建 ID 或缺失的 `cmux` 自定义命令注册。

## 桥内可选项（默认关闭，仅 Rust 生产运行时）

| 能力 | 开启方式 | 行为 | 风险与失败路径 | 验收 |
|---|---|---|---|---|
| `progress` | `CMUX_BRIDGE_ENABLE_PROGRESS=1`，或 bridge 配置文件 `progress = "tools"`（文件优先；默认 `off`） | 回合进行中把 transcript 的 `tool_use` / 失败 `tool_result` 映射为 ACP `tool_call` / `tool_call_update`，让飞书进度卡片显示工具名字与裁剪后的输入 | 默认关闭；只发工具名与白名单投影字段（Bash 命令 ≤600 字等），不发 Write/Edit 内容、工具输出或最终文本；单轮上限 200 条；回调失败只影响进度，不影响回合结果；Bash 命令可能包含敏感词，介意时保持关闭 | Rust 单测：`control::submit_emits_tool_progress_without_tool_output`、`acp::progress_notification_projects_input_and_hides_output`、config 解析测试；Python 参考实现冻结，不含此项 |

## 对抗式审查：未开启的候选

“采用”指进入可选能力表；“暂缓”指需要独立 spike 或更多证据；“拒绝”指不提供开关，避免把危险能力包装成默认关闭就合理化。

| 能力 | 现状/诉求 | 对抗式审查 | 决定 |
|---|---|---|---|
| `/compress` | cc-connect 的 ACP adapter 把 `CompressCommand()` 固定为 `/compact`，走普通 `session/prompt` | 会向已有 Claude Code 会话粘贴 `/compact`；`/compact` 是否产生 transcript `end_turn`、桥的回合等待是否会超时未验证；一旦超时会占用 30 分钟回合锁。失败后果是"看似压缩、实际卡住" | **暂缓**：先在独立测试会话验证回合结束信号和 transcript 行为，再考虑 `--enable compress` |
| `/history` | cc-connect 先读本地会话历史，空了再回退 `HistoryProvider` | ACP adapter 的 `HistoryProvider` 只读 Kimi transcript，对 cmux 会话会报"读取失败"；桥已有 `/read`，语义更贴近已有会话且不重复落入错误路径 | **拒绝**：保留 `/read`，不让用户看到两套不一致的历史 |
| `/cancel` | cc-connect 的 `/cancel` 是"停止当前执行 + 重置本地会话" | 在桥下重置后下一条消息会触发 `session/new`，而 `session/new` 现在会通过 `cmux new-workspace` 新起 Claude Code 工作区；用户以为只是取消，实际可能多开窗口。`/stop` 和 `/new` 已能分别完成两件事 | **拒绝**：避免隐式会话/工作区副作用 |
| `/commands` | 列出/添加/删除自定义命令 | `cmdCommands` 包含 `add`（写配置）与 `addexec`（需要 admin，但 `admin_from` 为空时 fail-closed）；cc-connect 没有按子命令粒度的禁用开关，放开整个命令等于同时放开配置写入 | **拒绝**：等待只读子命令或桥内 list 能力，不放开写入口 |
| `/model` `/reasoning` | ACP adapter 支持 `configOptions`、`session/set_config_option` | 桥没有读取/修改现有 Claude Code TUI 模型的可靠路径；误把 `session/new` 的默认模型当当前模型会误导。且原始约束要求不改变现有使用方式/Provider | **暂缓**：需要独立 spike 证明可在不重启会话的情况下可靠读取并应用 |
| `/mode` | ACP adapter 支持 `modes` 与 `session/set_mode` | 直接改变已有 Claude Code 权限模式，违反 Role.md 安全 P0 第 11 条（不得自动批准危险操作或修改现有 Claude Code 权限模式）；即使自动开启也仍属于该红线 | **拒绝**：不提供开关 |
| `/allow` | ToolAuthorizer / 权限授予 | 桥不实现 `session/request_permission`，不自动批准；现有会话的对话框仍要求在 Mac 上处理 | **拒绝** |
| `/usage` | cc-connect `/usage` 需要 `UsageReporter` | ACP adapter 没实现 `UsageReporter`，`/usage` 会直接返回不支持；桥也没有可靠数据源 | **暂缓**：先设计桥侧 `usage_update` 或 prompt usage 字段，另开 opt-in |
| `/cron` `/timer` `/heartbeat` | cc-connect 本地调度器，可定时把 prompt 送进当前会话 | 调度任务会在无人值守时向已有生产会话发消息；需要审计队列、持久化、失败重试和最大频率；默认打开风险过高，且当前未在隔离环境验证 | **暂缓**：单独设计 opt-in，先做只读列表/单一任务 + 频率上限 |
| `/shell` `/dir` `/show` `/diff` `/search` `/web` `/ps` `/workspace` `/bind` `/delete` `/alias` `/config` `/upgrade` `/restart` `/doctor` `/provider` `/memory` `/tts` `/start` `/retry` `/goal` `/bg` `/fg` | 宿主 shell、文件、配置、平台或版本相关命令 | 超出"控制 cmux 会话"的范围；文件传输边界、配置修改、重启/升级、宿主命令都违反最小权限；一些按 cc-connect 版本存在差异 | **拒绝**：不提供开关；如确需某条，先证明属于只读 cc-connect 本地元数据且不会触碰宿主/配置 |
| `/new` | 已实现的内建能力（`session/new` → `cmux new-workspace`） | 它是用户明确要求的新会话入口，已作为基线能力；不放进可选表，避免默认关闭导致 `/new` 再次不可用 | **保留在基线** |
| 附件（图片/文件） | cc-connect ACP adapter 把附件保存到 work_dir 后把路径拼进文本 prompt；桥只接收 text block | 桥当前对非 text block 仍返回 -32002；cc-connect 路径已能走 text。若未来直接支持 resource/image block，需要单独的 `CMUX_BRIDGE_ENABLE_ATTACHMENTS` 开关和文件边界测试 | **现状已可用（路径方式）；隐式 block 支持暂缓** |
| 流式回复 / 本地 Mac prompt 同步 / 历史回放 / 权限请求 / 模型热切换 | 桥内尚未实现 | 都属于桥的 ACP 语义扩展，不是简单配置开关；必须独立开关、Python/Rust 差分测试、失败降级和明确"未知"状态 | **暂缓**：后续能力按此模板逐项加入 |

## 安全不变量

1. 基线集合与可选能力互不影响；未传 `--enable` 时生成的配置不包含任何可选命令。
2. `--enable` 只接受 `OPTIONAL_CAPABILITIES` 里登记过的名称；拼写错误直接 `Refuse`，不会静默忽略。
3. 可选能力只移除对应命令的禁用项，不能借此开启任意内建命令。
4. 已永久拒绝的能力（权限模式、自动批准、宿主 shell/配置写入）不提供开关；即使把危险开关做成默认关闭，也不改变风险边界。
5. 未来新增桥内能力必须是默认 false 的环境变量（如 `CMUX_BRIDGE_ENABLE_<NAME>`），并在 `CAPABILITIES.md` 登记、在 Python/Rust 两侧同时实现、纳入差分测试。
6. 任何能力失败都必须有可读的失败消息或保留原有失败路径，不静默成功。

**已知差异（2026-12-28）：** `/cmux` 是 cc-connect 1.5.8 归属兼容的基线命令（默认可用，不是开关项）；`progress` 是默认关闭的桥内可选项，目前只在 Rust 生产运行时实现。Python 参考实现已冻结为 v1.5.5 基线差分 oracle（见 `cmux_bridge/REFERENCE_ONLY.md`），没有 `/cmux` 与 `progress`，因此第 5 条的“两侧同时实现”对这两个新增项尚未满足；切回 `--runtime python` 前必须知道这一点，若未来恢复 Python 运行时，先按本文件补齐对等实现与测试。

## 验证与开放问题

- 已自动化验证（`tests/test_enable_production.py`）：默认配置禁用全部可选命令与新增内建 ID（`goal` `retry` `start` `bg` `fg`）；`--enable` 只开启指定能力；非法能力被拒绝；TOML 可解析且基线命令未出现在 `disabled_commands`；Rust 运行时注册 `cmux`、Python 运行时不注册；旧配置缺失新 ID / `cmux` 时 `--check` 给出警告。桥内 `progress` 的默认关闭与输入裁剪/输出隐藏由 Rust 单测覆盖。
- 尚未在真实 cc-connect 会话里逐个发送 `/lang` `/quiet` `/name` `/whoami` `/skills` 验收；它们走 cc-connect 原命令路径，风险是配置/版本差异，不影响 Claude 会话。
- 待补 spike：`/compress` 的回合结束信号、桥侧 usage 数据源、调度器（cron/timer）隔离测试、模型热切换。
- 下一个负责人：后续新增能力先更新本文件的表格与安全不变量，再改 `OPTIONAL_CAPABILITIES` 或桥配置，最后跑 `cargo test` 与 Python 测试。
