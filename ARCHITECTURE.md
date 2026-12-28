# ARCHITECTURE — 推荐方案与对抗式审查

日期：2026-12-27 · 依据：RESEARCH.md（本目录）

## 1. 第一性原理：这个系统真正要解决的是什么

把需求剥到不能再剥，只有三件事实需要被桥接：

1. **"一个可寻址的、真实在跑的 Claude Code 进程"** — cmux 的 `surface UUID` + `session_id` + `pid` 是唯一稳定地址（§RESEARCH 3.2、3.8）。
2. **"把一段文字变成一个回合"** — 交付方式只有两种（`paste --submit` 改输入框并提交；`agent message` 走 hook 注入），并且提交前必须确认没有草稿/对话框（draft guard）、之后必须有"回合结束"信号（`Stop` 事件 + transcript `end_turn`）。
3. **"人机两端的对话转发与一个安全门"** — 这一层 cc-connect 已经实现了 80%：飞书/微信适配、白名单、会话存储、命令解析、去重、队列、通知。

所以问题不是"写一个远程控制产品"，而是**在已有的 cc-connect 与 cmux 之间放一个最小的适配器**，把 cmux 的 11 个（目前 4 个活的）Claude Code 会话伪装成 cc-connect 能理解的一组"可列举、可切换、可对话的会话"。

cc-connect 1.5.5 恰好提供了一个不用 fork 的外部进程接口：`type="acp"` + `command`（§RESEARCH 5.7、5.11）。这就是第一性原理推出来的位置：**Bridge 是一个 ACP Server 进程，不是平台、不是 agent 插件、不是 fork。**

## 2. 候选方案

| | 方案 A 纯配置 | 方案 B 独立 CMUX Bridge | 方案 C 原生 agent/cmux | 方案 D 复用 tmux adapter |
|---|---|---|---|---|
| 形态 | 不写代码，只用 cc-connect 现有配置 | 独立进程（Python / uv），实现 ACP 服务端；cc-connect 配 `type="acp"` | fork cc-connect，新增 `agent/cmux/` | 写 tmux 兼容壳或依赖 `local-tmux` |
| 关键依赖 | 现有 agent 类型（claudecode/tmux/acp） | ACP 协议（公开、版本化）+ cmux CLI/RPC | cc-connect 源码 | tmux 二进制、tmux CLI 语义 |

- **A** 的四个子路径全都不通：
  - `claudecode` adapter 新建 `claude --output-format stream-json --input-format stream-json` 进程（`agent/claudecode/session.go`）——不是已有进程，违反核心约束。
  - `tmux` adapter 需要 tmux 二进制（本机无），还要有 tmux pane，cmux surface 不是 tmux pane。
  - `acp` adapter 不带 `command` 就无法启动任何东西——纯配置 = 没有 server 可连。
  - `[[commands]] exec` 可以跑 shell 命令，但那是"发一条固定命令"，无法把 Claude 回复流式回传，也不能 `/list` 多会话；把 RPC 塞进 exec 是拿命令系统当消息总线，做不出多会话切换。
  → **A 不成立。**

- **B** 有两条实现路径和一个变体：
  - **B1（推荐）：Bridge 作为 ACP server**，由 cc-connect `type="acp"` 拉起，stdio JSON-RPC。cc-connect 提供平台、ACL、命令、持久化；Bridge 只做 cmux 适配。
  - B2：Bridge 作为 cc-connect 的 `[bridge]` 平台适配器（WebSocket 9810）——方向反了，平台适配器是"消息平台"，agent 仍在 cc-connect 里；要在这个层控制 cmux，得自己模拟整个 agent 接口，绕过 cc-connect 的事件模型。
  - B3：Bridge 自带一个 IM bot（直接调飞书/微信 API）——重复实现 allowlist、会话存储、卡片、命令、去重；表面简单，实质是把 cc-connect 已经做对的部分重写一遍。
  → **B1 是 B 的正确形态。**

- **C**：能力上限最高（能直接消费 cc-connect 的 `Agent`/`AgentSession`，可拿到 `RespondPermission`、事件类型），但代价是 fork 一个 Go 项目：需要装 Go 工具链（本机没有）、跟上游 main 的并发重构（每两周有 beta）、把"改 cmux 适配"和维护分支持久绑定。当前 cc-connect 的规模（1013 个文件）意味着 rebase 成本真实存在。**只有 B1 撞到 ACP 协议表达不了的需求时才考虑 C。** 目前看没有。

