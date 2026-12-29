# RUST_PORT — 运行时 Rust 重写（P0 + P2）的设计、对等验证与对抗式审查

日期：2026-12-27 · 范围：`cmux_bridge/` 的 8 个运行时模块（1,678 行）+ CLI（`cli.py` / `messages.py` 文案进同一 crate）→ 单个 Rust crate `rust/` → 单个二进制 `bin/cmux-bridge`。测试 harness、`scripts/enable_production.py` 仍是 Python。生产配置已于 2026-12-27 14:47 通过 `enable_production.py --apply` 切到 Rust 版并重启 cc-connect（PID 92966，ACP 子进程为 `bin/cmux-bridge`）。

> **2026-12-28 增补：** 原生 cmux socket（P0-1）、原生进程查询（P0-2）、`/read` hint 复用与 reply tag 单次查找（P1-3/P1-4）、每回合原生 events.stream（P1-5 决定不做持久 hub）、Rust provisioning 子命令（P2-6）、Python 冻结（P2-7）、Rust 黑盒测试/CI（P2-8）已落地。原文 §0–§6 保留为 2026-12-27 首版记录；最新状态、证据与测试数见 §7。

## 0. 结论

1. **单个 crate、单个二进制、零运行期依赖。** `bin/cmux-bridge`（753,072 字节，arm64，linker adhoc 签名），不需要 `.venv` / Python 即可被 cc-connect 拉起。依赖只有 `serde_json`（`preserve_order`）、`libc`、`sha2`；无 async runtime、无 clap。
2. **语义对等有实测证据，不靠目测。** 29 条用户文案与 Python 版逐字节相同；21 步 ACP 差分脚本对 Python 服务与 Rust 二进制产生完全相同的消息序列和等价的 cmux 调用序列；64 个 Rust 单测 + 9 个 Python 黑盒/差分测试；Python 全套 76 个测试仍全过。
3. **启动与内存收益实测。** ACP `initialize`：25.1 → 3.1 ms（8.1×），RSS 25.5 → 2.5 MB（10.3×）；`initialize` + `session/list`：76.5 → 45.5 ms（1.7×），RSS 25.8 → 3.0 MB。
4. **剩余开销不在桥本身。** 45.5 ms 里约 31 ms 是 3 次 `cmux` CLI 子进程 spawn（`sessions list`、`rpc input_state`、`ps`）。P1（原生 cmux socket 客户端）能把它压到接近 0，但协议未文档化，需要单独 spike；本轮不做。
5. **隔离真实 e2e 通过。** 真实 cc-connect 1.5.5 + 假 cloud_web 网关 + 新建隔离 Workspace：PONG 回合 1.63 s、DONE 回合 1.43 s、重复发送被跳过、`/read 2` 正确；cc-connect 直接子进程确为 `bin/cmux-bridge`；稳态 prompt 路径 3 次 cmux 调用（`rpc surface.input_state`、`events --no-heartbeat`、`paste --surface … --submit -`）。
6. **对抗式审查没有发现会提交到错误会话、绕过草稿/对话框保护、泄露正文或遗留孤儿进程的新路径。** 与 Python 版的行为分歧见 §4，均为有意、可解释且更偏向安全的一侧。
7. **`scripts/enable_production.py` 支持 `--runtime {rust,python}`，默认 rust；2026-12-27 14:47 已 `--apply` 并重启 cc-connect 切到 Rust 版。** `--check` 现报 `Rust 二进制`。

## 1. 模块映射与实现选择

| Python | Rust（`rust/src/`） | 说明 |
|---|---|---|
| `acp_server.py` | `acp.rs` | stdio NDJSON JSON-RPC；`session/prompt` 在独立线程执行，其余同步；`catch_unwind` 包住 `control::submit` |
| `control.py` | `control.rs` | `submit` / `cancel` / `read_recent`；`CancelToken` 用 `Mutex<{set, waker: Sender<Wake>}>` |
| `discovery.py` | `discovery.rs` | cmux JSON、`ps comm=`、`parallel_map`（`std::thread::scope`） |
| `events.py` | `events.rs` | `cmux events` 流 + 原生 `libc::kevent`（`EVFILT_VNODE`）文件监听 |
| `transcript.py` | `transcript.rs` | 2 MiB 尾部、64 KiB 反向分块扫描、按偏移增量读 |
| `state.py` | `state.rs` | `libc::flock` 会话锁、去重 `recent.json`、journal |
| `config.py` | `config.rs` | 环境变量与 cmux 查找顺序一致 |
| `util.py` | `util.rs` | 子进程超时 `SIGKILL`、`localtime_r`、0600 日志、`py_float_str` 兼容格式 |
| `messages.py` | `messages.rs` | 29 条文案，逐字节对等 |
| `cli.py` | `main.rs` | 无参数 → ACP 服务；`list` / `version` / `help`（P2 一并进入二进制） |

