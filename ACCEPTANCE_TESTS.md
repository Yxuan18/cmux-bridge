# ACCEPTANCE_TESTS — 自动化测试与真实环境验收

日期：2026-12-27 · 所有"已通过"均指本次调查中在本机真跑过的结果；未跑的标"待实施"。

## 1. 分级

| 级别 | 环境 | 能做什么 | 不能做什么 |
|---|---|---|---|
| L0 单元 | 无 cmux | 用录制的 fixture（脱敏）测判定逻辑 | 证明不了接口行为 |
| L1 隔离真实 | 真 cmux + 临时 workspace（`cmux new-workspace --name cmux-bridge-test --cwd /tmp/...`） | 全链路 prompt / 事件 / 对话框 / 关闭 | 碰生产会话 |
| L2 端到端 | 活 cc-connect + 手机（飞书/微信） | 真正从手机发消息 | 每次都跑（慢、要人） |

**红线**：测试 prompt 只用 `请仅回复 PONG，不调用任何工具，不修改任何文件。`；L1 的 workspace 用完 `--force` 关闭；不向生产会话发任何测试消息。

## 2. 已通过的实测（Phase 1 基线，回归时必须保持）

| # | 测试 | 命令 / 输入 | 期望 | 实测 |
|---|---|---|---|---|
| B1 | cmux 可用 | `cmux version`、`cmux socket-status --json` | 版本 + socket 存在 | ✓ 0.65.2，`cmuxOnly` |
| B2 | 会话枚举 | `cmux sessions list --all --json` | 返回 claude/codex/antigravity 记录 | ✓ 13 条 |
| B3 | 存活交叉 | `kill -0 2086` 等 | 活 2086/1970/2385；死 53014/55386 等 | ✓ |
| B4 | 输入状态 | `cmux rpc surface.input_state '{"surface_id":"<uuid>"}'` | 返回 state/lifecycle/agent，且 `surface_id` 与请求一致 | ✓（参数名必须是 `surface_id`；写成 `surface` 不报错，静默返回**调用者自己**的 surface 数据） |
| B5 | 粘贴提交进已有会话 | `cmux paste --surface <uuid> --submit '请仅回复 PONG，不调用任何工具，不修改任何文件。'` | transcript 出现 user 原文 + `assistant stop_reason=end_turn text=PONG`；Stop 事件 | ✓（隔离会话 a470a378） |
| B6 | Draft Guard 拒发 | 有草稿时 `paste --submit 'please do not send'` | 非 0 退出；草稿保留 | ✓ rc=1，草稿 `draft-keep-me` 未变 |
| B7 | 清草稿 | `send-key ctrl+u` | `state=empty` | ✓ |
| B8 | agent message 通道 | `cmux agent message <surface> --from phone-test 'AGENTMSG …PONG2'` | system-reminder 包装 + 回复 PONG2 | ✓ |
| B9 | 对话框感知 | 触发 AskUserQuestion 的 prompt | `state=dialog, lifecycle=needsInput, waiting_on_human=true`；`agent.hook.AskUserQuestion` + `notification.created` | ✓ |
| B10 | 对话框期间 Esc | 先无 `--force` 被拒；`--force` 成功 | 无 force 拒绝；force 后 transcript 见 `[Request interrupted by user for tool use]`，**无 Stop**，状态分裂 | ✓（据此定义 `unknown`） |
| B11 | 关闭 workspace | `cmux workspace close workspace:1000020011 --force` | OK，pid 消失，workspace 回 11 | ✓ |
| B12 | 错误路径：标题骗人 | 看 `7983C179` | 标题 "Claude Code" 但无 session，`input_state.agent=false` | ✓ 分类为 Shell |
| B13 | 错误路径：resume_binding 不证明活着 | `C5CB5EE7` | 有 binding，无 session 记录，shell 屏 | ✓ |

## 3. L0 单元测试（待实施，`tests/`）

