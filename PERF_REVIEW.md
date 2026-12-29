# PERF_REVIEW — 「100 倍」对抗式性能审查与方案

日期：2026-12-27 · 范围：`cmux-bridge` 全部模块（2435 行）· 状态：**只出方案，未改任何代码**

> 后续：P0+P2 的 Rust 运行时已落地（2026-12-27 晚）并于 14:47 切到生产，设计、对等验证、测量与对抗式审查见 `RUST_PORT.md`。

## 0. 结论

1. **端到端 100 倍不可能，而且端到端不是瓶颈。** 实测一个回合的 LLM 用时是 1–60 秒（`bridge.log` 9 个回合：2, 2, 2, 60, 2, 2, 1, 8, 2 秒）。桥接自身开销 323 毫秒，占 2 秒回合的 16%，但下限被三件事钉死：cc-connect 每条消息新起一个 Python 进程（24 ms，日志 47 次 `acp_start` 佐证）、`cmux` CLI 每次调用 ~20 ms（实测 4 种命令）、LLM 回合本身。把桥接开销压到 0，端到端也只快 0.3 秒。「100 倍」在这条路径上是物理不可能的。
2. **真正能 100 倍的是等待期的空转工作。** 回合进行中每 2 秒做一次探针：1 次 `cmux rpc`（20 ms 墙钟 + 1 次进程）+ 2 次 2MB transcript 全量解析（15 ms CPU，峰值分配 14 MB × 2）。30 分钟回合 = 900 次子进程、1800 次解析、约 13.5 秒 CPU、12.6 GB 瞬时分配、3.6 GB 读取。改成事件驱动后接近 0（>1000 倍），且回合越长方差越大。
3. **能拿到 2.5–3 倍的是每次交互的固定开销**，来自 4 处可删的重复工作：`find_live` 先列全量再过滤（116 ms，其中 `tree` 调用是冗余的）、`submit` 再查一次 `input_state`、`events --snapshot` 单独取序号（ack 帧已带）、`resume` 与 `prompt` 同进程却各自查一遍。每消息 21 个进程 → 8 个；323 ms → 约 110 ms。
4. **一处顺带的能力提升**：prompt 现在作为 argv 传给 `cmux paste`，正文会出现在本机 `ps` 输出里，且受 `ARG_MAX=1MB` 限制。`cmux paste` 支持从 stdin 读（实测可用，官方帮助写明上限 15 MiB）→ 正文不再进进程表，单条长度上限 ×15。
5. 本方案不新增常驻进程、不新增依赖（kqueue 在标准库 `select` 里）、不改 cc-connect、不直连未文档化的 cmux socket。净代码量下降（删掉 2 个冗余调用、1 个轮询循环）。（2026-12-28 复盘：在协议探测 + 自动回退前提下改为原生 cmux socket，见 §10；常驻进程仍未新增。）

| 维度 | 现状（实测） | 方案后（预估） | 倍数 |
|---|---|---|---|
| 回合等待期：每 2 秒的探针 | 1 进程 + 2 次全量解析 + 28 MB 分配 | 0（事件驱动，仅追加事件时读新字节） | >1000× |
| 30 分钟回合的等待期总消耗 | 900 进程 / 13.5 s CPU / 12.6 GB 分配 | ~2 次读 / <0.1 s / <1 MB | ~1000× |
| 单条消息桥接开销（不含 LLM） | 323 ms / 21 进程 | ~110 ms / 8 进程 | ~3× |
| `/list`（3 个会话） | 134 ms / 9 进程 | ~57 ms / 6 进程 | 2.4× |
| `/switch` | ~140 ms | ~68 ms | 2× |
| `/read` | ~150 ms（其中 120 ms 只为拿 transcript 路径） | ~53 ms | 2.8× |
| `/stop` | ~180 ms | ~88 ms | 2× |
| 单次 transcript 取末条回复 | 8 ms / 2 MB / 14 MB 分配 | 1.3 ms / 68 KB / <1 MB | 6× |
| 单条 prompt 长度上限 | ~1 MB（argv） | 15 MiB（stdin） | 15× |
| prompt 正文暴露面 | 本机 `ps` 可见 | 不可见 | — |

## 1. 第一性原理：这套系统最少必须做什么

一次手机消息要完成四件事，缺一不可：

1. **确认目标还活着且可写**：会话在 cmux 里、pid 是 claude、surface 存在、输入框为空且无对话框。→ 至少 1 次 `sessions list`（22 ms）+ 1 次 pid/`ps`（3 ms）+ 1 次 `input_state` RPC（20 ms）。**下界 ~45 ms，3 个 cmux 调用。**
2. **把文字送进终端**：`cmux paste --submit`（21 ms）。**下界 1 个调用。**
3. **知道文本被接收**：UserPromptSubmit hook 事件或 transcript 出现该文本。
4. **等回合结束并取回最后回复**：Stop hook 事件 + 读 transcript 新增字节。**下界 ~0，事件到达即可。**