`rust/src/testutil.rs` 仅 `#[cfg(test)]`。

关键实现选择：

- **线程 + `std::sync::mpsc`，不用 Tokio。** 桥的并发模型只有「一条 prompt 在等若干事件源」+ 若干短生命周期查询；阻塞线程模型更接近原 Python 语义，避免为一个几千行的 ACP 服务引入 async runtime。
- **`preserve_order`。** `bridge.log` / `journal.jsonl` 的键顺序与 Python 版一致（`ts` 在前），便于同一套日志阅读习惯和对等测试。
- **`sha2`。** `prompt_hash` 与 Python `hashlib.sha256` 的输出一致（`prompt_hash_matches_python_reference` 单测钉住）。
- **原生 kqueue 而不是轮询。** `FileWatch` 在 transcript 追加/重命名/删除时唤醒；kqueue 不可用或文件未出现时退化为定时复查，调用方按「到点重读」处理。
- **生成号隔离旧事件流。** `EventStream` 每次打开分配 `gen`；被替换的旧流后续到达的 `Event` / `StreamClosed` 被忽略，避免上一轮流把新一轮唤醒或提前结束。
- **取消立即可唤醒。** `CancelToken::set` 直接向等待循环发 `Wake::Cancel`；没有 Python 版每条 prompt 一个 daemon ticker 线程的开销。

## 2. 对等验证方法

### 2.1 单元测试（64 个，`cargo test --manifest-path rust/Cargo.toml`）

覆盖：transcript 反向扫描/大行跨块/按偏移增量/截断重启、状态机判定表、去重窗口、flock 互斥、journal、文案（含无行话断言）、事件流 ack/事件转发/EOF、kqueue 追加唤醒与超时、`submit` 端到端事件驱动、草稿/对话框拒绝、取消立即唤醒、hook-less 路径（文件追加结束回合不探针、对话框探针降级）、ACP 初始化/列表/恢复/未绑定占位/`/read` 拦截/图片拒绝/sender 前缀剥离、cancel 通知唤醒运行中的 prompt。测试用 shell 假 cmux + 假 claude（指向 `/bin/sleep` 的 `claude` 符号链接，`ps comm=` 走真实路径匹配）。

### 2.2 文案逐字节对等

从 Python `messages.py` 导出全部 29 条文案，与 Rust 输出逐字节比较，全部相同（比对脚本为临时用途，已删除；`messages.rs` 内保留无行话测试）。

### 2.3 ACP 差分测试（`tests/test_rust_acp.py::DifferentialParity`）

同一份 21 步脚本分别发给 Python ACP 服务（`.venv/bin/python -m cmux_bridge.acp_server`）和 Rust 二进制（假 cmux + 假 claude + 假 transcript），包括：`initialize`、`session/list`（2 个会话）、`session/resume`（合法/缺失/非法 UUID）、`session/new`、未绑定 prompt、`/read 3`、图片块、状态 unknown → `STATE_UNKNOWN`、另一会话 `BUSY_RUNNING`、空 prompt、paste 守卫失败（dialog / draft / 通用）、真实 prompt → `PONG`、重复发送、`session/cancel`、未知方法、cmux 掉线后 list/resume 报 `-32000`。断言：

- 两个运行时的**所有消息对象**（解析后）完全相等；
- 两个运行时的 **cmux 调用序列**（argv 列表）完全相等——仅对并行 `rpc surface.input_state` 的相邻顺序做规范化排序，因为并行线程完成顺序本来不确定；
- stdout 的 JSON 分隔符不同（Rust 紧凑，Python 默认带空格），比较的是解析后的对象，cc-connect 的 JSON 解析不受影响。

