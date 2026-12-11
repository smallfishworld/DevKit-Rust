use devkit_plugins::auth::{
    AuthProxyRequest, AuthProxyResponse, AuthScope, AuthSessionHost, CachedCookieJar,
    CookieProvider,
};
use devkit_services::{
    BoxFuture, EventSink, HostUiBridge, PluginAuthBridge, ServiceRegistry, ToolEvent,
    ToolInvokeRequest,
};
use serde::Serialize;
use serde_json::Value;
use std::collections::HashSet;
use std::sync::{Arc, Mutex};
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

/// 基于 Tauri v2 原生 `WebviewWindow::cookies_for_url` + 进程内存受控缓存的安全 Cookie 提供器
struct TauriCookieProvider {
    app: AppHandle,
    cache: Arc<CachedCookieJar>,
}

impl CookieProvider for TauriCookieProvider {
    fn cookies_for_url(
        &self,
        partition_id: &str,
        target_url: &url::Url,
    ) -> anyhow::Result<Vec<(String, String)>> {
        let label = format!("auth-{partition_id}");
        if let Some(win) = self.app.get_webview_window(&label) {
            let parsed = Url::parse(target_url.as_str())?;
            let cookies = win.cookies_for_url(parsed)?;
            let pairs: Vec<(String, String)> = cookies
                .into_iter()
                .map(|c| (c.name().to_string(), c.value().to_string()))
                .collect();
            if !pairs.is_empty() {
                self.cache.update(partition_id, pairs.clone());
            }
            return Ok(pairs);
        }
        if let Some(cached) = self.cache.get(partition_id) {
            return Ok(cached);
        }
        Err(anyhow::anyhow!("认证分区 {partition_id} 尚未登录，请先完成托管登录"))
    }
}

fn read_json_path<'a>(value: &'a Value, path: &str) -> Option<&'a Value> {
    let mut cur = value;
    for seg in path.split('.') {
        cur = cur.as_object()?.get(seg)?;
    }
    Some(cur)
}

struct ActiveLoginGuard {
    active: Arc<Mutex<HashSet<String>>>,
    key: String,
}

impl Drop for ActiveLoginGuard {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.active.lock() {
            guard.remove(&self.key);
        }
    }
}

struct TauriPluginAuthBridge {
    app: AppHandle,
    auth_host: Arc<AuthSessionHost>,
    active_logins: Arc<Mutex<HashSet<String>>>,
}

impl TauriPluginAuthBridge {
    /// 确保同源分区对应的托管登录 WebView 存在；返回 `true` 表示本次新创建了窗口。
    /// 登录成功后仅隐藏窗口而不关闭，以持续复用该分区的实时 Cookie Store（支持不同路径/子域 Cookie）。
    fn ensure_auth_window(
        &self,
        partition_key: &str,
        login_url: &str,
        title: &str,
        visible: bool,
    ) -> anyhow::Result<bool> {
        let label = format!("auth-{partition_key}");
        let parsed = Url::parse(login_url).map_err(|e| anyhow::anyhow!(e.to_string()))?;
        if let Some(existing) = self.app.get_webview_window(&label) {
            if visible {
                let _ = existing.set_title(title);
                let _ = existing.navigate(parsed);
                let _ = existing.show();
                let _ = existing.set_focus();
            }
            return Ok(false);
        }
        let data_dir = self
            .app
            .path()
            .app_data_dir()
            .map_err(|e| anyhow::anyhow!(e.to_string()))?
            .join("auth-partitions")
            .join(partition_key);
        WebviewWindowBuilder::new(&self.app, &label, WebviewUrl::External(parsed))
            .title(title)
            .inner_size(960.0, 680.0)
            .visible(visible)
            .data_directory(data_dir)
            .build()
            .map_err(|e| anyhow::anyhow!(e.to_string()))?;
        Ok(true)
    }