再加上 cc-connect 每条消息新起 ACP 进程的 24 ms Python 冷启动（桥接侧不可控）。**一次消息的绝对下限 ≈ 24 + 45 + 21 ≈ 90 ms**（不含 LLM）。现状 323 ms，距下限 3.6 倍——这就是「真正的性能极限」。

任何超出下界的工作都是可删的：冗余枚举（`tree`、全量 `find_live`）、重复查询（二次 `input_state`、独立 `snapshot`）、周期性轮询（2 秒探针）、全量重解析（每次都从 2MB 尾部重新 `json.loads`）。

## 2. 实测证据

全部数字来自本机 2026-12-27 只读测量（未向任何生产会话发送内容）。

### 2.1 cmux CLI 单次调用（子进程 spawn + socket 往返）

| 调用 | 耗时（min–avg） | 备注 |
|---|---|---|
| `cmux version`（不走 socket） | 9.5–10.0 ms | 纯进程起停成本 |
| `sessions list --all --json` | 21.6–22.7 ms | |
| `tree --all --json --id-format both` | 19.2–19.9 ms | 输出里**没有** state 字段 |
| `rpc surface.input_state` | 19.1–19.8 ms | 对已关闭 surface 返回 rc=1 `not_found: 未找到表面` |
| `events --snapshot` | 17.1–18.0 ms | |
| `events --no-heartbeat` 首帧 ack | 15.3–16.7 ms | ack 自带 `resume.next_seq`；不带 `--after` 时从当前开始（`replay_count=0`） |
| `paste ... --submit -`（错误路径） | 21 ms | stdin 写法被接受，报错是目标 not_found 而非参数错误 |
| `ps -o comm= -p PID` | 2.3–2.7 ms | |
| Unix socket connect+close | <0.05 ms | 20 ms 几乎全是进程 exec |

### 2.2 桥接函数（真实 3 个活会话）

| 函数 | 耗时 | 说明 |
|---|---|---|
| `list_live_sessions()` | 103–142 ms | 2 + 2N 个子进程（N=3 → 8 个） |
| `find_live(sid)` | 116–127 ms | 全量枚举后过滤，只为找一个 |
| 原型：定向 resolve（`sessions list` → 过滤 → `ps` → `input_state`，去掉 `tree`） | **42–46 ms** | 3 个子进程 |
| 原型：`/list` 并行 `input_state` + `ps`，去掉 `tree` | **33 ms**（串行 95–104 ms） | 4 条记录 |
| ACP 进程启动 → 响应 `initialize` | 23–25 ms | 其中 import 13.6 ms |
| `initialize` → 响应 `session/list` | 129–137 ms | 几乎全是 `list_live_sessions` |
| `transcript.last_final_text`（39 MB 文件） | 8.0–8.5 ms | 只读尾部 2 MB，但全量 `json.loads`（530 条，tracemalloc 峰值 14.0 MB） |
| `transcript.last_user_text` | 6.7–6.9 ms | 同上，再一次 14 MB |
| `transcript.summary_with_count` | 6.7–7.2 ms | |
| 原型：反向分块扫描找末条回复 | **1.3–1.6 ms**，读 68 KB | 遇到 78 KB 的大行也能跨块拼出（尾部 2MB 内最大行 78,118 字节，中位 1,515） |
| 原型：反向分块收集 `/read` 8 条 | 4.1–4.6 ms，读 1.8 MB | 近期条目很大，收益有限但内存峰值小 |
| `select.kqueue` 监听文件追加唤醒 | 0.05 ms | macOS 标准库可用 |

### 2.3 运行数据（`bridge.log`、`journal.jsonl`）

- 47 次 `acp_start` / 45 分钟，其中 40 次下一秒内紧跟 `acp_list` / `acp_resume` / `acp_new_unbound` → **cc-connect 每个请求新起一个 ACP 进程**。每条消息的完整链条是：`acp_start` → `acp_resume` → `submit_pasted` → `acp_prompt_done`，同一 pid 内完成 resume 与 prompt（如 pid 73996）。
- 回合时长：1–60 秒，其中 60 秒那次在等确认框（`DIALOG_OPEN`）。
- 现有 transcript：`~/.claude/projects` 1.3 GB / 50 个文件，最大的 232 MB；当前 3 个活会话是 39 / 20 / 39 MB。

## 3. 代码层面的浪费清单（按影响排序）

