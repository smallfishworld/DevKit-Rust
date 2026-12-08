<div align="center">
<img src="resources/branding/app-256.png" width="128" alt="DevKit-Rust app icon: blue-purple gradient DK monogram on a dark-purple rounded plate">

# DevKit-Rust Embedded Development Suite

**Language:** [简体中文](./README.md) | **English**

![License: MIT](https://img.shields.io/badge/License-MIT-yellow.svg)
![Platform](https://img.shields.io/badge/platform-Windows%20%7C%20macOS%20%7C%20Linux-blue)
![Stack](https://img.shields.io/badge/Tauri%20v2%20%2B%20Rust%20%2B%20Vue3-orange)

**An offline, cross-platform desktop toolbox for embedded software development** — rebuilt with **Tauri v2 + Rust Cargo Workspace + Vue 3 / Element Plus / xterm.js**

</div>

**DevKit-Rust** is the Rust rewrite of [DevKit](https://github.com/smallfishworld/DevKit). It preserves the familiar tabbed workbench and daily debugging workflows while replacing the Electron/Node backend with a pure async Rust runtime — delivering a smaller footprint, lower memory usage, and native support across **Windows, macOS (Apple Silicon), and Linux (x64)**.

## Screenshot

<div align="center">
<img src="docs/assets/main-ui.png" width="860" alt="DevKit-Rust main interface screenshot">
</div>

## Highlights

- **Tabbed Workbench & Quick Switch**: VS Code–style frameless window with multi-tab concurrent sessions, `Ctrl+K` quick tool switcher, recent session history, and theme support.
- **Terminal Quick-Command Macros**: Multi-step command library shared by Serial and SSH terminals (ASCII/HEX commands, delays, key presses, popup-free in-terminal recording, drag-and-drop groups, one-click playback, and MobaXterm macro import).
- **Large Log Analyzer & SFTP**: Stream-indexed huge log viewer with split filtering and timing delta inspection, alongside a dual-pane local ⇄ remote SFTP manager.
- **Sandboxed Device Plugins**: Embedded `rquickjs` JS plugin runtime featuring cross-transport `StreamHub` leases, secret redaction, host-proxied `auth.session` requests, and live hot-reload.
- **Live Bilingual UI**: Switch between **Simplified Chinese (`zh-CN`)** and **English (`en`)** in **Settings** without interrupting active serial, SSH, or transfer sessions.

## Built-in Tools

| Tool | Description | Platform |
|---|---|---|
| **Serial Terminal** | xterm.js emulation (ANSI color, VT100, direct typing), connection presets, HEX I/O, YMODEM/ZMODEM file transfer, periodic send, DTR/RTS, and auto-logging | All |
| **Serial–TCP Bridge** | 8-channel serial ⇄ TCP passthrough with shared serial config, multi-client support, and remote management | All |
| **TFTP Server** | Multi-instance RFC 1350 server with `blksize`/`timeout`/`tsize` extensions, interface binding, and transfer history | All |
| **SSH Terminal** | xterm.js + `russh` with password/private-key auth, connection presets, PTY resize sync (`vim`/`top`), and auto-logging | All |
| **SFTP Manager** | Dual-pane local ⇄ remote SFTP transfer, file permissions (`chmod`), and directory browsing | All |
| **Local Terminal** | Multi-instance local shell PTY terminal (PowerShell / CMD / Zsh / Bash) | All |
| **Network Assistant** | TCP Server (multi-client), TCP Client, and UDP debugging with ASCII/HEX views and periodic send | All |
| **Compare** | Side-by-side and inline text diff, hex diff, and two-pane folder comparison with multi-encoding support | All |
| **Large Log Analyzer** | Stream-indexed huge log viewer with fast search, split filter, and line-to-line timing delta | All |
| **Programmer Calculator** | Bitwise expression evaluator, synchronized HEX/DEC/OCT/BIN views, interactive 64-bit editor, and endian byte layout | All |
| **Timestamp Converter** | Automatic unit detection across seconds, milliseconds, microseconds, nanoseconds, `0xHEX`, and date strings | All |
| **Encoding Converter** | Live conversion between UTF-8, GBK, UTF-16BE, Unicode escapes, Base64, and URL encoding | All |
| **Endian Converter** | Multi-width (u16/u32/u64) LE/BE interpretation, signed/float decoding, and byte swapping | All |
| **Input Macro** | Global recording/playback, step editor, macro library, global hotkeys, wait-for-color sync, and screen coordinate picker | Windows |
| **Color Picker** | Full-screen magnifier pixel picker with multi-monitor/high-DPI physical coordinates and HEX/RGB copy | Windows |
| **Input Tester** | Global input capture and `SendInput` injection self-test (dev mode only) | Windows |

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