### 2.4 CLI 对等

`bin/cmux-bridge list` 与 `.venv/bin/python -m cmux_bridge.cli list` 在本机 3 个生产活会话上输出逐行相同（只读，未发送任何内容）。

### 2.5 隔离真实 e2e（2026-12-27）

环境：真实 cc-connect 1.5.5（隔离 `HOME=/tmp/...`，独立 `api.sock`，避开生产进程 PID 81488）+ `tests/harness/fake_cloud_gateway.py` + 新建临时 Workspace `cmux-bridge-rs`（新起 Claude 会话后接受 trust 对话框）+ cmux 包装脚本记录每次调用 argv。结果：

- `/list` 返回 4 个会话，第 4 个是 `cmux_bridge_rs_e2e · 💤 等待输入`；`/switch 4` 绑定成功；
- 发送 `请仅回复 PONG，不调用任何工具，不修改任何文件。` → 1.63 s 返回 `PONG`；发送 `请仅回复 DONE，不调用任何工具，不修改任何文件。` → 1.43 s 返回 `DONE`；
- 30 秒内重复同一内容 → `⚠️ 这条和刚发出去的内容一样，已经跳过（30 秒内不重复发）。`，无第三次 paste；
- `/read 2` → `📋 「cmux_bridge_rs_e2e」最近 2 条：… Claude：DONE`；
- `ps` 证实 e2e cc-connect 的直接子进程是 `/Users/xuan/SEC/chat/cmux-bridge/bin/cmux-bridge`；`bridge.log` 由 Rust 版写出（临时 state 目录）；
- 稳态 prompt 的 cmux 调用为 3 次：`rpc surface.input_state <surface>`、`events --no-heartbeat`、`paste --surface <surface> --submit -`（payload 走 stdin，不在 argv）。

清理：停止 e2e cc-connect 与假网关；`cmux workspace close workspace:1000020014 --force`；从 `~/.cmuxterm/claude-hook-sessions.json` 移除该会话的 `activeSessionsBySurface` / `activeSessionsByWorkspace` / `sessions` 条目；从 `~/.claude.json` 移除 `/private/tmp/cmux_bridge_rs_e2e` 项目条目；删除临时 transcript 目录和 `/tmp` 临时目录。复核：workspace 数回到 **11**，生产 3 个活会话原样，生产 cc-connect（PID 81488）未动，生产 `~/.local/state/cmux-bridge/bridge.log` 未被 e2e 写入。

## 3. 测量（2026-12-27，本机 arm64 macOS，release + LTO）

| 指标 | Python | Rust | 倍数 |
|---|---|---|---|
| ACP 进程启动 → 响应 `initialize`（中位数） | 25.1 ms | 3.1 ms | 8.1× |
| 此时 RSS | 25,520 KB | 2,480 KB | 10.3× |
| 启动 → `initialize` → `session/list`（3 个活会话） | 76.5 ms | 45.5 ms | 1.7× |
| 此时 RSS | 25,824 KB | 3,072 KB | 8.4× |
| 二进制 | 多文件 + `.venv` 解释器 | 753,072 字节单文件 | — |

口径：同一脚本分别拉起两个运行时，重复测量取中位数；RSS 取 `ps` 常驻集。cc-connect 每个请求新起一个 ACP 进程（上线后 `bridge.log` 的 `acp_start` 统计与本次 e2e 观察一致），因此每轮对话都吃到启动差异。`initialize` + `list` 省下的 31 ms = 启动 22 ms + list 计算约 9 ms（去掉冗余调用与并行查询）；45.5 ms 里约 31 ms 仍是 3 次 `cmux` CLI spawn + `ps`，这是下一步 P1 的对象。稳态每消息固定 3 次 cmux CLI spawn（约 60 ms 墙钟）。

## 4. 对抗式审查

### 4.1 已核对的安全性质（逐条有代码路径或测试）