- **D**：cmux 的 `local-tmux` 是"tmux 在 cmux 里面"，不是"cmux 是 tmux"。Linux/macOS 上 cmux 普通表面不暴露 tmux 控制口。要"复用 tmux adapter"，就得伪造 tmux CLI，把 `list-panes/capture-pane/send-keys` 一项项映射到 cmux RPC，还要模仿它的 200ms 轮询、TUI 剥离和 prompt 正则——比直接写 B1 更复杂，且继承了 tmux adapter 的 `RespondPermission` 不支持与终端解析缺陷。文档里 "Ordinary cmux terminals are unchanged" 已排除了零成本兼容的幻想。**不成立。**

## 3. 12 维度对比

打分：✓ 满足 / ~ 部分 / ✗ 不满足。每行"反向条件"指该方案在什么情况下失败，这是对抗式审查的要求。

| 维度 | A 纯配置 | B1 ACP Bridge | C 原生 adapter | D tmux 层 |
|---|---|---|---|---|
| 真正接管已有进程 | ✗（claudecode 新起 stream-json；tmux 需 tmux） | ✓（操作已有 surface 的已有 pid；不发新 claude） | ✓ | ✗（无 tmux 控制口） |
| 不改变工作习惯 | ✓ | ✓（cmux 里照常用；只是手机上能看能说） | ✓ | ~ |
| 改 cc-connect 源码 | ✓ 不用 | ✓ 不用（只加一段配置） | ✗ 要 fork | ~（还要假二进制） |
| 对现有会话侵入性 | ✗ 新进程 | 低：`paste --submit` 走正常输入，不改配置、不注入环境；draft guard 拒发时不强来 | 低 | 中（轮询/抓屏） |
| 会话识别准确性 | — | 高：surface UUID + session_id + kill -0 三层；列表来自 live 查询 | 高 | 低（标题/正则） |
| 回复提取准确性 | — | 高：transcript `end_turn` + `Stop` 事件；不用解析 TUI | 高 | 低（capture-pane diff） |
| 多会话支持 | ✗ | ✓：`/list`/`/switch` 复用 cc-connect；底层键是 surface UUID | ✓ | ~ |
| 安全性 | n/a | ✓（桥只监听 stdio，不开端口；ACL 复用 cc-connect 并收紧到白名单） | ✓ | — |
| 实现复杂度 | 低但无解 | 中：一个 Python 进程，~600–900 行 + 测试 | 高：Go 工具链 + fork + 编译 | 高 |
| 维护成本 | — | 低：ACP 协议稳定；cmux CLI 公开契约；cc-connect 升级不动 Bridge | 高：跟上游 rebase | 高 |
| 升级兼容性 | — | 好：`type="acp"` 是公开配置；main 分支仍保留 `agent/acp` | 差 | 差 |
| 微信/飞书体验 | — | 好：飞书卡片/文本由 cc-connect 管；微信数字文本 | 好 | — |

**反向条件（B1 何时会输）**：

