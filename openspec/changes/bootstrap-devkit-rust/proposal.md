# Proposal

## Why

现有 Electron 版 DevKit（约 4.3 万行源码，含 16 个嵌入式开发工具面板与插件/更新体系）在分发体积（~100MB+）、常驻内存占用、原生 `.node` 模块跨版本 ABI 编译与 `asarUnpack` 维护、以及高吞吐串口/大日志/大文件 Diff 性能上存在明显天花板。通过在独立仓库 `DevKit-Rust` 采用 **Tauri v2 + Rust 后端 + 复用现有 Vue 3 / Element Plus / xterm.js 前端**（方案 A）进行系统性重构，可在大幅瘦身（目标安装包 ~10–15MB）与提升核心 I/O 和计算性能的同时，复用约 2.58 万行成熟前端界面并趁机重构插件运行时、托管认证与自动更新三大架构痛点。

## What Changes

- **架构底座迁移（方案 A）**：以 Tauri v2 + Rust Cargo Workspace（`tokio` 异步运行时）替代 Electron 主进程与全部 Node 原生依赖（`serialport`、`node-pty`、`ssh2`、`koffi`、`uiohook-napi`、`iconv-lite` 等），通过统一 IPC 适配层承载原 DevKit `window.api.invoke(tool, action, panelId, payload)` 单通道契约，最大限度复用 Vue 3.5 + Element Plus + Pinia + xterm.js 前端。
- **纯算法与协议层独立化（`devkit-core`）**：将无状态协议状态机与高频纯算法（`vtguard`、`logtext`、`terminal-stream`、`ymodem`/`zmodem`、`bridge-protocol`、`diff`、大日志索引查询、`mobamacro`、`hexutil`、计算器与编码工具等）抽入独立 Rust crate，支持配合 `rust-anything` 录制/回放与原 DevKit 136 份单测构成黄金基线对拍验证。
- **全量核心工具迁移**：按阶段迁移全部 16 个工具面板对应的后端服务（串口、SSH、本地 PTY、SFTP、网络助手、TFTP、多串口 TCP 桥接、大日志查看器、文本/十六进制/文件夹 Diff、计算器、编码、大小端、时间戳、以及 Windows 原生取色/键鼠测试/键鼠宏），并保持非 Windows 平台自动裁剪 Windows 专属工具。
- **BREAKING — 插件系统重构**：移除 Electron `utilityProcess` 进程承载方式，抽象运行时无关的 `PluginRuntime` trait，首选内嵌轻量 JS 引擎 `rquickjs` 承载外部设备插件；保持 API v2 Manifest/Schema、多传输 `StreamSessionBridge`、连接代际租约、独立订阅、串口输入扣留、秘密值脱敏、开发态热重载及 HTTPS 扩展源 v2 治理；宿主继续不内置任何业务插件。
- **托管认证重构（`auth.session`）**：移除 Electron `BrowserWindow` + `session` 实现，改用 Tauri v2（`>= 2.4.0`）原生 `WebviewWindowBuilder::data_directory` 独立持久分区 + `window.cookies_for_url(url)` 读取含 `HttpOnly`/`Secure` 的 Cookie，由 Rust `reqwest` 代发同源 HTTPS 请求，Cookie 永不返回插件。
- **BREAKING — 自动更新系统重构**：移除 C# 更新助手（`DevKitUpdater.cs`）与 `resedit` 工具链；安装版（NSIS / MSI）接入官方 `tauri-plugin-updater`（Ed25519 签名校验 + GitHub Release `latest.json`）；便携版（ZIP / Portable）由纯 Rust 更新器实现原子替换与失败回滚，保留官方直连测速/镜像加速回退、GitHub API 限流发布页回退、SHA-256 校验、断点续传、后台下载进度与程序目录用户文件保护。
- **非目标（Out of Scope）**：不重写为纯 Rust 原生 GUI（如 GPUI/Iced/egui）；不兼容旧 Electron `utilityProcess` 二进制或已废弃的 `device-actions.json`；不在首期引入云端账户或在线同步服务。

## Capabilities

### New Capabilities

