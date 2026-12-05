# DevKit-Rust

**中文** | [English](./README.en.md)

嵌入式开发套件 [DevKit](https://github.com/smallfishworld/DevKit) 的 Rust 重构版本，基于 **Tauri v2 + Rust Cargo Workspace + Vue 3 / Element Plus / xterm.js** 构建。

## 分级平台支持策略

- **Tier 1 — Windows x64**：完整支持全部 16 个内置工具（含 Windows 原生键鼠宏、键鼠测试、高 DPI 物理像素取色）与双模式应用内自动更新（安装版 `tauri-plugin-updater` + 便携版纯 Rust 原子替换/回滚更新器）。
- **Tier 2 — macOS（Apple Silicon）& Linux（x64）**：支持全部 13 个跨平台核心工具（串口、SSH、本地 PTY 终端、SFTP、超大日志查看器、TFTP、TCP/UDP 网络助手、8 路串口↔TCP 桥接、Diff、程序员计算器、编码、大小端、时间戳、设备插件），自动隐藏 Windows 专属工具，更新引导前往 GitHub Release 下载。

## 仓库分层架构

- `frontend/`：复用自 DevKit 的 Vue 3.5 + TypeScript + Element Plus + Pinia + xterm.js 前端，经 `src/platform/tauri-bridge.ts` 对接 Tauri v2
- `crates/devkit-core/`：纯同步/无状态协议与算法核心（`vtguard`、`logtext`、`terminal_stream`、`transfer`、`bridge_proto`、`diff_engine`、`log_index`、`hexutil`、`macro_codec`、`plugin_contract`）
- `crates/devkit-services/`：异步 Tokio 后端服务层（`serial`、`ssh`、`sftp`、`local-terminal`、`logviewer`、`net`、`tftp`、`bridge`、`diff`、`codec`、`settings`、`quickcmds`、`win_native`）
- `crates/devkit-plugins/`：内嵌 `rquickjs` 沙箱插件运行时、跨传输 `StreamHub` 租约与口令脱敏、基于 Tauri `cookies_for_url` 的 `auth.session` 托管认证、`notify` 热重载与扩展源 v2 治理
- `crates/devkit-updater/`：便携版纯 Rust 更新器（403/429 发布页回退、官方直连测速与镜像切换、Range 断点续传、SHA-256 校验、用户文件保护与失败自动回滚）
- `crates/src-tauri/`：Tauri v2 桌面壳、统一 `tool_invoke` 命令与原生 `TauriCookieProvider`

## 快速构建与验证

```bash
# 1. 前端类型检查与生产构建
npm --prefix frontend ci
npm --prefix frontend run typecheck
npm --prefix frontend run build

# 2. Rust 全量测试与严格 Lint
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings

# 3. 构建并运行 Release 桌面端
cargo build --release -p devkit
./target/release/devkit
```

## 文档入口

- 长期架构设计：[docs/architecture.md](./docs/architecture.md)
- AI 与开发者协作守则：[AGENTS.md](./AGENTS.md)
- OpenSpec 权威主规格：[openspec/specs/](./openspec/specs/)（历史归档：[openspec/changes/archive/](./openspec/changes/archive/)）