1. **ACP 表达不了"Mac 本地用户提交的 prompt 同步到手机"**。ACP 是 request/response + notifications 的协议，server 主动推送只能用 `session/update` 的 `agent_message_chunk` 或 `agent_message`；那些会显示为 Claude 的回复。若 cc-connect 把外来 user 文本渲染成 assistant 气泡，手机上会看到"Claude 说：用户（Mac）刚说了…"，语义别扭但可用。缓解：Bridge 可把本地 prompt 的同步写成一条 `agent_message_chunk`，前缀"（Mac 本地提交）"，或降级到 `/read` 拉取。这个能力本来就是"在可靠可行的情况下"，不是硬需求。
2. **ACP 只有一个"当前会话"概念、而 cc-connect 的 `/list` 条目要来自 `session/list`**。若 cc-connect 在 `/list` 之后缓存列表、"当前会话"切换与 `session/list` 不同步 → 发错会话。核查结果：`/switch` 把 `agent_session_id` 持久化，下一轮 `StartSession(id)` 让我们 `session/resume` 到对应 surface；Bridge 在 `session/prompt` 时再按 sessionId 查表校验 surface 仍存活，可以杜绝错发（§5 安全第 5 条）。
3. **`session/prompt` 阻塞语义与长回合**。如果 `session/prompt` 要等到 `end_turn` 才返回，一个 10 分钟的任务期间我们无法处理 `session/cancel`？——不会：stdio JSON-RPC 是双向的，cancel notification 可在 prompt 处理中到达。engine 的注释（`core/engine.go` ~4437）也确认它按阻塞设计。仍列为风险，端到端时压测。
4. **B1 的进程由 cc-connect 拉起**：cc-connect 什么时候启动、什么时候重启？cc-connect 本身是 `cc-connect` 前台/daemon 进程；它每 session 起一个 ACP 子进程。子进程需要读 `cmux` CLI 与 `~/.claude/projects`——只要 cc-connect 以同一用户跑，权限没问题。风险是**多子进程并发访问 cmux socket**：cmux socket 支持多客户端；但我们的草稿检查与提交必须串行（用文件锁 `flock` 包住"检查 → 提交"临界区，见 §5 第 9 条）。

**结论：推荐 B1。** 如果实现中发现 ACP 协议表达不了某条硬需求（目前没有），再退回 C。

## 4. 最终推荐架构

```
手机（飞书 / 微信）
   │  平台协议
   ▼
cc-connect 1.5.5（进程，不改源码）
   │  project "sec"（现有项目，agent 改为 acp）  agent type="acp"
   │  cmd = <cmux-bridge>/.venv/bin/python  args = ["-m","cmux_bridge.acp_server"]
   │  PYTHONPATH = <cmux-bridge>                 ← stdio JSON-RPC (ACP)
   ▼
cmux-bridge（Python，uv 管理，标准库无外部依赖）
   ├─ acp_server.py      ACP：initialize / session/list / session/resume(load) / session/prompt / session/cancel
   │                     + /read 拦截 + session/new 新起 cmux 会话 + 未选会话占位（cmux-unbound）
   ├─ discovery.py       会话发现：cmux sessions list + tree + kill -0 + ps + input_state → Session 表
   ├─ control.py         提交：锁 → 复核 → input_state 分支 → 去重 → paste --submit → 等待 → 取消
   ├─ events.py          cmux events 订阅：UserPromptSubmit / Stop / Notification / AskUserQuestion
   ├─ transcript.py      读 ~/.claude/projects/<slug>/<session_id>.jsonl：最终回复、最近 N 条、user 文本
   ├─ state.py           per-session flock、30s 去重、journal
   ├─ config.py / util.py  路径与超时；subprocess(shell=False)；bridge.log JSONL
   └─ cli.py             `cmux-bridge list` / `version`（只读调试）
   │
   ▼ cmux CLI（参数化 subprocess，无 shell）+ cmux.sock RPC（JSON）
cmux 0.65.2  ←→  Workspace / Surface / 运行中的 Claude Code 进程
```

启动参数为什么不是 `uv run`：cc-connect 的 `Close()` 只杀直接子进程，`uv run` 会再 fork 一个 python，变成 ppid=1 的孤儿并让 cc-connect 报 `acp: close timed out waiting for I/O loop`（RESEARCH §3.15）。

### 4.1 数据模型（Bridge 内，内存 + 小 JSON 状态）

```
Session {
  session_id      # Claude Code session UUID（sessions list）
  surface_id      # cmux surface UUID（稳定地址）
  workspace_id    # cmux workspace UUID（仅展示用，恢复后会变）
  pid, pid_start  # 存活校验
  cwd             # 真实 cwd
  title           # 展示名：项目名（basename of cwd）
  lifecycle       # running / idle / needsInput / unknown（Bridge 自算，含交叉校验）
  turn            # 回合状态：inflight{session, since, source} / idle / unknown
  last_seq        # 已消费的 cmux events seq 游标
}
```