- **不伪装历史、驱动真实进程。** 所有提交走现有 cmux surface；`session/new` 仅在飞书 `/new` 路径下通过 `cmux new-workspace` 新起真实 Claude Code 进程并等待其就绪，失败时回退 `cmux-unbound` 占位；不通过 resume 伪造实时接管。
- **提交前复核。** 复用 resume 阶段的 hint 后仍重新读 `sessions list` + `ps` + `input_state` 校验 session / pid / comm / surface_id；有草稿、对话框、未知状态一律拒发；无 `--force`、无自动按键、不改权限模式。
- **无 shell 注入面。** 所有外部命令用 `Command::new(argv[0]).args(...)`，不经 shell；prompt 正文经 stdin 传入 `cmux paste --surface … --submit -`，不进 argv、不进 `ps`、不受 `ARG_MAX` 1 MB 限制（上限 15 MiB）。
- **并发与竞态。** 会话级 `flock` 非阻塞，忙则 `BUSY_LOCK`；同会话重复内容 30 秒去重（`recent.json` 先写临时文件再 rename，0600）；取消通过 `CancelToken` 唤醒等待线程；旧事件流按 generation 丢弃；输出经 `Mutex<Box<dyn Write>>` 整行串行化，prompt 线程与主线程不会交错半行 JSON。
- **失败可见。** 每个拒绝/失败映射到 `messages::*` 的 `⚠️` 文案并带下一步；`submit` 内部 panic 被 `catch_unwind` 捕获并转为 `INTERNAL` 文案；互斥锁中毒用 `unwrap_or_else(|e| e.into_inner())` 恢复，不连锁崩溃。
- **进程生命周期。** `EventStream` 退出先 `SIGTERM`，最多等 2 s 再 `kill` 并收割，reader 线程 join；`FileWatch` 用自管道唤醒 kqueue 线程后 join；锁用 `OwnedFd` 在 Drop 释放。
- **日志与密钥。** `bridge.log` 只写事件名、session 前 8 位、长度、错误码，不写正文；目录 0700、文件 0600；不打印环境变量、不打印配置内容。e2e 的 `bridge.log` 可见字段只有 `session` / `chars` / `code` / `reply_chars`。
- **文件边界。** transcript 只读尾部 2 MiB（`MAX_TAIL_BYTES`）；截断按字符数，与 Python 版对 Unicode 的行为一致；`/read` 默认 8 条、上限 50。

### 4.2 与 Python 版的已知行为分歧（有意，均不构成安全回退）

| # | 分歧 | Python 版 | Rust 版 | 判断 |
|---|---|---|---|---|
| 1 | `control::cancel` 遇到 cmux IO 错误 | 异常向上传播，可能导致 ACP 进程异常退出 | 返回 `CMUX_SOCKET_DOWN` 结果，`session/cancel` 仍正常回包 | 更稳 |
| 2 | 数值环境变量非法（如 `CMUX_BRIDGE_TURN_TIMEOUT=abc`） | 启动时报错 | 回退到默认值，不报错 | 可用性优先；默认值即文档值 |
| 3 | pid > `i32::MAX` | 按存活候选处理 | 视为不存活 | `ps` 也看不到，实际不可达 |
| 4 | `params.sessionId` 不是字符串 | 逻辑与 Rust 不同（视为空/回退） | 回退到当前绑定的 `session_id` | 不扩大目标范围 |
| 5 | `/read` 参数为非 ASCII 数字 | `str.isdigit()` 可能接受后在 `int()` 抛错 | 只认 ASCII 数字，否则按默认条数 | 更稳 |
| 6 | transcript `read_exact` 遇到短读/IO 错误 | 可能抛异常 | 本次返回空列表，下一次调用按偏移恢复 | 不编造内容 |
| 7 | stdout JSON 分隔符 | 带空格 | 紧凑 | 解析等价 |
| 8 | 平台 | 跨平台 | kqueue 仅 Darwin | cmux 只在 macOS，已在代码注释标明 |

### 4.3 未覆盖 / 残余风险

