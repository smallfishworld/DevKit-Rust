use crate::config_store::ConfigStore;
use crate::{BoxFuture, ToolService};
use anyhow::{anyhow, Result};
use devkit_core::diff_engine::{diff_text, DEFAULT_MAX_DIFF_ROWS};
use devkit_plugins::PluginSnapshot;
use devkit_updater::{DistributionKind, UpdateState};
use serde_json::{json, Value};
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
                _ => Err(anyhow!("diff 服务暂未在 MVP 中实现操作: {action}")),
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