**编号规则**：`/list` 每行展示 `NN. <name>`，序号是**当次 `/list` 输出顺序**；`/switch NN` 的解析由 cc-connect 的 `matchSession` 做，它按 `ListSessions()` 返回顺序索引（1 起始）——所以 Bridge 的 `session/list` 必须**稳定排序**（按 `(cwd, surface_id)` 排序，不按活跃时间），这样相邻两次 `/list` 的编号不会因为排序抖动而漂移。**底层键始终是 `session_id`**，编号只用于交互。若用户在 `/list` 之后很久才 `/switch 03`，编号可能已经不对应 → `session/resume` 时 Bridge 按 session_id 校验证书（cwd、surface 仍存在、pid 仍活）；校验失败就拒绝并回报"03 已变化，请重新 /list"。

### 4.2 ACP 方法实现

| ACP 方法 | Bridge 行为 |
|---|---|
| `initialize` | 返回 `agentCapabilities.loadSession=true`、`sessionCapabilities.list={}`、`sessionCapabilities.resume={}`（都 advertise，避免 cc-connect 走 `session/new`） |
| `session/list {cwd}` | 调 discovery；**每条返回 `cwd: ""`**（绕过 cc-connect `convertSessionList` 的 cwd 过滤，RESEARCH 5.11-7）；`title` = `<basename(cwd)> · <状态中文>`，并在 40 字预算内追加最近一条真实用户消息摘要（cc-connect 列表卡片按 40 字截断）；`sessionId` = Claude Code session UUID；`updatedAt` = transcript mtime。只列 `agent=claude ∧ pid 活` 的会话。 |
| `session/resume {sessionId, cwd}` / `session/load` | 校验 session_id 在 discovery 里且 pid 活 → 记住"当前 ACP 会话"映射 → 返回成功。不新起进程。 |
| `session/new` | 新起一个 cmux 工作区运行 Claude Code：解析 cwd（优先 `CMUX_BRIDGE_SPAWN_CWD`，否则 params.cwd；必须是绝对存在的目录），记录当前 live session 快照，执行 `cmux new-workspace --name <spawn_name> --cwd <cwd> --command <spawn_command>`（默认名称`新会话`、命令 `claude --dangerously-skip-permissions`），轮询 discovery 直到出现新的 live 且状态为「等待输入」的会话（超时默认 25 秒），返回该 session_id 并放入 hint。失败时仍返回占位 id `cmux-unbound`，记住友好错误文案，下一条 prompt 发出失败引导（代替 cc-connect 的 "启动 Agent 会话失败"）；`session/resume` 也接受占位 id。 |
| `session/prompt {sessionId, prompt}` | 见 §4.3。**阻塞到回合结束**再返回 `{"stopReason":"end_turn"}`，期间用 `session/update` 的 `agent_message_chunk` 发一条完整文本；`/read [N]` 在此拦截，不提交给 Claude。 |
| `session/cancel` | 找到 session → 检查 input_state：dialog/needsInput 时不发任何键；否则只发 `cmux send-key <surface> esc`（**不带 `--force`**）。不自动批准任何对话框。 |
| `session/request_permission`（server→client） | **MVP 不实现**（不自动批准；权限对话框只发通知） |

### 4.3 提交一个 prompt（手机 → 已有 cmux 会话）

