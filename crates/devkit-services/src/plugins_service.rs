use crate::config_store::ConfigStore;
use crate::{BoxFuture, EventSink, HostUiBridge, ToolEvent, ToolService};
use anyhow::{anyhow, Result};
use devkit_core::plugin_contract::{validate_manifest_v2, PluginManifestV2};
use devkit_plugins::bridge::{StreamHub, Transport};
use devkit_plugins::runtime::{PluginRuntime, RQuickJsRuntime};
use devkit_plugins::sources::{
    evaluate_source_entry, InstallPolicyVerdict, PluginDevWatcher, SourceEntryV2,
};
use devkit_plugins::PluginSnapshot;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InstalledPluginRecord {
    pub manifest: PluginManifestV2,
    pub root_dir: String,
    pub source_label: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginInstanceRecord {
    pub id: String,
    pub plugin_id: String,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub name: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub auto_enabled: bool,
    #[serde(default)]
    pub config: Value,
}

fn default_true() -> bool {
    true
}

impl InstalledPluginRecord {
    fn to_descriptor_value(&self) -> Value {
        let mut obj = serde_json::to_value(&self.manifest).unwrap_or_else(|_| json!({}));
        if let Some(map) = obj.as_object_mut() {
            map.insert("rootDir".into(), Value::String(self.root_dir.clone()));
            map.insert("sourceLabel".into(), Value::String(self.source_label.clone()));
            map.entry("actions".to_string()).or_insert_with(|| json!([]));
            map.entry("configSchema".to_string()).or_insert_with(|| json!([]));
        }
        obj
    }
}

struct ActiveBinding {
    instance_id: String,
    plugin_id: String,
    transport: Transport,
    panel_id: String,
    connection_id: u64,
    runtime: RQuickJsRuntime,
}

pub struct PluginsService {
    sink: Arc<dyn EventSink>,
    store: Arc<ConfigStore>,
    ui: Arc<dyn HostUiBridge>,
    host_version: String,
    stream_hub: Arc<Mutex<StreamHub>>,
    bindings: Mutex<HashMap<String, ActiveBinding>>,
    watchers: Mutex<HashMap<String, PluginDevWatcher>>,
    logs: Mutex<Vec<Value>>,
}

impl PluginsService {
    pub fn new(
        sink: Arc<dyn EventSink>,
        store: Arc<ConfigStore>,
        ui: Arc<dyn HostUiBridge>,
        stream_hub: Arc<Mutex<StreamHub>>,
    ) -> Self {
        Self {
            sink,
            store,
            ui,
            host_version: env!("CARGO_PKG_VERSION").to_string(),
            stream_hub,
            bindings: Mutex::new(HashMap::new()),
            watchers: Mutex::new(HashMap::new()),
            logs: Mutex::new(Vec::new()),
        }
    }

    async fn load_plugins(&self) -> Vec<InstalledPluginRecord> {
        let val = self.store.get_section("installedPlugins", json!([])).await;
        serde_json::from_value(val).unwrap_or_default()
    }

    async fn save_plugins(&self, list: &[InstalledPluginRecord]) -> Result<()> {
        self.store
            .set_section("installedPlugins", serde_json::to_value(list)?)
            .await
    }

    async fn load_instances(&self) -> Vec<PluginInstanceRecord> {
        let val = self.store.get_section("pluginInstances", json!([])).await;
        serde_json::from_value(val).unwrap_or_default()
    }

    async fn save_instances(&self, list: &[PluginInstanceRecord]) -> Result<()> {
        self.store
            .set_section("pluginInstances", serde_json::to_value(list)?)
            .await
    }

    async fn append_log(&self, instance_id: &str, level: &str, message: &str) {
        let entry = json!({
            "instanceId": instance_id,
            "level": level,
            "message": message,
            "ts": std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0)
        });
        {
            let mut guard = self.logs.lock().await;
            guard.push(entry.clone());
            if guard.len() > 300 {
                let drop_n = guard.len() - 300;
                guard.drain(..drop_n);
            }
        }
        self.sink.emit(ToolEvent {
            tool: "plugins".into(),
            panel_id: "plugin-catalog".into(),
            event_type: "log".into(),
            payload: entry,
        });
    }

    fn emit_status(&self, instance_id: &str, state: &str, panel_id: Option<&str>, error: Option<&str>) {
        self.sink.emit(ToolEvent {
            tool: "plugins".into(),
            panel_id: "plugin-catalog".into(),
            event_type: "status".into(),
            payload: json!({
                "instanceId": instance_id,
                "state": state,
                "panelId": panel_id,
                "error": error
            }),
        });
    }

    async fn install_dir(&self, dir_path: &str) -> Result<Value> {
        let root = Path::new(dir_path);
        let manifest_path = root.join("manifest.json");
        let raw = tokio::fs::read_to_string(&manifest_path)
            .await
            .map_err(|_| anyhow!("插件目录缺少 manifest.json: {}", manifest_path.display()))?;
        let manifest: PluginManifestV2 =
            serde_json::from_str(&raw).map_err(|e| anyhow!("manifest.json 格式无效: {e}"))?;
        validate_manifest_v2(&manifest, &self.host_version).map_err(|e| anyhow!(e))?;

        let entry_path = root.join(&manifest.entry);
        if !entry_path.is_file() {
            return Err(anyhow!("插件入口文件不存在: {}", entry_path.display()));
        }

        let mut list = self.load_plugins().await;
        list.retain(|p| p.manifest.id != manifest.id);
        let record = InstalledPluginRecord {
            manifest: manifest.clone(),
            root_dir: root.to_string_lossy().into_owned(),
            source_label: "local-dir".into(),
        };
        list.push(record.clone());
        self.save_plugins(&list).await?;

        Ok(json!({ "ok": true, "plugin": record.to_descriptor_value() }))
    }

    async fn bind_instance(&self, instance_id: &str, transport_str: &str, panel_id: &str) -> Result<Value> {
        let transport = match transport_str {
            "serial" => Transport::Serial,
            "ssh" => Transport::Ssh,
            "net" => Transport::Net,
            "pty" => Transport::Pty,
            other => return Err(anyhow!("不支持的传输类型: {other}")),
        };
        let instances = self.load_instances().await;
        let inst = instances
            .iter()
            .find(|i| i.id == instance_id)
            .ok_or_else(|| anyhow!("未找到插件配置实例: {instance_id}"))?;
        if !inst.enabled {
            return Err(anyhow!("插件配置实例已禁用"));
        }

        let plugins = self.load_plugins().await;
        let plugin = plugins
            .iter()
            .find(|p| p.manifest.id == inst.plugin_id)
            .ok_or_else(|| anyhow!("未找到已安装插件: {}", inst.plugin_id))?;
        if !plugin.manifest.transports.is_empty()
            && !plugin
                .manifest
                .transports
                .iter()
                .any(|t| t == transport_str)
        {
            return Err(anyhow!(
                "插件 {} 不支持 {} 传输",
                plugin.manifest.id,
                transport_str
            ));
        }

        let entry_file = PathBuf::from(&plugin.root_dir).join(&plugin.manifest.entry);
        let source = tokio::fs::read_to_string(&entry_file).await?;
        let mut runtime = RQuickJsRuntime::new()?;
        runtime.load_source(&source)?;

        let connection_id = {
            let mut hub = self.stream_hub.lock().await;
            hub.on_connected(transport, panel_id)
        };

        for log in runtime.drain_logs() {
            self.append_log(instance_id, &log.level, &log.message).await;
        }

        self.bindings.lock().await.insert(
            instance_id.to_string(),
            ActiveBinding {
                instance_id: instance_id.to_string(),
                plugin_id: plugin.manifest.id.clone(),
                transport,
                panel_id: panel_id.to_string(),
                connection_id,
                runtime,
            },
        );
        self.emit_status(instance_id, "running", Some(panel_id), None);
        Ok(json!({ "ok": true, "instanceId": instance_id, "connectionId": connection_id }))
    }

    async fn run_action(&self, instance_id: &str, action_id: &str, args: Value, timeout_ms: u64) -> Result<Value> {
        let timeout = Duration::from_millis(timeout_ms.clamp(50, 30_000));
        let mut map = self.bindings.lock().await;
        let binding = map
            .get_mut(instance_id)
            .ok_or_else(|| anyhow!("插件实例尚未绑定到活跃会话: {instance_id}"))?;

        let result = binding.runtime.invoke_action(action_id, args, timeout);
        let logs = binding.runtime.drain_logs();
        let panel_id = binding.panel_id.clone();
        drop(map);

        for log in logs {
            self.append_log(instance_id, &log.level, &log.message).await;
        }

        match result {
            Ok(val) => Ok(json!({ "ok": true, "result": val })),
            Err(err) => {
                let msg = err.to_string();
                self.append_log(instance_id, "error", &msg).await;
                self.emit_status(instance_id, "error", Some(&panel_id), Some(&msg));
                Ok(json!({ "ok": false, "error": msg }))
            }
        }
    }
}

