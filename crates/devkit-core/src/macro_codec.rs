use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ImportedMacroStep {
    #[serde(rename = "type")]
    pub step_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub crlf: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instance_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub action_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ImportedMacro {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    pub steps: Vec<ImportedMacroStep>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct MacroImportResult {
    pub macros: Vec<ImportedMacro>,
    pub dropped_legacy_steps: usize,
}

/// 兼容导入 DevKit JSON 宏：
/// - 支持顶层数组、`{ list: [...] }`、`{ items: [...] }` 或任意 `{ <section>: [...] }`
/// - 自动过滤已移除的 `device-action` 旧步骤，保留 `group` / `mode` / `crlf` / `plugin-action` 等全部字段
/// - 兼容旧版单命令对象（无 `steps` 时按 `{ text, mode, newline }` 迁移为单步 `cmd`）
pub fn import_devkit_macros_json(raw: &str) -> Result<MacroImportResult, String> {
    let cleaned = raw.trim_start_matches('\u{feff}').trim();
    let val: Value =
        serde_json::from_str(cleaned).map_err(|e| format!("宏 JSON 解析失败: {e}"))?;
    let list = val
        .as_array()
        .or_else(|| val.get("list").and_then(Value::as_array))
        .or_else(|| val.get("items").and_then(Value::as_array))
        .or_else(|| {
            val.as_object()
                .and_then(|obj| obj.values().find_map(Value::as_array))
        })
        .ok_or_else(|| "宏 JSON 须为数组或包含 list / items 数组".to_string())?;

    let mut macros = Vec::new();
    let mut dropped_legacy_steps = 0usize;

    for item in list {
        let name = item
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("未命名宏")
            .to_string();
        let group = item
            .get("group")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        let icon = item
            .get("icon")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| {
                !s.is_empty()
                    && s.len() <= 32_768
                    && (s.starts_with("preset:") || s.starts_with("data:image/"))
            })
            .map(ToOwned::to_owned);
        let mut steps = Vec::new();
        if let Some(arr) = item.get("steps").and_then(Value::as_array) {
            for s in arr {
                let stype = s.get("type").and_then(Value::as_str).unwrap_or("");
                if stype == "device-action" {
                    dropped_legacy_steps += 1;
                    continue;
                }
                if !stype.is_empty() {
                    steps.push(ImportedMacroStep {
                        step_type: stype.to_string(),
                        text: s.get("text").and_then(Value::as_str).map(ToOwned::to_owned),
                        mode: s.get("mode").and_then(Value::as_str).map(ToOwned::to_owned),
                        crlf: s.get("crlf").and_then(Value::as_bool),
                        ms: s.get("ms").and_then(Value::as_u64),
                        key: s.get("key").and_then(Value::as_str).map(ToOwned::to_owned),
                        instance_id: s
                            .get("instanceId")
                            .and_then(Value::as_str)
                            .map(ToOwned::to_owned),
                        action_id: s
                            .get("actionId")
                            .and_then(Value::as_str)
                            .map(ToOwned::to_owned),
                    });
                }
            }
        } else if let Some(text) = item.get("text").and_then(Value::as_str) {
            let mode = item
                .get("mode")
                .and_then(Value::as_str)
                .unwrap_or("ascii")
                .to_string();
            let crlf = item
                .get("crlf")
                .and_then(Value::as_bool)
                .or_else(|| {
                    item.get("newline")
                        .and_then(Value::as_str)
                        .map(|n| n != "none" && !n.is_empty())
                })
                .unwrap_or(true);
            steps.push(ImportedMacroStep {
                step_type: "cmd".into(),
                text: Some(text.to_string()),
                mode: Some(mode),
                crlf: Some(crlf),
                ms: None,
                key: None,
                instance_id: None,
                action_id: None,
            });
        }
        macros.push(ImportedMacro {
            name,
            group,
            icon,
            steps,
        });
    }

    Ok(MacroImportResult {
        macros,
        dropped_legacy_steps,
    })
}

/// 解析 MobaXterm `.mxtmacros` 文本格式（识别名称、文本行、`SLEEP` 延时与 `<RETURN>`）
pub fn import_moba_macros(raw: &str) -> Vec<ImportedMacro> {
    let mut macros = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('[') || !trimmed.contains('=') {
            continue;
        }
        let Some((name, body)) = trimmed.split_once('=') else {
            continue;
        };
        let mut steps = Vec::new();
        for token in body.split('%') {
            let t = token.trim();
            if t.is_empty() {
                continue;
            }
            if let Some(rest) = t.strip_prefix("SLEEP ") {
                if let Ok(ms) = rest.trim().parse::<u64>() {
                    steps.push(ImportedMacroStep {
                        step_type: "sleep".into(),
                        text: None,
                        mode: None,
                        crlf: None,
                        ms: Some(ms),
                        key: None,
                        instance_id: None,
                        action_id: None,
                    });
                }
            } else if t.eq_ignore_ascii_case("RETURN") {
                steps.push(ImportedMacroStep {
                    step_type: "key".into(),
                    text: None,
                    mode: None,
                    crlf: None,
                    ms: None,
                    key: Some("\r".into()),
                    instance_id: None,
                    action_id: None,
                });
            } else {
                steps.push(ImportedMacroStep {
                    step_type: "cmd".into(),
                    text: Some(t.to_string()),
                    mode: Some("ascii".into()),
                    crlf: Some(false),
                    ms: None,
                    key: None,
                    instance_id: None,
                    action_id: None,
                });
            }
        }
        if !steps.is_empty() {
            macros.push(ImportedMacro {
                name: name.trim().to_string(),
                group: None,
                icon: None,
                steps,
            });
        }
    }
    macros
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drops_legacy_device_action_steps_during_json_import() {
        let raw = r#"{"items":[{"name":"boot","steps":[{"type":"text","text":"reboot"},{"type":"device-action"},{"type":"delay","ms":500}]}]}"#;
        let res = import_devkit_macros_json(raw).unwrap();
        assert_eq!(res.dropped_legacy_steps, 1);
        assert_eq!(res.macros.len(), 1);
        assert_eq!(res.macros[0].steps.len(), 2);
    }

    #[test]
    fn imports_devkit_exported_list_json_preserving_group_icon_and_legacy_without_icon() {
        let raw = "\u{feff}{\"list\":[{\"name\":\"查看版本\",\"group\":\"调试\",\"icon\":\"preset:cpu\",\"steps\":[{\"type\":\"cmd\",\"text\":\"uname -a\",\"mode\":\"ascii\",\"crlf\":true},{\"type\":\"sleep\",\"ms\":200},{\"type\":\"key\",\"key\":\"\\r\"}]},{\"name\":\"旧版命令\",\"steps\":[{\"type\":\"cmd\",\"text\":\"ls\",\"mode\":\"ascii\",\"crlf\":true}]}]}";
        let res = import_devkit_macros_json(raw).unwrap();
        assert_eq!(res.macros.len(), 2);
        assert_eq!(res.macros[0].name, "查看版本");
        assert_eq!(res.macros[0].group.as_deref(), Some("调试"));
        assert_eq!(res.macros[0].icon.as_deref(), Some("preset:cpu"));
        assert_eq!(res.macros[0].steps.len(), 3);
        assert_eq!(res.macros[0].steps[0].step_type, "cmd");
        assert_eq!(res.macros[0].steps[0].crlf, Some(true));
        assert_eq!(res.macros[0].steps[0].mode.as_deref(), Some("ascii"));
        assert_eq!(res.macros[1].name, "旧版命令");
        assert_eq!(res.macros[1].icon, None);
    }

    #[test]
    fn parses_mobaxterm_macro_lines() {
        let raw = "[Macros]\nReboot=reboot%RETURN%SLEEP 1000%dmesg%RETURN%\n";
        let list = import_moba_macros(raw);
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].name, "Reboot");
        assert_eq!(list[0].steps.len(), 5);
        assert_eq!(list[0].steps[2].ms, Some(1000));
    }
}