| # | 位置 | 浪费 | 量化 |
|---|---|---|---|
| W1 | `control.py:198` `_wait_turn` 循环 | 每 2 秒跑一次 `_probe`：`input_state` RPC + `last_final_text`；在 ack 前还多跑一次 `last_user_text`。全程持有 `cmux events` 流却仍轮询 | 每次探针 20 ms 墙钟 + 1 进程 + 15 ms CPU + 28 MB 分配；60 s 回合 30 次，30 分钟回合 900 次 |
| W2 | `transcript.py:_tail_lines` | 每次调用读尾部 2 MB 并 `json.loads` 全部 530 条 | 8 ms / 14 MB 峰值；`_wait_turn` 里重复调用 |
| W3 | `discovery.py:find_live` | 调用 `list_live_sessions` 枚举全部会话再过滤 | 116 ms → 44 ms；`/read` 花了 120 ms 只为拿 `transcript_path` |
| W4 | `discovery.py:tree_surface_index` | 每次枚举都调 `cmux tree` | 20 ms；`input_state` 对不存在的 surface 返回 `not_found`（实测），`sessions list` 记录自带 `workspace_id` → 冗余 |
| W5 | `control.py:82` 与 `:96` | `find_live` 内部刚做过 `input_state`，`_submit_locked` 又做一次 | 20 ms + 1 进程 |
| W6 | `control.py:104` `snapshot_latest_seq` | 单独调 `events --snapshot` 拿序号 | 18 ms + 1 进程；`events` 首帧 ack 已带 `next_seq` |
| W7 | `control.py:107` `last_final_uuid` | 提交前为拿「上一条回复的 uuid」全量解析尾部 | 8 ms + 14 MB；只需要记下文件大小，之后只看新增字节 |
| W8 | `control.py:28` `_paste` | 正文作为 argv 传入 | 本机 `ps` 可见；`ARG_MAX=1 MB` 上限 |
| W9 | `state.py:is_duplicate` | `_load_recent()` 读两次，而且条件写每次都会重写文件 | 约 0.2 ms，顺手修 |
| W10 | `discovery.py` 列表路径 | 每个会话单独起一个 `ps` | 2.7 ms × N；可一次 `ps -o pid=,comm= -p p1,p2,...` |
| W11 | `util.py:log_event` | 每次写日志都 `os.chmod` 一次 | 可忽略，顺手修 |

## 4. 方案

七项改动，每项独立可落、可单独回滚。全部在现有文件内，不加依赖、不加常驻进程。

### O1 — 等待期改为纯事件驱动，删掉 2 秒轮询

- **改动**：`_wait_turn` 阻塞在 `cmux events` 流的 `stream.next(remaining)` 上，超时只用来检查总截止时间（1800 s）。对话框事件（`AskUserQuestion` / `PermissionRequest` / `Notification`）到达时做一次 `input_state` 确认；`Stop` 到达时读 transcript 新增字节。对没有 hook 上报的会话，用 `select.kqueue` 监听 `transcript_path` 的 `KQ_NOTE_WRITE|KQ_NOTE_EXTEND`（0.05 ms 唤醒），文件追加即触发增量读取并检查 Stop / ack。两者都没有时（文件不存在或 kqueue 不可用）降级为 1 秒轮询，并在报告里标注「此处无事件源」。
- **收益**：探针次数 150/5 分钟 → 0；30 分钟回合 900 进程 → 0、13.5 s CPU → ~0、12.6 GB 分配 → ~0；hook-less 会话的回合结束延迟从最坏 +2 s → ~0。
- **正确性**：ack 仍由 `UserPromptSubmit` 事件或新增字节里的 user 条目判定；`NO_ACK` 超时窗口（15 s）用定时器保留；`AskUserQuestion` 等事件仍触发一次 RPC 复核，不是盲信事件。Esc 之后的 hook/RPC 矛盾由 `compute_state` 现有的「未知」规则处理，不变。
- **风险**：若某类会话的 Stop 事件不送达且 transcript 在另一路径，需要确认 `kqueue` 监控的路径就是记录里的 `transcript_path`（现状 `_probe` 读的就是它，等价）。保留环境变量开关回退旧轮询一个版本。
- **验证**：用包装脚本替换 `config.CMUX_BIN` 记录每次 argv，跑一个 10 秒隔离回合，断言等待期 `cmux` 调用数为 0（现状约 5 次）；kqueue 单测：追加一行后 100 ms 内返回，78 KB 单行跨块能解析；回归 46 个单测。

### O2 — transcript 按偏移增量读 + 反向分块扫描

