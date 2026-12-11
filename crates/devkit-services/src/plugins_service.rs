use crate::config_store::ConfigStore;
use crate::{BoxFuture, EventSink, HostUiBridge, NoopPluginAuthBridge, PluginAuthBridge, ToolEvent, ToolService};
use anyhow::{anyhow, Result};
use devkit_core::plugin_contract::{
    is_safe_relative_entry, validate_manifest_v2, PluginManifestV2,
};
use devkit_plugins::bridge::{StreamHub, Transport};
use devkit_plugins::runtime::{
    AsyncPluginHost, AsyncPluginLaunch, HostPluginOutput, HostRpcRequest,
};
use devkit_plugins::sources::{
    evaluate_source_entry, fetch_https_bounded, parse_source_index_v2, validate_https_url,
    verify_package_sha256, InstallPolicyVerdict, PluginDevWatcher, PluginSourceRecord,
    SourceEntryV2, MAX_PLUGIN_PACKAGE_BYTES, MAX_SOURCE_INDEX_BYTES, OFFICIAL_PLUGIN_SOURCE_ID,
    OFFICIAL_PLUGIN_SOURCE_URL,
};
use devkit_plugins::PluginSnapshot;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::{mpsc as tokio_mpsc, Mutex};
use tokio::task::JoinHandle;