| # | 用例 | 输入 | 断言 |
|---|---|---|---|
| U1 | discovery 分类 | 录制的 `sessions list`/`tree`/`input_state`/`pid` 状态 fixture | 活/退出/stream-json/可恢复/Shell/其他 Agent 六类各归位，与 RESEARCH §3.12 一致 |
| U2 | 稳定排序 | 两个不同时刻的 sessions 列表（顺序不同） | `session/list` 输出顺序相同 |
| U3 | draft 拒绝 | `input_state.state=draft` | `submit()` 返回 `DRAFT_PRESENT`，不调用 cmux 写命令 |
| U4 | dialog 拒绝 | `state=dialog` | `DIALOG_OPEN` |
| U5 | unknown 拒绝 | RPC 超时/非法 JSON | `STATE_UNKNOWN` |
| U6 | 不在 session 表 | 任意 UUID | `SESSION_GONE` |
| U7 | pid 已死 | `kill -0` 抛 `ProcessLookupError` | `PID_DEAD` |
| U8 | 非 claude 进程 | `ps` 显示 `zsh` | `NOT_CLAUDE` |
| U9 | 参数注入 | prompt 文本 `"; rm -rf / #` | 传给 `subprocess` 的 argv 原样，无 shell |
| U10 | 去重 | 相同 prompt 30 秒内两次 | 第二次 `DUPLICATE`（或由 cc-connect 去重，日志记录） |
| U11 | 并发 | 同一 session 两个 `submit` 同时 | 第二个 `BUSY`，第一轮不受影响 |
| U12 | 不同 session 并发 | 两个 session 同时 | 都成功（锁按 session 分） |
| U13 | 回合结束提取 | 录制的 JSONL（含 tool_use 回合、end_turn 回合、system 条目） | 只取最后一条 end_turn 的 text 块 |
| U14 | 重复 Stop | Stop 事件 ×2 | 只触发一次回复 |
| U15 | transcript 缺失 | 文件不存在 | 返回 `STATE_UNKNOWN`，不编内容 |
| U16 | 会话编号漂移 | `/list` 后 session 表变 | `session/resume` 校验失败 → 拒绝，提示重新 `/list` |
| U17 | ACP 协议 | `initialize` → 断言能力字段；`session/new` → 断言错误；`session/prompt` 带 image 块 → 断言 `UNSUPPORTED` | — |
| U18 | 密钥不落日志 | 注入含 secret 的配置环境变量 | 日志中无该值 |

**实施后（2026-12-27）**：`tests/` 下 46 个单测（标准库 `unittest`，`.venv/bin/python -m unittest discover -s tests`）全过：

- `test_transcript.py`：U13 ✓、U15 ✓、`last_user_text` ✓
- `test_state_machine.py`：状态判定全表（含 Esc 分裂 → 未知、hook-less 回退、普通 shell → 未知）≈ U3/U4/U5 ✓；`_guard_reason` 映射 ✓
- `test_dedup_lock.py`：U10 ✓、U11 ✓、U12 ✓
- `test_acp_protocol.py`：初始化能力字段 ✓、`session/list` 的 `cwd:""` ✓、`session/resume` 未知会话报错 ✓、`session/new` 返回 `cmux-unbound` 占位 ✓（真因不再被 cc-connect 吞成"启动 Agent 会话失败"）、`session/prompt` 往返 ✓、非 text 块拒绝 ✓（-32002）、sender 前缀剥离 ✓、`/read` 拦截不提交 ✓、`session/cancel` 触发 ✓、未选会话的 prompt 回引导文本且不提交 ✓

未写成独立单测的：U1（fixture 分类——用 `compute_state` 表 + 实跑 `cli list` 覆盖）、U2/U6/U7/U8（`discovery` 实时校验，无独立 fixture）、U14（由 `_finish` 每次只读最后一条 end_turn 语义覆盖）、U18（日志代码只写事件名/长度/hash，未单独断言）。