- **改动**：提交前只 `os.stat` 记下 `(size)` 作为基线；回合结束或有文件事件时只读 `[baseline:]` 的新字节。`last_final_text` / `last_user_text` 改为从文件尾按 64 KB 块倒序扫描、遇到第一条满足条件的记录即返回；块内出现跨块行时把上一块余量拼回（尾部实测最大行 78 KB，2 MB 上限兜底）。`/read` 用同一原语收集 N 条。保留 `_MAX_TAIL_BYTES = 2 MB` 作为上限。
- **收益**：单次取末条 8 ms / 2 MB / 14 MB 分配 → 1.3 ms / 68 KB / <1 MB（6×）；回合等待期从每次探针 15 ms 解析 → 每回合约一次增量读（几 KB）。
- **正确性**：截断在行中间的 JSON 跳过；跨块行必须能拼回（单测覆盖）；没有新增字节且无 Stop 事件时仍按超时/无文本返回同一错误码（`NO_TEXT`）。
- **验证**：单测（跨块大行、部分行、空文件、不存在文件）；在 39 MB 真实 transcript 上基准对比（给出上述数字）；用真实隔离会话跑一轮，确认回复内容与现状一致。

### O3 — 定向 `resolve(session_id)`：一次列会话、去掉 `tree`、只查一次 `input_state`

- **改动**：新增 `discovery.resolve(session_id)`：`sessions list`（1 次）→ 按 `session_id` + `active_for_surface` + uuid 过滤 → `pid_alive` + `ps comm`（1 次）→ `input_state(surface_id)`（1 次）→ 返回 `LiveSession`，并附带刚取到的 `ist` 供调用方复用。`find_live` 变成它的薄包装。`list_live_sessions` 去掉 `tree` 调用：`sessions list` 记录已带 `workspace_id`；surface 存在性由 `input_state` 的返回证明（实测已关闭 surface 返回 `not_found`）。**区分错误**：`not_found` 才丢弃该会话；超时/其他 RPC 错误保留为「未知」（与现状 `compute_state` 对 `ist is None` 的处理一致，避免一次 RPC 抖动把会话从 `/list` 里藏掉）。`/list` 路径用 `ThreadPoolExecutor(max_workers=min(N,8))` 并行查各会话，并把 `ps` 合并为一次 `ps -o pid=,comm= -p p1,p2,...`。`submit` 复用 `resolve` 给的 `ist` 作为提交前的最后检查（这次 RPC 仍然在 paste 前一刻发生，只是不再做第二次）。
- **收益**：`find_live` 116 → 44 ms（3×）；`submit` 少 1 次 RPC（-20 ms）；`/read` 只需 `transcript_path`，跳过 `input_state`（-20 ms，总 150 → 53 ms）；`/list` 134 → 57 ms；进程数 `/list` 9 → 6（N=3，N=10 时 22 → 13）。
- **正确性**：少了 `tree` 的存在性判断，前提是 `input_state` 对关闭的 surface 必报 `not_found`——已实测一次；实施前再抓一个刚关闭的 surface 复测。`ps comm` 检查保留（防 pid 复用，2.7 ms）。
- **验证**：fake cmux 包装脚本断言每次操作的 argv 序列与次数（`/list` ≤ 6、resolve = 3）；对已关闭 surface 的 `resolve` 返回 `None`；对一个 `ps` 失败的 pid 返回「未知」而不是消失；回归测试。

### O4 — 用事件流 ack 帧代替 `events --snapshot`

- **改动**：`EventStream` 不带 `--after` 启动，读首帧 ack 里的 `resume.next_seq` 作为起点（实测 15 ms）。顺序改为「先起流、拿到 ack、再 paste」，事件不丢。删掉 `snapshot_latest_seq` 调用。
- **收益**：每条消息少 1 个进程、18 ms。
- **验证**：连跑 10 次，断言 paste 之后到达的 `UserPromptSubmit` / `Stop` 事件都能收到（隔离会话）；ack 超时（>2 s）时退回 `--after` 旧路径并记日志。

### O5 — `resume` 与 `prompt` 同进程复用解析结果

- **改动**：`AcpServer` 记住最近一次 `session/resume` 得到的 `(session_id, surface_id, pid)`；`session/prompt` 若 `sessionId` 相同，跳过 `find_live`，只做 `pid_alive` + `ps comm`（3 ms）+ 一次新鲜 `input_state`（20 ms，复用为提交前检查）。
- **收益**：每条消息再省约 100 ms（两条 RPC/ps 链合并成 1 次状态检查）；消息开销 323 → 约 110 ms、21 → 8 进程。
- **正确性**：新鲜 `input_state` 仍是提交前最后一步；若返回 `not_found` 走 `SESSION_GONE`，与现状一致。
- **验证**：日志里每条消息的 `acp_resume` → `acp_prompt_done` 之间 `cmux` 调用计数；单测模拟 resume 后 prompt。

### O6 — prompt 走 stdin 传给 `cmux paste`