- **P1 未做。** 每消息仍 spawn 3 个 `cmux` 进程（约 60 ms）；原生 Unix socket 客户端需要先确认 cmux 内部协议与版本稳定性，属独立 spike。
- **clippy 未跑。** 本机 stable 工具链未安装 clippy 组件；`cargo test` 无警告。
- **无 Developer ID 签名。** 二进制是 ld 自动 adhoc 签名，本机构建/运行正常（无 quarantine）；拷到别的 Mac 分发需要正式签名/公证（超出本项目范围）。
- **Rust 端 `#[allow(dead_code)]` 的 parity 辅助函数。** `messages::no_session_picked`、`transcript::iter_records_reverse` / `last_final_text` / `last_user_text` / `summary`、`Lookup.status` 保留为对等面，未在生产路径调用。
- **`enable_production.py` 默认 runtime 为 rust，生产已于 2026-12-27 14:47 切换并重启 cc-connect。** 回滚：`--runtime python --apply` 后重启，或 `cp ~/.cc-connect/config.toml.bak-<时间戳> ~/.cc-connect/config.toml`。
- **未改动**：cc-connect 二进制、launchd/后台服务、cmux / Claude Code 配置、生产会话内容（仅通过生成器改写 `~/.cc-connect/config.toml` 并重启 cc-connect）。

## 5. 构建、测试与切换

```bash
cd /Users/xuan/SEC/chat/cmux-bridge
export PATH="$HOME/.cargo/bin:$PATH"
cargo test --manifest-path rust/Cargo.toml                       # 64 个 Rust 单测
cargo build --release --manifest-path rust/Cargo.toml
cp rust/target/release/cmux-bridge bin/cmux-bridge               # 753,072 字节
.venv/bin/python -m unittest discover -s tests                   # 76 个 Python 测试（含 9 个 Rust 黑盒/差分）
bin/cmux-bridge list                                             # 只读：等价于 Python cli list
bin/cmux-bridge version

# 切换生产（需要确认后执行；默认就是 rust）
.venv/bin/python scripts/enable_production.py                    # 预览 + preflight（只读握手，不提交消息）
.venv/bin/python scripts/enable_production.py --apply            # 备份后写入 cmd = bin/cmux-bridge
.venv/bin/python scripts/enable_production.py --check
# 重启 cc-connect 生效；回滚：--runtime python --apply
```

Preflight 会真实拉起二进制做 `initialize` + `session/list`（只读），不向任何会话发送内容。

## 6. 下一步（待用户决定）

1. 确认后 `enable_production.py --apply` 切生产到 Rust 版并重启 cc-connect；观察 `bridge.log` 一轮真实手机消息。
2. P1：cmux 原生 socket 客户端 spike（协议未文档化；成功可去掉每消息 3 次 CLI spawn，预计每消息再省 ~60 ms，`/list` 省得更多）。
3. 可选：CI 里跑 `cargo fmt --check`、`cargo clippy`（需安装组件）、`cargo test` + Python 测试。

## 7. 2026-12-28 增补：P0–P2 原生优化与工程化

### 7.1 新增/修改模块

| 模块 | 内容 |
|---|---|
| `rust/src/cmux_socket.rs`（新） | 原生 cmux Unix socket 协议 v2 客户端：`system.capabilities` 探测（`version == 2` + 必需方法）、正/负缓存、`surface.input_state` / `terminal.paste` / `surface.send_key` / `events.stream`；`events.stream` 在返回前校验首帧 ack 并负缓存失败；不读取/记录 capability token |
| `rust/src/discovery.rs` | `input_state` 优先原生 socket，协议/传输失败回退 CLI；macOS 进程名用 `KERN_PROCARGS2`（与 `ps -o comm=` 等价），失败回退 `ps` |
| `rust/src/control.rs` | `paste` / `send_key` 优先原生，守卫类 server error 不回退；原生 paste 前重新读 `input_state` 复核草稿/对话框；`Outcome.live` 携带本次已复核的 `LiveSession`；`read_recent_with_hint` 让 `/read` 复用 hint |
| `rust/src/events.rs` | `EventStream` 优先原生 `events.stream`（先校验 ack），失败回退 `cmux events` CLI；退出时 shutdown socket 唤醒 reader |
| `rust/src/acp.rs` | 回复标识直接使用 `Outcome.live`（`reply_tag=always` 无二次查找）；`/read` 传 hint 并刷新；仅当 `live` 缺失才兜底 `discovery::lookup` |
| `rust/src/provision.rs`（新） | `scripts/enable_production.py` 的 Rust 迁移：`check` / `preflight` / `install`（`--apply` 才备份后写；不打印 `app_secret`） |
| `rust/src/main.rs` | 子命令新增 `check` / `preflight` / `install`（alias `enable`） |
| `rust/tests/blackbox.rs`（新） | Rust 集成测试：ACP 初始化/列表/恢复/prompt/`/read`（断言 hint 复用）、CLI `version`/`list`、未知子命令退出码 |
| `.github/workflows/ci.yml`（新） | macOS CI：`cargo fmt --check`、`cargo clippy --all-targets -- -D warnings`、`cargo test`、release build、Python 全套测试 |
| `cmux_bridge/REFERENCE_ONLY.md`（新） | Python 参考实现冻结决定与边界 |