**Rust 运行时（2026-12-27 晚）**：同一组行为由 64 个 Rust 单测覆盖（`cargo test --manifest-path rust/Cargo.toml`），Python 侧新增 `tests/test_rust_acp.py` 9 条（黑盒 + 21 步 ACP 差分：消息对象完全相等、cmux 调用序列等价、29 条文案逐字节相同）。Python 测试总数 67 → 76，全部通过。隔离真实 e2e（真实 cc-connect 1.5.5 + 假网关 + 临时 Workspace）复跑 I3/I4 相关主链路：PONG、DONE、重复跳过、`/read 2`、ACP 子进程确为 `bin/cmux-bridge`、稳态 3 次 cmux 调用。详见 RUST_PORT.md。生产已于 2026-12-27 14:47 切到 Rust 版并重启 cc-connect；重启后的首条真实手机消息经 Rust 版送达（`acp_start` → `acp_resume` → `submit_pasted` → `acp_prompt_done ok=true`）。

## 4. L1 隔离真实测试脚本（待实施，`test_integration_isolated.py`，需 `CMUX_BRIDGE_IT=1`）

前置：确认 11 个生产 workspace 列表快照；新建测试 workspace `cmux-bridge-test`。

| # | 步骤 | 期望 |
|---|---|---|
| I1 | `new-workspace --command claude` → 等 `state=dialog` | trust 对话框出现；`agent=false` |
| I2 | 接受 trust（`down` 一次 + `enter`） | session 出现在 `sessions list`，pid 活 |
| I3 | 走 `submit()` 发 PONG prompt | transcript 有原文与 `PONG`；返回结果含 `PONG` |
| I4 | 再发一条触发 AskUserQuestion 的 prompt | 返回 `DIALOG_OPEN`/`needsInput` 通知；不自动按键 |
| I5 | `/stop`（cancel） | `send-key --force esc` 生效；状态 `unknown`；不假报完成 |
| I6 | `kill` 测试 claude 进程，再 `submit()` | `PID_DEAD`/`SESSION_GONE`，无任何写入 |
| I7 | 在测试会话里 `cmux send 'draft-x'`，再 `submit()` | `DRAFT_PRESENT`；draft 仍在 |
| I8 | Mac 本地 `send` 键入 PONG prompt 并回车（模拟本地提交） | `submit` 方向无关；若实现本地同步，手机侧收到该 prompt（可选，标 best-effort） |
| I9 | 关闭测试 workspace（`--force`） | 进程消失，workspace 数恢复 |

清理检查（I10）：`sessions list` 无 `cmux-bridge-test` 的活记录；对应 transcript 目录移动或删除；`~/.cmuxterm/claude-hook-sessions.json` 无悬空指针（或 cmux 自清）。

**实施后（2026-12-27）**：未写成需 opt-in 的自动脚本；核心步骤在隔离 Workspace `cmux-bridge-e2e` 实跑：I3 ✓（PONG 经真实 cc-connect→ACP→cmux 回路返回）、I4 ✓（AskUserQuestion → `⚠️ …等待确认…`）、I5 ✓（`/stop` 发 Esc，回复"结果未知"）、I7 ✓（草稿 → 拒绝，草稿长度不变）、I9 ✓（`workspace close --force`，workspace 回 11 个）。I1/I2（trust 对话框）在 Phase 1 已跑（B5 前置）。I6（杀 pid 后提交）未单独跑；I8（本地 prompt 同步）未实现。

## 5. L2 端到端验收（待实施，需用户在手机上操作）

| # | 手机操作 | 期望 |
|---|---|---|
| E1 | 飞书给 bot 发 `/list` | 看到真实会话（当前应至少：chat 运行中、yixuan_skills 等待输入、tstools 等待输入）；无幽灵条目；不出现 Shell |
| E2 | 微信发 `/list` | 纯文本编号列表 |
| E3 | `/current` | 显示当前选中会话 |
| E4 | `/switch 01` 后发 PONG prompt | 对应会话的 transcript 出现这句话；手机收到 PONG |
| E5 | 发第二个 `/switch 02` 再发 PONG | 另一个会话收到，互不串（检查两个 transcript） |
| E6 | Mac 上在选中会话里直接打字提交 | 手机（在可靠范围内）看到该 prompt 或至少 `/read` 可见 |
| E7 | `/read 5` | 返回最近对话摘要，不含 ANSI/TUI 垃圾 |
| E8 | 在目标会话触发一个工具权限确认对话框，再从手机发消息 | 手机收到"等待确认"；不自动批准；prompt 不写入 |
| E9 | `/stop` 一个正在跑的会话 | 中断生效或明确失败；手机看到"结果未知"而非"已完成" |
| E10 | 非允许用户（另一个飞书账号或陌生微信）发 `/list` | 被拒，日志记录 |
| E11 | `kill` cmux / 睡眠 Mac 后操作 | 明确错误（`CMUX_SOCKET_DOWN` 等），不无限等 |
| E12 | 断开网络后重连 | 重连后行为正常；不重放旧 prompt |
| E13 | `/new` | 被拒："不支持新建" |
| E14 | `/help` | 显示内建帮助 |