- `workbench`: Tauri v2 离线跨平台多工具工作台，覆盖统一 IPC 桥接、多面板懒加载、分屏与宽度持久化、标签拆窗、双语实时切换、换肤、DK Monogram 品牌标识、配置持久化与平台能力裁剪。
- `serial-terminal`: 串口终端与传输服务，覆盖多口连接、ANSI/VT 与回滚保护、后台持续采集与无感返回、20 万行彩色回滚与按需磁盘历史、清屏与时间戳边界、YMODEM/ZMODEM、日志保留清理、连接预设及插件事务/输入扣留/秘密值隔离。
- `ssh-and-local-terminals`: 基于 `russh` 与 `portable-pty` 的 SSH 与本地终端，覆盖认证与预设、标准 VT 语义与尺寸同步、磁盘日志、ACK 流控背压、凭据安全存储与 SSH 插件接入。
- `sftp-and-log-viewer`: SFTP 双栏文件管理与超大日志流式查看器，覆盖递归上传下载/符号链接环检测/半截文件清理，以及稀疏字节偏移索引、多编码换行解析、布尔/正则流式过滤、`tail -f` 追踪与筛选导出。
- `network-services`: 独立网络与桥接服务，覆盖 TFTP（RFC 1350 及扩展）并发传输、TCP/UDP 网络助手、最多 8 路串口↔TCP 桥接、Telnet IAC 状态机、JSON 行远程通道管理及网络会话插件接入。
- `terminal-command-macros`: 串口与 SSH 共享的终端快捷命令宏系统，覆盖多步骤文本/HEX/特殊键/延时回放、分组与拖拽维护、DevKit JSON 与 MobaXterm 宏兼容导入及插件动作步骤。
- `developer-utilities`: 嵌入式工程辅助工具，覆盖程序员计算器、编码与大小端转换、时间戳双向转换、文本/十六进制/文件夹大文件 Diff，以及 Windows 多屏高 DPI 物理像素取色与坐标拾取。
- `desktop-automation`: Windows 原生桌面键鼠自动化，覆盖 Win32 Hook 全局录制与 `SendInput` 注入自检、事件与等待像素颜色编辑、变速/循环/急停与防卡键、悬浮 HUD、宏库管理及敏感提示。
- `device-plugins`: 重构后的设备插件系统与托管认证，覆盖 `PluginRuntime`（首选 `rquickjs`）、API v2 校验与条件/多规则表单、跨协议 `StreamSessionBridge` 租约与订阅、基于 Tauri `cookies_for_url` 的 `auth.session`、开发态热重载、HTTPS 扩展源 v2 治理及零内置业务插件边界。
- `app-updates`: 重构后的双模式应用自动更新系统，覆盖安装版 `tauri-plugin-updater` 签名更新与便携版纯 Rust 原子替换/回滚更新、GitHub API 限流回退、官方直连测速与镜像加速、SHA-256 校验、断点续传、后台下载状态与用户文件保护。

### Modified Capabilities

（无——`DevKit-Rust` 为新建仓库，当前 `openspec/specs/` 为空，所有能力均作为新基线建立。）

## Impact

- **仓库与构建体系**：新增 Cargo Workspace（`devkit-core`、`devkit-services`、`devkit-plugins`、`devkit-updater`、`src-tauri`）与复用自原 DevKit 的 Vite + Vue 3 前端目录，打包发布切换为 Tauri v2 + GitHub Actions 多平台流水线。
- **前端适配面**：原 DevKit 前端仅需替换 `preload` / `window.api` 通信适配层（改为 Tauri `invoke` / `listen`）、文件拖放路径与系统对话框调用、以及更新/插件配置细微接口差异，核心面板 UI 逻辑保持复用。
- **插件生态（`DevKit-Plugins`）**：插件业务代码仍以 JavaScript 编写，但在 `rquickjs` 环境下不再依赖 Node 专属内置模块（改由宿主通过标准 API v2 上下文提供流、认证、定时、日志与编码能力），现有外部插件需做轻量化去 Node 化适配。
- **验证与分阶段里程碑**：按 **Phase 0（Tauri 壳 + WebView2 Cookie & Win32 Hook POC）→ Phase 1（`devkit-core` 纯算法与 `rust-anything` 黄金对拍）→ Phase 2（串口/SSH/PTY/SFTP/网络/桥接/大日志）→ Phase 3（工具箱与 Windows 自动化）→ Phase 4（`rquickjs` 插件、`auth.session` 与自动更新重构）→ Phase 5（多平台打包、品牌验证与 CI）** 渐进交付。
