pub mod bridge;
pub mod codec;
pub mod config_store;
pub mod local_terminal;
pub mod logviewer;
pub mod net;
pub mod net_ifaces;
pub mod plugins_service;
pub mod serial;
pub mod settings;
pub mod sftp;
pub mod ssh;
pub mod stub_services;
pub mod term_history;
pub mod tftp;
pub mod updates_service;
pub mod win_native;
#[cfg(windows)]
pub mod win_serial;

use anyhow::{anyhow, Result};
use devkit_plugins::bridge::StreamHub;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use tokio::sync::Mutex;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolInvokeRequest {
    pub tool: String,
    pub action: String,
    pub panel_id: String,
    #[serde(default)]
    pub payload: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolEvent {
    pub tool: String,
    pub panel_id: String,
    #[serde(rename = "type")]
    pub event_type: String,
    pub payload: Value,
}

pub trait EventSink: Send + Sync {
    fn emit(&self, event: ToolEvent);
}

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// 宿主原生 UI 桥接：文件/目录选择器与系统目录打开（在 `src-tauri` 由 `rfd` 与系统命令实现）
pub trait HostUiBridge: Send + Sync {
    fn pick_directory(&self, title: &str) -> BoxFuture<'_, Option<String>>;
    fn pick_file(&self, title: &str, filters: Vec<(String, Vec<String>)>) -> BoxFuture<'_, Option<String>>;
    fn open_path(&self, path: &str) -> Result<()>;
}

pub struct NoopHostUiBridge;

impl HostUiBridge for NoopHostUiBridge {
    fn pick_directory(&self, _title: &str) -> BoxFuture<'_, Option<String>> {
        Box::pin(async { None })
    }
    fn pick_file(&self, _title: &str, _filters: Vec<(String, Vec<String>)>) -> BoxFuture<'_, Option<String>> {
        Box::pin(async { None })
    }
    fn open_path(&self, _path: &str) -> Result<()> {
        Ok(())
    }
}

/// 托管认证桥接：供设备插件（如 `serial-url-relay`）在隔离 WebView 分区完成登录与同源代发请求
pub trait PluginAuthBridge: Send + Sync {
    fn login<'a>(
        &'a self,
        partition_id: &'a str,
        options: Value,
    ) -> BoxFuture<'a, Result<Value>>;

    fn request<'a>(
        &'a self,
        partition_id: &'a str,
        capabilities: &'a std::collections::HashSet<String>,
        options: Value,
    ) -> BoxFuture<'a, Result<Value>>;
}

pub struct NoopPluginAuthBridge;

impl PluginAuthBridge for NoopPluginAuthBridge {
    fn login<'a>(
        &'a self,
        _partition_id: &'a str,
        _options: Value,
    ) -> BoxFuture<'a, Result<Value>> {
        Box::pin(async { Err(anyhow!("当前宿主环境未启用托管认证窗口")) })
    }

    fn request<'a>(
        &'a self,
        _partition_id: &'a str,
        _capabilities: &'a std::collections::HashSet<String>,
        _options: Value,
    ) -> BoxFuture<'a, Result<Value>> {
        Box::pin(async { Err(anyhow!("当前宿主环境未启用托管认证代发")) })
    }
}

pub trait ToolService: Send + Sync {
    fn invoke<'a>(
        &'a self,
        panel_id: &'a str,
        action: &'a str,
        payload: Value,
    ) -> BoxFuture<'a, Result<Value>>;

    fn dispose<'a>(&'a self, _panel_id: &'a str) -> BoxFuture<'a, Result<()>> {
        Box::pin(async { Ok(()) })
    }
}

pub struct ServiceRegistry {
    services: HashMap<String, Arc<dyn ToolService>>,
}

impl ServiceRegistry {
    pub fn new(sink: Arc<dyn EventSink>) -> Self {
        Self::with_ui(sink, Arc::new(NoopHostUiBridge))
    }

    pub fn with_ui(sink: Arc<dyn EventSink>, ui: Arc<dyn HostUiBridge>) -> Self {
        Self::with_bridges(sink, ui, Arc::new(NoopPluginAuthBridge))
    }