```
0. argv 级 thin wrapper：/read 拦截；非 text 块拒绝（-32002）；剥掉 cc-connect 的
   `[cc-connect sender_id=…]\n` 前缀（仅当平台侧开启了注入时）
1. 取 per-session 文件锁（fcntl.flock 非阻塞，<state>/locks/<session>.lock）→ 拿不到即 BUSY，不排队
2. 重新校验（每次都要，不用缓存）：
   a. discovery.find_live(sessionId)：sessions list 里 agent=claude ∧ active_for_surface ∧ pid 活
      ∧ ps comm 属于 claude ∧ surface 在 cmux tree 里；否则 SESSION_GONE
   b. cmux rpc surface.input_state {"surface_id": …}；响应 surface_id 必须一致，否则 STATE_UNKNOWN
3. 输入状态分支（不修改任何东西）：
   - state=dialog 或 lifecycle=needsInput → DIALOG_OPEN（"等待人工确认，未发送"）
   - state=draft → DRAFT_PRESENT（"Mac 上有未提交的草稿，未发送"，不报草稿内容）
   - state!=empty → STATE_UNKNOWN（普通 shell 也落这里）
   - lifecycle=running ∧ hook agent_lifecycle=running → BUSY
   - hook=needsInput ∧ state=empty（Esc 后分裂）→ 允许尝试，cmux 自己的 guard 兜底
4. 去重：(session_id, sha256(text)) 30 秒窗口 → DUPLICATE
5. 记录：journal（session, chars, hash 前 8 位）；取 cmux events 最新 seq；取 transcript 当前
   最后一条 end_turn 的 uuid 作为 before_uuid
6. cmux paste --surface <surface_uuid> --submit -- <text>   （argv 数组，shell=False，-- 结束选项）
   - rc != 0 → 把 stderr 映射成 DRAFT_PRESENT / DIALOG_OPEN（cmux guard 拒绝）或 CMD_FAILED；
     不重试
   - 成功后记入去重窗口
7. 等回合（TURN_TIMEOUT 30 分钟）：
   - 订阅 cmux events --after <seq> --no-heartbeat（读线程 + 队列）
   - ack：该 surface 的 agent.hook.UserPromptSubmit，或 transcript 的 last_user_text 命中
     （hook-less 会话兜底）；ACK_TIMEOUT 15 秒内无 ack → NO_ACK
   - 每 ~2 秒 probe 一次（对无事件的会话是唯一来源）：
     * input_state → dialog/needsInput → DIALOG_OPEN（本轮未完成，不按键）
     * transcript 出现新的 end_turn 文本 → OK，返回该文本
   - Stop 事件 → 读 transcript（重试 3×0.3s，防 Stop 先于落盘）；读不到 → NO_TEXT
   - SessionEnd → SESSION_GONE
   - cancel_event 被置（/stop）→ CANCELLED（"已发送中断；回合结果未知"）
8. 释放锁
```

**为什么不用 `agent message` 做默认**：`paste --submit` 是"操作者发言"语义，进入正常对话，Claude 会当指令执行；`agent message` 是 system-reminder，带"来自另一个 agent，不是操作者指令"的免责声明（RESEARCH 3.9），Claude 可能把它当建议处理的概率更高。**`agent message` 留作"草稿存在时的可选通道"**：当 Mac 上有草稿，用户想发的短指令可以走它（不改输入框），但要在手机端明确标注"以提示方式发送，不覆盖 Mac 草稿"。MVP 先不做，避免双通道混淆。

**关于直接使用 `cmux send`**：它逐字符模拟键入，慢且会与用户键入的人机冲突（半截文字）；不用。`send-key` 只用于 `ctrl+u` 清空空草稿（仅在"明确要求清除草稿"命令下，MVP 不做）与 `esc`（/stop）。

### 4.4 状态机（展示给手机的状态）

按 `discovery.compute_state(hook_lifecycle, input_state)` 实时计算，输入状态优先、hook 记录只在 `input_state.lifecycle == unknown`（hook-less 会话）时回退：

| 展示 | 判据 |
|---|---|
| 等待确认 | `state == dialog` 或 `lifecycle == needsInput` |
| 有草稿 | `state == draft` |
| 正在运行 | `state == empty` ∧ （`lifecycle == running` 且 hook 不为 needsInput；或 `lifecycle == unknown` 且 hook `running`） |
| 等待输入 | `state == empty` ∧ （`lifecycle == idle` 且 hook 不为 needsInput；或 `lifecycle == unknown` 且 hook `idle`） |
| 未知 | 其余一切：`state != empty`、RPC 失败、hook 与 input_state 矛盾（Esc 后 `needsInput` + `running`）、普通 shell |

"未知"永远不折叠进"等待输入"或"已完成"。

### 4.5 回复提取（Claude → 手机）

