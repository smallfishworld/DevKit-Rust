use devkit_services::{EventSink, ServiceRegistry, ToolEvent, ToolInvokeRequest};
use serde::Serialize;
use serde_json::Value;
use std::sync::Arc;
use tauri::{AppHandle, Emitter, Manager, State, Url};

struct TauriEventSink {
    app: AppHandle,
}

impl EventSink for TauriEventSink {
    fn emit(&self, event: ToolEvent) {
        let _ = self.app.emit("tool:event", event);
    }
}

struct AppState {
    registry: Arc<ServiceRegistry>,
}

#[derive(Serialize)]
struct WinInfo {
    version: String,
    electron: String,
    chrome: String,
    node: String,
    platform: String,
}

#[tauri::command]
async fn tool_invoke(
    state: State<'_, AppState>,
    req: ToolInvokeRequest,
) -> Result<Value, String> {
    state
        .registry
        .invoke(req)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
fn win_info() -> WinInfo {
    let platform = if cfg!(target_os = "windows") {
        "win32"
    } else if cfg!(target_os = "macos") {
        "darwin"
    } else {
        "linux"
    };
    WinInfo {
        version: env!("CARGO_PKG_VERSION").into(),
        electron: format!("tauri-{}", tauri::VERSION),
        chrome: "system-webview".into(),
        node: "rust".into(),
        platform: platform.into(),
    }
}

#[tauri::command]
fn win_clipboard_read() -> Result<String, String> {
    let mut cb = arboard::Clipboard::new().map_err(|e| e.to_string())?;
    cb.get_text().map_err(|e| e.to_string())
}

#[tauri::command]
fn win_clipboard_write(text: String) -> Result<bool, String> {
    let mut cb = arboard::Clipboard::new().map_err(|e| e.to_string())?;
    cb.set_text(text).map_err(|e| e.to_string())?;
    Ok(true)
}

#[tauri::command]
fn win_tab_window(_name: String, _command: Value) -> Result<bool, String> {
    Ok(true)
}

/// Phase 0 POC: 验证 Tauri v2 原生 `cookies_for_url` 读取 Webview 底层 Cookie（含 HttpOnly/Secure）
#[tauri::command]
fn auth_poc_cookies_for_url(
    app: AppHandle,
    window_label: String,
    target_url: String,
) -> Result<Vec<String>, String> {
    let win = app
        .get_webview_window(&window_label)
        .ok_or_else(|| format!("未找到窗口: {window_label}"))?;
    let parsed = Url::parse(&target_url).map_err(|e| e.to_string())?;
    let cookies = win.cookies_for_url(parsed).map_err(|e| e.to_string())?;
    Ok(cookies
        .into_iter()
        .map(|c| format!("{}={}", c.name(), c.value()))
        .collect())
}

pub fn run() {
    tauri::Builder::default()
        .setup(|app| {
            let sink = Arc::new(TauriEventSink {
                app: app.handle().clone(),
            });
            let registry = Arc::new(ServiceRegistry::new(sink));
            app.manage(AppState { registry });
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            tool_invoke,
            win_info,
            win_clipboard_read,
            win_clipboard_write,
            win_tab_window,
            auth_poc_cookies_for_url
        ])
        .run(tauri::generate_context!())
        .expect("error while running DevKit-Rust");
}
