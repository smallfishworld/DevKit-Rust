use crate::config_store::ConfigStore;
use crate::{BoxFuture, ToolService};
use anyhow::{anyhow, Result};
use devkit_core::diff_engine::{diff_folders, diff_hex, diff_text, DEFAULT_MAX_DIFF_ROWS};
use devkit_core::macro_codec::{import_devkit_macros_json, import_moba_macros};
use devkit_plugins::PluginSnapshot;
use devkit_updater::{DistributionKind, UpdateState};
use serde_json::{json, Value};
use std::path::Path;
use std::sync::Arc;

pub struct QuickCmdsService {
    store: Arc<ConfigStore>,
}

impl QuickCmdsService {
    pub fn new(store: Arc<ConfigStore>) -> Self {
        Self { store }
    }
}

impl ToolService for QuickCmdsService {
    fn invoke<'a>(
        &'a self,
        _panel_id: &'a str,
        action: &'a str,
        payload: Value,
    ) -> BoxFuture<'a, Result<Value>> {
        Box::pin(async move {
            match action {
                "config:get" => Ok(self
                    .store
                    .get_section("quickcmds", json!({ "groups": [], "items": [] }))
                    .await),
                "config:set" => {
                    self.store.set_section("quickcmds", payload.clone()).await?;
                    Ok(payload)
                }
                "import" => {
                    let raw = payload
                        .get("content")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    let format = payload
                        .get("format")
                        .and_then(Value::as_str)
                        .unwrap_or("json");
                    if format == "moba" {
                        let macros = import_moba_macros(raw);
                        Ok(json!({ "ok": true, "macros": macros, "droppedLegacySteps": 0 }))
                    } else {
                        let res = import_devkit_macros_json(raw).map_err(|e| anyhow!(e))?;
                        Ok(json!({
                            "ok": true,
                            "macros": res.macros,
                            "droppedLegacySteps": res.dropped_legacy_steps
                        }))
                    }
                }
                _ => Ok(json!({ "ok": true })),
            }
        })
    }
}

pub struct DiffService;

impl ToolService for DiffService {
    fn invoke<'a>(
        &'a self,
        _panel_id: &'a str,
        action: &'a str,
        payload: Value,
    ) -> BoxFuture<'a, Result<Value>> {
        Box::pin(async move {
            match action {
                "text" => {
                    let left = payload.get("left").and_then(Value::as_str).unwrap_or_default();
                    let right = payload.get("right").and_then(Value::as_str).unwrap_or_default();
                    let max_rows = payload
                        .get("maxRows")
                        .and_then(Value::as_u64)
                        .map(|n| n as usize)
                        .unwrap_or(DEFAULT_MAX_DIFF_ROWS);
                    Ok(serde_json::to_value(diff_text(left, right, max_rows))?)
                }
                "hex" => {
                    let left_path = payload
                        .get("leftPath")
                        .and_then(Value::as_str)
                        .ok_or_else(|| anyhow!("缺少左侧文件路径"))?;
                    let right_path = payload
                        .get("rightPath")
                        .and_then(Value::as_str)
                        .ok_or_else(|| anyhow!("缺少右侧文件路径"))?;
                    let max_rows = payload
                        .get("maxRows")
                        .and_then(Value::as_u64)
                        .map(|n| n as usize)
                        .unwrap_or(DEFAULT_MAX_DIFF_ROWS);
                    let lb = tokio::fs::read(left_path).await?;
                    let rb = tokio::fs::read(right_path).await?;
                    Ok(serde_json::to_value(diff_hex(&lb, &rb, max_rows))?)
                }
                "folder" => {
                    let left_dir = payload
                        .get("leftDir")
                        .and_then(Value::as_str)
                        .ok_or_else(|| anyhow!("缺少左侧文件夹路径"))?;
                    let right_dir = payload
                        .get("rightDir")
                        .and_then(Value::as_str)
                        .ok_or_else(|| anyhow!("缺少右侧文件夹路径"))?;
                    let entries = diff_folders(Path::new(left_dir), Path::new(right_dir))?;
                    Ok(json!({ "ok": true, "entries": entries }))
                }
                _ => Err(anyhow!("diff 服务未知操作: {action}")),
            }
        })
    }
}

pub struct PluginsService;

impl ToolService for PluginsService {
    fn invoke<'a>(
        &'a self,
        _panel_id: &'a str,
        action: &'a str,
        _payload: Value,
    ) -> BoxFuture<'a, Result<Value>> {
        Box::pin(async move {
            match action {
                "snapshot" | "list" => Ok(serde_json::to_value(PluginSnapshot::empty(
                    env!("CARGO_PKG_VERSION"),
                ))?),
                "sources:list" => Ok(json!({
                    "ok": true,
                    "hostVersion": env!("CARGO_PKG_VERSION"),
                    "sources": []
                })),
                _ => Ok(json!({ "ok": true })),
            }
        })
    }
}

pub struct AppUpdatesService;

impl ToolService for AppUpdatesService {
    fn invoke<'a>(
        &'a self,
        _panel_id: &'a str,
        action: &'a str,
        _payload: Value,
    ) -> BoxFuture<'a, Result<Value>> {
        Box::pin(async move {
            let dist = if cfg!(target_os = "windows") {
                DistributionKind::Portable
            } else {
                DistributionKind::Unsupported
            };
            match action {
                "state" | "check" => Ok(serde_json::to_value(UpdateState::idle(
                    env!("CARGO_PKG_VERSION"),
                    dist,
                ))?),
                _ => Ok(json!({ "ok": true })),
            }
        })
    }
}
