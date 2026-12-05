use devkit_plugins::auth::{AuthProxyRequest, AuthProxyResponse, AuthScope, AuthSessionHost, CookieProvider};
use devkit_services::{BoxFuture, EventSink, HostUiBridge, ServiceRegistry, ToolEvent, ToolInvokeRequest};
use serde::Serialize;
use serde_json::Value;
use std::collections::HashSet;
use std::sync::Arc;
use tauri::{AppHandle, Emitter, Manager, State, Url, WebviewUrl, WebviewWindowBuilder};

struct TauriHostUiBridge;

impl HostUiBridge for TauriHostUiBridge {
    fn pick_directory(&self, title: &str) -> BoxFuture<'_, Option<String>> {
        let title = title.to_string();
        Box::pin(async move {
            rfd::AsyncFileDialog::new()
                .set_title(&title)
                .pick_folder()
                .await
                .map(|h| h.path().to_string_lossy().into_owned())
        })
    }

    fn pick_file(
        &self,
        title: &str,
        filters: Vec<(String, Vec<String>)>,
    ) -> BoxFuture<'_, Option<String>> {
        let title = title.to_string();
        Box::pin(async move {
            let mut dialog = rfd::AsyncFileDialog::new().set_title(&title);
            for (name, exts) in &filters {
                let ext_refs: Vec<&str> = exts.iter().map(String::as_str).collect();
                dialog = dialog.add_filter(name, &ext_refs);
            }
            dialog
                .pick_file()
                .await
                .map(|h| h.path().to_string_lossy().into_owned())
        })
    }

    fn open_path(&self, path: &str) -> anyhow::Result<()> {
        #[cfg(target_os = "macos")]
        {
            std::process::Command::new("open").arg(path).spawn()?;
        }
        #[cfg(target_os = "windows")]
        {
            std::process::Command::new("explorer").arg(path).spawn()?;
        }
        #[cfg(target_os = "linux")]
        {
            std::process::Command::new("xdg-open").arg(path).spawn()?;
        }
        Ok(())
    }
}

struct TauriEventSink {
    app: AppHandle,
}

impl EventSink for TauriEventSink {
    fn emit(&self, event: ToolEvent) {
        let _ = self.app.emit("tool:event", event);
    }
}

/// 基于 Tauri v2 原生 `WebviewWindow::cookies_for_url` 的安全 Cookie 提供器（支持 HttpOnly/Secure）
struct TauriCookieProvider {
    app: AppHandle,
}

impl CookieProvider for TauriCookieProvider {
    fn cookies_for_url(
        &self,
        partition_id: &str,
        target_url: &url::Url,
    ) -> anyhow::Result<Vec<(String, String)>> {
        let label = format!("auth-{partition_id}");
        let win = self
            .app
            .get_webview_window(&label)
            .ok_or_else(|| anyhow::anyhow!("未找到认证分区窗口: {label}"))?;
        let parsed = Url::parse(target_url.as_str())?;
        let cookies = win.cookies_for_url(parsed)?;
        Ok(cookies
            .into_iter()
            .map(|c| (c.name().to_string(), c.value().to_string()))
            .collect())
    }
}

struct AppState {
    registry: Arc<ServiceRegistry>,
    auth_host: Arc<AuthSessionHost>,
}