- **改动**：`_paste` 改为 `cmux paste --surface <id> --submit -`，正文经 `input=` 传入（`util.run` 已支持 `input_text`）。
- **收益**：正文不再出现在本机 `ps` 的 argv 中（当前任何本机进程都能看到每条消息全文）；单条上限从 `ARG_MAX` 1 MB 提高到 `cmux paste` 文档写的 15 MiB（15×）；无性能损失（错误路径实测同为 21 ms）。
- **验证**：单测断言 argv 里不含正文；隔离会话发送 300 KB 文本确认可达（现状会 `ARG_MAX` 失败——注意 macOS `exec` 含环境变量，实际上限更低）；远端 `ps` 检查不到正文。

### O7 — 小修

- `is_duplicate`：只读一次、只在有变化时写；`log_event` 仅在文件新建时 `chmod`；`_finish` 重试循环改为增量读（O2 之后自然便宜）。

### 合并收益

| 操作 | 现状 | 方案后 | 进程数（现→后） |
|---|---|---|---|
| 消息（resume + prompt + paste，不含 LLM） | 323 ms | ~110 ms（3×） | 21 → 8 |
| `/list`（3 会话） | 134 ms | ~57 ms | 9 → 6 |
| `/switch` | ~140 ms | ~68 ms | 9 → 4 |
| `/read` | ~150 ms | ~53 ms | 10 → 3 |
| `/stop` | ~180 ms | ~88 ms | 11 → 5 |
| 回合等待期（30 分钟） | 900 进程 / 13.5 s CPU / 12.6 GB 分配 | ~0 / <0.1 s / <1 MB | 900 → ~2 |

变化顺序建议：O6 → O3 → O4 → O5 → O2 → O1 → O7（先改安全与调用次数，再改等待循环；O1 改动面最大，放最后）。

## 5. 被否决的方案

| 方案 | 表面收益 | 放弃理由 |
|---|---|---|
| ~~直连 cmux Unix socket（`CMUX_SOCKET_PATH`）~~ → **2026-12-28 以 v2 能力探测 + 自动回退方式采纳**（见 §10） | 每次调用省 ~15–17 ms（exec + spawn），消息再快 ~50 ms | 原担心：协议未文档化、认证靠 `CMUX_SOCKET_CAPABILITY`、cmux 升级即碎。Spike 验证：同用户本地 socket 接受原始 NDJSON，`system.capabilities` 可探测 `version == 2` 与必要方法；探测/传输失败自动回退已有 CLI 路径，故保留可维护性 |
| 常驻 daemon 缓存 sessions / state | `/list`、`resolve` 降到 ~1 ms | 新增常驻资源（违反「不增加资源」），缓存失效要自己重建，还要处理多 ACP 进程并发 |
| 直接改 cc-connect / 换 ACP 进程模型 | 去掉每消息 24 ms 冷启动、每请求 15 ms Python 起停 | 越界：不替换二进制、不改现有工具 |
| 去掉 `ps comm` 检查 | 每会话省 2.7 ms | 安全相关（pid 复用后可能是非 claude 进程），收益微不足道 |
| 用 `cmux tree` 拿 state | 省掉 `input_state` | 实测 tree 输出里没有 state 字段 |
| 给 `/read` 加全文索引 | `/read` 从 7 ms 到 <1 ms | 写入索引本身要解析每次追加，成本高于收益；反向分块已够（4.3 ms） |

## 6. 「100 倍」的诚实分解

- **可 100 倍**：等待期空转（每 2 秒的探针与全量重解析）——从 O(回合秒数) 的进程/CPU/分配降到 O(事件数)，实测下界接近 0；越大回合越明显。
- **可 2.5–3 倍**：每次交互的桥接固定开销 323 → ~110 ms、进程 21 → 8。剩余 110 ms 的构成：cc-connect 起 Python 24 ms（不可控）+ 3 次 cmux 调用 62 ms（不可控，CLI 契约）+ 本进程内工作 ~20 ms。（2026-12-28 之后：Rust 单二进制消除了 Python 24 ms 起停；原生 socket 将 3 次 cmux 调用的 62 ms 降到约 3 ms 往返 + 无 spawn，见 §10。）
- **物理上限**：端到端耗时 = Feishu 往返（未测）+ cc-connect 进程起停 24 ms + 桥接下界 ~65 ms + **LLM 回合 1–60 秒**。任何桥接优化都改不了最后一项；端到端压到 0 也只快最多 ~6%。
- **结论**：把「能力」定义成用户能感知的速度，本方案收益 2.5–3 倍；定义成系统在长回合下的资源效率，收益 100–1000 倍；定义成端到端延迟，上限就是 LLM 回合，谈不上 100 倍。

