# Design

## Context

动机与重构目标见 [proposal.md](./proposal.md)。原 Electron 版 DevKit 具备清晰的三层分离（`src/main` ~1.27 万行、`src/shared` ~0.43 万行、`src/renderer` ~2.58 万行），且已在 IPC 边界上约束了统一的 `window.api.invoke(tool, action, panelId, payload)` 单通道契约与 136 份单测。这一现状使得 `DevKit-Rust` 可以采用 **Tauri v2 + Rust Cargo Workspace + 复用现有 Vue 3 / Element Plus / xterm.js 前端** 的方案 A，在控制 UI 改动面的前提下彻底重构后端、原生能力、插件运行时、托管认证与自动更新体系。

本设计覆盖全部 10 个能力规格（见 `specs/*/spec.md`），采用 **Tier 1 / Tier 2 分级跨平台策略**：
- **Tier 1（Windows x64）**：完整支持全部 16 个工具、安装版/便携版应用内自动更新与完整打包冒烟验收。
- **Tier 2（macOS arm64 / Linux x64）**：提供 13 个跨平台核心工具（自动隐藏 Windows 专属键鼠/取色工具），CI 自动产出对应构建包；更新入口引导前往 GitHub Release 手动下载；Linux WebKitGTK 下若 WebGL 上下文受限自动降级 Canvas 渲染兜底。

## Goals / Non-Goals

**Goals:**
- **清晰分层的 Cargo Workspace**：分离纯逻辑核心（零 OS/GUI 依赖）、异步系统服务、插件运行时、独立便携更新器与 Tauri 桌面壳，支持全量 `cargo test --workspace` 与 `rust-anything` 对拍验证。
- **前端最小化适配复用**：在前端抽出一层 `src/platform/bridge.ts` 实现 `window.api` 契约，将原 Electron preload IPC 透明映射到 Tauri `invoke` / `listen` / `WebviewWindow` / 文件对话框与拖放事件。
- **彻底消除 Node 原生 ABI 维护成本**：用纯 Rust crate 与 Win32 官方绑定替代 `serialport`、`node-pty`、`ssh2`、`koffi`、`uiohook-napi`、`iconv-lite` 与 C# `DevKitUpdater.cs`。
- **高吞吐有界资源模型**：终端显示队列、解析 ACK 背压、磁盘日志写入与超大日志稀疏索引均具备明确内存上界与失败可观测性。
- **安全边界内置化**：插件能力门控、连接代际租约、秘密值跨批脱敏、`auth.session` 同源 Cookie 隔离、更新包签名/SHA-256 校验与目录保护由宿主 Rust 层强约束执行。

**Non-Goals:**
- 不自研原生 Rust GUI（GPUI/Iced/egui/Slint）或替换 xterm.js 终端渲染器。
- 不在宿主中嵌入完整 Node.js 运行时，也不兼容依赖 Node 内置模块（`node:fs`/`node:http` 等）的旧插件写法。
- 不在首期提供完整 VT 样式重放型磁盘历史（磁盘历史仍定位为按需分页可读文本层，实时彩色回滚维持 20 万行边界）。

## Decisions

### 1. Cargo Workspace 与仓库目录架构

采用前后端同仓、Rust 多 crate Workspace 结构：

