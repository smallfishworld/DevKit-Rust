# DevKit-Rust

嵌入式开发套件 [DevKit](https://github.com/smallfishworld/DevKit) 的 Rust 重构版本，基于 **Tauri v2 + Rust Cargo Workspace + Vue 3 / Element Plus / xterm.js** 构建。

## 当前阶段：MVP v0.1.0 已可编译运行

- **单文件 Release 二进制**：~11 MB（内嵌全部 16 个懒加载 Vue 前端面板，较 Electron 版 ~104 MB 瘦身约 90%）。
- **已打通核心链路**：
  - Tauri v2 桌面壳 + 统一 `tool_invoke` 单通道 IPC + `tauri-bridge.ts` 前端无痛复用；
  - `devkit-core` 核心算法层（`vtguard`、`logtext`、`codec`、`diff_engine`、`log_index`、`plugin_contract`）；
  - `devkit-services` 首批 MVP 后端服务（`settings` 持久化/双语/主题、`codec` GBK、`diff` 文本对比、`local-terminal` `portable-pty` 真实本地终端、`serial` `serialport` 串口枚举与收发、`quickcmds` 快捷命令、`plugins`/`app-updates` 基础契约）；
  - `src-tauri` 内置 `auth_poc_cookies_for_url`（Tauri v2 原生 `cookies_for_url` 验证接口）。

## 快速构建与验证

```bash
# 1. 前端类型检查与生产构建
npm --prefix frontend install
npm --prefix frontend run typecheck
npm --prefix frontend run build

# 2. Rust Workspace 测试与严格 Lint
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings

# 3. 构建并运行桌面端
cargo build --release -p devkit
./target/release/devkit
```

## OpenSpec 规划文档

完整需求、架构设计与后续阶段任务见 [`openspec/changes/bootstrap-devkit-rust/`](./openspec/changes/bootstrap-devkit-rust/)：

- **变更提案**：[proposal.md](./openspec/changes/bootstrap-devkit-rust/proposal.md)
- **架构设计**：[design.md](./openspec/changes/bootstrap-devkit-rust/design.md)
- **分阶段实施计划**：[tasks.md](./openspec/changes/bootstrap-devkit-rust/tasks.md)
- **10 个能力域规格**：[`openspec/changes/bootstrap-devkit-rust/specs/`](./openspec/changes/bootstrap-devkit-rust/specs/)