    pub fn with_bridges(
        sink: Arc<dyn EventSink>,
        ui: Arc<dyn HostUiBridge>,
        auth: Arc<dyn PluginAuthBridge>,
    ) -> Self {
        let store = Arc::new(config_store::ConfigStore::default_location());
        let stream_hub = Arc::new(Mutex::new(StreamHub::new()));
        let mut services: HashMap<String, Arc<dyn ToolService>> = HashMap::new();
        services.insert("settings".into(), Arc::new(settings::SettingsService::new(store.clone())));
        services.insert("codec".into(), Arc::new(codec::CodecService));
        services.insert(
            "local-terminal".into(),
            Arc::new(local_terminal::LocalTerminalService::new(
                sink.clone(),
                store.clone(),
                ui.clone(),
            )),
        );
        services.insert(
            "serial".into(),
            Arc::new(serial::SerialService::new(
                sink.clone(),
                store.clone(),
                ui.clone(),
                stream_hub.clone(),
            )),
        );
        services.insert(
            "logviewer".into(),
            Arc::new(logviewer::LogViewerService::new(
                sink.clone(),
                store.clone(),
                ui.clone(),
            )),
        );
        services.insert(
            "net".into(),
            Arc::new(net::NetService::new(
                sink.clone(),
                store.clone(),
                stream_hub.clone(),
            )),
        );
        services.insert(
            "tftp".into(),
            Arc::new(tftp::TftpService::new(sink.clone(), store.clone(), ui.clone())),
        );
        services.insert(
            "bridge".into(),
            Arc::new(bridge::BridgeService::new(sink.clone(), store.clone())),
        );
        services.insert(
            "ssh".into(),
            Arc::new(ssh::SshService::new(
                sink.clone(),
                store.clone(),
                ui.clone(),
                stream_hub.clone(),
            )),
        );
        services.insert(
            "sftp".into(),
            Arc::new(sftp::SftpService::new(
                sink.clone(),
                store.clone(),
                ui.clone(),
            )),
        );
        #[cfg(windows)]
        {
            services.insert(
                "input".into(),
                Arc::new(win_native::InputService::new(sink.clone())),
            );
            services.insert("color".into(), Arc::new(win_native::ColorService));
            services.insert(
                "macro".into(),
                Arc::new(win_native::MacroService::new(
                    sink.clone(),
                    store.clone(),
                    ui.clone(),
                )),
            );
        }
        services.insert(
            "quickcmds".into(),
            Arc::new(stub_services::QuickCmdsService::new(store.clone(), ui.clone())),
        );
        services.insert(
            "diff".into(),
            Arc::new(stub_services::DiffService::new(ui.clone())),
        );
        services.insert(
            "plugins".into(),
            Arc::new(plugins_service::PluginsService::with_auth(
                sink.clone(),
                store.clone(),
                ui.clone(),
                stream_hub,
                auth,
            )),
        );
        services.insert(
            "app-updates".into(),
            Arc::new(updates_service::AppUpdatesService::new(sink, store, ui)),
        );
        Self { services }
    }

    pub async fn invoke(&self, req: ToolInvokeRequest) -> Result<Value> {
        let Some(service) = self.services.get(&req.tool) else {
            if req.action == "dispose" {
                return Ok(Value::Bool(true));
            }
            return Err(anyhow!("未知工具服务: {}", req.tool));
        };
        if req.action == "dispose" {
            if req.tool == "app-updates" {
                return Err(anyhow!("无法从面板关闭应用更新服务"));
            }
            service.dispose(&req.panel_id).await?;
            return Ok(Value::Bool(true));
        }
        service.invoke(&req.panel_id, &req.action, req.payload).await
    }