## 7. 验证总计划（实施时按此验收）

1. **单元测试（新增）**：fake `cmux` 包装脚本记录 argv → 断言每操作进程数与序列（消息 ≤ 8、`/list` ≤ 6、`/read` ≤ 3、`/stop` ≤ 5）；`paste` argv 不含正文；反向分块扫描（跨块 78 KB 行、截断、空文件）；kqueue 追加唤醒；`resolve` 对 `not_found` 返回 `None`、对超时保留为「未知」。
2. **回归**：现有 46 个单测全过；现有 e2e（假网关）流程不变。
3. **基准脚本**（可复跑）：复算本文件 §2 的每一行——`list_live_sessions`、`resolve`、`/list`、`/read`、`last_final_text` 的耗时与进程数（`ps` 计数），目标值即 §4 合并收益表。
4. **端到端对照（隔离 workspace，不碰生产会话）**：同一 10 秒回合，改前/改后对比等待期 `cmux` 调用数（10 s ≈ 5 → 0）、CPU 时间（`resource.getrusage`）、峰值内存；再用 60 秒回合复测。
5. **正确性对照**：`NO_ACK`、`TIMEOUT`、`DIALOG_OPEN`、`DRAFT_PRESENT`、`CANCELLED`、`NO_TEXT` 六个分支各跑一次，文案与错误码与现状一致。

## 8. 假设与未测项

- `cmux paste` 成功路径耗时按 20–21 ms 估（错误路径实测 21 ms；`cmux version` 起停 9.5 ms）。
- Feishu ↔ cc-connect 的往返耗时未测（需要真机飞书，且不在桥接代码里）。
- cc-connect 的 ACP 进程生命周期来自 `bridge.log` 47 次 `acp_start` 的观测，未读其源码复核。
- 本次审查只读，未修改任何代码，未向任何生产会话发送内容。

## 9. 实施结果（2026-12-27）

O1–O7 全部落地，未新增依赖、未加常驻进程、未改 cc-connect；`tests/` 从 46 个单测增至 67 个，全部通过。改动文件：`transcript.py`（反向分块扫描 + 按偏移增量读）、`events.py`（ack 帧 + `FileWatch`/`wait_file_change`）、`discovery.py`（`lookup`/`Lookup`/`input_state_detail`、并行 `input_state`、去掉 `tree`）、`control.py`（stdin paste、事件驱动等待、取消唤醒）、`acp_server.py`（resume→prompt 复用解析结果）、`state.py`、`util.py`、`config.py`（`HOOKLESS_POLL`）、`tests/test_perf_paths.py`（21 条新测）、`tests/test_acp_protocol.py`（修了一个既有测试泄漏：重复 patch 同目标后 FIFO 恢复，导致 `discovery.list_live_sessions` 在后续测试里仍是桩）。

### 9.1 复测数字（同一台机器，只读；e2e 隔离 workspace）

| 项 | 实施前 | 实施后 |
|---|---|---|
| `/list`（真实 3 会话） | 103–142 ms | **47–54 ms** |
| `lookup`（真实会话） | 116–127 ms | **42–45 ms** |
| `lookup` 带 hint（resume 后） | — | **20 ms** |
| ACP 启动 → `session/list` | 129–137 ms | **122–127 ms** |
| `last_final_text`（39–41 MB transcript） | 7.1–8.5 ms | **0.1–2.3 ms** |
| `last_user_text` | 6.7–6.9 ms | **0.2–2.3 ms** |
| `summary_with_count`（8 条） | 6.7–7.2 ms | **0.6–4.0 ms** |
| 结果一致性（新旧算法对比 3 个真实 transcript） | — | 三项全部 `match=True` |

一条提示：**批量 `ps -p a,b,c` 在 macOS 上要 ~57 ms**（会遍历进程表），单 pid `ps -p X` 只要 ~2.5 ms，且只要有一个 pid 不存在整条命令失败。`claude_pids` 因此改成逐 pid 并行（`ThreadPoolExecutor`），没有用批量。

### 9.2 真实 e2e（cc-connect 1.5.5 + 假 cloud_web 网关 + 隔离 Workspace `cmux-bridge-perf`）

用包装脚本替换 `CMUX_BRIDGE_CMUX_BIN` 记录每次 cmux 调用（`/tmp/ccperf/cmux_calls.log`，测后已删）：