```text
DevKit-Rust/
├── openspec/                     # 权威规格与变更规划
├── frontend/                     # 复用自 DevKit 的 Vue 3.5 + TS + Element Plus + xterm.js
│   ├── src/
│   │   ├── platform/bridge.ts    # Tauri v2 适配层，实现原 window.api 契约
│   │   ├── components/
│   │   ├── panels/               # 16 个懒加载工具面板
│   │   ├── stores/
│   │   ├── i18n/
│   │   └── tools/registry.ts     # 按后端返回 platform 标志条件裁剪 Windows 专属工具
│   └── package.json
├── crates/
│   ├── devkit-core/              # 纯同步/无状态算法与协议（无 tokio/tauri 依赖，可与 rust-anything 对拍）
│   │   ├── vtguard               # ED3/RIS 中和、备用屏识别、跨批拼接
│   │   ├── logtext               # ANSI 剥离、换行归一、时间戳、TX 审计、裸 CR 判定
│   │   ├── terminal_stream       # OutputWindow ACK 窗口、LogFormatter、水位控制
│   │   ├── transfer              # YMODEM / ZMODEM 协议帧状态机
│   │   ├── bridge_proto          # Telnet IAC 状态机、JSON 行远程管理协议
│   │   ├── diff_engine           # 文本（similar）/ 十六进制 / 文件夹 diff 与大结果截断
│   │   ├── log_index             # 稀疏字节偏移索引（stride=64）、多编码换行扫描、布尔/正则编译
│   │   ├── macro_codec           # DevKit JSON / MobaXterm (.mxtmacros) 解析、hexutil、计算器、编解码
│   │   └── plugin_contract       # API v2 Manifest / Schema 校验（含 x-visibleWhen）、SemVer 比较
│   ├── devkit-services/          # 异步 I/O 与 OS 服务层（tokio + ToolService trait）
│   │   ├── registry              # 统一 ToolService 路由表与 panelId 生命周期管理
│   │   ├── serial                # serialport / tokio-serial + tx_broker + secret_redactor + retention
│   │   ├── terminal              # SessionHistory 磁盘历史、ACK 窗口、系统防休眠与睡眠事件观测
│   │   ├── ssh & sftp            # russh + russh-sftp（含环检测与断线半截文件清理）
│   │   ├── local_terminal        # portable-pty + 多平台 Shell Profile 枚举
│   │   ├── net & tftp & bridge   # tokio::net TCP/UDP、RFC 1350 TFTP、8 路串口↔TCP 桥接
│   │   ├── logviewer             # 基于 devkit-core::log_index 的流式会话与 tail -f
│   │   ├── settings & quickcmds  # 本地配置持久化、keyring/系统安全凭据封装、共享命令宏
│   │   └── win_native            # #[cfg(windows)] Win32 Hook/SendInput、多屏高 DPI 截屏取色、桌面宏回放
│   ├── devkit-plugins/           # 重构后的插件宿主引擎
│   │   ├── runtime               # PluginRuntime trait（首选 RQuickJsRuntime；预留 JsonRpcRuntime 扩展点）
│   │   ├── bridge                # StreamSessionBridge 统一抽象（serial/ssh/net/pty）、连接代际租约、订阅、扣留
│   │   ├── auth                  # AuthSessionHost trait + 源白名单/禁头校验 + reqwest 代发
│   │   ├── store & sources       # 插件安装校验、开发态 notify 热重载、HTTPS 扩展源 v2 治理
│   ├── devkit-updater/           # 便携版纯 Rust 独立更新器二进制与共享校验库
│   │   ├── mirror                # 官方直连测速、镜像切换、断点续传、SHA-256 校验、发布页 403/429 回退
│   │   └── swapper               # 独立 helper 二进制：占用/同名预检、原子替换、用户文件迁回与失败回滚
│   └── src-tauri/                # Tauri v2 桌面壳入口
│       ├── commands              # tool_invoke / window controls / clipboard / dialogs / updater
│       ├── windows               # 无边框主窗、Tab 独立窗管理、HUD 置顶非聚焦窗、取色全屏窗、auth.session 登录窗
│       └── branding              # DK Monogram SVG 单源派生图标与 Windows AUMID 配置
├── resources/branding/           # DK Monogram SVG 母版与派生资源
└── Cargo.toml                    # Workspace 根配置
```

- **理由**：将纯逻辑隔离在 `devkit-core` 使单元测试与 `rust-anything` 录制对拍无需拉起 Tauri/WebView，编译和回归以秒级完成；将 `devkit-updater` 拆为独立可执行体解决 Windows 上运行中主进程无法自覆盖自身 `.exe` 的限制。
- **替代方案**：单 crate 全塞进 `src-tauri` → 编译慢、难以复用给便携更新器与独立测试夹具，否决。

### 2. 统一 IPC 桥接与前端适配层

