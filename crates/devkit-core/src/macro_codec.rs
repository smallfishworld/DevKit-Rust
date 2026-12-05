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
    pub ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ImportedMacro {
    pub name: String,
    pub steps: Vec<ImportedMacroStep>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct MacroImportResult {
    pub macros: Vec<ImportedMacro>,
    pub dropped_legacy_steps: usize,
}

/// 兼容导入 DevKit JSON 宏：自动过滤已移除的 `device-action` 旧步骤，保留其余有效步骤
pub fn import_devkit_macros_json(raw: &str) -> Result<MacroImportResult, String> {
    let val: Value = serde_json::from_str(raw).map_err(|e| format!("宏 JSON 解析失败: {e}"))?;
    let list = val
        .as_array()
        .or_else(|| val.get("items").and_then(Value::as_array))
        .ok_or_else(|| "宏 JSON 须为数组或包含 items 数组".to_string())?;

    let mut macros = Vec::new();
    let mut dropped_legacy_steps = 0usize;

    for item in list {
        let name = item
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("未命名宏")
            .to_string();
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
                        ms: s.get("ms").and_then(Value::as_u64),
                        key: s.get("key").and_then(Value::as_str).map(ToOwned::to_owned),
                    });
                }
            }
        }
        macros.push(ImportedMacro { name, steps });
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
                        step_type: "delay".into(),
                        text: None,
                        ms: Some(ms),
                        key: None,
                    });
                }
            } else if t.eq_ignore_ascii_case("RETURN") {
                steps.push(ImportedMacroStep {
                    step_type: "key".into(),
                    text: None,
                    ms: None,
                    key: Some("Enter".into()),
                });
            } else {
                steps.push(ImportedMacroStep {
                    step_type: "text".into(),
                    text: Some(t.to_string()),
                    ms: None,
                    key: None,
                });
            }
        }
        if !steps.is_empty() {
            macros.push(ImportedMacro {
                name: name.trim().to_string(),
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
    fn parses_mobaxterm_macro_lines() {
        let raw = "[Macros]\nReboot=reboot%RETURN%SLEEP 1000%dmesg%RETURN%\n";
        let list = import_moba_macros(raw);
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].name, "Reboot");
        assert_eq!(list[0].steps.len(), 5);
        assert_eq!(list[0].steps[2].ms, Some(1000));
    }
}