/// 插件 API v2 宿主兼容版本号（对齐 DevKit 0.3.x 插件协议基线，避免 Rust 重写 0.1.0-beta.x 误拦官方 v2 插件）
pub const PLUGIN_HOST_COMPAT_VERSION: &str = "0.3.4";

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginInstallSource {
    pub name: String,
    pub url: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InstalledPluginRecord {
    pub manifest: PluginManifestV2,
    pub root_dir: String,
    #[serde(default)]
    pub source_label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub install_source: Option<PluginInstallSource>,
    #[serde(default)]
    pub managed: bool,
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
    #[serde(default = "default_config_version")]
    pub config_version: u32,
}

fn default_true() -> bool {
    true
}

fn default_config_version() -> u32 {
    2
}

impl InstalledPluginRecord {
    fn to_descriptor_value(&self) -> Value {
        let mut obj = serde_json::to_value(&self.manifest).unwrap_or_else(|_| json!({}));
        if let Some(map) = obj.as_object_mut() {
            map.insert("builtin".into(), Value::Bool(false));
            map.insert("rootDir".into(), Value::String(self.root_dir.clone()));
            map.insert("path".into(), Value::String(self.root_dir.clone()));
            map.insert("sourceLabel".into(), Value::String(self.source_label.clone()));
            if let Some(src) = &self.install_source {
                if let Ok(v) = serde_json::to_value(src) {
                    map.insert("installSource".into(), v);
                }
            }
            map.entry("actions".to_string()).or_insert_with(|| json!([]));
            map.entry("configSchema".to_string())
                .or_insert_with(|| json!({ "type": "object", "properties": {} }));
            map.entry("transports".to_string()).or_insert_with(|| json!([]));
            map.entry("capabilities".to_string()).or_insert_with(|| json!([]));
        }
        obj
    }
}

/// 对齐原版 DevKit `applyDefaults`：根据插件 `manifest.configSchema` 递归补全顶层、嵌套对象与对象数组项的默认值
fn apply_schema_defaults(value: Value, schema: &Value) -> Value {
    let Some(props) = schema.get("properties").and_then(Value::as_object) else {
        return value;
    };
    let mut out = match value {
        Value::Object(map) => map,
        other => return other,
    };
    for (key, child_schema) in props {
        if !out.contains_key(key) {
            if let Some(default_val) = child_schema.get("default") {
                out.insert(key.clone(), default_val.clone());
            }
        }
        if let Some(current) = out.get_mut(key) {
            let child_type = child_schema.get("type").and_then(Value::as_str);
            if child_type == Some("object") && current.is_object() {
                let owned = std::mem::replace(current, Value::Null);
                *current = apply_schema_defaults(owned, child_schema);
            } else if child_type == Some("array") {
                if let (Some(arr), Some(items_schema)) =
                    (current.as_array_mut(), child_schema.get("items"))
                {
                    if items_schema.get("type").and_then(Value::as_str) == Some("object") {
                        for entry in arr.iter_mut() {
                            if entry.is_object() {
                                let owned = std::mem::replace(entry, Value::Null);
                                *entry = apply_schema_defaults(owned, items_schema);
                            }
                        }
                    }
                }
            }
        }
    }
    Value::Object(out)
}

struct ActiveBinding {
    instance_id: String,
    plugin_id: String,
    transport: Transport,
    panel_id: String,
    connection_id: u64,
    capabilities: HashSet<String>,
    state: String,
    last_error: Option<String>,
    value: Option<Value>,
    host: Arc<AsyncPluginHost>,
    bg_tasks: Vec<JoinHandle<()>>,
}

impl ActiveBinding {
    async fn shutdown(self, stream_hub: &Arc<Mutex<StreamHub>>) {
        for task in self.bg_tasks {
            task.abort();
        }
        self.host.dispose().await;
        stream_hub
            .lock()
            .await
            .cleanup_owner(self.transport, &self.panel_id, &self.instance_id);
    }

    fn status_value(&self) -> Value {
        let bound = self.state != "stopped" && self.state != "error";
        json!({
            "instanceId": self.instance_id,
            "pluginId": self.plugin_id,
            "transport": self.transport,
            "panelId": self.panel_id,
            "connectionId": self.connection_id,
            "bound": bound,
            "state": self.state,
            "error": self.last_error,
            "value": self.value
        })
    }
}

pub struct PluginsService {
    sink: Arc<dyn EventSink>,
    store: Arc<ConfigStore>,
    ui: Arc<dyn HostUiBridge>,
    auth: Arc<dyn PluginAuthBridge>,
    host_version: String,
    stream_hub: Arc<Mutex<StreamHub>>,
    bindings: Arc<Mutex<HashMap<String, ActiveBinding>>>,
    watchers: Mutex<HashMap<String, PluginDevWatcher>>,
    logs: Arc<Mutex<Vec<Value>>>,
}

impl PluginsService {
    pub fn new(
        sink: Arc<dyn EventSink>,
        store: Arc<ConfigStore>,
        ui: Arc<dyn HostUiBridge>,
        stream_hub: Arc<Mutex<StreamHub>>,
    ) -> Self {
        Self::with_auth(sink, store, ui, stream_hub, Arc::new(NoopPluginAuthBridge))
    }

    pub fn with_auth(
        sink: Arc<dyn EventSink>,
        store: Arc<ConfigStore>,
        ui: Arc<dyn HostUiBridge>,
        stream_hub: Arc<Mutex<StreamHub>>,
        auth: Arc<dyn PluginAuthBridge>,
    ) -> Self {
        Self {
            sink,
            store,
            ui,
            auth,
            host_version: PLUGIN_HOST_COMPAT_VERSION.to_string(),
            stream_hub,
            bindings: Arc::new(Mutex::new(HashMap::new())),
            watchers: Mutex::new(HashMap::new()),
            logs: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn managed_plugins_dir(&self) -> PathBuf {
        self.store.data_dir().join("plugins").join("installed")
    }

    fn emit_changed(&self, panel_id: &str) {
        self.sink.emit(ToolEvent {
            tool: "plugins".into(),
            panel_id: "plugin-catalog".into(),
            event_type: "changed".into(),
            payload: json!({}),
        });
        if panel_id != "plugin-catalog" {
            self.sink.emit(ToolEvent {
                tool: "plugins".into(),
                panel_id: panel_id.to_string(),
                event_type: "changed".into(),
                payload: json!({}),
            });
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

    /// 读取扩展源列表，始终确保官方扩展源位于首位（保留用户开关状态与最近刷新缓存）
    async fn load_sources(&self) -> Vec<PluginSourceRecord> {
        let raw = self.store.get_section("pluginSources", json!([])).await;
        let saved: Vec<PluginSourceRecord> = serde_json::from_value(raw).unwrap_or_default();

        let existing_official = saved
            .iter()
            .find(|s| s.id == OFFICIAL_PLUGIN_SOURCE_ID || s.url == OFFICIAL_PLUGIN_SOURCE_URL);

        let mut official = PluginSourceRecord::official_default();
        if let Some(prev) = existing_official {
            official.enabled = prev.enabled;
            official.refreshed_at = prev.refreshed_at;
            official.entries = prev.entries.clone();
        }

        let mut out = vec![official];
        for item in saved {
            if item.id == OFFICIAL_PLUGIN_SOURCE_ID || item.url == OFFICIAL_PLUGIN_SOURCE_URL {
                continue;
            }
            out.push(PluginSourceRecord {
                official: false,
                ..item
            });
        }
        out
    }

    async fn save_sources(&self, list: &[PluginSourceRecord]) -> Result<()> {
        self.store
            .set_section("pluginSources", serde_json::to_value(list)?)
            .await
    }

    async fn append_log_to(
        logs: &Arc<Mutex<Vec<Value>>>,
        sink: &Arc<dyn EventSink>,
        instance_id: &str,
        panel_id: &str,
        level: &str,
        message: &str,
    ) {
        let ts = now_ms();
        let entry = json!({
            "timestamp": ts,
            "ts": ts,
            "instanceId": instance_id,
            "panelId": panel_id,
            "level": level,
            "message": message.chars().take(4096).collect::<String>(),
        });
        {
            let mut guard = logs.lock().await;
            guard.push(entry.clone());
            if guard.len() > 300 {
                let drop_n = guard.len() - 300;
                guard.drain(..drop_n);
            }
        }
        sink.emit(ToolEvent {
            tool: "plugins".into(),
            panel_id: "plugin-catalog".into(),
            event_type: "log".into(),
            payload: entry.clone(),
        });
        if panel_id != "plugin-catalog" {
            sink.emit(ToolEvent {
                tool: "plugins".into(),
                panel_id: panel_id.to_string(),
                event_type: "log".into(),
                payload: entry,
            });
        }
    }

    fn emit_status_to(
        sink: &Arc<dyn EventSink>,
        instance_id: &str,
        plugin_id: &str,
        transport: Option<Transport>,
        state: &str,
        panel_id: Option<&str>,
        error: Option<&str>,
    ) {
        Self::emit_status_with_value(
            sink,
            instance_id,
            plugin_id,
            transport,
            state,
            panel_id,
            error,
            None,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_status_with_value(
        sink: &Arc<dyn EventSink>,
        instance_id: &str,
        plugin_id: &str,
        transport: Option<Transport>,
        state: &str,
        panel_id: Option<&str>,
        error: Option<&str>,
        value: Option<&Value>,
    ) {
        let bound = state != "stopped" && state != "error";
        let payload = json!({
            "instanceId": instance_id,
            "pluginId": plugin_id,
            "transport": transport,
            "state": state,
            "bound": bound,
            "panelId": panel_id.unwrap_or(""),
            "error": error,
            "value": value
        });
        sink.emit(ToolEvent {
            tool: "plugins".into(),
            panel_id: "plugin-catalog".into(),
            event_type: "status".into(),
            payload: payload.clone(),
        });
        if let Some(pid) = panel_id {
            if !pid.is_empty() && pid != "plugin-catalog" {
                sink.emit(ToolEvent {
                    tool: "plugins".into(),
                    panel_id: pid.to_string(),
                    event_type: "status".into(),
                    payload,
                });
            }
        }
    }

    async fn install_dir(&self, panel_id: &str, dir_path: &str) -> Result<Value> {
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
            install_source: None,
            managed: false,
        };
        list.push(record.clone());
        self.save_plugins(&list).await?;
        self.emit_changed(panel_id);

        Ok(json!({ "ok": true, "plugin": record.to_descriptor_value() }))
    }

    /// 解析并安装 `.devkit-plugin.json` 官方 JSON 插件包（支持来自扩展源或本地文件）
    pub async fn install_json_bundle(
        &self,
        panel_id: &str,
        raw_bytes: &[u8],
        install_source: Option<PluginInstallSource>,
        expected: Option<(&str, &str)>,
    ) -> Result<Value> {
        if raw_bytes.len() > MAX_PLUGIN_PACKAGE_BYTES {
            return Err(anyhow!("JSON 插件包超过 4 MiB 上限"));
        }
        let bundle: Value =
            serde_json::from_slice(raw_bytes).map_err(|e| anyhow!("JSON 插件包格式无效: {e}"))?;
        let manifest_val = bundle
            .get("manifest")
            .ok_or_else(|| anyhow!("JSON 插件包缺少 manifest 字段"))?;
        let files_obj = bundle
            .get("files")
            .and_then(Value::as_object)
            .ok_or_else(|| anyhow!("JSON 插件包缺少 files 对象"))?;
        if files_obj.len() > 127 {
            return Err(anyhow!("插件包文件数量超过 127 上限"));
        }

        let manifest: PluginManifestV2 = serde_json::from_value(manifest_val.clone())
            .map_err(|e| anyhow!("插件 manifest 字段无效: {e}"))?;
        validate_manifest_v2(&manifest, &self.host_version).map_err(|e| anyhow!(e))?;

        if let Some((exp_id, exp_ver)) = expected {
            if manifest.id != exp_id || manifest.version != exp_ver {
                return Err(anyhow!(
                    "插件包与扩展索引不匹配（期望 {}@{}，实际 {}@{}）",
                    exp_id,
                    exp_ver,
                    manifest.id,
                    manifest.version
                ));
            }
        }

        // 先检测该插件是否正被活跃会话绑定
        {
            let active = self.bindings.lock().await;
            if active.values().any(|b| b.plugin_id == manifest.id) {
                return Err(anyhow!("插件正在使用中，请先停止对应会话绑定后再覆盖安装"));
            }
        }

        let install_base = self.managed_plugins_dir();
        tokio::fs::create_dir_all(&install_base).await?;
        let stage_dir = install_base.join(format!(".stage-{}-{}", manifest.id, now_ms()));
        let target_dir = install_base.join(&manifest.id);
        let _ = tokio::fs::remove_dir_all(&stage_dir).await;
        tokio::fs::create_dir_all(&stage_dir).await?;

        let write_result = async {
            let mut total_bytes = 0usize;
            let mut seen_lower = HashSet::new();
            seen_lower.insert("manifest.json".to_string());

            for (rel_path, content_val) in files_obj {
                let normalized = rel_path.replace('\\', "/");
                if !is_safe_relative_entry(&normalized) {
                    return Err(anyhow!("插件包包含越界或非法路径: {rel_path}"));
                }
                let lower = normalized.to_ascii_lowercase();
                if lower == ".devkit-install-source.json" || !seen_lower.insert(lower) {
                    return Err(anyhow!("插件包包含保留或重复路径: {rel_path}"));
                }
                let text = content_val
                    .as_str()
                    .ok_or_else(|| anyhow!("JSON 插件包的 files 值须为文本: {rel_path}"))?;
                total_bytes += text.len();
                if total_bytes > MAX_PLUGIN_PACKAGE_BYTES {
                    return Err(anyhow!("插件包展开内容超过 4 MiB 上限"));
                }
                let dst = stage_dir.join(&normalized);
                if let Some(parent) = dst.parent() {
                    tokio::fs::create_dir_all(parent).await?;
                }
                tokio::fs::write(&dst, text.as_bytes()).await?;
            }

            let manifest_bytes = serde_json::to_vec_pretty(&manifest)?;
            tokio::fs::write(stage_dir.join("manifest.json"), &manifest_bytes).await?;

            if !stage_dir.join(&manifest.entry).is_file() {
                return Err(anyhow!("插件包缺少声明的入口文件: {}", manifest.entry));
            }
            if let Some(src) = &install_source {
                tokio::fs::write(
                    stage_dir.join(".devkit-install-source.json"),
                    serde_json::to_vec_pretty(src)?,
                )
                .await?;
            }

            if target_dir.exists() {
                let _ = tokio::fs::remove_dir_all(&target_dir).await;
            }
            tokio::fs::rename(&stage_dir, &target_dir).await?;
            Ok(())
        }
        .await;

        if let Err(err) = write_result {
            let _ = tokio::fs::remove_dir_all(&stage_dir).await;
            return Err(err);
        }

        let source_label = install_source
            .as_ref()
            .map(|s| s.name.clone())
            .unwrap_or_else(|| "local-bundle".into());

        let mut list = self.load_plugins().await;
        list.retain(|p| p.manifest.id != manifest.id);
        let record = InstalledPluginRecord {
            manifest,
            root_dir: target_dir.to_string_lossy().into_owned(),
            source_label,
            install_source,
            managed: true,
        };
        list.push(record.clone());
        self.save_plugins(&list).await?;
        self.emit_changed(panel_id);

        Ok(json!({ "ok": true, "plugin": record.to_descriptor_value() }))
    }

    async fn bind_instance(
        &self,
        instance_id: &str,
        transport_str: &str,
        panel_id: &str,
    ) -> Result<Value> {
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
            .ok_or_else(|| anyhow!("未找到插件配置实例: {instance_id}"))?
            .clone();
        if !inst.enabled {
            return Err(anyhow!("插件配置实例已禁用"));
        }

        let plugins = self.load_plugins().await;
        let plugin = plugins
            .iter()
            .find(|p| p.manifest.id == inst.plugin_id)
            .ok_or_else(|| anyhow!("未找到已安装插件: {}", inst.plugin_id))?
            .clone();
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

        // 若该实例已绑定，先平滑停止旧运行时
        if let Some(old) = self.bindings.lock().await.remove(instance_id) {
            old.shutdown(&self.stream_hub).await;
        }

        let entry_file = PathBuf::from(&plugin.root_dir).join(&plugin.manifest.entry);
        let source = tokio::fs::read_to_string(&entry_file)
            .await
            .map_err(|e| anyhow!("读取插件入口脚本失败 ({}): {e}", entry_file.display()))?;

        let (connection_id, mut rx_sub, mut disc_sub) = {
            let mut hub = self.stream_hub.lock().await;
            let cid = hub
                .active_connection_id(transport, panel_id)
                .unwrap_or_else(|| hub.on_connected(transport, panel_id));
            (cid, hub.subscribe_rx(), hub.subscribe_disconnects())
        };

        let capabilities: HashSet<String> = plugin.manifest.capabilities.iter().cloned().collect();
        let has_auth = capabilities.contains("auth.session");

        Self::emit_status_to(
            &self.sink,
            instance_id,
            &plugin.manifest.id,
            Some(transport),
            "starting",
            Some(panel_id),
            None,
        );

        let (rpc_tx, mut rpc_rx) = tokio_mpsc::unbounded_channel::<HostRpcRequest>();
        let (out_tx, mut out_rx) = tokio_mpsc::unbounded_channel::<HostPluginOutput>();
        let host = Arc::new(AsyncPluginHost::spawn(rpc_tx, out_tx)?);

        // 后台任务 1：插件日志 & 状态事件转发
        let logs_ref = self.logs.clone();
        let sink_out = self.sink.clone();
        let bindings_out = self.bindings.clone();
        let inst_out = instance_id.to_string();
        let panel_out = panel_id.to_string();
        let plugin_out = plugin.manifest.id.clone();
        let out_task = tokio::spawn(async move {
            while let Some(ev) = out_rx.recv().await {
                match ev {
                    HostPluginOutput::Log { level, message } => {
                        Self::append_log_to(
                            &logs_ref,
                            &sink_out,
                            &inst_out,
                            &panel_out,
                            &level,
                            &message,
                        )
                        .await;
                    }
                    HostPluginOutput::State(v) => {
                        let (cur_state, cur_err) = {
                            let mut map = bindings_out.lock().await;
                            if let Some(b) = map.get_mut(&inst_out) {
                                b.value = Some(v.clone());
                                (b.state.clone(), b.last_error.clone())
                            } else {
                                ("ready".to_string(), None)
                            }
                        };
                        Self::emit_status_with_value(
                            &sink_out,
                            &inst_out,
                            &plugin_out,
                            Some(transport),
                            &cur_state,
                            Some(&panel_out),
                            cur_err.as_deref(),
                            Some(&v),
                        );
                    }
                    HostPluginOutput::Fatal(msg) => {
                        Self::append_log_to(
                            &logs_ref,
                            &sink_out,
                            &inst_out,
                            &panel_out,
                            "error",
                            &msg,
                        )
                        .await;
                        Self::emit_status_to(
                            &sink_out,
                            &inst_out,
                            &plugin_out,
                            Some(transport),
                            "error",
                            Some(&panel_out),
                            Some(&msg),
                        );
                    }
                }
            }
        });

        // 后台任务 2：处理插件发起的异步宿主 RPC（stream.* / auth.*）
        let host_rpc = host.clone();
        let hub_rpc = self.stream_hub.clone();
        let auth_rpc = self.auth.clone();
        let caps_rpc = capabilities.clone();
        let inst_rpc = instance_id.to_string();
        let panel_rpc = panel_id.to_string();
        let rpc_task = tokio::spawn(async move {
            while let Some(req) = rpc_rx.recv().await {
                let host_reply = host_rpc.clone();
                let hub = hub_rpc.clone();
                let auth = auth_rpc.clone();
                let caps = caps_rpc.clone();
                let owner_id = inst_rpc.clone();
                let target_panel = panel_rpc.clone();

                // 单独 spawn 避免长耗时 auth.login 阻塞其他并发 RPC
                tokio::spawn(async move {
                    let res = handle_plugin_rpc(
                        &hub,
                        &auth,
                        transport,
                        &target_panel,
                        connection_id,
                        &owner_id,
                        &caps,
                        &req.method,
                        &req.args,
                    )
                    .await;
                    host_reply.reply_rpc(req.rpc_id, res.map_err(|e| e.to_string()));
                });
            }
        });

        let normalized_config =
            apply_schema_defaults(inst.config.clone(), &plugin.manifest.config_schema);
        let launch = AsyncPluginLaunch {
            source,
            config: normalized_config,
            session: json!({
                "transport": transport_str,
                "panelId": panel_id,
                "connectionId": connection_id.to_string()
            }),
            auto_enabled: inst.auto_enabled,
            has_auth_capability: has_auth,
        };

        let summary = match host.activate(launch, Duration::from_secs(10)).await {
            Ok(s) => s,
            Err(err) => {
                out_task.abort();
                rpc_task.abort();
                host.dispose().await;
                self.stream_hub
                    .lock()
                    .await
                    .cleanup_owner(transport, panel_id, instance_id);
                let msg = err.to_string();
                Self::append_log_to(
                    &self.logs,
                    &self.sink,
                    instance_id,
                    panel_id,
                    "error",
                    &msg,
                )
                .await;
                Self::emit_status_to(
                    &self.sink,
                    instance_id,
                    &plugin.manifest.id,
                    Some(transport),
                    "error",
                    Some(panel_id),
                    Some(&msg),
                );
                return Err(err);
            }
        };

        // 后台任务 3：转发所属会话的实时 RX 数据流，并在会话断开时自动解绑
        let host_rx = host.clone();
        let bindings_rx = self.bindings.clone();
        let hub_disc = self.stream_hub.clone();
        let sink_disc = self.sink.clone();
        let inst_rx = instance_id.to_string();
        let plugin_rx = plugin.manifest.id.clone();
        let panel_rx = panel_id.to_string();
        let dispatch_on_data = inst.auto_enabled && summary.has_on_data;
        let rx_task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    ev = rx_sub.recv() => {
                        match ev {
                            Ok(data) => {
                                if data.transport == transport
                                    && data.panel_id == panel_rx
                                    && data.connection_id == connection_id
                                {
                                    host_rx.push_data(
                                        data.text,
                                        data.bytes,
                                        data.received_at,
                                        dispatch_on_data,
                                    );
                                }
                            }
                            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                            Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                        }
                    }
                    disc = disc_sub.recv() => {
                        if let Ok(d) = disc {
                            if d.transport == transport
                                && d.panel_id == panel_rx
                                && d.connection_id == connection_id
                            {
                                let removed = bindings_rx.lock().await.remove(&inst_rx);
                                if let Some(b) = removed {
                                    b.shutdown(&hub_disc).await;
                                }
                                Self::emit_status_to(
                                    &sink_disc,
                                    &inst_rx,
                                    &plugin_rx,
                                    Some(transport),
                                    "stopped",
                                    Some(&panel_rx),
                                    None,
                                );
                                break;
                            }
                        }
                    }
                }
            }
        });

        let binding = ActiveBinding {
            instance_id: instance_id.to_string(),
            plugin_id: plugin.manifest.id.clone(),
            transport,
            panel_id: panel_id.to_string(),
            connection_id,
            capabilities,
            state: "ready".into(),
            last_error: None,
            value: None,
            host,
            bg_tasks: vec![out_task, rpc_task, rx_task],
        };
        let status_val = binding.status_value();
        self.bindings
            .lock()
            .await
            .insert(instance_id.to_string(), binding);

        Self::emit_status_to(
            &self.sink,
            instance_id,
            &plugin.manifest.id,
            Some(transport),
            "ready",
            Some(panel_id),
            None,
        );

        Ok(json!({
            "ok": true,
            "instanceId": instance_id,
            "connectionId": connection_id,
            "status": status_val
        }))
    }

    async fn run_action(
        &self,
        instance_id: &str,
        action_id: &str,
        args: Value,
        timeout_ms: Option<u64>,
    ) -> Result<Value> {
        let (host, panel_id, plugin_id, transport, has_auth) = {
            let mut map = self.bindings.lock().await;
            let binding = map
                .get_mut(instance_id)
                .ok_or_else(|| anyhow!("插件实例尚未绑定到活跃会话: {instance_id}"))?;
            binding.state = "running".into();
            binding.last_error = None;
            (
                binding.host.clone(),
                binding.panel_id.clone(),
                binding.plugin_id.clone(),
                binding.transport,
                binding.capabilities.contains("auth.session"),
            )
        };

        Self::emit_status_to(
            &self.sink,
            instance_id,
            &plugin_id,
            Some(transport),
            "running",
            Some(&panel_id),
            None,
        );

        let default_ms = if has_auth { 600_000 } else { 30_000 };
        let timeout = Duration::from_millis(timeout_ms.unwrap_or(default_ms).clamp(50, 600_000));
        let result = host.run_action(action_id, args, timeout).await;

        match result {
            Ok(val) => {
                {
                    let mut map = self.bindings.lock().await;
                    if let Some(b) = map.get_mut(instance_id) {
                        b.state = "ready".into();
                    }
                }
                Self::emit_status_to(
                    &self.sink,
                    instance_id,
                    &plugin_id,
                    Some(transport),
                    "ready",
                    Some(&panel_id),
                    None,
                );
                if val.get("ok").and_then(Value::as_bool) == Some(false) {
                    let msg = val
                        .get("error")
                        .and_then(Value::as_str)
                        .unwrap_or("插件动作执行失败")
                        .to_string();
                    return Ok(json!({ "ok": false, "error": msg }));
                }
                Ok(json!({ "ok": true, "result": val }))
            }
            Err(err) => {
                let msg = err.to_string();
                {
                    let mut map = self.bindings.lock().await;
                    if let Some(b) = map.get_mut(instance_id) {
                        b.state = "ready".into();
                        b.last_error = Some(msg.clone());
                    }
                }
                Self::append_log_to(
                    &self.logs,
                    &self.sink,
                    instance_id,
                    &panel_id,
                    "error",
                    &msg,
                )
                .await;
                Self::emit_status_to(
                    &self.sink,
                    instance_id,
                    &plugin_id,
                    Some(transport),
                    "ready",
                    Some(&panel_id),
                    Some(&msg),
                );
                Ok(json!({ "ok": false, "error": msg }))
            }
        }
    }
}

fn decode_write_payload(val: &Value) -> Result<Vec<u8>> {
    match val {
        Value::String(s) => Ok(s.as_bytes().to_vec()),
        Value::Array(arr) => {
            let mut out = Vec::with_capacity(arr.len());
            for item in arr {
                let n = item
                    .as_u64()
                    .ok_or_else(|| anyhow!("stream.write 字节数组元素无效"))?;
                if n > 255 {
                    return Err(anyhow!("stream.write 字节值超出 0..255"));
                }
                out.push(n as u8);
            }
            Ok(out)
        }
        _ => Err(anyhow!("stream.write 参数须为字符串或字节数组")),
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_plugin_rpc(
    hub: &Arc<Mutex<StreamHub>>,
    auth: &Arc<dyn PluginAuthBridge>,
    transport: Transport,
    panel_id: &str,
    connection_id: u64,
    owner_id: &str,
    capabilities: &HashSet<String>,
    method: &str,
    args: &Value,
) -> Result<Value> {
    let arr = args.as_array();
    match method {
        "stream.write" => {
            if !capabilities.contains("stream.write") {
                return Err(anyhow!("插件未声明 stream.write 能力"));
            }
            let data = arr
                .and_then(|a| a.first())
                .ok_or_else(|| anyhow!("stream.write 缺少数据参数"))?;
            let secret = arr
                .and_then(|a| a.get(1))
                .and_then(|o| o.get("secret"))
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let bytes = decode_write_payload(data)?;
            hub.lock().await.write_to_session(
                transport,
                panel_id,
                connection_id,
                None,
                bytes,
                secret,
            )?;
            Ok(json!({ "ok": true }))
        }
        "stream.acquire" => {
            let lease = hub.lock().await.acquire_exclusive(
                transport,
                panel_id,
                connection_id,
                owner_id,
                capabilities,
            )?;
            Ok(json!({
                "connectionId": lease.connection_id.to_string(),
                "leaseId": lease.lease_id
            }))
        }
        "stream.lease.write" => {
            let lease_id = arr
                .and_then(|a| a.first())
                .and_then(Value::as_str)
                .ok_or_else(|| anyhow!("stream.lease.write 缺少 leaseId"))?;
            let data = arr
                .and_then(|a| a.get(1))
                .ok_or_else(|| anyhow!("stream.lease.write 缺少数据"))?;
            let secret = arr
                .and_then(|a| a.get(2))
                .and_then(|o| o.get("secret"))
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let bytes = decode_write_payload(data)?;
            hub.lock().await.write_to_session(
                transport,
                panel_id,
                connection_id,
                Some(lease_id),
                bytes,
                secret,
            )?;
            Ok(json!({ "ok": true }))
        }
        "stream.lease.release" => {
            if let Some(lease_id) = arr.and_then(|a| a.first()).and_then(Value::as_str) {
                hub.lock()
                    .await
                    .release_exclusive_by_id(transport, panel_id, lease_id);
            }
            Ok(json!({ "ok": true }))
        }
        "stream.hold" => {
            if !capabilities.contains("stream.exclusive") {
                return Err(anyhow!("插件未声明 stream.exclusive 能力"));
            }
            let opts = arr.and_then(|a| a.first());
            let max_bytes = opts
                .and_then(|o| o.get("maxBytes"))
                .and_then(Value::as_u64)
                .unwrap_or(4096) as usize;
            let max_ms = opts
                .and_then(|o| o.get("maxMs"))
                .and_then(Value::as_u64)
                .unwrap_or(15_000);
            hub.lock().await.begin_session_hold(
                transport,
                panel_id,
                connection_id,
                owner_id,
                max_bytes,
                max_ms,
            )?;
            Ok(json!({ "ok": true }))
        }
        "stream.releaseHold" => {
            let replay = arr
                .and_then(|a| a.first())
                .and_then(Value::as_bool)
                .unwrap_or(false);
            hub.lock().await.release_session_hold(
                transport,
                panel_id,
                connection_id,
                owner_id,
                replay,
            )?;
            Ok(json!({ "ok": true }))
        }
        "auth.login" => {
            if !capabilities.contains("auth.session") {
                return Err(anyhow!("插件未声明 auth.session 能力"));
            }
            let opts = arr.and_then(|a| a.first()).cloned().unwrap_or(json!({}));
            auth.login(owner_id, opts).await
        }
        "auth.request" => {
            if !capabilities.contains("auth.session") {
                return Err(anyhow!("插件未声明 auth.session 能力"));
            }
            let opts = arr.and_then(|a| a.first()).cloned().unwrap_or(json!({}));
            auth.request(owner_id, capabilities, opts).await
        }
        other => Err(anyhow!("不支持的插件宿主 RPC: {other}")),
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
                    let sources = self.load_sources().await;
                    let statuses: Vec<Value> = self
                        .bindings
                        .lock()
                        .await
                        .values()
                        .map(ActiveBinding::status_value)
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
                        sources: sources
                            .into_iter()
                            .filter_map(|s| serde_json::to_value(s).ok())
                            .collect(),
                    };
                    Ok(serde_json::to_value(snap)?)
                }
                "install:file" => {
                    let picked = self
                        .ui
                        .pick_file(
                            "选择插件包 (.devkit-plugin.json) 或 manifest.json",
                            vec![("DevKit Plugin".into(), vec!["json".into()])],
                        )
                        .await;
                    let Some(file_path) = picked else {
                        return Ok(json!({ "ok": false, "code": "CANCELLED" }));
                    };
                    let bytes = tokio::fs::read(&file_path).await?;
                    if let Ok(val) = serde_json::from_slice::<Value>(&bytes) {
                        if val.get("manifest").is_some() && val.get("files").is_some() {
                            return self.install_json_bundle(panel_id, &bytes, None, None).await;
                        }
                    }
                    let dir = Path::new(&file_path)
                        .parent()
                        .map(|p| p.to_string_lossy().into_owned())
                        .unwrap_or(file_path);
                    self.install_dir(panel_id, &dir).await
                }
                "install:dir" => {
                    let dir = payload
                        .get("dir")
                        .and_then(Value::as_str)
                        .ok_or_else(|| anyhow!("缺少插件目录路径"))?;
                    self.install_dir(panel_id, dir).await
                }
                "uninstall" | "remove" => {
                    let plugin_id = payload
                        .get("pluginId")
                        .and_then(Value::as_str)
                        .ok_or_else(|| anyhow!("缺少 pluginId"))?;
                    let mut plugins = self.load_plugins().await;
                    let removed_managed: Vec<String> = plugins
                        .iter()
                        .filter(|p| p.manifest.id == plugin_id && p.managed)
                        .map(|p| p.root_dir.clone())
                        .collect();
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

                    let to_stop: Vec<ActiveBinding> = {
                        let mut bindings = self.bindings.lock().await;
                        removed_ids
                            .into_iter()
                            .filter_map(|id| bindings.remove(&id))
                            .collect()
                    };
                    for b in to_stop {
                        b.shutdown(&self.stream_hub).await;
                    }
                    for dir in removed_managed {
                        let _ = tokio::fs::remove_dir_all(dir).await;
                    }
                    self.emit_changed(panel_id);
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
                        .unwrap_or_else(|| format!("inst-{}", now_ms()));
                    let label = inner
                        .get("label")
                        .or_else(|| inner.get("name"))
                        .and_then(Value::as_str)
                        .unwrap_or(&plugin_id)
                        .to_string();
                    let raw_config = inner.get("config").cloned().unwrap_or_else(|| json!({}));
                    let plugins = self.load_plugins().await;
                    let config = plugins
                        .iter()
                        .find(|p| p.manifest.id == plugin_id)
                        .map(|p| apply_schema_defaults(raw_config.clone(), &p.manifest.config_schema))
                        .unwrap_or(raw_config);
                    let rec = PluginInstanceRecord {
                        id: id.clone(),
                        plugin_id,
                        label: label.clone(),
                        name: label,
                        enabled: inner.get("enabled").and_then(Value::as_bool).unwrap_or(true),
                        auto_enabled: inner
                            .get("autoEnabled")
                            .and_then(Value::as_bool)
                            .unwrap_or(false),
                        config,
                        config_version: 2,
                    };
                    let mut list = self.load_instances().await;
                    list.retain(|i| i.id != rec.id);
                    list.push(rec.clone());
                    self.save_instances(&list).await?;

                    // 若该实例已处于绑定状态，配置变更或停用时自动重绑/停止
                    let existing_bound = {
                        let mut map = self.bindings.lock().await;
                        map.remove(&id)
                    };
                    if let Some(old) = existing_bound {
                        let old_transport = match old.transport {
                            Transport::Serial => "serial",
                            Transport::Ssh => "ssh",
                            Transport::Net => "net",
                            Transport::Pty => "pty",
                        };
                        let old_panel = old.panel_id.clone();
                        let old_plugin = old.plugin_id.clone();
                        let old_t_enum = old.transport;
                        old.shutdown(&self.stream_hub).await;
                        if rec.enabled {
                            let _ = self.bind_instance(&id, old_transport, &old_panel).await;
                        } else {
                            Self::emit_status_to(
                                &self.sink,
                                &id,
                                &old_plugin,
                                Some(old_t_enum),
                                "stopped",
                                Some(&old_panel),
                                None,
                            );
                        }
                    }

                    self.emit_changed(panel_id);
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
                    if let Some(old) = self.bindings.lock().await.remove(id) {
                        let old_panel = old.panel_id.clone();
                        let old_plugin = old.plugin_id.clone();
                        let old_t = old.transport;
                        old.shutdown(&self.stream_hub).await;
                        Self::emit_status_to(
                            &self.sink,
                            id,
                            &old_plugin,
                            Some(old_t),
                            "stopped",
                            Some(&old_panel),
                            None,
                        );
                    }
                    self.emit_changed(panel_id);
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
                    match self.bind_instance(instance_id, transport, target_panel).await {
                        Ok(v) => Ok(v),
                        Err(e) => Ok(json!({ "ok": false, "error": e.to_string() })),
                    }
                }
                "unbind" | "stop" => {
                    let instance_id = payload
                        .get("instanceId")
                        .and_then(Value::as_str)
                        .ok_or_else(|| anyhow!("缺少 instanceId"))?;
                    if let Some(b) = self.bindings.lock().await.remove(instance_id) {
                        let pid = b.panel_id.clone();
                        let plugin_id = b.plugin_id.clone();
                        let transport = b.transport;
                        b.shutdown(&self.stream_hub).await;
                        Self::emit_status_to(
                            &self.sink,
                            instance_id,
                            &plugin_id,
                            Some(transport),
                            "stopped",
                            Some(&pid),
                            None,
                        );
                    } else {
                        Self::emit_status_to(
                            &self.sink,
                            instance_id,
                            "",
                            None,
                            "stopped",
                            Some(panel_id),
                            None,
                        );
                    }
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
                    let timeout_ms = payload.get("timeoutMs").and_then(Value::as_u64);
                    self.run_action(instance_id, action_id, args, timeout_ms)
                        .await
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
                    let sources = self.load_sources().await;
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
                    let raw_url = payload
                        .get("url")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .trim();
                    if name.is_empty() || raw_url.is_empty() {
                        return Ok(json!({ "ok": false, "error": "扩展源名称与地址不能为空" }));
                    }
                    let parsed_url = match validate_https_url(raw_url, None) {
                        Ok(u) => u.to_string(),
                        Err(e) => return Ok(json!({ "ok": false, "error": e.to_string() })),
                    };
                    let mut list = self.load_sources().await;
                    if list.iter().filter(|s| !s.official).count() >= 16 {
                        return Ok(json!({ "ok": false, "error": "最多添加 16 个自定义扩展源" }));
                    }
                    if list.iter().any(|s| s.url == parsed_url) {
                        return Ok(json!({ "ok": false, "error": "该扩展源已添加" }));
                    }
                    list.push(PluginSourceRecord {
                        id: format!("src-{}", now_ms()),
                        name: name.chars().take(128).collect(),
                        url: parsed_url,
                        official: false,
                        enabled: true,
                        refreshed_at: None,
                        entries: Vec::new(),
                    });
                    self.save_sources(&list).await?;
                    Ok(json!({
                        "ok": true,
                        "hostVersion": self.host_version,
                        "sources": list
                    }))
                }
                "sources:toggle" => {
                    let id = payload.get("id").and_then(Value::as_str).unwrap_or("");
                    let enabled = payload.get("enabled").and_then(Value::as_bool).unwrap_or(true);
                    let mut list = self.load_sources().await;
                    let mut found = false;
                    for s in &mut list {
                        if s.id == id {
                            s.enabled = enabled;
                            found = true;
                        }
                    }
                    if !found {
                        return Ok(json!({ "ok": false, "error": "扩展源不存在" }));
                    }
                    self.save_sources(&list).await?;
                    Ok(json!({
                        "ok": true,
                        "hostVersion": self.host_version,
                        "sources": list
                    }))
                }
                "sources:remove" => {
                    let id = payload.get("id").and_then(Value::as_str).unwrap_or("");
                    let mut list = self.load_sources().await;
                    if list.iter().any(|s| s.id == id && s.official) {
                        return Ok(json!({ "ok": false, "error": "官方扩展源不可删除，仅可停用" }));
                    }
                    list.retain(|s| s.id != id);
                    self.save_sources(&list).await?;
                    Ok(json!({
                        "ok": true,
                        "hostVersion": self.host_version,
                        "sources": list
                    }))
                }
                "sources:refresh" => {
                    let target_id = payload
                        .get("id")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty());
                    let mut list = self.load_sources().await;
                    let mut matched = false;
                    let mut last_err: Option<String> = None;

                    for src in &mut list {
                        let should_refresh = match target_id {
                            Some(id) => src.id == id,
                            None => src.enabled,
                        };
                        if !should_refresh {
                            continue;
                        }
                        matched = true;
                        if !src.enabled {
                            return Ok(json!({ "ok": false, "error": "请先启用扩展源" }));
                        }
                        match fetch_https_bounded(&src.url, MAX_SOURCE_INDEX_BYTES).await {
                            Ok(bytes) => match parse_source_index_v2(&bytes, &src.url) {
                                Ok(entries) => {
                                    src.entries = entries;
                                    src.refreshed_at = Some(now_ms());
                                }
                                Err(e) => last_err = Some(e.to_string()),
                            },
                            Err(e) => last_err = Some(e.to_string()),
                        }
                    }

                    if !matched && target_id.is_some() {
                        return Ok(json!({ "ok": false, "error": "扩展源不存在" }));
                    }
                    if let Some(err) = last_err {
                        if target_id.is_some() {
                            return Ok(json!({ "ok": false, "error": err }));
                        }
                    }
                    self.save_sources(&list).await?;
                    Ok(json!({
                        "ok": true,
                        "hostVersion": self.host_version,
                        "sources": list
                    }))
                }
                "sources:install" => {
                    let source_id = payload
                        .get("sourceId")
                        .and_then(Value::as_str)
                        .ok_or_else(|| anyhow!("缺少 sourceId"))?;
                    let plugin_id = payload
                        .get("pluginId")
                        .and_then(Value::as_str)
                        .ok_or_else(|| anyhow!("缺少 pluginId"))?;
                    let sha256 = payload
                        .get("sha256")
                        .and_then(Value::as_str)
                        .ok_or_else(|| anyhow!("缺少 sha256"))?;

                    let sources = self.load_sources().await;
                    let Some(source) = sources.iter().find(|s| s.enabled && s.id == source_id) else {
                        return Ok(json!({ "ok": false, "error": "扩展源未启用或不存在" }));
                    };
                    let Some(entry) = source
                        .entries
                        .iter()
                        .find(|e| e.id == plugin_id && e.sha256.eq_ignore_ascii_case(sha256))
                    else {
                        return Ok(json!({ "ok": false, "error": "下载条目已变化，请刷新扩展源后重新选择" }));
                    };

                    if let InstallPolicyVerdict::Blocked(reason) =
                        evaluate_source_entry(entry, &self.host_version)
                    {
                        return Ok(json!({ "ok": false, "error": reason }));
                    }

                    let bytes = match fetch_https_bounded(&entry.url, MAX_PLUGIN_PACKAGE_BYTES).await {
                        Ok(b) => b,
                        Err(e) => return Ok(json!({ "ok": false, "error": e.to_string() })),
                    };
                    if !verify_package_sha256(&bytes, &entry.sha256) {
                        return Ok(json!({ "ok": false, "error": "插件 SHA-256 校验失败，已中止安装" }));
                    }

                    let provenance = PluginInstallSource {
                        name: source.name.clone(),
                        url: source.url.clone(),
                    };
                    match self
                        .install_json_bundle(
                            panel_id,
                            &bytes,
                            Some(provenance),
                            Some((&entry.id, &entry.version)),
                        )
                        .await
                    {
                        Ok(v) => Ok(v),
                        Err(e) => Ok(json!({ "ok": false, "error": e.to_string() })),
                    }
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
            let removed: Vec<ActiveBinding> = {
                let mut bindings = self.bindings.lock().await;
                if panel_id == "*" {
                    self.watchers.lock().await.clear();
                    bindings.drain().map(|(_, b)| b).collect()
                } else {
                    let keys: Vec<String> = bindings
                        .iter()
                        .filter(|(_, b)| b.panel_id == panel_id)
                        .map(|(k, _)| k.clone())
                        .collect();
                    keys.into_iter()
                        .filter_map(|k| bindings.remove(&k))
                        .collect()
                }
            };
            for b in removed {
                b.shutdown(&self.stream_hub).await;
            }
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::net::NetService;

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
        assert_eq!(status_res["statuses"][0]["state"], "ready");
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

    #[tokio::test]
    async fn official_source_is_present_by_default_and_cannot_be_removed() {
        let root = std::env::temp_dir().join(format!("devkit_plugin_src_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let store = Arc::new(ConfigStore::new(root.join("config.json")));
        let hub = Arc::new(Mutex::new(StreamHub::new()));
        let svc = PluginsService::new(
            Arc::new(NoopSink),
            store,
            Arc::new(crate::NoopHostUiBridge),
            hub,
        );

        let res = svc.invoke("plugin-catalog", "sources:list", Value::Null).await.unwrap();
        assert_eq!(res["ok"], true);
        assert_eq!(res["hostVersion"], PLUGIN_HOST_COMPAT_VERSION);
        let sources = res["sources"].as_array().unwrap();
        assert_eq!(sources.len(), 1);
        assert_eq!(sources[0]["id"], OFFICIAL_PLUGIN_SOURCE_ID);
        assert_eq!(sources[0]["official"], true);
        assert_eq!(sources[0]["url"], OFFICIAL_PLUGIN_SOURCE_URL);

        // 官方扩展源禁止删除
        let rm = svc
            .invoke(
                "plugin-catalog",
                "sources:remove",
                json!({ "id": OFFICIAL_PLUGIN_SOURCE_ID }),
            )
            .await
            .unwrap();
        assert_eq!(rm["ok"], false);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn official_json_bundle_auto_responds_over_live_tcp_session() {
        let root = std::env::temp_dir().join(format!("devkit_plugin_tcp_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let store = Arc::new(ConfigStore::new(root.join("config.json")));
        let hub = Arc::new(Mutex::new(StreamHub::new()));
        let sink: Arc<dyn EventSink> = Arc::new(NoopSink);

        let net_svc = NetService::new(sink.clone(), store.clone(), hub.clone());
        let plugin_svc = PluginsService::new(
            sink,
            store,
            Arc::new(crate::NoopHostUiBridge),
            hub.clone(),
        );

        // 构造真实官方 text-hex-responder 形态的 .devkit-plugin.json 扩展包
        let bundle = json!({
            "manifest": {
                "id": "devkit.text-hex-responder",
                "name": "文本 / HEX 自动应答",
                "version": "2.0.0",
                "apiVersion": 2,
                "minHostVersion": "0.1.10",
                "transports": ["serial", "ssh", "net"],
                "entry": "src/index.cjs",
                "description": "自动应答测试",
                "configSchema": { "type": "object", "properties": {} },
                "actions": [{ "id": "send", "label": "发送回复" }],
                "autoRespond": true,
                "capabilities": ["stream.read", "stream.write"]
            },
            "files": {
                "src/index.cjs": r#"
                    exports.activate = async function activate(ctx) {
                        let buf = '';
                        return {
                            async run(actionId) {
                                if (actionId === 'send') {
                                    await ctx.stream.write(ctx.config.response + '\r\n');
                                    return { ok: true };
                                }
                                throw new Error('unknown');
                            },
                            async onData(ev) {
                                buf += ev.text || '';
                                const lines = buf.split(/\r\n|\r|\n/);
                                buf = lines.pop() || '';
                                for (const line of lines) {
                                    if (line === ctx.config.match) {
                                        await ctx.stream.write(ctx.config.response + '\r\n');
                                    }
                                }
                            },
                            async dispose() {}
                        };
                    };
                "#
            }
        });

        let installed = plugin_svc
            .install_json_bundle(
                "plugin-catalog",
                serde_json::to_vec(&bundle).unwrap().as_slice(),
                Some(PluginInstallSource {
                    name: "DevKit 官方扩展源".into(),
                    url: OFFICIAL_PLUGIN_SOURCE_URL.into(),
                }),
                Some(("devkit.text-hex-responder", "2.0.0")),
            )
            .await
            .unwrap();
        assert_eq!(installed["ok"], true);
        assert_eq!(installed["plugin"]["autoRespond"], true);
        assert_eq!(installed["plugin"]["actions"].as_array().unwrap().len(), 1);

        plugin_svc
            .invoke(
                "plugin-catalog",
                "instance:save",
                json!({
                    "instance": {
                        "id": "resp-1",
                        "pluginId": "devkit.text-hex-responder",
                        "label": "PING->PONG",
                        "enabled": true,
                        "autoEnabled": true,
                        "config": { "match": "PING", "response": "PONG" }
                    }
                }),
            )
            .await
            .unwrap();

        // 启动本地 TCP Server（由插件绑定）和 TCP Client（模拟远端设备发 PING）
        let srv = net_svc
            .invoke(
                "net-srv",
                "start",
                json!({ "mode": "tcp-server", "host": "127.0.0.1", "port": 0 }),
            )
            .await
            .unwrap();
        let port: u16 = srv["localAddr"]
            .as_str()
            .unwrap()
            .rsplit(':')
            .next()
            .unwrap()
            .parse()
            .unwrap();

        let bound = plugin_svc
            .invoke(
                "net-srv",
                "bind",
                json!({ "instanceId": "resp-1", "transport": "net" }),
            )
            .await
            .unwrap();
        assert_eq!(bound["ok"], true);
        assert_eq!(bound["status"]["state"], "ready");

        // 直接用 tokio::net::TcpStream 扮演设备侧验证插件通过 NetService 回写 PONG
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut client = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .unwrap();
        client.write_all(b"PING\r\n").await.unwrap();

        let mut reply_buf = [0u8; 64];
        let n = tokio::time::timeout(Duration::from_secs(3), client.read(&mut reply_buf))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&reply_buf[..n], b"PONG\r\n");

        plugin_svc.dispose("*").await.unwrap();
        net_svc.dispose("*").await.unwrap();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    #[ignore = "requires live internet access to GitHub DevKit-Plugins official release"]
    async fn live_official_source_fetch_install_and_execute_both_official_plugins() {
        let root = std::env::temp_dir().join(format!("devkit_official_live_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let store = Arc::new(ConfigStore::new(root.join("config.json")));
        let hub = Arc::new(Mutex::new(StreamHub::new()));
        let sink: Arc<dyn EventSink> = Arc::new(NoopSink);

        let net_svc = NetService::new(sink.clone(), store.clone(), hub.clone());
        let plugin_svc = PluginsService::new(
            sink,
            store,
            Arc::new(crate::NoopHostUiBridge),
            hub.clone(),
        );

        // 1. 刷新真实官方扩展源
        let refreshed = plugin_svc
            .invoke(
                "plugin-catalog",
                "sources:refresh",
                json!({ "id": OFFICIAL_PLUGIN_SOURCE_ID }),
            )
            .await
            .unwrap();
        assert_eq!(refreshed["ok"], true, "sources:refresh failed: {refreshed}");
        let official = &refreshed["sources"][0];
        let entries = official["entries"].as_array().unwrap();
        assert!(entries.len() >= 2, "expected >= 2 official plugins, got {entries:?}");

        // 2. 安装两个官方插件（全链路下载 + SHA-256 校验 + .devkit-plugin.json 展开）
        for entry in entries {
            let pid = entry["id"].as_str().unwrap();
            let sha = entry["sha256"].as_str().unwrap();
            let res = plugin_svc
                .invoke(
                    "plugin-catalog",
                    "sources:install",
                    json!({
                        "sourceId": OFFICIAL_PLUGIN_SOURCE_ID,
                        "pluginId": pid,
                        "sha256": sha
                    }),
                )
                .await
                .unwrap();
            assert_eq!(res["ok"], true, "install {pid} failed: {res}");
        }

        // 3. 验证官方 devkit.text-hex-responder v2.0.0（文本 + HEX 双模式实测）
        plugin_svc
            .invoke(
                "plugin-catalog",
                "instance:save",
                json!({
                    "instance": {
                        "id": "official-resp-text",
                        "pluginId": "devkit.text-hex-responder",
                        "label": "Official Text Responder",
                        "enabled": true,
                        "autoEnabled": true,
                        "config": {
                            "mode": "text",
                            "match": "PING",
                            "response": "PONG_OFFICIAL",
                            "rules": [],
                            "newline": "crlf",
                            "ignoreCase": false,
                            "replyDelayMs": 0,
                            "maxBufferBytes": 8192
                        }
                    }
                }),
            )
            .await
            .unwrap();

        let srv = net_svc
            .invoke(
                "net-official",
                "start",
                json!({ "mode": "tcp-server", "host": "127.0.0.1", "port": 0 }),
            )
            .await
            .unwrap();
        let port: u16 = srv["localAddr"]
            .as_str()
            .unwrap()
            .rsplit(':')
            .next()
            .unwrap()
            .parse()
            .unwrap();

        let bound = plugin_svc
            .invoke(
                "net-official",
                "bind",
                json!({ "instanceId": "official-resp-text", "transport": "net" }),
            )
            .await
            .unwrap();
        assert_eq!(bound["ok"], true, "bind text-hex-responder failed: {bound}");

        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut client = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .unwrap();
        client.write_all(b"PING\r\n").await.unwrap();
        let mut buf = [0u8; 64];
        let n = tokio::time::timeout(Duration::from_secs(3), client.read(&mut buf))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&buf[..n], b"PONG_OFFICIAL\r\n");

        // 手动触发官方插件的 send 动作
        let manual = plugin_svc
            .invoke(
                "net-official",
                "run",
                json!({ "instanceId": "official-resp-text", "actionId": "send" }),
            )
            .await
            .unwrap();
        assert_eq!(manual["ok"], true, "manual send failed: {manual}");
        let n2 = tokio::time::timeout(Duration::from_secs(3), client.read(&mut buf))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&buf[..n2], b"PONG_OFFICIAL\r\n");

        // 4. 验证官方 devkit.serial-url-relay v1.1.0（map 来源 + 独占租约 + secret 脱敏回传 + 结果确认）
        let tx_captured = Arc::new(std::sync::Mutex::new(Vec::<(Vec<u8>, bool)>::new()));
        let tx_cap_cb = tx_captured.clone();
        let secrets_captured = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let sec_cap_cb = secrets_captured.clone();
        let (ser_cid, rx_pub) = {
            let mut h = hub.lock().await;
            let cid = h.register_session(
                Transport::Serial,
                "ser-official",
                Some(Arc::new(move |bytes: Vec<u8>, secret: bool| {
                    tx_cap_cb.lock().unwrap().push((bytes, secret));
                    Ok(())
                })),
                Some(Arc::new(move |secret: String| {
                    sec_cap_cb.lock().unwrap().push(secret);
                })),
            );
            (cid, h.rx_publisher())
        };

        plugin_svc
            .invoke(
                "plugin-catalog",
                "instance:save",
                json!({
                    "instance": {
                        "id": "official-relay-map",
                        "pluginId": "devkit.serial-url-relay",
                        "label": "Official Relay Map",
                        "enabled": true,
                        "autoEnabled": true,
                        "config": {
                            "auto": true,
                            "replySource": "map",
                            "replyMap": [{ "input": "NONCE1234", "reply": "SECRET_PASS_999" }],
                            "replyCharset": "printable",
                            "replyMinLength": 4,
                            "replyMaxLength": 128,
                            "rules": [{
                                "id": "auto-unlock",
                                "label": "自动解锁",
                                "trigger": "auto",
                                "triggerWords": "debug",
                                "match": "prefix",
                                "prefix": "Challenge:",
                                "result": "line",
                                "successLine": "Unlocked",
                                "failureLine": "Denied",
                                "newline": "cr",
                                "holdInput": true
                            }]
                        }
                    }
                }),
            )
            .await
            .unwrap();

        let bound_relay = plugin_svc
            .invoke(
                "ser-official",
                "bind",
                json!({ "instanceId": "official-relay-map", "transport": "serial" }),
            )
            .await
            .unwrap();
        assert_eq!(bound_relay["ok"], true, "bind serial-url-relay failed: {bound_relay}");

        // 模拟设备吐出 Challenge 行，官方插件自动回传 SECRET_PASS_999\r（标记 secret=true）
        let _ = rx_pub.send(devkit_plugins::bridge::StreamDataEvent {
            transport: Transport::Serial,
            panel_id: "ser-official".into(),
            connection_id: ser_cid,
            text: "Challenge: NONCE1234\r\n".into(),
            bytes: b"Challenge: NONCE1234\r\n".to_vec(),
            received_at: now_ms(),
        });
        tokio::time::sleep(Duration::from_millis(250)).await;

        {
            let writes = tx_captured.lock().unwrap();
            assert_eq!(writes.len(), 1, "expected 1 secret write, got {writes:?}");
            assert_eq!(writes[0].0, b"SECRET_PASS_999\r");
            assert!(writes[0].1, "reply must be written with secret=true");
        }
        assert_eq!(
            secrets_captured.lock().unwrap().as_slice(),
            &["SECRET_PASS_999".to_string()]
        );

        // 模拟设备确认 Unlocked
        let _ = rx_pub.send(devkit_plugins::bridge::StreamDataEvent {
            transport: Transport::Serial,
            panel_id: "ser-official".into(),
            connection_id: ser_cid,
            text: "Unlocked\r\n".into(),
            bytes: b"Unlocked\r\n".to_vec(),
            received_at: now_ms(),
        });
        tokio::time::sleep(Duration::from_millis(120)).await;

        plugin_svc.dispose("*").await.unwrap();
        net_svc.dispose("*").await.unwrap();
        let _ = std::fs::remove_dir_all(&root);
    }
}