- **主路径**：保持原 DevKit 单通道契约，Tauri 侧暴露核心 Command `tool_invoke(tool: String, action: String, panel_id: String, payload: serde_json::Value)`，以及少量窗口/系统级 Command（`win_minimize`、`win_toggle_maximize`、`win_close`、`win_info`、`win_clipboard_read/write`、`tab_window_*`）。
- **高频二进制/流事件**：对于终端输出帧（高吞吐串口/SSH/PTY）、SFTP 进度、更新下载进度等高频推送，优先使用 Tauri v2 **`Channel<T>`**（或按 `panelId` 命名的定向事件 + 批量帧合并），避免全局广播引起无关窗口反序列化开销；`tab-windows` 跨窗口迁移时由 Rust 后端维护 `panelId -> windowLabel` 路由表，确保拆窗/合窗期间事件无缝切向目标窗口。
- **文件拖放**：前端改用 Tauri v2 原生 `onDragDropEvent` 获取本地文件路径，替代 Electron `webUtils.getPathForFile`。
- **替代方案**：为每个工具定义几十个零散 `#[tauri::command]` → 破坏原 DevKit 的架构铁律并扩大前端改造面，否决。

### 3. `devkit-core` 迁移与 `rust-anything` 黄金对拍策略

- 对输入输出确定且边界复杂的模块（`vtguard`、`logtext`、`terminal_stream`、`ymodem`/`zmodem`、`bridge_proto`、`diff_engine`、`log_index`、`macro_codec`、`hexutil`、`calc`），利用已安装的 `rust-anything` 对原 DevKit TS 实现与 136 份测试向量执行行为录制与回放对拍，同时将这些测试向量沉淀为 `devkit-core` 的永久单元测试夹具。
- 含强异步副作用和 OS 状态的服务（串口驱动、SSH、ConPTY、Win32 Hook、Tauri 窗口管理）不强行套用 `rust-anything`，直接按 `specs/` 契约用 Rust 惯用异步模型重写并配集成/回环测试。

### 4. 串口与终端数据流、背压与历史边界

```text
Device / PTY / SSH Bytes
   │  (立即记录主机接收时刻 Instant/SystemTime)
   ▼
[Decoder (UTF-8/GBK) + SecretRedactor (跨批口令脱敏)]
   ├──► [Plugin Broadcast & Exclusive Lease Tap (带 connectionId 代际)]
   ├──► [SessionHistory Async Writer (有界 channel, 写盘错误显式上报, 清屏冲刷边界)]
   └──► [VtGuard (中和 ED3/RIS, 识别备用屏) + OutputWindow ACK 流控 (32ms 合并)]
             │  (前端 xterm.js 写完回调发回 ACK；超出高水位丢旧并标记 skipped)
             ▼
        xterm.js (WebGL, 200k 行彩色回滚；触顶或存在 skipped 时按页查 SessionHistory)
```

- **串口发送仲裁（`tx_broker`）**：串口底层句柄由 `SerialService` 唯一持有，手工输入、快捷命令、YMODEM/ZMODEM 与设备插件全部经由 `tx_broker` 串行仲裁；当插件持有 `stream.exclusive` 租约并开启输入扣留时，用户手工输入进入有界暂存队列（受字节与时长双重上限约束），仅在同一租约且同一 `connectionId` 下允许顺序补发，任何异常/超时/断线均立刻清空丢弃并释放租约。
- **防休眠与睡眠观测**：串口连接活跃时通过操作系统防空闲休眠 API（Windows `SetThreadExecutionState(ES_CONTINUOUS | ES_SYSTEM_REQUIRED)`）阻止自动休眠；监听系统挂起/恢复事件写入归档审计标记，休眠后驱动交付的积压数据显式标注时间不确定。

### 5. 核心后端服务选型映射

