use semver::Version;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::{Component, Path};

fn default_config_schema() -> Value {
    json!({
        "type": "object",
        "properties": {}
    })
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginManifestV2 {
    pub id: String,
    pub name: String,
    pub version: String,
    pub api_version: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_host_version: Option<String>,
    pub entry: String,
    #[serde(default)]
    pub description: String,
    #[serde(default = "default_config_schema")]
    pub config_schema: Value,
    #[serde(default)]
    pub actions: Vec<Value>,
    #[serde(default)]
    pub auto_respond: bool,
    #[serde(default)]
    pub transports: Vec<String>,
    #[serde(default)]
    pub capabilities: Vec<String>,
}

pub fn satisfies_min_version(current: &str, min_required: &str) -> bool {
    let Ok(cur) = Version::parse(current.trim_start_matches('v')) else {
        return false;
    };
    let Ok(min) = Version::parse(min_required.trim_start_matches('v')) else {
        return false;
    };
    if min.pre.is_empty() {
        (cur.major, cur.minor, cur.patch) >= (min.major, min.minor, min.patch)
    } else {
        cur >= min
    }
}

pub fn is_safe_relative_entry(entry: &str) -> bool {
    if entry.trim().is_empty() || entry.contains('\0') {
        return false;
    }
    let path = Path::new(entry);
    if path.is_absolute() {
        return false;
    }
    for comp in path.components() {
        if matches!(comp, Component::ParentDir | Component::RootDir | Component::Prefix(_)) {
            return false;
        }
    }
    true
}

pub fn is_valid_plugin_id(id: &str) -> bool {
    if id.is_empty() || id.len() > 96 {
        return false;
    }
    let mut chars = id.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first.is_ascii_lowercase() || first.is_ascii_digit()) {
        return false;
    }
    chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '.' | '_' | '-'))
}

pub fn validate_manifest_v2(
    manifest: &PluginManifestV2,
    host_version: &str,
) -> Result<(), String> {
    if !is_valid_plugin_id(manifest.id.trim()) {
        return Err(format!("插件 id 无效: {}", manifest.id));
    }
    if manifest.name.trim().is_empty() || manifest.name.len() > 128 {
        return Err("插件名称无效".into());
    }
    if manifest.api_version != 2 {
        return Err(format!("不支持的 apiVersion: {}，仅支持 2", manifest.api_version));
    }
    if Version::parse(manifest.version.trim_start_matches('v')).is_err() {
        return Err(format!("插件版本不是合法语义版本: {}", manifest.version));
    }
    if let Some(ref min_host) = manifest.min_host_version {
        if !min_host.trim().is_empty() && !satisfies_min_version(host_version, min_host) {
            return Err(format!(
                "当前宿主版本 {} 低于插件要求最低版本 {}",
                host_version, min_host
            ));
        }
    }
    if !is_safe_relative_entry(&manifest.entry) {
        return Err(format!("插件入口路径越界或非法: {}", manifest.entry));
    }
    Ok(())
}

pub fn is_field_visible(field_schema: &Value, form_values: &Value) -> bool {
    let Some(cond) = field_schema.get("x-visibleWhen") else {
        return true;
    };
    let Some(cond_obj) = cond.as_object() else {
        return true;
    };
    let Some(values_obj) = form_values.as_object() else {
        return false;
    };
    for (key, expected) in cond_obj {
        let actual = values_obj.get(key);
        match (actual, expected) {
            (Some(a), Value::Array(arr)) => {
                if !arr.iter().any(|v| v == a) {
                    return false;
                }
            }
            (Some(a), exp) => {
                if a != exp {
                    return false;
                }
            }
            (None, _) => return false,
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn validates_manifest_and_rejects_traversal() {
        let m = PluginManifestV2 {
            id: "devkit.serial-url-relay".into(),
            name: "Serial URL Relay".into(),
            version: "1.2.0".into(),
            api_version: 2,
            min_host_version: Some("0.1.0".into()),
            entry: "src/index.cjs".into(),
            description: "demo".into(),
            config_schema: json!({ "type": "object", "properties": {} }),
            actions: vec![json!({ "id": "run", "label": "Run" })],
            auto_respond: true,
            transports: vec!["serial".into()],
            capabilities: vec!["stream.read".into()],
        };
        assert!(validate_manifest_v2(&m, "0.3.4").is_ok());
        assert!(validate_manifest_v2(&m, "0.0.9").is_err());

        // 省略 minHostVersion 时同样应合法（官方 serial-url-relay 形态）
        let mut no_min = m.clone();
        no_min.min_host_version = None;
        assert!(validate_manifest_v2(&no_min, "0.1.0-beta.1").is_ok());

        let mut bad = m.clone();
        bad.entry = "../escape.js".into();
        assert!(validate_manifest_v2(&bad, "0.3.4").is_err());
    }

    #[test]
    fn evaluates_visible_when_conditions() {
        let schema = json!({ "type": "boolean", "x-visibleWhen": { "mode": "text" } });
        assert!(is_field_visible(&schema, &json!({ "mode": "text" })));
        assert!(!is_field_visible(&schema, &json!({ "mode": "hex" })));
    }
}
