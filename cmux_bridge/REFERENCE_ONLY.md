# Python 参考实现状态：冻结为差分 oracle / 应急回退

**决定（2026-12-28）：** `cmux_bridge/` 冻结为参考实现与测试 oracle，不再是默认部署路径，也不追赶新的性能优化。

## 原因

- 生产默认与唯一推荐的运行时是单个 Rust 二进制 `bin/cmux-bridge`（`rust/`）。
- Python 版继续存在有两个具体用途：
  1. `tests/test_rust_acp.py::DifferentialParity` 用它做同一脚本的语义差分 oracle；
  2. `scripts/enable_production.py --runtime python` 保留为应急回退。
- 双份维护的主要成本来自性能/传输层优化（原生 cmux Unix socket、macOS 进程查询、Rust provisioning CLI、CI/Rust 集成测试）。这些只在 Rust 版实现；Python 版保留等价的 CLI 路径和语义，不复制这些底层实现。

## 边界

- **允许更新**：修复与 Rust 语义不一致的 bug、ACP 协议/文案同步、测试需要的稳健性修复（例如 P1-3 hint、P1-4 Outcome 携带 live）。
- **不再移植**：P0-1 原生 socket 传输、P0-2 原生进程查询、P1-5 原生事件流、P2-6 Rust provisioning、P2-8 Rust 集成测试/CI。
- 生产切换/回滚见 `README.md` 与 `RUST_PORT.md`；新的功能默认只加到 Rust。