- 主路径：**transcript**。回合结束后读 `~/.claude/projects/<slug>/<session_id>.jsonl` 尾部，找最后一条 `assistant` ∧ `stop_reason=end_turn` 的 `text` 块拼接。
- 触发：`agent.hook.Stop` 事件（按 session_id/surface_id 匹配）或 inflight 回合的轮询兜底（无事件源时的降级：`os.stat` transcript mtime 变化 → 读尾部）。
- 流式中途展示（可选）：`session/update` 发 `agent_message_chunk` 不是必须的；MVP 可以在回合结束后一次性发完整文本（cc-connect 的飞书卡片/微信都能显示多段）。若做了，也只是同一最终文本的增量，不解析终端。
- 重复抑制：把回合的 `(session_id, last_assistant_uuid)` 记录，同一 `end_turn` 条目只发一次；Stop 事件成对到达按上述键去重（RESEARCH 3.14）。
- 本地（Mac 提交）的 prompt → 手机：`workspace.prompt.submitted`（无 surface_id）+ 最近窗口内 `UserPromptSubmit`（有 surface_id）配对；正文从 transcript 的 `user` 条目取（跳过 tool_result、跳过以 `<` 开头的 system 注入）。若配对不上 → 丢弃不猜（宁可漏报，不可错报）。可选能力。
- `/read`：读 transcript 最近 N 条的人类可读摘要（user / assistant text），不读屏幕。这样绕开了 ANSI、TUI 重绘、截断问题。

### 4.6 MVP 命令映射

| 手机命令 | 谁处理 | 行为 |
|---|---|---|
| `/list` | cc-connect（`agent.ListSessions()`） + Bridge `session/list` | 返回示例格式：`01. chat\n    等待输入`…；数据全是实测值 |
| `/switch 03` | cc-connect `matchSession` + Bridge `session/resume` 校验 | 持久化 session_id；失败则清回 |
| `/current` | cc-connect | 显示当前会话 |
| `/status` | cc-connect (+ Bridge 的 Session 快照) | 运行/等待/未知 + 输出通道状态 |
| `/read [N]` | cc-connect 不认识 → 原样转发 → Bridge 在 `session/prompt` 里拦截 | 返回最近 N 条对话文本（transcript），不提交给 Claude。cc-connect 会先回一句"已转发给 Agent 处理…"，无法去掉 |
| `/stop` | cc-connect → `AgentSessionCanceller.CancelTurn` → Bridge `session/cancel` | `send-key esc`（无 --force）；dialog 时不发；回报"已发送中断；结果未知" |
| `/help` | cc-connect | 内建帮助 |
| 普通文本 | cc-connect → Bridge `session/prompt` | §4.3 |
| `/new` | cc-connect → `session/new` | cc-connect 先新建本地会话；下一条消息触发 `session/new`，Bridge 用 `cmux new-workspace` 新起 Claude Code 会话并直接接管；失败则下一条消息收到"新会话没有起来"的引导 |
| 其他内建命令 | cc-connect | 生产配置 `disabled_commands` 只留 `/list /switch /current /status /stop /help /version` |
| `/history` | cc-connect → ACP Kimi only | 不可用；用 `/read` 替代 |
| 其他可选能力 | cc-connect 内建命令（默认关闭） | 基线之外的 cc-connect 本地能力通过 `enable_production.py --enable <能力>` 逐项显式开启；候选审查、拒绝/暂缓原因见 `CAPABILITIES.md` |

飞书：cc-connect 本身在飞书用卡片；`/list` 文本格式由 `session/list` 的 title 决定。微信：纯文本 + 编号。

## 5. 安全设计（P0 逐条映射）

