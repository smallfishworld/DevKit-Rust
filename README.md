<div align="center">
<img src="resources/branding/app-256.png" width="128" alt="DevKit-Rust 应用图标：深紫圆角底板上的蓝紫渐变 DK 连体标识">

# DevKit-Rust 嵌入式开发套件

**语言 / Language:** **简体中文** | [English](./README.en.md)

![License: MIT](https://img.shields.io/badge/License-MIT-yellow.svg)
![平台](https://img.shields.io/badge/platform-Windows%20%7C%20macOS%20%7C%20Linux-blue)
![技术栈](https://img.shields.io/badge/Tauri%20v2%20%2B%20Rust%20%2B%20Vue3-orange)

**面向嵌入式软件开发的跨平台离线集成工具箱**：一个轻量原生程序，面板化集成日常零散调试与开发工具

</div>

**DevKit-Rust** 是嵌入式开发套件 [DevKit](https://github.com/smallfishworld/DevKit) 的 Rust 重构版本，基于 **Tauri v2 + Rust Cargo Workspace + Vue 3 / Element Plus / xterm.js** 构建。在保留原有高频交互与工作台体验的同时，以纯 Rust 异步后端替代 Electron/Node 主进程，大幅降低内存占用与安装包体积，并原生支持 **Windows、macOS（Apple Silicon）与 Linux（x64）**。

## 界面预览

<div align="center">
<img src="docs/assets/main-ui.png" width="860" alt="DevKit-Rust 主界面截图">
</div>

## 核心特性

- **多标签工作台 & 快捷键**：VS Code 风格无边框窗口，支持多标签页并行会话、`Ctrl+K` 快速切换工具、最近会话记录与主题切换。
- **终端快捷命令宏**：串口 / SSH 共享的多步骤命令宏库，支持 ASCII/HEX 命令、延时、按键序列、终端内无弹窗录制、分组拖拽排序、一键回放与 MobaXterm 宏导入。
- **超大日志分析 & SFTP**：内置流式索引超大日志查看器（支持分屏过滤与时间戳差值测量）及双栏本地 ⇄ 远程 SFTP 文件管理。
- **沙箱化设备插件体系**：内嵌 `rquickjs` JS 插件运行时，支持跨传输 `StreamHub` 租约与口令脱敏、基于宿主 Cookie 的 `auth.session` 托管认证及热重载。
- **双语实时切换**：内置 `简体中文` 与 `English` 双语界面，可在「设置」中实时切换而不中断现有串口、SSH 或传输会话。

## 工具一览

| 工具 | 说明 | 平台支持 |
|---|---|---|
| **串口助手** | xterm 终端仿真（ANSI 彩色 / VT100 / 直接键入）、连接预设、HEX 收发、YMODEM/ZMODEM 文件传输、定时发送、DTR/RTS、自动日志 | 全平台 |
| **串口–TCP 桥接** | 8 路串口 ⇄ TCP 透传、共享串口参数、多客户端接入与远程管理模式 | 全平台 |
| **TFTP 服务器** | 多实例 RFC 1350 服务端，支持 `blksize`/`timeout`/`tsize` 扩展、网卡绑定与传输记录 | 全平台 |
| **SSH 终端** | xterm 终端 + `russh`：密码 / 私钥认证、连接预设、PTY 尺寸同步（`vim`/`top` 正常）、自动日志 | 全平台 |
| **SFTP 管理器** | 双栏本地 ⇄ 远程 SFTP 文件传输、权限（chmod）修改与目录浏览 | 全平台 |
| **本地终端** | 多实例本地 Shell PTY 终端（PowerShell / CMD / Zsh / Bash 等） | 全平台 |
| **网络调试助手** | TCP Server（多客户端）/ TCP Client / UDP 调试，支持 ASCII/HEX 视图与定时发送 | 全平台 |
| **文本对比** | 文本 / 文件夹 / 十六进制对比，支持多编码与目录同步过滤 | 全平台 |
| **超大日志分析器** | 流式索引超大日志文件，支持高速检索、分屏过滤与行间时间差计算 | 全平台 |
| **程序员计算器** | 位运算表达式求值、HEX/DEC/OCT/BIN 同步转换、交互式 64 位 bit 编辑器与字节序布局 | 全平台 |
| **时间戳转换** | 秒 / 毫秒 / 微秒 / 纳秒 / `0xHEX` / 日期文本自动识别与实时互转 | 全平台 |
| **编码转换** | UTF-8 / GBK / UTF-16BE / Unicode 转义 / Base64 / URL 实时编解码 | 全平台 |
| **大小端转换** | 多位宽（u16 / u32 / u64）LE/BE 解释、有符号/浮点解码与字节序交换 | 全平台 |
| **键鼠宏** | 全局操作录制 / 回放、步骤编辑、宏库、全局热键、等待颜色同步与截屏取点 | Windows |
| **取色器** | 全屏放大镜取点、多屏 / 高 DPI 物理像素坐标换算、一键复制 HEX/RGB | Windows |
| **键鼠输入测试** | 全局键鼠捕获与 `SendInput` 注入自检（仅开发模式显示） | Windows |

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
