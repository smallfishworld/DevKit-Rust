# Tasks

## 1. Phase 0: 仓库骨架、Tauri 桥接与关键技术 POC

- [x] 1.1 初始化 Cargo Workspace（`devkit-core`、`devkit-services`、`devkit-plugins`、`devkit-updater`、`src-tauri`）与 `frontend/`（Vite + Vue 3.5 + TS + Element Plus + Pinia + xterm.js），验证 `cargo check --workspace` 与 `npm run typecheck` 通过
- [x] 1.2 实现统一 IPC 契约：Rust 侧 `ToolService` trait、服务注册表、`tool_invoke` Command 与定向事件/Channel 路由，前端侧 `src/platform/bridge.ts` 实现 `window.api` 与拖放路径适配，并通过端到端 ping/dispose 冒烟测试
- [x] 1.3 迁移工作台基础壳：无边框自绘标题栏、工具箱首页、多标签管理、暗色/多主题换肤、双语实时切换（`zh-CN`/`en`）、配置持久化与跨平台工具注册表裁剪（非 Windows 跳过 Windows 专属项），验证离线冷启动与多平台构建检查通过
- [ ] 1.4 完成高危 POC #1（托管认证 Cookie 提取）：验证 Tauri v2（`>= 2.4.0`）`WebviewWindowBuilder::data_directory` 独立分区登录窗 + `cookies_for_url` 读取含 `HttpOnly`/`Secure` Cookie + `reqwest` 代发同源请求，记录窗口关闭后的 Cookie 保活方案结论
- [ ] 1.5 完成高危 POC #2（Windows 原生能力）：在 Windows 上验证 `windows` crate 实现 `SetWindowsHookExW` 低级键鼠捕获、`SendInput` 注入自检与高 DPI 多屏物理像素截屏采样，确认无坐标偏移且退出必释放按键状态

## 2. Phase 1: `devkit-core` 纯算法与协议层（黄金基线对拍）

- [ ] 2.1 迁移终端清洗与流控算法（`vtguard`、`logtext`、`terminal_stream` 含 OutputWindow ACK 水位与 LogFormatter），对照原 DevKit `vtguard-test`/`logtext-test`/`termflow-test`/`terminal-test` 用例及 `rust-anything` 录制样本验证 100% 字节级等价（`cargo test -p devkit-core`）
- [ ] 2.2 迁移串口与桥接协议状态机（`ymodem`、`zmodem`、`bridge_proto` 含 Telnet IAC 与 JSON 行协议），以原测试向量验证全部正常/异常帧与转义边界通过 `cargo test -p devkit-core`
- [ ] 2.3 迁移工程算法引擎（`diff_engine` 文本/十六进制/文件夹对比与大结果截断、`log_index` 稀疏字节索引/UTF-8/GBK/GB18030/UTF-16 换行与 `\r\r\n` 剥离/布尔与正则查询编译、`macro_codec` 含 MobaXterm 解析、`hexutil`、程序员计算器与大小端/时间戳算法），通过全量单元测试与黄金向量对拍
- [x] 2.4 实现 API v2 插件契约校验 crate 模块（`plugin_contract`：Manifest/SemVer/`minHostVersion`/入口越界校验、配置 Schema 与 `x-visibleWhen` 条件显隐及对象数组校验），对照原 `plugin-sdk-v2-test` 全部用例验证通过

## 3. Phase 2: 核心通信、终端、网络与大日志服务

- [ ] 3.1 实现串口服务（`serialport` 专用收发线程、`tx_broker` 发送仲裁、`secret_redactor` 跨批口令脱敏、YMODEM/ZMODEM 进度与取消、12 个月默认日志保留清理、系统防休眠与休眠/唤醒审计标记、顶部连接参数预设）并适配复用 `SerialPanel.vue`，验证串口收发、清屏边界、20 万行彩色回滚与按需磁盘历史测试全部通过
- [ ] 3.2 实现 SSH 与本地终端服务（`russh` 密码/私钥连接与 `keyring` 安全凭据存储/明文提示回退、`portable-pty` 多 Shell Profile 枚举与清理、终端尺寸同步、ACK 背压与磁盘历史）并适配 `SshPanel.vue` 与 `LocalTerminalPanel.vue`，通过 PTY 冒烟与断线清理测试
- [ ] 3.3 实现 SFTP 双栏文件管理服务（`russh-sftp` 本地/远端浏览与基础操作、递归上传下载、符号链接环检测、断线/取消即时清理半截文件）并适配 `SftpPanel.vue`，通过本地/回环集成测试验证环防护与半截文件清理
- [ ] 3.4 实现超大日志流式查看器服务（基于 `devkit-core::log_index` 的多实例会话、大文件随机行切片、流式布尔/正则过滤上限保护、`tail -f` 增量追踪与筛选导出）并适配 `LogViewerPanel.vue`，用百 MB 级多编码测试日志验证内存占用与查询性能
- [ ] 3.5 实现独立网络与桥接服务（TFTP RFC 1350 + `blksize`/`timeout`/`tsize` 并发与根目录防穿越、TCP/UDP 网络助手、最多 8 路串口↔TCP 桥接含冲突拦截/Telnet IAC/JSON 行远程管理）并适配 `TftpPanel.vue`、`NetPanel.vue`、`BridgePanel.vue`，通过回环与并发测试
- [ ] 3.6 实现串口/SSH 共享快捷命令宏服务（文本/HEX/按键/延时、分组与拖拽排序、DevKit JSON 与 MobaXterm 兼容导入及废弃步骤丢弃）并打通双面板分屏（20%–80% 持久宽度 + 共享命令栏）与 Tab 拆窗/移回主窗口，验证迁移期间连接、终端输出与分屏比例保持不断