#[derive(Serialize)]
struct WinInfo {
    version: String,
    tauri: String,
    webview: String,
    rust: String,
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
    let (platform, webview) = if cfg!(target_os = "windows") {
        ("win32", "WebView2")
    } else if cfg!(target_os = "macos") {
        ("darwin", "WKWebView")
    } else {
        ("linux", "WebKitGTK")
    };
    WinInfo {
        version: env!("CARGO_PKG_VERSION").into(),
        tauri: tauri::VERSION.into(),
        webview: webview.into(),
        rust: format!("{} ({})", env!("DEVKIT_RUSTC_VERSION"), std::env::consts::ARCH),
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
fn win_tab_window(app: AppHandle, name: String, command: Value) -> Result<bool, String> {
    let label = format!("tab-{name}");
    let action = command
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or("show");

    match action {
        "show" | "attach" => {
            if let Some(win) = app.get_webview_window(&label) {
                let _ = win.show();
                let _ = win.set_focus();
                return Ok(true);
            }
            let url = WebviewUrl::App(format!("index.html?detached={name}").into());
            let win = WebviewWindowBuilder::new(&app, &label, url)
                .title(format!("DevKit - {name}"))
                .inner_size(1200.0, 800.0)
                .decorations(false)
                .resizable(true)
                .build()
                .map_err(|e| e.to_string())?;

            let app_clone = app.clone();
            let tab_name = name.clone();
            win.on_window_event(move |ev| {
                if let tauri::WindowEvent::Destroyed = ev {
                    let _ = app_clone.emit(
                        "win:tab-window-closed",
                        serde_json::json!({ "name": tab_name, "closeWorkbench": false }),
                    );
                }
            });
            Ok(true)
        }
        "hide" => {
            if let Some(win) = app.get_webview_window(&label) {
                let _ = win.hide();
            }
            Ok(true)
        }
        "focus" => {
            if let Some(win) = app.get_webview_window(&label) {
                let _ = win.set_focus();
            }
            Ok(true)
        }
        "minimize" => {
            if let Some(win) = app.get_webview_window(&label) {
                let _ = win.minimize();
            }
            Ok(true)
        }
        "toggle-maximize" => {
            if let Some(win) = app.get_webview_window(&label) {
                if win.is_maximized().unwrap_or(false) {
                    let _ = win.unmaximize();
                } else {
                    let _ = win.maximize();
                }
            }
            Ok(true)
        }
        "close" => {
            if let Some(win) = app.get_webview_window(&label) {
                let _ = win.close();
            }
            Ok(true)
        }
        "move" => {
            if let Some(win) = app.get_webview_window(&label) {
                let dx = command.get("offsetX").and_then(Value::as_i64).unwrap_or(0) as i32;
                let dy = command.get("offsetY").and_then(Value::as_i64).unwrap_or(0) as i32;
                if let Ok(pos) = win.outer_position() {
                    let _ = win.set_position(tauri::Position::Physical(
                        tauri::PhysicalPosition::new(pos.x + dx, pos.y + dy),
                    ));
                }
            }
            Ok(true)
        }
        _ => Ok(true),
    }
}

/// 打开独立持久分区的托管登录窗（复用主窗应用标识，Cookie 与主窗彻底隔离）
#[tauri::command]
fn auth_open_login_window(
    app: AppHandle,
    partition_id: String,
    login_url: String,
) -> Result<String, String> {
    let scope = AuthScope::validate(&login_url, &[])?;
    let label = format!("auth-{partition_id}");
    if let Some(existing) = app.get_webview_window(&label) {
        let _ = existing.show();
        let _ = existing.set_focus();
        return Ok(label);
    }
    let data_dir = app
        .path()
        .app_data_dir()
        .map_err(|e| e.to_string())?
        .join("auth-partitions")
        .join(&partition_id);
    let parsed = Url::parse(&scope.login_url).map_err(|e| e.to_string())?;
    WebviewWindowBuilder::new(&app, &label, WebviewUrl::External(parsed))
        .title("DevKit Login")
        .inner_size(960.0, 680.0)
        .data_directory(data_dir)
        .build()
        .map_err(|e| e.to_string())?;
    Ok(label)
}

/// 托管认证同源代发请求（提取分区 Cookie，永不返回给调用方）
#[tauri::command]
async fn auth_proxy_request(
    state: State<'_, AppState>,
    partition_id: String,
    login_url: String,
    auth_origins: Vec<String>,
    req: AuthProxyRequest,
) -> Result<AuthProxyResponse, String> {
    let scope = AuthScope::validate(&login_url, &auth_origins)?;
    let caps: HashSet<String> = ["auth.session".to_string()].into_iter().collect();
    state
        .auth_host
        .proxy_request(&caps, &scope, &partition_id, req)
        .await
        .map_err(|e| e.to_string())
}

pub fn run() {
    let builder = tauri::Builder::default();
    #[cfg(feature = "installer-updater")]
    let builder = builder.plugin(tauri_plugin_updater::Builder::new().build());

    builder
        .setup(|app| {
            let sink = Arc::new(TauriEventSink {
                app: app.handle().clone(),
            });
            let registry = Arc::new(ServiceRegistry::with_ui(
                sink,
                Arc::new(TauriHostUiBridge),
            ));
            let cookies = Arc::new(TauriCookieProvider {
                app: app.handle().clone(),
            });
            let auth_host = Arc::new(
                AuthSessionHost::new(cookies).expect("failed to initialize AuthSessionHost"),
            );
            app.manage(AppState {
                registry,
                auth_host,
            });
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            tool_invoke,
            win_info,
            win_clipboard_read,
            win_clipboard_write,
            win_tab_window,
            auth_open_login_window,
            auth_proxy_request
        ])
        .run(tauri::generate_context!())
        .expect("error while running DevKit-Rust");
}