    pub async fn dispose_all(&self) {
        for service in self.services.values() {
            let _ = service.dispose("*").await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    struct NoopSink;
    impl EventSink for NoopSink {
        fn emit(&self, _event: ToolEvent) {}
    }

    #[tokio::test]
    async fn routes_mvp_services_end_to_end() {
        let reg = ServiceRegistry::new(Arc::new(NoopSink));

        let gbk = reg
            .invoke(ToolInvokeRequest {
                tool: "codec".into(),
                action: "gbk:encode".into(),
                panel_id: "p1".into(),
                payload: json!({ "text": "中文" }),
            })
            .await
            .unwrap();
        assert_eq!(gbk["bytes"], 4);

        let diff = reg
            .invoke(ToolInvokeRequest {
                tool: "diff".into(),
                action: "text".into(),
                panel_id: "p2".into(),
                payload: json!({ "left": "a\nb\n", "right": "a\nc\n" }),
            })
            .await
            .unwrap();
        assert_eq!(diff["added"], 1);
        assert_eq!(diff["removed"], 1);

        let term = reg
            .invoke(ToolInvokeRequest {
                tool: "local-terminal".into(),
                action: "attach".into(),
                panel_id: "t1".into(),
                payload: Value::Null,
            })
            .await
            .unwrap();
        assert!(term["profiles"].is_array());

        // Settings appearance + locale roundtrip
        let ap = reg
            .invoke(ToolInvokeRequest {
                tool: "settings".into(),
                action: "appearance:set".into(),
                panel_id: "s1".into(),
                payload: json!({ "uiTheme": "light", "terminalTheme": "devkit-light", "followSystem": true }),
            })
            .await
            .unwrap();
        assert_eq!(ap["uiTheme"], "light");
        let loc = reg
            .invoke(ToolInvokeRequest {
                tool: "settings".into(),
                action: "locale:set".into(),
                panel_id: "s1".into(),
                payload: json!({ "language": "en" }),
            })
            .await
            .unwrap();
        assert_eq!(loc, json!("en"));

        // Diff UI contract: diff:text, diff:hex, read/write/stat, folder:scan & folder:sync
        let td = reg
            .invoke(ToolInvokeRequest {
                tool: "diff".into(),
                action: "diff:text".into(),
                panel_id: "__diff__".into(),
                payload: json!({
                    "a": ["line1", "line2", "only_left"],
                    "b": ["line1", "LINE2"],
                    "opts": { "ignoreCase": true, "ignoreSpace": false }
                }),
            })
            .await
            .unwrap();
        assert_eq!(td["same"], 1);
        assert_eq!(td["minor"], 1);
        assert_eq!(td["del"], 1);

        let hd = reg
            .invoke(ToolInvokeRequest {
                tool: "diff".into(),
                action: "diff:hex".into(),
                panel_id: "__diff__".into(),
                payload: json!({ "leftHex": "DE AD BE EF", "rightHex": "DE AD 00 EF" }),
            })
            .await
            .unwrap();
        assert_eq!(hd["diffCount"], 1);
        assert_eq!(hd["identical"], false);

        let tmp = std::env::temp_dir().join(format!("devkit_diff_e2e_{}", std::process::id()));
        let left_dir = tmp.join("left");
        let right_dir = tmp.join("right");
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&left_dir).unwrap();
        std::fs::create_dir_all(&right_dir).unwrap();
        std::fs::write(left_dir.join("a.txt"), "hello").unwrap();
        std::fs::write(right_dir.join("a.txt"), "hello").unwrap();
        std::fs::write(left_dir.join("only_l.txt"), "from left").unwrap();

        let scan = reg
            .invoke(ToolInvokeRequest {
                tool: "diff".into(),
                action: "folder:scan".into(),
                panel_id: "__diff__".into(),
                payload: json!({ "left": left_dir.to_string_lossy(), "right": right_dir.to_string_lossy(), "filter": {} }),
            })
            .await
            .unwrap();
        assert_eq!(scan["ok"], true);
        assert_eq!(scan["counts"]["identical"], 1);
        assert_eq!(scan["counts"]["only-left"], 1);

        let sync = reg
            .invoke(ToolInvokeRequest {
                tool: "diff".into(),
                action: "folder:sync".into(),
                panel_id: "__diff__".into(),
                payload: json!({
                    "dir": "left-to-right",
                    "op": "copy",
                    "rel": "only_l.txt",
                    "left": left_dir.to_string_lossy(),
                    "right": right_dir.to_string_lossy()
                }),
            })
            .await
            .unwrap();
        assert_eq!(sync["ok"], true);
        assert_eq!(std::fs::read_to_string(right_dir.join("only_l.txt")).unwrap(), "from left");
        let _ = std::fs::remove_dir_all(&tmp);

        // Bridge UI contract: attach, list, list-ips, start/stop with cid
        let br = reg
            .invoke(ToolInvokeRequest {
                tool: "bridge".into(),
                action: "attach".into(),
                panel_id: "b1".into(),
                payload: Value::Null,
            })
            .await
            .unwrap();
        assert_eq!(br["identity"]["channels"].as_array().unwrap().len(), 8);
        let br_ips = reg
            .invoke(ToolInvokeRequest {
                tool: "bridge".into(),
                action: "list-ips".into(),
                panel_id: "b1".into(),
                payload: Value::Null,
            })
            .await
            .unwrap();
        assert!(br_ips["ips"].is_array());

        // TFTP UI contract: config:get, list-ips
        let tf_cfg = reg
            .invoke(ToolInvokeRequest {
                tool: "tftp".into(),
                action: "config:get".into(),
                panel_id: "tf1".into(),
                payload: Value::Null,
            })
            .await
            .unwrap();
        assert!(tf_cfg["port"].is_u64());
        let tf_ips = reg
            .invoke(ToolInvokeRequest {
                tool: "tftp".into(),
                action: "list-ips".into(),
                panel_id: "tf1".into(),
                payload: Value::Null,
            })
            .await
            .unwrap();
        assert!(tf_ips["ips"].is_array());

        // Net UI contract: attach returns normalized { config: { last } }
        let net_cfg = reg
            .invoke(ToolInvokeRequest {
                tool: "net".into(),
                action: "attach".into(),
                panel_id: "n1".into(),
                payload: Value::Null,
            })
            .await
            .unwrap();
        assert!(net_cfg["config"]["last"].is_object());

        let ports = reg
            .invoke(ToolInvokeRequest {
                tool: "serial".into(),
                action: "list".into(),
                panel_id: "s1".into(),
                payload: Value::Null,
            })
            .await
            .unwrap();
        assert!(ports.is_array());

        let snap = reg
            .invoke(ToolInvokeRequest {
                tool: "plugins".into(),
                action: "snapshot".into(),
                panel_id: "app".into(),
                payload: Value::Null,
            })
            .await
            .unwrap();
        assert_eq!(snap["ok"], true);
        assert!(snap["statuses"].is_array());

        let upd = reg
            .invoke(ToolInvokeRequest {
                tool: "app-updates".into(),
                action: "state".into(),
                panel_id: "app".into(),
                payload: Value::Null,
            })
            .await
            .unwrap();
        assert_eq!(upd["phase"], "idle");

        let disposed = reg
            .invoke(ToolInvokeRequest {
                tool: "calc".into(),
                action: "dispose".into(),
                panel_id: "c1".into(),
                payload: Value::Null,
            })
            .await
            .unwrap();
        assert_eq!(disposed, Value::Bool(true));
    }
}