- `/list`：`sessions list` 1 次 + 各会话 `rpc surface.input_state` 并行 N 次；**无 `tree`**。回复：徽章 + 本地时间，4 个活会话。
- `/switch 4` → 选中测试会话；`请仅回复 PONG，不调用任何工具，不修改任何文件。` → 回 `PONG`（4.3 s）；换一句 → `DONE`（3.1 s）。
- 一条消息的稳态 cmux 调用（日志逐条核对）：**`rpc surface.input_state`（hint 复核）+ `events --no-heartbeat`（无 `--after`）+ `paste --surface … --submit -`** = 3 次；无 `sessions list`（resume 已缓存 hint）、无 `tree`、无 `--snapshot`；**等待期间 0 次 cmux 调用**（旧实现 2 秒一次 `rpc`）。
- `/read 2`：只调 1 次 `sessions list`（`with_state=False`），返回「你：… / Claude：PONG」，无「不是 cc-connect 命令」提示。
- 30 秒内重发同一句 → `DUPLICATE` 拒绝（只做了 1 次 hint 复核 RPC，无 paste）。
- 一次误选生产会话（正在运行）的发送被 `BUSY` 拒绝，未 paste（保护仍在）。
- 测试残留已清理：Workspace 关闭（workspace 数回到 11）、transcript 目录、`~/.claude.json` trust 条目、hook store 条目、`~/.cc-connect/sessions/perf_*.json`、`/tmp` 临时目录。

### 9.3 未覆盖 / 遗留

- hook-less 路径（`input_state.lifecycle=unknown`，如 `tstools`）没有在真实 e2e 里发消息（不碰生产会话）；由单测覆盖（file watch 结束回合、无探针、对话框降级探针、NO_ACK 分支）。
- 长回合（60 s 以上）的真实 e2e 未跑；等待期 0 调用已由调用日志证明。
- `DRAFT_PRESENT`、`NO_ACK`、`TIMEOUT` 分支由单测覆盖，未在真实会话重跑。

## 10. 2026-12-28 原生传输 / 进程查询 Spike 与 P0–P2 结果（Rust）

### 10.1 Spike 证据（只读/假服务器；未改 cmux，未向生产会话发消息）

| 项 | 观测 |
|---|---|
| cmux socket 路径解析 | `CMUX_SOCKET_PATH` / `CMUX_SOCKET`；否则 `$HOME/.local/state/cmux/last-socket-path`；否则 `$HOME/.local/state/cmux/cmux.sock`。本机生产：`/Users/xuan/.local/state/cmux/cmux.sock`，`access_mode=cmuxOnly` |
| 协议帧 | CLI 发 `_cmux_capability_v1 <token> <json>\n`；同用户本地连接直接发 `{"id":"…","method":"…","params":{…}}\n` 也被接受；响应 `{"id":"…","ok":true,"result":…}` / `{"id":"…","ok":false,"error":{"code":"…","message":"…"}}`，ID 回显 |
| 能力探测 | `system.capabilities` 返回 `version: 2`、`access_mode: "cmuxOnly"`、`methods` 列表；已确认 `surface.input_state`、`terminal.paste`、`surface.send_key`、`workspace.create`。`events.stream` 不在 `methods` 列表里但实测可用 |
| 延迟 | socket connect+close < 0.05 ms；原生 `surface.input_state` RPC 约 1 ms 往返；`events.stream` ack 中位 ~0.99 ms、最大 ~1.05 ms（对比 CLI `events --no-heartbeat` 首帧 ack 15.3–16.7 ms） |
| 认证/安全边界 | 不读取、不记录、不打印 capability token；不发 `_cmux_capability_v1` 前缀；只访问本用户本地 socket。若 cmux 未来要求 token 或访问模式变化，调用失败后自动回退 CLI；`CMUX_BRIDGE_CMUX_SOCKET=""` 可显式禁用原生传输 |
| macOS 进程名校验 | `ps -o comm=` 返回 invoked path（如 `~/.local/bin/claude`）；`proc_pidpath`/`proc_name` 返回版本二进制/版本号，语义不等价，**不能**替代。`sysctl [CTL_KERN, KERN_PROCARGS2, pid]` 的第一个 argv 与 `ps -o comm=` 逐字节一致；原生中位 0.005 ms vs `ps` 2.703 ms（约 500×），失败回退 `ps` |

### 10.2 落地（P0–P2）