    async fn check_authenticated(
        &self,
        partition_key: &str,
        scope: &AuthScope,
        check: &Value,
    ) -> bool {
        let Some(check_url) = check.get("url").and_then(Value::as_str) else {
            return false;
        };
        let check_type = check
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("http-ok");
        let caps: HashSet<String> = ["auth.session".to_string()].into_iter().collect();
        let req = AuthProxyRequest {
            method: "GET".into(),
            url: check_url.to_string(),
            headers: vec![
                ("Accept".into(), "application/json, */*".into()),
                ("Cache-Control".into(), "no-cache".into()),
            ],
            body: None,
            timeout_ms: Some(8_000),
        };
        let Ok(resp) = self
            .auth_host
            .proxy_request(&caps, scope, partition_key, req)
            .await
        else {
            return false;
        };
        if !(200..300).contains(&resp.status) {
            return false;
        }
        if check_type == "http-ok" {
            return true;
        }
        let field = check
            .get("field")
            .and_then(Value::as_str)
            .unwrap_or("authenticated");
        serde_json::from_str::<Value>(&resp.body)
            .ok()
            .and_then(|v| read_json_path(&v, field).and_then(Value::as_bool))
            .unwrap_or(false)
    }
}

impl PluginAuthBridge for TauriPluginAuthBridge {
    fn login<'a>(
        &'a self,
        _partition_id: &'a str,
        options: Value,
    ) -> BoxFuture<'a, anyhow::Result<Value>> {
        Box::pin(async move {
            let login_url = options
                .get("loginUrl")
                .and_then(Value::as_str)
                .ok_or_else(|| anyhow::anyhow!("auth.login 缺少 loginUrl"))?
                .to_string();
            let auth_origins: Vec<String> = options
                .get("authOrigins")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(ToOwned::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            let scope = AuthScope::validate(&login_url, &auth_origins)
                .map_err(|e| anyhow::anyhow!(e))?;
            let partition_key = scope.partition_key();
            let check = options.get("check").cloned().unwrap_or(Value::Null);
            let title = options
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or("DevKit Login")
                .to_string();

            let _guard = {
                let mut active = self
                    .active_logins
                    .lock()
                    .map_err(|_| anyhow::anyhow!("认证登录状态锁异常"))?;
                if !active.insert(partition_key.clone()) {
                    return Err(anyhow::anyhow!("该认证分区的登录窗口已打开，请完成当前登录"));
                }
                ActiveLoginGuard {
                    active: self.active_logins.clone(),
                    key: partition_key.clone(),
                }
            };

            // 先静默加载持久化分区 Cookie 并检测是否已登录，避免已有登录态时反复弹窗
            if !check.is_null() {
                let created = self.ensure_auth_window(&partition_key, &scope.login_url, &title, false)?;
                if created {
                    tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                }
                if self.check_authenticated(&partition_key, &scope, &check).await {
                    return Ok(serde_json::json!({ "ok": true, "authenticated": true }));
                }
            }

            self.ensure_auth_window(&partition_key, &scope.login_url, &title, true)?;
            let label = format!("auth-{partition_key}");

            let timeout_ms = options
                .get("timeoutMs")
                .and_then(Value::as_u64)
                .unwrap_or(180_000)
                .clamp(5_000, 600_000);
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(timeout_ms);

            while tokio::time::Instant::now() < deadline {
                if self.app.get_webview_window(&label).is_none() {
                    return Err(anyhow::anyhow!("登录窗口已关闭，认证未完成"));
                }
                if !check.is_null()
                    && self.check_authenticated(&partition_key, &scope, &check).await
                {
                    if let Some(win) = self.app.get_webview_window(&label) {
                        let _ = win.hide();
                    }
                    return Ok(serde_json::json!({ "ok": true, "authenticated": true }));
                }
                tokio::time::sleep(std::time::Duration::from_millis(750)).await;
            }
            Err(anyhow::anyhow!("等待托管登录超时"))
        })
    }

    fn request<'a>(
        &'a self,
        _partition_id: &'a str,
        capabilities: &'a HashSet<String>,
        options: Value,
    ) -> BoxFuture<'a, anyhow::Result<Value>> {
        let caps = capabilities.clone();
        Box::pin(async move {
            let login_url = options
                .get("loginUrl")
                .and_then(Value::as_str)
                .ok_or_else(|| anyhow::anyhow!("auth.request 缺少 loginUrl"))?;
            let auth_origins: Vec<String> = options
                .get("authOrigins")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(ToOwned::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            let scope = AuthScope::validate(login_url, &auth_origins)
                .map_err(|e| anyhow::anyhow!(e))?;
            let partition_key = scope.partition_key();
            let url = options
                .get("url")
                .and_then(Value::as_str)
                .ok_or_else(|| anyhow::anyhow!("auth.request 缺少 url"))?
                .to_string();
            // 对齐原版 DevKit auth.ts：未指定 method 时默认 POST
            let method = options
                .get("method")
                .and_then(Value::as_str)
                .unwrap_or("POST")
                .to_string();
            let headers: Vec<(String, String)> = options
                .get("headers")
                .and_then(Value::as_object)
                .map(|obj| {
                    obj.iter()
                        .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
                        .collect()
                })
                .unwrap_or_default();
            let body = options
                .get("body")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned);
            let timeout_ms = options.get("timeoutMs").and_then(Value::as_u64);

            // 冷启动直接发起 auth.request 时静默拉起分区隐藏 WebView 以读取落盘 Cookie
            let label = format!("auth-{partition_key}");
            if self.app.get_webview_window(&label).is_none()
                && self
                    .ensure_auth_window(&partition_key, &scope.login_url, "DevKit Login", false)
                    .unwrap_or(false)
            {
                tokio::time::sleep(std::time::Duration::from_millis(250)).await;
            }

            let resp = self
                .auth_host
                .proxy_request(
                    &caps,
                    &scope,
                    &partition_key,
                    AuthProxyRequest {
                        method,
                        url,
                        headers,
                        body,
                        timeout_ms,
                    },
                )
                .await?;
            Ok(serde_json::json!({
                "status": resp.status,
                "text": resp.body,
                "body": resp.body,
                "truncated": resp.truncated
            }))
        })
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
fn win_show_main(app: AppHandle) -> bool {
    if let Some(win) = app.get_webview_window("main") {
        let _ = win.show();
        let _ = win.set_focus();
        return true;
    }
    false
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
    let partition_key = if partition_id.trim().is_empty() {
        scope.partition_key()
    } else {
        partition_id
    };
    let label = format!("auth-{partition_key}");
    let parsed = Url::parse(&scope.login_url).map_err(|e| e.to_string())?;
    if let Some(existing) = app.get_webview_window(&label) {
        let _ = existing.navigate(parsed);
        let _ = existing.show();
        let _ = existing.set_focus();
        return Ok(label);
    }
    let data_dir = app
        .path()
        .app_data_dir()
        .map_err(|e| e.to_string())?
        .join("auth-partitions")
        .join(&partition_key);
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
    let partition_key = if partition_id.trim().is_empty() {
        scope.partition_key()
    } else {
        partition_id
    };
    let caps: HashSet<String> = ["auth.session".to_string()].into_iter().collect();
    state
        .auth_host
        .proxy_request(&caps, &scope, &partition_key, req)
        .await
        .map_err(|e| e.to_string())
}