## 4. Phase 3: 工程辅助工具与 Windows 原生桌面自动化

- [ ] 4.1 接入并适配跨平台工程辅助工具面板（`CalculatorPanel.vue`、`EncodingPanel.vue`、`EndianPanel.vue`、`TimestampPanel.vue`、`DiffPanel.vue`）对接 `devkit-core` 与文件 I/O 服务，验证大文件 Diff 截断保护、负数补码、带毫秒日期反查及全量单元测试通过
- [ ] 4.2 实现 Windows 原生取色与坐标拾取服务（`#[cfg(windows)]` 全屏覆盖光标所在显示器、物理像素采样与高 DPI 零偏移、Esc/右键取消与报错处理）并适配 `ColorPanel.vue`，在 Windows 125%/150% 缩放与多屏环境下手工冒烟验证通过
- [ ] 4.3 实现 Windows 原生键鼠测试与桌面键鼠宏服务（Win32 Hook 全局录制、敏感提示、`SendInput` 注入自检、事件与等待像素颜色编辑、变速/循环/急停与退出必释放防卡键、置顶非聚焦 HUD 窗口、宏库分组与 JSON 导入导出）并适配 `InputTestPanel.vue` 与 `MacroPanel.vue`，通过状态机单测与 Windows 冒烟验证

## 5. Phase 4: 三大重构域落地（插件运行时、托管认证、自动更新）

- [x] 5.1 实现重构版插件宿主核心（`devkit-plugins`：`PluginRuntime` trait + `RQuickJsRuntime` 内存上限/执行超时中断/轻量 Web 标准 polyfill、独立沙箱实例生命周期、高频 `status`/`log` 增量事件同步与一键重试绑定），通过插件隔离、超时中止与崩溃恢复单元测试
- [x] 5.2 接通多传输 `StreamSessionBridge`（`serial`/`ssh`/`net`/`pty`）的独立订阅、连接代际租约、串口有界输入扣留/同租约顺序补发、秘密值隔离与快捷命令宏插件动作步骤，并适配 `DevKit-Plugins` 参考插件完成端到端回归测试
- [x] 5.3 实现基于 Tauri v2 `data_directory` + `cookies_for_url` + `reqwest` 的 `auth.session` 托管认证宿主（同源白名单、受禁请求头拦截、有界响应文本、Cookie 零泄漏与登录子窗应用标识一致），通过越界拦截单元测试与真实登录窗口冒烟测试
- [x] 5.4 实现本地插件开发目录防抖热重载（`notify`）与 HTTPS 扩展源 v2 版本治理（SHA-256、`minHostVersion`、`transports`、`deprecated`、`yanked` 拦截）并适配扩展中心 UI，通过治理与热重载测试
- [x] 5.5 实现安装版 `tauri-plugin-updater` 签名更新通道（Ed25519 校验 + GitHub Release `latest.json` + 双语发布说明展示），验证有效签名放行与篡改签名拒绝
- [x] 5.6 实现便携版纯 Rust 更新器 `devkit-updater`（GitHub API 403/429 发布页回退、官方直连测速与 `updates.mirrors` 镜像切换、Range 断点续传、SHA-256 校验、后台下载状态栏/标题栏进度、退出前占用与同名冲突拦截、用户文件保护备份迁回与失败回滚），通过替身进程更新/占用/回滚自动化 harness 测试

## 6. Phase 5: 品牌一致性、双语完整度、多平台打包与 CI 发布

- [ ] 6.1 建立 DK Monogram 单源 SVG 派生管线（PNG 多尺寸 + Windows `16/20/24/32` 档位多尺寸 ICO + AUMID 一致性）与双语词条完整性校验脚本，确保 `cargo clippy --workspace --all-targets`、`cargo test --workspace`、前端 `npm run typecheck`、图标检查与双语一致性检查全部零报错
- [ ] 6.2 配置 GitHub Actions CI（`ci.yml`：Windows/macOS/Linux 构建、测试、PTY 与更新器 harness 验证）与发布流水线（`release.yml`：生成安装版 + 便携版及 `.sha256` / `latest.json` 签名元数据、校验唯一双语下载表 marker 并上传 Release）
- [ ] 6.3 编写双语 `README.md` / `README.en.md`、`AGENTS.md` 开发协作守则与 `docs/architecture.md` 长期架构文档，完成 Windows 真实打包产物的安装版与便携版升级/回滚冒烟验收

## Workflow follow-up

- 每个阶段完成后按需通过 `openspec sync` 同步已交付能力到主规格 `openspec/specs/`，或在全部阶段验收通过后执行 `openspec archive` 归档本变更。
- 与 Electron 版 `DevKit` 并行观测一个稳定发布周期确认零关键回退后，再切换默认发布主渠道。