### 7.2 验证结果

- Rust：`cargo test --manifest-path rust/Cargo.toml`（168 个单测 + 3 个 `rust/tests/blackbox.rs` 集成测试）全部通过；`cargo fmt --check`、`cargo clippy --all-targets -- -D warnings` 通过。
- Python：`.venv/bin/python -m unittest discover -s tests` 113 个测试全部通过（含 `tests/test_rust_acp.py` 差分测试；测试环境设 `CMUX_BRIDGE_CMUX_SOCKET=""`，禁用原生 socket，避免触达真实 cmux）。
- 静态检查：`cargo fmt --check` 与 `cargo clippy --all-targets -- -D warnings` 已纳入 CI。
- 生产 socket 只做过只读探测；未向生产会话发送测试消息，未改全局配置/后台服务/cc-connect/cmux 二进制。

### 7.3 P1-5 持久事件流评估（结论：暂不做）

Spike 测得原生 `events.stream` 首帧 ack 中位 ~0.99 ms（CLI 15.3–16.7 ms），连接+关闭 <0.05 ms。每回合在 paste 前订阅原生流已保留「不丢事件」语义；跨回合常驻 hub 只再省每回合 <1 ms 的连接/ack，却引入跨请求生命周期、断线重连、订阅者广播、generation/陈旧事件过滤等复杂度，收益/风险不划算。若未来实测回合启动延迟仍受这 ~1 ms 影响，再重评。

### 7.4 2026-12-28 增补：cc-connect v1.5.8-beta.1 兼容（P0–P2）

对照 cc-connect tag `v1.5.8-beta.1`（commit `1d319c82`）：`/list` `/switch` `/delete` 受 `core/session_ownership.go::OwnedAgentSessionIDs` + `core/engine.go::applySessionFilter` 过滤，只显示在 cc-connect 自己的 session store 里唯一归属当前用户的 agent session ID；`filter_external_sessions` 不能绕过。未修改 cc-connect、其 session store 或全局配置。

- **P0 会话归属兼容（`rust/src/claim.rs`、`rust/src/acp.rs`）**：新增 cc-connect 自定义命令 `/cmux`（provisioning 在 Rust 运行时自动注册）：
  - `/cmux list` 枚举全部活着的 cmux Claude 会话，显示短号、状态与归属标签（当前 / 已跟踪 / 可接管 / 归属未知）。归属判定只读扫描 `~/.cc-connect/sessions/*.json` 的 `sessions` 里 `agent_session_id` 与 `past_agent_session_ids`（跳过快照旁的 `*-task-status.json`、`*-replay-claims.json`），只提取 ID，不读消息/用户元数据；任一 session store 损坏或出现未知格式就 fail-closed，不猜归属。
  - `/cmux claim <短号>` 只接受唯一匹配、至少 6 位十六进制、当前状态为「等待输入」且未被 cc-connect 跟踪的会话，把 `session_id + surface_id` 以一次性记录（0600，`claim_ttl` 默认 300 秒）写入状态目录；`/cmux cancel` 清除。
  - `session/new` 在任何新开会话逻辑之前消费 pending claim：再次确认 store 可读且目标未被跟踪，重新 `lookup` 目标存活、surface 未变、`input_state.state=empty` / `lifecycle=idle`、`live.state=等待输入`，然后直接返回该已有 cmux session UUID。cc-connect 的 `session/new` 路径会把它记为当前新对话的 `agent_session_id` 并落盘（`engine.go` 的 `setAgentSessionID`/`sessions.Save`），所以这是 cc-connect 自己记录的**真实归属**，不是别名/假壳，也不改 store。任何校验失败都返回 `UNBOUND_SID`，**不**新开 workspace、不发消息，并用 `spawn_error` 在用户下一条消息里说明。
  - 单用户/单聊天假设：pending claim 是全局一次性记录，不能绑定发起者（ACP `session/new` 不带用户身份）；`allow_from`/`allow_chat` 已限制为一个用户 + 一个 DM chat，且 TTL 短、一次消费、可 `/cmux cancel`。多用户部署前需要上游提供认领入口。