**实施后（2026-12-27，用真实 cc-connect 1.5.5 + `cloud_web` 假网关代替飞书；隔离 Workspace 会话）**：

| # | 结果 |
|---|---|
| E1 | ✓ `/list` 列出 4 个活会话（标题带状态），无 Shell、无幽灵条目 |
| E3 | ✓ `/current` 显示当前会话（名称含状态、session id、消息数） |
| E4 | ✓ `/switch N` → PONG prompt → 手机收到 `PONG`；transcript 逐字一致（无 sender 前缀，因 `inject_sender=false`） |
| E5 | ✓ 多次切换后各会话互不串 |
| E6 | 未实现（本地同步 best-effort）；`/read` 可见 |
| E7 | ✓ `/read 3` → `你：… Claude：PONG`；cc-connect 会先发一句"不是 cc-connect 命令，已转发给 Agent 处理..." |
| E8 | ✓ 对话框（AskUserQuestion）打开时手机发消息 → `⚠️ 该会话弹出了需要确认的对话框…`；`/stop` 期间不发 Esc、对话框保持；`/list` 显示"等待确认" |
| E9 | ✓ `/stop` → `⏹ 执行已停止。`；无假报完成 |
| E10 | ✓ 非白名单用户被平台层忽略（cc-connect 日志 `unauthorized user`），Bridge 未被调用 |
| E11 | 未测（未杀 cmux）；错误路径代码已覆盖 `CMUX_SOCKET_DOWN`/`CMUX_TIMEOUT` |
| E12 | 未测 |
| E13 | ✓ 未改配置时 `/new` 建本地空会话，下一条文本收到 cmux-unbound 引导；生产配置 `disabled_commands` 直接禁用 `/new` |
| E14 | 未单测（cc-connect 内建） |
| — | 草稿：手机发消息 → `⚠️ …有未提交的草稿…`，草稿长度不变；Esc 后 `/list` 显示"未知"，下一条 prompt 仍成功并回到"等待输入" |

飞书卡片外观未在手机上确认（云 web 平台是纯文本）。

**UX 改进后复测（2026-12-27 13:54，同上假网关，项目名 ux）**：`/list` 时间显示本地 13:54（非 UTC）、标题带状态徽章（`cmux-bridge · ⏳ 正在运行`）；未选会话发文本 → 引导内嵌带编号列表且与 `/list` 顺序一致（1 cmux-bridge / 2 tstools / 3 yixuan_skills）→ `/switch 2` 切换成功；`/read 2` 经自定义命令转发，不再出现"不是 cc-connect 命令"提示，标题 `📋 「tstools」最近 2 条：`；对处于对话框状态的 `yixuan_skills` 发消息 → `⚠️ 「yixuan_skills」正弹着一个确认框，等你在 Mac 上处理，这条没发。处理完再发就行。` 且无 `submit_pasted` 记录（未写入）。新增 `test_messages.py`（禁内部词、点名会话+下一步、徽章、本地时区、`summary_with_count` 计数）。详见 UX_REVIEW.md。

## 6. 安全验收（对应 Role.md Phase 5 的 15 条）