| 能力域 | Electron 原依赖 | DevKit-Rust 选型 | 关键注意点 |
|---|---|---|---|
| 串口 | `serialport` | `serialport` + 专用读/写线程桥接 `tokio` channel | 避免 Windows 上异步串口 crate 兼容性差异；统一封装连接代际 `u64` |
| SSH / SFTP | `ssh2` | `russh` + `russh-sftp` | 支持密码、OpenSSH 私钥、keepalive、PTY resize、递归传输符号链接环检测与断线删半截文件 |
| 本地终端 | `node-pty` | `portable-pty` | 原生支持 Windows ConPTY 与 Unix PTY；关闭标签强制清理进程树 |
| 编码 / Diff | `iconv-lite`, `diff` | `encoding_rs`, `similar` | `log_index` 单独支持 UTF-16 LE/BE 2 字节对齐换行与 `\r\r\n` 尾随回车剥离 |
| 安全凭据 | `safeStorage` | `keyring`（Windows Credential Manager / macOS Keychain） | 凭据存储不可用时按 spec 回退本地配置并向界面明示明文风险 |
| 网络 / TFTP / 桥接 | `node:net`, `node:dgram` | `tokio::net::{TcpListener, TcpStream, UdpSocket}` | TFTP 根目录 canonicalize 防路径穿越；桥接最多 8 路并做端口占用表互斥 |
| Windows 键鼠与取色 | `uiohook-napi`, `koffi` | `windows` crate（`SetWindowsHookExW`, `SendInput`, `BitBlt`/`GetPixel`, `MonitorFromPoint`, `GetDpiForMonitor`） | 仅 `#[cfg(windows)]` 编译；Hook 运行于专用消息循环线程；退出/急停必定遍历释放所有按下态 VK/鼠标键 |

### 6. 插件系统重构设计（`PluginRuntime` + `rquickjs`）

- **抽象解耦**：在 `devkit-plugins` 定义 `PluginRuntime` trait（`load`、`invoke_action`、`on_data`、`dispose`、`abort`），屏蔽具体引擎差异。
- **默认实现 `RQuickJsRuntime`**：每个活跃插件实例独占一个 `rquickjs::AsyncRuntime` + `AsyncContext`（配置明确的内存上限与执行超时中断钩子 `set_interrupt_handler`，避免死循环或 OOM 拖垮宿主）。
  - 宿主通过 JS 全局/上下文注入标准 API v2：`ctx.stream`（`write`、`exchange`、`subscribe`、`acquire`、`holdInput`、`flushHeldInput`）、`ctx.auth`（`login`、`request`）、`ctx.log`、`ctx.sleep`、`ctx.signal`、`ctx.encoding`（UTF-8/GBK/HEX/Base64 辅助函数）。
  - 异步操作经 `tokio` channel 回到宿主服务执行，并在每次回调前二次核验 `connectionId` 代际与 `manifest.capabilities` 权限。
- **开发态热重载**：使用 `notify` + `notify-debouncer-mini` 监听本地插件目录，防抖后重验 manifest 并原子重绑受影响实例。
- **替代方案**：
  - `extism`/`wasmtime`（WASM）→ 强沙箱但要求插件开发者配置 WASM 编译链，对嵌入式开发者门槛高、二进制增重 ~15MB；保留作为未来可选 `PluginRuntime` 扩展。
  - 独立 JSON-RPC 子进程 → 进程隔离彻底但运行 JS 插件仍依赖外部 Node/Bun；保留作为未来多语言（Python/Rust）插件扩展点。

### 7. 托管认证（`auth.session`）基于 Tauri v2 原生 Cookie API 的设计

- **数据流**：
  1. 插件（须声明 `auth.session`）调用 `ctx.auth.login(opts)` 或 `ctx.auth.request(opts)`。
  2. 宿主校验 `loginUrl`（必须为干净的 HTTPS URL）、`authOrigins`（最多 16 个合法 origin）、`timeoutMs` 范围、请求目标必须命中 `authOrigins`，以及禁止插件传入 `Cookie`/`Host`/`Content-Length` 等受控请求头。
  3. 需要交互登录时，宿主以 `sha256(loginUrl.origin)` 派生独立持久化目录 `app_data/auth-partitions/<hash>`，使用 `WebviewWindowBuilder::data_directory(partition_dir)` 创建托管登录窗（复用主窗口 DK 图标与 Windows AUMID）。
  4. 用户完成登录或后端执行 `authCheck` / `request` 时，宿主通过 Tauri v2（`>= 2.4.0`）原生 API **`webview_window.cookies_for_url(target_url)`** 直接读取 WebView2/WebKit Cookie 存储（包含 `HttpOnly` 与 `Secure` Cookie）。
  5. 宿主使用 `reqwest::Client`（`rustls-tls`，禁止重定向跨源泄露 Cookie）拼接 `Cookie` 请求头代发请求，仅将状态码与受限长度（≤ 64 KiB）响应文本返回给插件。Cookie 明文从不写入插件上下文、配置文件或日志。
