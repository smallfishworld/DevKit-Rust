# DevKit-Rust

嵌入式开发套件 [DevKit](https://github.com/smallfishworld/DevKit) 的 Rust 重构版本，基于 **Tauri v2 + Rust Cargo Workspace + Vue 3 / Element Plus / xterm.js** 构建。

## 当前阶段

仓库目前处于 **OpenSpec 需求、架构设计与实施规划阶段**（尚未进入代码实现）。

核心规划文档均位于 [`openspec/changes/bootstrap-devkit-rust/`](./openspec/changes/bootstrap-devkit-rust/)：

- **变更提案**：[proposal.md](./openspec/changes/bootstrap-devkit-rust/proposal.md)
- **架构设计**：[design.md](./openspec/changes/bootstrap-devkit-rust/design.md)
- **分阶段实施计划**：[tasks.md](./openspec/changes/bootstrap-devkit-rust/tasks.md)
- **10 个能力域需求规格**：[`openspec/changes/bootstrap-devkit-rust/specs/`](./openspec/changes/bootstrap-devkit-rust/specs/)
  - `workbench` — 跨平台离线工作台、分屏、拆窗、双语、换肤与品牌
  - `serial-terminal` — 串口终端、回滚保护、后台采集、磁盘历史与文件传输
  - `ssh-and-local-terminals` — SSH 与本地 PTY 终端
  - `sftp-and-log-viewer` — SFTP 双栏文件管理与超大日志流式查看器
  - `network-services` — TFTP、TCP/UDP 调试与多串口 TCP 桥接
  - `terminal-command-macros` — 跨终端快捷命令宏
  - `developer-utilities` — 计算器、编码、大小端、时间戳、Diff 与高 DPI 取色
  - `desktop-automation` — Windows 原生键鼠测试与桌面键鼠宏
  - `device-plugins` — 重构版设备插件系统（`rquickjs`）与托管认证（Tauri `cookies_for_url`）
  - `app-updates` — 重构版双模式自动更新（安装版 `tauri-plugin-updater` + 便携版纯 Rust 更新器）

## 下一步

评审确认 OpenSpec 规划后，即可按 `tasks.md` 从 **Phase 0（骨架与双高危 POC）** 开始实施。