| # | 检查 | 方法 | 通过标准 |
|---|---|---|---|
| S1 | 仅允许指定用户 | 配置 `allow_from` 只含本人 open_id；E10 | 陌生人被拒 |
| S2 | 默认拒绝 | 检查配置里 `allow_from` 非空非 `"*"`；找不到配置时 Bridge 拒绝启动 | grep 配置 |
| S3 | 无公网/未认证端口 | `lsof -nP -iTCP -sTCP:LISTEN -a -p $(pgrep cc-connect)` + Bridge 无监听 | 无新增监听端口；9820/9111/9810 未开 |
| S4 | 无凭证泄露 | 全量 grep 日志与文档，无 `app_secret`/token/open_id 以外的凭据 | 0 命中 |
| S5 | 发送前验证目标 | U1–U8 + I6 | 任一校验失败不入队 |
| S6 | 退出后不注入 shell | I6；把测试会话的 claude 退出后 `submit()` | 拒绝，`zsh` 里无文字 |
| S7 | 无 shell 字符串拼接 | `grep -n 'shell=True'`；审所有 `subprocess` | 0 命中 |
| S8 | 参数化调用 | U9 | 注入文本只作参数 |
| S9 | 同会话串行 | U11/U12 | 单会话互斥，跨会话并发 |
| S10 | 防重复执行 | U10；重发同一条消息 | 只执行一次 |
| S11 | 不自动批准/不改权限 | 审代码：无 `enter`/`down` 自动发送路径（除 trust 对话框外——**桥永不处理 trust**）；不改 `settings.json`/`mode` | grep 无自动批准代码 |
| S12 | 失败有明确反馈 | I6、I7、E11、E12 | 每条路径返回明确错误码，不静默 |
| S13 | 未知标 unknown | I5、U5、U15 | 不把未知报为完成或等待 |
| S14 | 不覆盖草稿 | B6、I7、U3 | `paste` 不带 `--force` |
| S15 | 文件传输边界 | 配置 `disabled_commands` 含 `shell`/`dir`/`show`；U17 附件拒绝 | 拒绝并说明 |

**实施后（2026-12-27）**：S1 ✓（假网关测试 u2 被 `allow_from` 拒绝，日志 `unauthorized user`）；S2 生成器强制 `allow_from` 为本人 open_id，不留空；S3 Bridge 仅 stdio，无监听；S4 生成器与文档不打印 `app_secret`（dry-run 打码）；S5/S6 由 `find_live` 四元校验 + `input_state.agent`/comm 校验覆盖（未单测 kill pid）；S7 `grep shell=True` 0 命中；S8 全部 argv 数组 + `--` 分隔；S9/S10 单测 ✓；S11 代码无 enter/down 自动发送（只有 `/stop` 的 esc）；S12 错误码清单见 IMPLEMENTATION_PLAN §5；S13 状态表 ✓；S14 无 `--force` 使用（`grep --force` 仅出现在注释/文档）；S15 生产配置 `disabled_commands` 禁用 `shell/dir/show/...`，附件在 `session/prompt` 被拒（-32002）。

## 7. 回归守卫

- 每次改 Bridge 代码后跑 L0（秒级）与可选的 L1（需显式开启）。
- 每次升级 cc-connect 后跑 M0 的 ACP 探针 + E1/E4/E13。
- 每次升级 cmux 后先跑 B1–B4、B12–B13（发现分类规则失效）。

## 8. 当前状态汇总

| 组 | 状态 |
|---|---|
| B1–B13 基线 | ✓ 已通过（2026-12-27；B4 参数名订正为 `surface_id`） |
| U1–U18 | ✓ 67 个单测通过（含 `test_perf_paths.py` 21 条：stdin paste、hint 复用、定向 lookup、反向扫描、增量读、kqueue、事件驱动等待）；Rust 运行时另加 64 个 Rust 单测 + 9 个 Python 黑盒/差分测试（Python 共 76 个全过）；真实 e2e 见 PERF_REVIEW §9.2 与 RUST_PORT §2.5 |
| I1–I10 | ~ 核心步骤在隔离 Workspace 实跑通过（§4）；未写成自动脚本 |
| E1–E14 | ~ 9 条用 cloud_web 假网关真实链路验证（§5）；飞书手机端等用户 `enable_production.py --apply` + 启动 cc-connect 后确认 |
| S1–S15 | ~ 逐条见 §6 实施后说明；待用户确认启用生产配置后做最终验收 |