impl ToolService for PluginsService {
    fn invoke<'a>(
        &'a self,
        panel_id: &'a str,
        action: &'a str,
        payload: Value,
    ) -> BoxFuture<'a, Result<Value>> {
        Box::pin(async move {
            match action {
                "snapshot" | "list" | "status" | "instance:list" => {
                    let plugins = self.load_plugins().await;
                    let instances = self.load_instances().await;
                    let sources = self.store.get_section("pluginSources", json!([])).await;
                    let statuses: Vec<Value> = self
                        .bindings
                        .lock()
                        .await
                        .values()
                        .map(|b| {
                            json!({
                                "instanceId": b.instance_id,
                                "pluginId": b.plugin_id,
                                "transport": b.transport,
                                "panelId": b.panel_id,
                                "connectionId": b.connection_id,
                                "bound": true,
                                "state": "running"
                            })
                        })
                        .collect();
                    let logs = self.logs.lock().await.clone();
                    let snap = PluginSnapshot {
                        ok: true,
                        host_version: self.host_version.clone(),
                        plugins: plugins.into_iter().map(|p| p.to_descriptor_value()).collect(),
                        instances: instances
                            .into_iter()
                            .filter_map(|i| serde_json::to_value(i).ok())
                            .collect(),
                        statuses,
                        logs,
                        sources: sources.as_array().cloned().unwrap_or_default(),
                    };
                    Ok(serde_json::to_value(snap)?)
                }
                "install:file" => {
                    let picked = self
                        .ui
                        .pick_file(
                            "选择插件 manifest.json 文件",
                            vec![("Plugin Manifest".into(), vec!["json".into()])],
                        )
                        .await;
                    let Some(file_path) = picked else {
                        return Ok(json!({ "ok": false, "code": "CANCELLED" }));
                    };
                    let dir = Path::new(&file_path)
                        .parent()
                        .map(|p| p.to_string_lossy().into_owned())
                        .unwrap_or(file_path);
                    self.install_dir(&dir).await
                }
                "install:dir" => {
                    let dir = payload
                        .get("dir")
                        .and_then(Value::as_str)
                        .ok_or_else(|| anyhow!("缺少插件目录路径"))?;
                    self.install_dir(dir).await
                }
                "uninstall" | "remove" => {
                    let plugin_id = payload
                        .get("pluginId")
                        .and_then(Value::as_str)
                        .ok_or_else(|| anyhow!("缺少 pluginId"))?;
                    let mut plugins = self.load_plugins().await;
                    plugins.retain(|p| p.manifest.id != plugin_id);
                    self.save_plugins(&plugins).await?;
                    let mut instances = self.load_instances().await;
                    let removed_ids: Vec<String> = instances
                        .iter()
                        .filter(|i| i.plugin_id == plugin_id)
                        .map(|i| i.id.clone())
                        .collect();
                    instances.retain(|i| i.plugin_id != plugin_id);
                    self.save_instances(&instances).await?;
                    let mut bindings = self.bindings.lock().await;
                    for id in removed_ids {
                        bindings.remove(&id);
                    }
                    Ok(json!({ "ok": true }))
                }
                "instance:save" => {
                    let inner = payload.get("instance").cloned().unwrap_or(payload);
                    let plugin_id = inner
                        .get("pluginId")
                        .and_then(Value::as_str)
                        .ok_or_else(|| anyhow!("缺少 pluginId"))?
                        .to_string();
                    let id = inner
                        .get("id")
                        .and_then(Value::as_str)
                        .filter(|s| !s.trim().is_empty())
                        .map(ToOwned::to_owned)
                        .unwrap_or_else(|| {
                            let ts = std::time::SystemTime::now()
                                .duration_since(std::time::UNIX_EPOCH)
                                .map(|d| d.as_millis())
                                .unwrap_or(0);
                            format!("inst-{ts}")
                        });
                    let label = inner
                        .get("label")
                        .or_else(|| inner.get("name"))
                        .and_then(Value::as_str)
                        .unwrap_or(&plugin_id)
                        .to_string();
                    let rec = PluginInstanceRecord {
                        id,
                        plugin_id,
                        label: label.clone(),
                        name: label,
                        enabled: inner.get("enabled").and_then(Value::as_bool).unwrap_or(true),
                        auto_enabled: inner
                            .get("autoEnabled")
                            .and_then(Value::as_bool)
                            .unwrap_or(false),
                        config: inner.get("config").cloned().unwrap_or_else(|| json!({})),
                    };
                    let mut list = self.load_instances().await;
                    list.retain(|i| i.id != rec.id);
                    list.push(rec.clone());
                    self.save_instances(&list).await?;
                    Ok(json!({ "ok": true, "instance": rec }))
                }
                "instance:delete" => {
                    let id = payload
                        .get("instanceId")
                        .or_else(|| payload.get("id"))
                        .and_then(Value::as_str)
                        .ok_or_else(|| anyhow!("缺少实例 id"))?;
                    let mut list = self.load_instances().await;
                    list.retain(|i| i.id != id);
                    self.save_instances(&list).await?;
                    self.bindings.lock().await.remove(id);
                    Ok(json!({ "ok": true }))
                }
                "bind" | "retry" => {
                    let instance_id = payload
                        .get("instanceId")
                        .and_then(Value::as_str)
                        .ok_or_else(|| anyhow!("缺少 instanceId"))?;
                    let transport = payload
                        .get("transport")
                        .and_then(Value::as_str)
                        .unwrap_or("serial");
                    let target_panel = payload
                        .get("panelId")
                        .and_then(Value::as_str)
                        .unwrap_or(panel_id);
                    self.bind_instance(instance_id, transport, target_panel).await
                }
                "unbind" | "stop" => {
                    let instance_id = payload
                        .get("instanceId")
                        .and_then(Value::as_str)
                        .ok_or_else(|| anyhow!("缺少 instanceId"))?;
                    if let Some(b) = self.bindings.lock().await.remove(instance_id) {
                        self.stream_hub
                            .lock()
                            .await
                            .on_disconnected(b.transport, &b.panel_id);
                    }
                    self.emit_status(instance_id, "stopped", None, None);
                    Ok(json!({ "ok": true }))
                }
                "action:run" | "run" => {
                    let instance_id = payload
                        .get("instanceId")
                        .and_then(Value::as_str)
                        .ok_or_else(|| anyhow!("缺少 instanceId"))?;
                    let action_id = payload
                        .get("actionId")
                        .and_then(Value::as_str)
                        .ok_or_else(|| anyhow!("缺少 actionId"))?;
                    let args = payload.get("args").cloned().unwrap_or(Value::Null);
                    let timeout_ms = payload
                        .get("timeoutMs")
                        .and_then(Value::as_u64)
                        .unwrap_or(5_000);
                    self.run_action(instance_id, action_id, args, timeout_ms).await
                }
                "watch:start" => {
                    let plugin_id = payload
                        .get("pluginId")
                        .and_then(Value::as_str)
                        .ok_or_else(|| anyhow!("缺少 pluginId"))?
                        .to_string();
                    let dir = payload
                        .get("dir")
                        .and_then(Value::as_str)
                        .ok_or_else(|| anyhow!("缺少监听目录"))?;
                    let sink = self.sink.clone();
                    let pid_for_cb = plugin_id.clone();
                    let watcher = PluginDevWatcher::watch_dir(
                        Path::new(dir),
                        Duration::from_millis(300),
                        move || {
                            sink.emit(ToolEvent {
                                tool: "plugins".into(),
                                panel_id: "plugin-catalog".into(),
                                event_type: "dev-reload".into(),
                                payload: json!({ "pluginId": pid_for_cb }),
                            });
                        },
                    )?;
                    self.watchers.lock().await.insert(plugin_id, watcher);
                    Ok(json!({ "ok": true }))
                }
                "watch:stop" => {
                    let plugin_id = payload
                        .get("pluginId")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    self.watchers.lock().await.remove(plugin_id);
                    Ok(json!({ "ok": true }))
                }
                "sources:list" => {
                    let sources = self.store.get_section("pluginSources", json!([])).await;
                    Ok(json!({
                        "ok": true,
                        "hostVersion": self.host_version,
                        "sources": sources
                    }))
                }
                "sources:add" => {
                    let name = payload
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .trim();
                    let url = payload
                        .get("url")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .trim();
                    if name.is_empty() || url.is_empty() {
                        return Ok(json!({ "ok": false, "error": "扩展源名称与地址不能为空" }));
                    }
                    let mut list = self
                        .store
                        .get_section("pluginSources", json!([]))
                        .await
                        .as_array()
                        .cloned()
                        .unwrap_or_default();
                    let ts = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_millis())
                        .unwrap_or(0);
                    list.push(json!({
                        "id": format!("src-{ts}"),
                        "name": name,
                        "url": url,
                        "official": false,
                        "enabled": true,
                        "entries": []
                    }));
                    self.store
                        .set_section("pluginSources", Value::Array(list.clone()))
                        .await?;
                    Ok(json!({
                        "ok": true,
                        "hostVersion": self.host_version,
                        "sources": list
                    }))
                }
                "sources:toggle" => {
                    let id = payload.get("id").and_then(Value::as_str).unwrap_or("");
                    let enabled = payload.get("enabled").and_then(Value::as_bool).unwrap_or(true);
                    let mut list = self
                        .store
                        .get_section("pluginSources", json!([]))
                        .await
                        .as_array()
                        .cloned()
                        .unwrap_or_default();
                    for s in &mut list {
                        if s.get("id").and_then(Value::as_str) == Some(id) {
                            if let Some(m) = s.as_object_mut() {
                                m.insert("enabled".into(), Value::Bool(enabled));
                            }
                        }
                    }
                    self.store
                        .set_section("pluginSources", Value::Array(list.clone()))
                        .await?;
                    Ok(json!({
                        "ok": true,
                        "hostVersion": self.host_version,
                        "sources": list
                    }))
                }
                "sources:remove" => {
                    let id = payload.get("id").and_then(Value::as_str).unwrap_or("");
                    let mut list = self
                        .store
                        .get_section("pluginSources", json!([]))
                        .await
                        .as_array()
                        .cloned()
                        .unwrap_or_default();
                    list.retain(|s| s.get("id").and_then(Value::as_str) != Some(id));
                    self.store
                        .set_section("pluginSources", Value::Array(list.clone()))
                        .await?;
                    Ok(json!({
                        "ok": true,
                        "hostVersion": self.host_version,
                        "sources": list
                    }))
                }
                "sources:refresh" => {
                    let sources = self.store.get_section("pluginSources", json!([])).await;
                    Ok(json!({
                        "ok": true,
                        "hostVersion": self.host_version,
                        "sources": sources
                    }))
                }
                "sources:evaluate" => {
                    let entry: SourceEntryV2 = serde_json::from_value(payload)?;
                    match evaluate_source_entry(&entry, &self.host_version) {
                        InstallPolicyVerdict::Allowed { deprecated } => {
                            Ok(json!({ "ok": true, "allowed": true, "deprecated": deprecated }))
                        }
                        InstallPolicyVerdict::Blocked(reason) => {
                            Ok(json!({ "ok": true, "allowed": false, "reason": reason }))
                        }
                    }
                }
                _ => Ok(json!({ "ok": true })),
            }
        })
    }

    fn dispose<'a>(&'a self, panel_id: &'a str) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let mut bindings = self.bindings.lock().await;
            if panel_id == "*" {
                bindings.clear();
                self.watchers.lock().await.clear();
            } else {
                bindings.retain(|_, b| b.panel_id != panel_id);
            }
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct NoopSink;
    impl EventSink for NoopSink {
        fn emit(&self, _event: ToolEvent) {}
    }

    #[tokio::test]
    async fn full_plugin_lifecycle_install_bind_run_and_timeout_isolation() {
        let root = std::env::temp_dir().join(format!("devkit_plugin_e2e_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let pdir = root.join("demo-plugin");
        std::fs::create_dir_all(&pdir).unwrap();
        std::fs::write(
            pdir.join("manifest.json"),
            r#"{"id":"demo","name":"Demo","version":"1.0.0","apiVersion":2,"minHostVersion":"0.1.0","entry":"index.js","transports":["serial"],"capabilities":["stream.read"]}"#,
        )
        .unwrap();
        std::fs::write(
            pdir.join("index.js"),
            r#"
            devkit.registerAction("sum", (a) => ({ total: a.x + a.y }));
            devkit.registerAction("loop", () => { while (true) {} });
            "#,
        )
        .unwrap();

        let store = Arc::new(ConfigStore::new(root.join("config.json")));
        let hub = Arc::new(Mutex::new(StreamHub::new()));
        let svc = PluginsService::new(
            Arc::new(NoopSink),
            store,
            Arc::new(crate::NoopHostUiBridge),
            hub,
        );

        let installed = svc
            .invoke("app", "install:dir", json!({ "dir": pdir.to_string_lossy() }))
            .await
            .unwrap();
        assert_eq!(installed["ok"], true);

        svc.invoke(
            "app",
            "instance:save",
            json!({ "id": "inst-1", "pluginId": "demo", "name": "Demo #1", "enabled": true, "config": {} }),
        )
        .await
        .unwrap();

        let bound = svc
            .invoke(
                "serial-1",
                "bind",
                json!({ "instanceId": "inst-1", "transport": "serial", "panelId": "serial-1" }),
            )
            .await
            .unwrap();
        assert_eq!(bound["ok"], true);

        let status_res = svc.invoke("serial-1", "status", Value::Null).await.unwrap();
        assert_eq!(status_res["ok"], true);
        assert_eq!(status_res["statuses"].as_array().unwrap().len(), 1);
        let inst_res = svc
            .invoke("serial-1", "instance:list", Value::Null)
            .await
            .unwrap();
        assert_eq!(inst_res["ok"], true);
        assert_eq!(inst_res["instances"].as_array().unwrap().len(), 1);

        let sum = svc
            .invoke(
                "serial-1",
                "action:run",
                json!({ "instanceId": "inst-1", "actionId": "sum", "args": { "x": 19, "y": 23 } }),
            )
            .await
            .unwrap();
        assert_eq!(sum["ok"], true);
        assert_eq!(sum["result"]["total"], 42);

        // 超时死循环安全中断并返回错误，不崩溃宿主
        let timeout_res = svc
            .invoke(
                "serial-1",
                "action:run",
                json!({ "instanceId": "inst-1", "actionId": "loop", "timeoutMs": 60 }),
            )
            .await
            .unwrap();
        assert_eq!(timeout_res["ok"], false);

        svc.dispose("*").await.unwrap();
        let _ = std::fs::remove_dir_all(&root);
    }
}
