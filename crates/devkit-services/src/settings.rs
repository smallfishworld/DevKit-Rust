use crate::config_store::ConfigStore;
use crate::{BoxFuture, ToolService};
use anyhow::{anyhow, Result};
use serde_json::{json, Value};
use std::sync::Arc;

pub struct SettingsService {
    store: Arc<ConfigStore>,
}

impl SettingsService {
    pub fn new(store: Arc<ConfigStore>) -> Self {
        Self { store }
    }

    fn default_appearance() -> Value {
        json!({
            "uiTheme": "dark",
            "terminalTheme": "devkit-dark",
            "followSystem": false
        })
    }

    fn sanitize_appearance(raw: &Value) -> Value {
        let def = Self::default_appearance();
        json!({
            "uiTheme": raw.get("uiTheme").and_then(Value::as_str).unwrap_or(def["uiTheme"].as_str().unwrap()),
            "terminalTheme": raw.get("terminalTheme").and_then(Value::as_str).unwrap_or(def["terminalTheme"].as_str().unwrap()),
            "followSystem": raw.get("followSystem").and_then(Value::as_bool).unwrap_or(false)
        })
    }

    fn sanitize_locale(raw: &Value) -> &'static str {
        let s = raw
            .as_str()
            .or_else(|| raw.get("language").and_then(Value::as_str))
            .unwrap_or("zh-CN");
        if s.eq_ignore_ascii_case("en") || s.to_ascii_lowercase().starts_with("en-") {
            "en"
        } else {
            "zh-CN"
        }
    }
}

impl ToolService for SettingsService {
    fn invoke<'a>(
        &'a self,
        _panel_id: &'a str,
        action: &'a str,
        payload: Value,
    ) -> BoxFuture<'a, Result<Value>> {
        Box::pin(async move {
            match action {
                "appearance:get" => {
                    let saved = self
                        .store
                        .get_section("appearance", Self::default_appearance())
                        .await;
                    Ok(Self::sanitize_appearance(&saved))
                }
                "appearance:set" => {
                    let sanitized = Self::sanitize_appearance(&payload);
                    self.store.set_section("appearance", sanitized.clone()).await?;
                    Ok(sanitized)
                }
                "locale:get" => {
                    let saved = self
                        .store
                        .get_section("locale", json!({ "language": "zh-CN" }))
                        .await;
                    Ok(Value::String(Self::sanitize_locale(&saved).into()))
                }
                "locale:set" => {
                    let lang = Self::sanitize_locale(&payload);
                    self.store
                        .set_section("locale", json!({ "language": lang }))
                        .await?;
                    Ok(Value::String(lang.into()))
                }
                _ => Err(anyhow!("未知设置操作: {action}")),
            }
        })
    }
}
