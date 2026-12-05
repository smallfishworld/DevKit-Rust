# DevKit-Rust

[中文](./README.md) | **English**

The Rust rewrite of [DevKit](https://github.com/smallfishworld/DevKit) — an offline, cross-platform embedded software development toolbox built with **Tauri v2 + Rust Cargo Workspace + Vue 3 / Element Plus / xterm.js**.

## Platform Support Policy

- **Tier 1 — Windows x64**: Full support for all 16 tools (including Windows native keyboard/mouse macros, input self-test, high-DPI screen color picker) plus dual-mode in-app auto-updater (installer `tauri-plugin-updater` + portable atomic Rust swapper).
- **Tier 2 — macOS (Apple Silicon) & Linux (x64)**: All 13 cross-platform core tools (Serial, SSH, Local Terminal PTY, SFTP, Large Log Viewer, TFTP, TCP/UDP Net Helper, 8-ch Serial↔TCP Bridge, Diff, Programmer Calculator, Encoding, Endian, Timestamp, Device Plugins). Update checks direct users to GitHub Releases.

## Workspace Layout

- `frontend/` — Vue 3.5 + TypeScript + Element Plus + Pinia + xterm.js UI bridged via `src/platform/tauri-bridge.ts`
- `crates/devkit-core/` — Pure, deterministic protocol & algorithm engines (`vtguard`, `logtext`, `terminal_stream`, `transfer`, `bridge_proto`, `diff_engine`, `log_index`, `hexutil`, `macro_codec`, `plugin_contract`)
- `crates/devkit-services/` — Async Tokio backend services (`serial`, `ssh`, `sftp`, `local-terminal`, `logviewer`, `net`, `tftp`, `bridge`, `diff`, `codec`, `settings`, `quickcmds`, `win_native`)
- `crates/devkit-plugins/` — Embedded `rquickjs` sandboxed JS plugin runtime, cross-transport `StreamHub` leases/redaction, Tauri `auth.session` proxy, `notify` hot-reload, HTTPS extension source v2 governance
- `crates/devkit-updater/` — Portable Rust atomic updater with GitHub API 403/429 fallback, speed-probed mirror selection, HTTP Range resume, SHA-256 verification and user-file preservation/rollback
- `crates/src-tauri/` — Tauri v2 desktop shell, unified `tool_invoke` IPC command and native `cookies_for_url` auth provider

## Build & Verify

```bash
# 1. Frontend typecheck & bundle
npm --prefix frontend ci
npm --prefix frontend run typecheck
npm --prefix frontend run build

# 2. Rust tests & strict clippy
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings

# 3. Release binary
cargo build --release -p devkit
./target/release/devkit
```

## Documentation

- Architecture: [docs/architecture.md](./docs/architecture.md)
- Contributor & AI Guidelines: [AGENTS.md](./AGENTS.md)
- OpenSpec Canonical Specifications: [openspec/specs/](./openspec/specs/) (Archived changes: [openspec/changes/archive/](./openspec/changes/archive/))