- **关键约束验证（Phase 0 POC 必验）**：Windows WebView2 下关闭登录窗后，若需在不弹窗的情况下后台刷新/读取该持久分区的 Cookie，需在 POC 验证“隐藏复用同 `data_directory` Webview 实例”或“登录完成即时持久化到内存受控 CookieJar（仅当次会话或加密存盘）并在过期时重新拉起登录窗”的稳定性与资源开销，选定最简可靠路径。

### 8. 双模式自动更新重构设计

- **分发形态识别**：启动时根据安装标记（如 NSIS/MSI 安装目录标志或内置编译 feature `portable` / `installer`）确定当前分发形态，避免安装版与便携版混用更新通道。
- **安装版（Installer）**：接入官方 `tauri-plugin-updater`，CI 发布时自动生成带 Ed25519 签名的 `latest.json` 上传至 GitHub Release；前端复用现有更新对话框展示双语 Release Notes 与进度，校验失败直接拒绝安装。
- **便携版（Portable / ZIP）**：彻底移除 `DevKitUpdater.cs`，由 `devkit-updater` 提供：
  1. **元数据检查**：优先调用 GitHub Releases API；遭遇 403/429 时自动切换零配额发布页通道（解析 `/releases/latest` 跳转版本号 + 稳定包名直链 `HEAD` 长度 + `<包名>.sha256` 边车附件）。
  2. **智能测速下载与续传**：先测官方直连吞吐；达标则纯直连不碰第三方镜像；偏慢则并行探测内置或 `updates.mirrors` 镜像列表，选用显著更快者并在界面标明；支持 HTTP `Range` 断点续传、超时重试、流式 SHA-256 校验与后台下载进度推送。
  3. **纯 Rust 原子替换与回滚**：退出前预检程序目录（写权限、符号链接、新旧文件清单比对、用户自建文件与新版内置文件同名冲突、Windows Restart Manager `RmGetList` 检测文件占用）；全部通过后将 `devkit-updater` 拷贝至临时目录拉起并退出主进程，由更新器完成“备份用户文件 → 原子替换程序文件 → 放回用户文件（放回失败原样留备份并写标记通知新版提示）→ 拉起新版；任一步骤失败则回滚旧版并写失败原因”。

### 9. 多窗口（Tab 拆窗）、HUD、取色与品牌构建

- **Tab 拆窗**：独立窗口承载同一个前端 SPA（通过 URL query 如 `?mode=detached&windowId=...` 进入精简单标签模式），不渲染首页；由于所有后端会话按 `panelId` 托管在 Rust 后端，前端拆窗/合窗仅需同步面板状态快照并重绑 `panelId -> windowLabel` 事件路由，彻底避免 Electron 下跨窗口 DOM 移动的复杂性。
- **HUD 与取色窗**：HUD 采用 `decorations(false).always_on_top(true).skip_taskbar(true).focusable(false)` 轻量窗口；Windows 取色器由 Rust 捕获光标所在物理显示器整屏位图后交由无边框覆盖窗展示，鼠标采样直接映射物理像素坐标，确保 125%/150% DPI 与副屏零偏移。
- **DK Monogram 品牌管线**：保留同一份 SVG 母版，使用脚本或 Rust `resvg` 构建工具生成 `16/20/24/32/48/64/128/256/512/1024` 多尺寸 PNG 与 Windows 多尺寸 ICO，并纳入 CI 一致性检查。

## Risks / Trade-offs

