# DevKit-Rust 长期架构文档

## 1. 分层总览

```text
Vue 3 + Element Plus + xterm.js (frontend/)
        │  window.api (src/platform/tauri-bridge.ts)
        ▼
Tauri v2 Shell (crates/src-tauri)
  ├── tool_invoke / win_info / clipboard / auth_open_login_window / auth_proxy_request
  └── TauriEventSink -> emit("tool:event", ToolEvent)
        │
        ▼
ServiceRegistry (crates/devkit-services)
  ├── Core I/O: serial, ssh, sftp, local-terminal, logviewer, net, tftp, bridge
  ├── Utilities: codec, diff, quickcmds, settings
  ├── Tier-1 Only (#[cfg(windows)]): input, color, macro
  └── Orchestrators: plugins -> devkit-plugins, app-updates -> devkit-updater
        │
        ▼
Pure Engines (crates/devkit-core)
  └── vtguard, logtext, terminal_stream, transfer, bridge_proto, diff_engine, log_index, hexutil, macro_codec, plugin_contract
```

## 2. 关键不变量

- **终端背压与历史边界**：实时终端通过 `OutputWindow` 实施有界 ACK 流控与丢旧保护；`VtGuard` 中和 `CSI 3J` / 降级 `ESC c`、仅识别不改写备用屏；超大日志由 `IndexedLogFile` 每 64 行建立稀疏字节偏移检查点，避免全量载入内存。
- **插件沙箱与租约围栏**：`RQuickJsRuntime` 为每个活跃实例提供独立 QuickJS 上下文（16 MB 内存上限 + 超时/外部取消中断）；`StreamHub` 以单调递增 `connection_id` 隔离跨重连的旧租约与串口扣留输入；`SecretRedactor` 跨批隐藏口令回显。
- **托管认证隔离**：`auth.session` 通过 `WebviewWindowBuilder::data_directory` 隔离分区，后端经 `cookies_for_url` 提取含 `HttpOnly`/`Secure` Cookie 后由 `reqwest`（禁止跨源重定向）代发同源请求，Cookie 永不返回插件。
- **双模式自动更新**：Windows 安装版通过 `installer-updater` 特性启用 `tauri-plugin-updater` 签名校验；Windows 便携版由 `devkit-updater` 执行 403/429 发布页回退、直连优先测速/镜像加速、Range 断点续传、SHA-256 校验与原子替换/用户文件保护/失败回滚。