- **P0 内建基线漂移（`rust/src/provision.rs`、`scripts/enable_production.py`）**：`ALL_BUILTINS` 对齐 48 个 canonical ID（新增 `goal` `retry` `start` `bg` `fg`；`disabled_commands` 解析按 canonical ID，不能用 `background`/`foreground` 代替）。Rust 生成配置在 `[[commands]]` 注册 `cmux`（Python 回退不注册，因为它没有 `/cmux` 处理）；`check` / `install --check` 对旧配置缺失已知新内建 ID 或缺失 `cmux` 注册输出警告（静态 48 ID 对照，不动态探测 cc-connect 未来版本）。
- **P0 provisioning 读到 1.5.8 辅助文件崩溃**：cc-connect 1.5.8 会在 session store 旁写 `sec_*-task-status.json`（JSON 数组）与 `*-replay-claims.json`（无 `user_meta` 的 map）。旧 `user_ids_from_store` 按 `sec_*.json` 全量读取，遇到数组会报错导致 `install` / `--apply` 无法运行；Rust 与 Python 现在都跳过这两个固定后缀文件（claim store 扫描同样跳过），并各加单测。
- **P1 工具进度（`rust/src/transcript.rs`、`rust/src/control.rs`、`rust/src/acp.rs`、`rust/src/config.rs`）**：`progress = "tools"`（或 `CMUX_BRIDGE_ENABLE_PROGRESS=1`）开启；默认 `off`，遵守 `CAPABILITIES.md` 默认关闭不变量。仅在 prompt 已确认后、最终回复前，从本回合新增 transcript 条目提取 `tool_use` 与 `is_error` 的 `tool_result`，按工具 id 去重，单轮最多 200 条，映射为 ACP `tool_call` / `tool_call_update(status=failed)`；工具输入只发白名单裁剪字段（Bash 命令 ≤600 字等），绝不发 Write/Edit 内容、工具输出或最终文本。`check_entries` 不改变原有 ack/Stop/重复检测/最终回复路径。
- **P1 `session/resume` 位置缓存（`rust/src/location_cache.rs`、`rust/src/acp.rs`）**：`session/list` 将已解析会话写入 `locations.json`（0600，最多 128 条、保留 1 小时）；`session/resume` 在 `location_ttl`（默认 120 秒，0 关闭）内使用前复核：UUID 合法、pid 存活且是 claude、macOS `proc_pidinfo(PROC_PIDTBSDINFO)` 内核启动时间（sec+usec）匹配（防 PID 复用）、目标 surface 的 `input_state` 可用且 `surface_id` 精确匹配、缓存 `hook_lifecycle` 与当前 `input_state.lifecycle` 不矛盾；任一不符回退完整 `discovery::find_live` 并刷新缓存。使用缓存后 `session/list` + `session/resume` 只调 1 次 `cmux sessions list`（黑盒断言）。
- **P2 标题截断（`rust/src/discovery.rs`）**：`LiveSession::title()` 先在 40 字符内预留 ` · <状态徽章>` 再裁剪名称加省略号，保证 cc-connect 1.5.8 卡片 40 字符截断后状态徽章仍可见；`label()` 同样把名称裁到 32 字符以内。
- **测试**：新增/扩展 claim（store 扫描、辅助文件忽略、前缀选择、pending 一次性/过期/损坏）、ACP（`/cmux list`、`/cmux claim` + 新进程 `session/new` 接管、拒绝已跟踪、接管失败不 spawn、进度投影与输出隐藏）、control（进度事件、敏感输出不外泄）、location cache（防 PID 复用、stale 启动时间与 lifecycle 回退）、discovery 标题、config 新键、provisioning 基线/警告、Python provisioning 测试；Rust 168 单测 + 3 集成测试，Python 113 测试全部通过。
- **已知差异**：Python 参考实现冻结，没有 `/cmux` 与 `progress`；`claim_ttl`、`location_ttl`、`progress` 为 Rust 侧配置。回退 Python 仅保持 v1.5.5 兼容（会重新受到 1.5.8 归属过滤影响）。