/// 宏录制/回放悬浮状态条（置顶、无边框、跳过任务栏、不抢占焦点）
#[tauri::command]
fn macro_hud_show(app: AppHandle, text: String, recording: bool) -> Result<bool, String> {
    let label = "macro-hud";
    if let Some(win) = app.get_webview_window(label) {
        let script = format!(
            "document.getElementById('t').className={};document.getElementById('t').textContent={};",
            serde_json::to_string(if recording { "rec" } else { "" }).unwrap_or_default(),
            serde_json::to_string(&text).unwrap_or_default()
        );
        let _ = win.eval(&script);
        let _ = win.show();
        return Ok(true);
    }
    let html = "data:text/html;charset=utf-8,<!doctype html><html><body style=\"margin:0;background:rgba(20,20,20,.92);color:#4ade80;font:13px sans-serif;display:flex;align-items:center;justify-content:center;height:100vh\"><div id=\"t\"></div></body></html>";
    let parsed = Url::parse(html).map_err(|e| e.to_string())?;
    let win = WebviewWindowBuilder::new(&app, label, WebviewUrl::External(parsed))
        .inner_size(280.0, 64.0)
        .decorations(false)
        .always_on_top(true)
        .skip_taskbar(true)
        .resizable(false)
        .focused(false)
        .build()
        .map_err(|e| e.to_string())?;
    let script = format!(
        "document.getElementById('t').textContent={};",
        serde_json::to_string(&text).unwrap_or_default()
    );
    let _ = win.eval(&script);
    Ok(true)
}