- **[Risk] Tauri v2 `cookies_for_url` 在登录窗关闭后无法脱离活 Webview 实例读取 WebView2 Cookie 存储** → **Mitigation**：在 Phase 0 优先验证 Windows WebView2 行为；若必须持有 Webview 句柄，则采用“隐藏且按分区惰性保活/空闲回收的后台 Webview，或登录成功即时将同源 Cookie 同步至宿主加密内存 CookieJar，遇 401/过期再拉起可见登录窗”策略。
- **[Risk] 原 `DevKit-Plugins` 外部插件使用了少量 Node 内置 API（如 `Buffer`、`URL`）在 `rquickjs` 中缺失** → **Mitigation**：在 `rquickjs` 初始化脚本中注入标准轻量 polyfill（`URL`、`TextEncoder`/`TextDecoder`、`atob`/`btoa`、最小 `Uint8Array`/Hex 辅助）并更新 `@devkit/plugin-sdk` 契约文档与单测夹具。
- **[Risk] Tauri WebView2 下 xterm.js WebGL 上下文在最小化或拆窗后丢失** → **Mitigation**：沿用原 DevKit 已验证的 `visibilitychange` 重建 WebGL addon 机制，并在 Phase 0/Phase 2 做最小化与分屏/拆窗专项冒烟验证。
- **[Risk] Windows `SetWindowsHookExW` 全局键鼠钩子在调试器暂停或回调耗时过长时会被系统静默摘除** → **Mitigation**：钩子回调仅做极简事件打包写入无锁 channel 立即返回 `CallNextHookEx`，所有录制处理、等色检测与 IPC 推送全部异步化在工作线程执行。
- **[Risk] 前端拆窗若重建 Vue 组件，终端实时屏幕状态可能丢失** → **Mitigation**：Rust 侧在 `terminal_stream` 保留有界热帧环形缓存（或序列化当前可见状态），拆窗/合窗切换目标窗口时回放热缓存无缝续接，同时在 Phase 2 明确验收该场景。
- **[Risk] 跨平台开发者在 macOS/Linux 上无法直接运行 Windows 原生 API 测试** → **Mitigation**：将 Win32 调用隔离在 `win_native` 平台适配层，逻辑层（宏回放状态机、坐标/颜色匹配、更新器冲突预检与回滚状态机）全部纯跨平台单测覆盖，Windows 专属集成与打包测试由 GitHub Actions `windows-latest` runner 自动验证。

## Migration Plan

1. **阶段 0（骨架与双高危 POC）**：搭建 Cargo Workspace + Tauri v2 壳 + 复用前端基础壳与 `bridge.ts`，优先跑通 **WebView2 `cookies_for_url` 分区登录 POC** 与 **Windows Win32 Hook / `SendInput` / 高 DPI 取色 POC**，任何假设不成立在此时立即修正设计，不向下游扩散。
2. **阶段 1（`devkit-core` 黄金基线）**：逐模块迁移纯算法与协议状态机，用 `rust-anything` 与原 DevKit 136 份测试向量做字节级等价验证。
3. **阶段 2（核心通信与大文件服务）**：交付串口、SSH、本地 PTY、SFTP、大日志查看器、TFTP、网络助手、8 路串口 TCP 桥接与快捷命令宏，并打通双面板分屏与 Tab 拆窗。
4. **阶段 3（工程工具与 Windows 桌面自动化）**：交付计算器、编码、大小端、时间戳、Diff、取色、键鼠测试与桌面键鼠宏（含 HUD）。
5. **阶段 4（三大重构域收官）**：交付 `rquickjs` 插件宿主 + 跨传输租约/扣留/脱敏 + Tauri `auth.session` + 扩展源 v2，以及安装版 `tauri-plugin-updater` + 便携版 `devkit-updater`。
6. **阶段 5（品牌、双语、多平台打包与灰度验证）**：完成 DK Monogram 资源一致性校验、双语完整度校验、GitHub Actions Windows/macOS/Linux 构建发布流水线，并与 Electron 版并行验证一个稳定小版本周期，验证通过后再将主推下载切换为 `DevKit-Rust`（用户数据目录独立或只读导入，保证可随时无损回退 Electron 版）。
