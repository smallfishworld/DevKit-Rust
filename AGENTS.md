# AGENTS.md — DevKit-Rust 开发协作守则

## 项目概览

- **DevKit-Rust**：Tauri v2 + Rust Cargo Workspace + Vue 3.5 + TypeScript + Element Plus + Pinia + xterm.js 的嵌入式开发工具箱。
- **平台策略**：Tier 1（Windows x64 完整 16 工具 + 双模式自动更新）；Tier 2（macOS arm64 / Linux x64 13 个跨平台核心工具，自动隐藏 Windows 专属项）。

## 架构铁律

1. **单通道 IPC**：所有业务调用统一走 `window.api.invoke(tool, action, panelId, payload)` → Tauri `tool_invoke` → `ServiceRegistry` → 对应 `ToolService` 实现；不新增零散业务 `#[tauri::command]`（窗口/剪贴板/原生认证窗口等宿主能力除外）。
2. **纯逻辑下沉 `devkit-core`**：凡无异步 OS 副作用的协议状态机、解析器与算法（VT 清洗、流控窗口、Diff、日志索引、宏编解码、插件 Schema 校验）一律放入 `crates/devkit-core` 并附带单元测试。
3. **安全边界硬约束**：
   - 插件仅在 `devkit-plugins` 的独立 `rquickjs` 沙箱运行（带内存上限与超时中断），不得暴露宿主 Cookie 或未声明能力；
   - `auth.session` 必须由 Rust 宿主通过 `TauriCookieProvider`（`cookies_for_url`）+ `reqwest`（`Policy::none()`）代发同源请求；
   - Windows 专属 Win32 绑定严格隔离在 `#[cfg(windows)]` 内，禁止破坏 macOS/Linux 编译。
4. **`tauri.conf.json` 与 `custom-protocol`**：`crates/src-tauri/Cargo.toml` 必须保持 `default = ["custom-protocol"]`，确保 `cargo build --release -p devkit` 直接内嵌 `frontend/dist`。

## 每次提交前强制检查

```bash
npm --prefix frontend run typecheck
npm --prefix frontend run build
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
```

## OpenSpec 规范

- 需求变更先通过 `openspec` 更新规格与任务，并通过 `openspec validate <change> --strict` 后再实施。
- 禁止将未交付能力写成已交付；`docs/` 仅保留长期架构文档，不堆积一次性计划。