- **P0-1 原生 socket 客户端**（`rust/src/cmux_socket.rs`）：`system.capabilities` 逐 socket 路径缓存（正 60 s / 负 5 s），要求 `version == 2` 且具备 `surface.input_state`、`terminal.paste`、`surface.send_key`；`input_state` / `paste` / `send_key` / `events.stream` 走原生，`method_not_found` / `unauthorized` 等协议错误标记为不可回退并失效缓存，传输/普通错误走 CLI 回退。`not_found` 视为会话不存在（不触发 CLI）。`events.stream` 在返回前用 `poll` 校验首帧 ack（失败按协议/传输负缓存），避免缺少 `events.stream` 的实现把等待拖到 `NO_ACK`。原生 `paste` 前重新读取 `input_state` 复核草稿/对话框，保留 CLI 自身 guard 的语义。
- **P0-2 原生进程校验**（`rust/src/discovery.rs`）：`KERN_PROCARGS2` 解析 argc + exec path；失败回退 `ps -o comm= -p`。
- **P1-3 `/read` 复用 ACP 缓存 hint**：`read_recent_with_hint` 用 hint 跳过 `sessions list`，仍实时 `input_state` 复核并把最新状态写回 hint；标题保留实时状态。
- **P1-4 `reply_tag = "always"` 不再二次查找**：`control::Outcome.live` 携带 `control::submit` 已解析/复核的 `LiveSession`，ACP 回复标识直接使用并刷新 hint。
- **P1-5 持久事件流：暂不做**。每回合原生 `events.stream` 已在 paste 前订阅（保留不丢事件保证），单回合 ack ~1 ms；跨回合常驻 hub 只再省每回合 <1 ms 的连接/ack 成本，却要引入跨请求生命周期、重连、订阅者广播、陈旧事件过滤；按当前收益/复杂度判断不划算，记录在此，等真实延迟数据变化再评估。
- **P2-6 provisioning 进 Rust 单二进制**：`cmux-bridge check|preflight|install`（`rust/src/provision.rs`），默认只预览、`--apply` 才备份后写；不打印 `app_secret`；Python `scripts/enable_production.py` 保留为参考。
- **P2-7 Python 参考实现冻结**：见 `cmux_bridge/REFERENCE_ONLY.md`；仅修语义 bug 与同步测试，不复制底层性能优化。
- **P2-8 Rust 集成测试与 CI**：`rust/tests/blackbox.rs` 覆盖 ACP 初始化/列表/恢复/消息/`/read`（含 hint 复用）、CLI 子命令与假 cmux；`.github/workflows/ci.yml` 跑 `cargo fmt --check`、`cargo clippy --all-targets -- -D warnings`、`cargo test`、release build 与 Python 差分测试。

### 10.3 验证与边界

- 单元/集成测试全部使用假 cmux 与假 socket；生产 socket 仅做过只读探测（未向生产会话发送内容）。`CMUX_BRIDGE_CMUX_SOCKET=""` 在测试与 CI 中禁用原生 socket，避免误触真实 cmux。
- 原生协议不是 cmux 的稳定公开契约：已用能力探测 + 失败回退降低维护风险，但不保证未来 cmux 版本自动兼容；若 cmux 升级变更协议，行为回退到 CLI 路径（性能下降但语义不变）。
- resume 之后的稳态 prompt 路径 cmux 子进程数：0（原为 3）；`session/resume` 与 `/list` 仍用 `cmux sessions list`（低频）。
- 未做：transcript 索引/缓存、Tokio/async 运行时、修改 cc-connect/cmux。生产配置/二进制替换仍需用户确认后执行。

## 11. 2026-12-28 增补：cc-connect v1.5.8 兼容修复（P0–P2）的路径与开销

- **`session/resume` 不再重复 `cmux sessions list`**：`session/list` 已解析的会话写入短 TTL 位置缓存（`locations.json`，默认 120 秒，0600）；`session/resume` 使用前复核 pid 存活、进程名、macOS 内核启动时间、surface 的 `input_state` 与生命周期一致性，不符即回退完整 `find_live`。`rust/tests/blackbox.rs` 断言一次 `session/list` + `session/resume` + prompt + `/read` 全流程 `sessions` 子进程调用从 2 次降到 1 次；未做生产计时，按此前测量每次 `cmux sessions list` 约 10–20 ms 量级。缓存不用于 prompt 路径的实时校验。
- **工具进度不增加轮询**：仍由原有的 `events.stream` / transcript kqueue 唤醒驱动；只在已读出的 transcript 条目里解析 `tool_use` / 失败 `tool_result`，按 id 去重并限制单轮 200 条。默认 `progress = "off"`，开启后每条工具事件一次 stdout JSON 写（`tool_call`/`tool_call_update`），不读取工具输出、不发文件内容。`submit_with_progress` 的 `progress = None` 路径与原路径相同。
- **`/cmux list|claim`** 只在用户显式输入命令时运行：`/cmux list` 一次 `cmux sessions list` + 一次只读 session store 扫描（生产目录 3 个 JSON 文件，其中 2 个辅助文件按固定后缀跳过），不写 store、不发消息；`/cmux claim` 额外写一次 0600 原子文件。`session/new` 的归属复核一次 store 扫描 + 一次 `lookup`（含 `input_state`），失败不昂贵地 spawn。
- **标题**在现有 40 字符预算内先保留状态徽章，不增加渲染开销。