#[tauri::command]
fn macro_hud_hide(app: AppHandle) -> Result<bool, String> {
    if let Some(win) = app.get_webview_window("macro-hud") {
        let _ = win.close();
    }
    Ok(true)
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
            let cookies = Arc::new(TauriCookieProvider {
                app: app.handle().clone(),
                cache: Arc::new(CachedCookieJar::default()),
            });
            let auth_host = Arc::new(
                AuthSessionHost::new(cookies).expect("failed to initialize AuthSessionHost"),
            );
            let auth_bridge = Arc::new(TauriPluginAuthBridge {
                app: app.handle().clone(),
                auth_host: auth_host.clone(),
                active_logins: Arc::new(Mutex::new(HashSet::new())),
            });
            let registry = Arc::new(ServiceRegistry::with_bridges(
                sink,
                Arc::new(TauriHostUiBridge),
                auth_bridge,
            ));
            app.manage(AppState {
                registry,
                auth_host,
            });
            // 安全兜底：若前端首帧未在 4s 内回调 win_show_main，仍自动显示主窗口避免不可见
            let fallback_handle = app.handle().clone();
            std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_millis(4000));
                if let Some(win) = fallback_handle.get_webview_window("main") {
                    if !win.is_visible().unwrap_or(true) {
                        let _ = win.show();
                        let _ = win.set_focus();
                    }
                }
            });
            Ok(())
        })
        .on_window_event(|window, event| {
            if let tauri::WindowEvent::DragDrop(ev) = event {
                // wry WebView2 (Windows) 通过 ScreenToClient 返回物理像素，需除以 DPI 缩放换算为 CSS 逻辑像素；
                // wry WKWebView (macOS) 与 WebKitGTK (Linux) 直接返回逻辑像素，无需再除。
                #[cfg(target_os = "windows")]
                let scale = window.scale_factor().unwrap_or(1.0).max(0.1);
                #[cfg(not(target_os = "windows"))]
                let scale = 1.0_f64;
                let label = window.label().to_string();
                let payload = match ev {
                    tauri::DragDropEvent::Enter { paths, position } => serde_json::json!({
                        "type": "enter",
                        "windowLabel": label,
                        "paths": paths.iter().map(|p| p.to_string_lossy().into_owned()).collect::<Vec<_>>(),
                        "x": position.x / scale,
                        "y": position.y / scale
                    }),
                    tauri::DragDropEvent::Over { position } => serde_json::json!({
                        "type": "over",
                        "windowLabel": label,
                        "paths": [],
                        "x": position.x / scale,
                        "y": position.y / scale
                    }),
                    tauri::DragDropEvent::Drop { paths, position } => serde_json::json!({
                        "type": "drop",
                        "windowLabel": label,
                        "paths": paths.iter().map(|p| p.to_string_lossy().into_owned()).collect::<Vec<_>>(),
                        "x": position.x / scale,
                        "y": position.y / scale
                    }),
                    tauri::DragDropEvent::Leave => serde_json::json!({
                        "type": "leave",
                        "windowLabel": label,
                        "paths": [],
                        "x": -1.0,
                        "y": -1.0
                    }),
                    _ => return,
                };
                let _ = window.emit("native:file-drop", payload);
            }
        })
        .invoke_handler(tauri::generate_handler![
            tool_invoke,
            win_show_main,
            win_info,
            win_clipboard_read,
            win_clipboard_write,
            win_tab_window,
            auth_open_login_window,
            auth_proxy_request,
            macro_hud_show,
            macro_hud_hide
        ])
        .run(tauri::generate_context!())
        .expect("error while running DevKit-Rust");
}