| # | Role.md 要求 | 设计 | 验证 |
|---|---|---|---|
| 1 | 仅指定用户 | cc-connect `allow_from` 写死允许的飞书 open_id（及/或微信 id）；`admin_from` 只给本人 | 验收：陌生 open_id 发消息被拒（看 cc-connect 日志） |
| 2 | 默认拒绝 | `allow_from` 不得为空、不得 `"*"`（当前 config 两者都没设 → 必须改）；Bridge 不对外暴露任何网络端口 | 配置检查 + netstat |
| 3 | 不开放公网 socket / 未认证端口 | Bridge 仅 stdio（由 cc-connect 拉起）；management API 9820 / webhook 9111 / bridge 9810 保持关闭；不新增监听 | `lsof -i` 验证 |
| 4 | 不泄露凭证 | 不读不写 `~/.cc-connect/config.toml` 的密钥；文档/日志/错误信息不打印 `app_secret`、token、env；日志里 prompt 只存 hash 与长度 | 代码审查 + grep |
| 5 | 发送前验证目标 | §4.3 步骤 3（每次都查，不缓存）；`session_id ↔ surface_id ↔ pid ↔ claude` 四元校验 | 单元测试用假 cmux 断言拒绝路径 |
| 6 | 退出后不向 shell 注入 | 提交前 `input_state.agent == true` 且 pid 命令行含 claude；`prompt` 走 `paste` 而不是 `send`（send 会把字符打给 shell） | 单测：kill 掉 pid 后提交 → 拒绝 |
| 7 | 不用字符串拼接 shell | 全部 `subprocess.run([...], shell=False)`；`os.execv` 路径处理 | 代码审查 + lint |
| 8 | 参数化 subprocess | 同上；`--` 分隔选项与文本；uuid 正则校验（`^[0-9A-Fa-f-]{36}$`） | 单测注入 `; rm -rf` 文本只当参数 |
| 9 | 同会话串行化 | 文件锁 `flock` per session（跨进程，因为 cc-connect 可能起多个 ACP 子进程）；拿不到锁回复"上一轮还在运行"；不排队堆积（或队列上限 1） | 并发测试两 prompt 同时来 → 第二条被拒或等第一条完 |
| 10 | 防重复执行 | cc-connect MessageDedup（60s，messageID）已有一层；Bridge 侧再按 `(session_id, sha256(prompt), 30s 窗口)` 去重；`paste` 失败不自动重试（避免重放） | 单测 + 重发同一消息 |
| 11 | 不自动批准 / 不改权限模式 | 驱动已有会话时不实现 `session/request_permission` 应答；不发任何选项键（`down/enter`）；不写 `~/.claude/settings.json`、不改已有会话的 `mode`/`permission_mode`。例外：`/new` 新架会话按用户指定命令 `claude --dangerously-skip-permissions` 启动（可用 `CMUX_BRIDGE_SPAWN_COMMAND` 覆盖） | 代码中无 `enter` 键发送（除显式 `/stop` 之外的键只有 esc）；grep 验证；新会话启动命令单测断言 |
| 12 | 超时/断线/退出/休眠/socket 失效的明确反馈 | 每条路径都有明确的失败分类回复：`EMPTY`、`BUSY`、`CMUX_TIMEOUT`、`CMUX_SOCKET_DOWN`、`SESSION_GONE`、`STATE_UNKNOWN`、`DIALOG_OPEN`、`DRAFT_PRESENT`、`DUPLICATE`、`CMD_FAILED`、`NO_ACK`、`TIMEOUT`、`CANCELLED`、`NO_TEXT`、`INTERNAL`（见 `control.Outcome`） | 验收表逐条 |
| 13 | 未知标 unknown | §4.4 状态机；Esc 后的分裂状态 → `未知`；事件缺口（seq 跳号）→ `未知` | 单测 |
| 14 | 不覆盖 Mac 未提交输入 | `state == draft` 一律拒绝 `paste`；绝不用 `--force`；不清空草稿；`send` 不用 | 隔离测试复现（RESEARCH 3.10 步骤 4）已成回归用例 |
| 15 | 文件传输边界 | MVP 不提供任何文件上传下载命令；`[[commands]]` 的 exec 只允许白名单（`/read` 读 transcript 尾部），不开放 `shell`/`dir`/`show` 等命令（用 `disabled_commands`）；Bridge 拒绝 ACP 的图像/文件附件（`prompt` 里非 text 部分丢弃并告知） | 配置 + 单测 |

补充：
- **Bridge 自己的日志**：`~/.local/state/cmux-bridge/bridge.log`，只记 session_id、prompt 长度与 hash、动作、结果码；不记 prompt 正文。0600 权限。
- **注入面**：`paste --submit` 的文本只经由 argv 传递，不经过 shell；即使含 `$(...)` 也只是文本。
- **编号漂移**：编号只用于 `/switch` 的输入解析，底层校验 session_id；不在任何持久状态里保存编号。

## 6. 文件范围（已实施）

全部新增在 `/Users/xuan/SEC/chat/cmux-bridge/`，不进 cc-connect 仓：

```
pyproject.toml                 # uv 管理，[tool.uv] package = false，无外部依赖
uv.lock
cmux_bridge/
  __init__.py
  acp_server.py                # stdin/stdout NDJSON JSON-RPC；initialize/session.* 分发；/read 拦截；cmux-unbound 占位
  discovery.py                 # sessions list/tree/kill -0/ps/input_state → LiveSession[]；compute_state
  control.py                   # submit / cancel / read_recent；锁、复核、去重、paste、等回合
  events.py                    # cmux events 订阅（--after 游标、读线程 + 队列）
  transcript.py                # JSONL 尾部读取、end_turn 提取、last_user_text、/read 摘要
  state.py                     # per-session flock、30s 去重、journal
  config.py                    # 路径常量与超时；cmux 二进制查找
  util.py                      # ensure_state_dir / log_event / run(shell=False)
  cli.py                       # `cmux-bridge list`（只读）/ `version`
scripts/
  enable_production.py         # 生成并（--apply 时）备份+写入 ~/.cc-connect/config.toml；带握手 preflight
tests/
  test_transcript.py           # fixture JSONL：end_turn 提取、摘要、last_user_text
  test_state_machine.py        # compute_state 全表；_guard_reason 映射
  test_dedup_lock.py           # 去重窗口、flock 互斥、跨 session 独立
  test_acp_protocol.py         # initialize/session.list/resume/new/prompt/cancel/read/unbound
  harness/fake_cloud_gateway.py  # 本地 cloud_web 假网关（long_poll/send），仅供端到端
  harness/e2e_client.py        # 往假网关 inbox 推消息、读 outbound
```

**配置变更（需要用户确认后才做）** — `scripts/enable_production.py` 生成，改写现有 `~/.cc-connect/config.toml` 的 `sec` 项目（**不新增项目**：每个 `[[projects]]` 会各自建一个平台连接，同 app 两个项目会打架）：

```toml
[[projects]]
name = "sec"
inject_sender = false
disabled_commands = ["name", "usage", "history", "allow", "model", "reasoning", "mode", "lang",
  "quiet", "provider", "memory", "cron", "timer", "heartbeat", "compress", "cancel", "commands",
  "skills", "config", "doctor", "upgrade", "restart", "alias", "delete", "bind", "search", "shell",
  "show", "dir", "tts", "workspace", "whoami", "web", "diff", "ps"]

[projects.agent]
type = "acp"

[projects.agent.options]
cmd = "/Users/xuan/SEC/chat/cmux-bridge/bin/cmux-bridge"
args = []
work_dir = "/Users/xuan/SEC"

[projects.agent.options.env]
CMUX_BRIDGE_SPAWN_CWD = "/Users/xuan/SEC/chat"

[projects.history_bootstrap]
enabled = false

[[projects.platforms]]
type = "feishu"

[projects.platforms.options]
app_id = "<保留原值>"
app_secret = "<保留原值>"
allow_from = "<本人飞书 open_id，从会话存储读>"
allow_chat = "<DM chat id>"
```

`admin_from` 不设（留空 = 特权命令全拒，Fail-closed）；特权命令也都进了 `disabled_commands`。

**不改**：cc-connect 源码与二进制；cmux 配置；`~/.claude/settings.json`；任何生产会话。

**可选**：一个 `launchd` 或手动的 cc-connect 启动方式（cc-connect 不是 daemon 也能前台跑）。MVP 阶段先手动前台运行，验收后再谈常驻。

## 7. 已知风险与开放问题（交接）

- ~~ACP adapter 的端到端行为未实测~~ → 已验证（RESEARCH §3.15）。
- ~~`session/request_permission` 我们不应答时 cc-connect 的行为~~ → 我们不发这个请求；回合中由 2s probe 看到 `state=dialog` 就返回 `DIALOG_OPEN`，不卡回合。
- ~~cc-connect 拉 ACP 子进程的 stdio 缓冲/超时~~ → 单条 `session/update` 文本，未见问题；长流式未压测。
- `paste --submit` 在 Claude 忙碌时的排队语义仍未验证（RESEARCH §4 第 3 条）——实现里忙于 running 时直接 `BUSY` 拒绝，不依赖排队。
- 本地 prompt 同步是"尽力而为"能力，未实现，不承诺。
- 飞书交互卡片展示未在手机上看过（端到端用的是 cloud_web 文本平台）；文本输出已验证。
- hook-less 会话的状态只能靠 hook 记录 + transcript 探测，延迟最多 ~2s。
