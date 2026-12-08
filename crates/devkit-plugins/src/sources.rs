use anyhow::{anyhow, Result};
use devkit_core::plugin_contract::{is_valid_plugin_id, satisfies_min_version};
use notify::{Event, RecommendedWatcher, RecursiveMode, Watcher};
use reqwest::redirect::Policy;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};
use url::Url;

pub const OFFICIAL_PLUGIN_SOURCE_ID: &str = "devkit-official";
pub const OFFICIAL_PLUGIN_SOURCE_NAME: &str = "DevKit 官方扩展源";
pub const OFFICIAL_PLUGIN_SOURCE_URL: &str =
    "https://github.com/smallfishworld/DevKit-Plugins/releases/download/install-index-v2/index.json";
pub const MAX_SOURCE_INDEX_BYTES: usize = 512 * 1024;
pub const MAX_PLUGIN_PACKAGE_BYTES: usize = 4 * 1024 * 1024;

const ALLOWED_TRANSPORTS: &[&str] = &["serial", "ssh", "net", "pty"];
const GITHUB_MIRROR_PREFIXES: &[&str] = &[
    "https://gh-proxy.com/",
    "https://ghfast.top/",
];

fn default_api_v2() -> u32 {
    2
}

/// 兼容字符串原因（v2 规范）与旧布尔值两种 `deprecated` 字段形态
fn deserialize_deprecated<'de, D>(deserializer: D) -> std::result::Result<Option<String>, D::Error>
where
    D: Deserializer<'de>,
{
    let val = Option::<Value>::deserialize(deserializer)?;
    match val {
        None | Some(Value::Null) | Some(Value::Bool(false)) => Ok(None),
        Some(Value::Bool(true)) => Ok(Some("该插件已标记弃用".into())),
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                Ok(None)
            } else {
                Ok(Some(trimmed.to_string()))
            }
        }
        _ => Err(serde::de::Error::custom("deprecated 字段类型无效")),
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SourceEntryV2 {
    pub id: String,
    #[serde(default)]
    pub name: String,
    pub version: String,
    #[serde(default = "default_api_v2")]
    pub api_version: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_host_version: Option<String>,
    pub sha256: String,
    pub url: String,
    #[serde(default)]
    pub transports: Vec<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_deprecated"
    )]
    pub deprecated: Option<String>,
    #[serde(default)]
    pub yanked: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginSourceRecord {
    pub id: String,
    pub name: String,
    pub url: String,
    #[serde(default)]
    pub official: bool,
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refreshed_at: Option<u64>,
    #[serde(default)]
    pub entries: Vec<SourceEntryV2>,
}

fn default_enabled() -> bool {
    true
}

impl PluginSourceRecord {
    pub fn official_default() -> Self {
        Self {
            id: OFFICIAL_PLUGIN_SOURCE_ID.into(),
            name: OFFICIAL_PLUGIN_SOURCE_NAME.into(),
            url: OFFICIAL_PLUGIN_SOURCE_URL.into(),
            official: true,
            enabled: true,
            refreshed_at: None,
            entries: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtensionSourceIndexV2 {
    pub version: u32,
    pub plugins: Vec<SourceEntryV2>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstallPolicyVerdict {
    Allowed { deprecated: bool },
    Blocked(String),
}

pub fn validate_https_url(raw: &str, base: Option<&str>) -> Result<Url> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 2048 {
        return Err(anyhow!("扩展源地址无效"));
    }
    let parsed = match base {
        Some(b) => Url::parse(b)
            .and_then(|bu| bu.join(trimmed))
            .map_err(|_| anyhow!("扩展源地址格式无效: {trimmed}"))?,
        None => Url::parse(trimmed).map_err(|_| anyhow!("扩展源地址格式无效: {trimmed}"))?,
    };
    if parsed.scheme() != "https"
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.fragment().is_some()
    {
        return Err(anyhow!("请输入不含凭据或片段的 HTTPS 地址"));
    }
    Ok(parsed)
}

pub fn parse_source_index_v2(raw_bytes: &[u8], index_url: &str) -> Result<Vec<SourceEntryV2>> {
    let parsed: ExtensionSourceIndexV2 = serde_json::from_slice(raw_bytes)
        .map_err(|e| anyhow!("扩展索引 JSON 格式无效: {e}"))?;
    if parsed.version != 2 || parsed.plugins.len() > 128 {
        return Err(anyhow!("需要版本 2 的扩展索引，最多 128 个插件"));
    }
    let mut ids = HashSet::new();
    let mut result = Vec::with_capacity(parsed.plugins.len());
    for mut item in parsed.plugins {
        let id = item.id.trim().to_string();
        if !is_valid_plugin_id(&id) || !ids.insert(id.clone()) {
            return Err(anyhow!("扩展索引包含无效或重复插件 ID: {}", item.id));
        }
        item.id = id;
        if item.name.trim().is_empty() {
            item.name = item.id.clone();
        } else {
            item.name = item.name.trim().to_string();
        }
        item.version = item.version.trim().to_string();
        if item.version.is_empty() || item.version.len() > 64 {
            return Err(anyhow!("插件 {} 版本字段无效", item.id));
        }
        if item.api_version != 2 {
            return Err(anyhow!("扩展索引条目仅支持 apiVersion 2"));
        }
        item.sha256 = item.sha256.trim().to_ascii_lowercase();
        if item.sha256.len() != 64 || !item.sha256.chars().all(|c| c.is_ascii_hexdigit()) {
            return Err(anyhow!("插件 {} 缺少有效的 SHA-256", item.id));
        }
        let resolved_url = validate_https_url(&item.url, Some(index_url))?;
        item.url = resolved_url.to_string();
        let mut dedup_transports = Vec::new();
        for t in &item.transports {
            if !ALLOWED_TRANSPORTS.contains(&t.as_str()) {
                return Err(anyhow!("插件 {} 的 transports 字段无效: {t}", item.id));
            }
            if !dedup_transports.contains(t) {
                dedup_transports.push(t.clone());
            }
        }
        item.transports = dedup_transports;
        result.push(item);
    }
    Ok(result)
}

async fn fetch_single_https_bounded(
    client: &reqwest::Client,
    initial_url: &str,
    max_bytes: usize,
) -> Result<Vec<u8>> {
    let mut current = validate_https_url(initial_url, None)?;
    let mut resp = client
        .get(current.clone())
        .header("Accept", "application/json, */*")
        .header("User-Agent", "DevKit-Rust/plugin-sources")
        .send()
        .await?;

    for _hop in 0..4 {
        let status = resp.status();
        if status.is_redirection() {
            let Some(loc) = resp.headers().get("location").and_then(|v| v.to_str().ok()) else {
                return Err(anyhow!("扩展源重定向缺少 Location"));
            };
            current = validate_https_url(loc, Some(current.as_str()))?;
            resp = client
                .get(current.clone())
                .header("Accept", "application/json, */*")
                .header("User-Agent", "DevKit-Rust/plugin-sources")
                .send()
                .await?;
            continue;
        }
        break;
    }

    if !resp.status().is_success() {
        return Err(anyhow!("扩展源请求失败（HTTP {}）", resp.status().as_u16()));
    }
    if let Some(len) = resp.content_length() {
        if len as usize > max_bytes {
            return Err(anyhow!("扩展源响应超过大小限制"));
        }
    }

    let mut out = Vec::new();
    let mut resp = resp;
    while let Some(chunk) = resp.chunk().await? {
        if out.len() + chunk.len() > max_bytes {
            return Err(anyhow!("扩展源响应超过大小限制"));
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

/// 下载扩展源索引或插件包：优先直连 HTTPS；若为 GitHub 资源且直连失败/超时，自动回退镜像（安装包仍严格校验 SHA-256）。
pub async fn fetch_https_bounded(url: &str, max_bytes: usize) -> Result<Vec<u8>> {
    let target = validate_https_url(url, None)?;
    let client = reqwest::Client::builder()
        .redirect(Policy::none())
        .connect_timeout(Duration::from_secs(8))
        .timeout(Duration::from_secs(20))
        .build()?;

    let mut candidates = vec![target.to_string()];
    if target.host_str() == Some("github.com") {
        for prefix in GITHUB_MIRROR_PREFIXES {
            candidates.push(format!("{prefix}{target}"));
        }
    }

    let mut last_err: Option<anyhow::Error> = None;
    for candidate in candidates {
        match fetch_single_https_bounded(&client, &candidate, max_bytes).await {
            Ok(bytes) => return Ok(bytes),
            Err(e) => last_err = Some(e),
        }
    }
    Err(last_err.unwrap_or_else(|| anyhow!("扩展源下载失败")))
}

pub fn evaluate_source_entry(entry: &SourceEntryV2, host_version: &str) -> InstallPolicyVerdict {
    if entry.yanked {
        return InstallPolicyVerdict::Blocked("该插件版本已被扩展源撤回（yanked），禁止安装".into());
    }
    if entry.api_version != 2 {
        return InstallPolicyVerdict::Blocked(format!(
            "不支持的 apiVersion: {}，仅支持 2",
            entry.api_version
        ));
    }
    if let Some(ref min_host) = entry.min_host_version {
        if !min_host.trim().is_empty() && !satisfies_min_version(host_version, min_host) {
            return InstallPolicyVerdict::Blocked(format!(
                "当前宿主版本 {} 低于插件要求的最低版本 {}",
                host_version, min_host
            ));
        }
    }
    if entry.sha256.trim().len() != 64 || !entry.sha256.chars().all(|c| c.is_ascii_hexdigit()) {
        return InstallPolicyVerdict::Blocked("扩展源条目缺少合法的 SHA-256 校验和".into());
    }
    InstallPolicyVerdict::Allowed {
        deprecated: entry.deprecated.is_some(),
    }
}

pub fn verify_package_sha256(bytes: &[u8], expected_hex: &str) -> bool {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let actual: String = hasher
        .finalize()
        .iter()
        .map(|b| format!("{:02x}", b))
        .collect();
    actual.eq_ignore_ascii_case(expected_hex.trim())
}

pub struct PluginDevWatcher {
    _watcher: RecommendedWatcher,
}

impl PluginDevWatcher {
    pub fn watch_dir<F>(dir: &Path, debounce: Duration, on_change: F) -> Result<Self>
    where
        F: Fn() + Send + Sync + 'static,
    {
        let cb = Arc::new(on_change);
        let last = Arc::new(std::sync::Mutex::new(Instant::now() - debounce));
        let mut watcher = notify::recommended_watcher(move |res: notify::Result<Event>| {
            if let Ok(ev) = res {
                if !ev.paths.is_empty() {
                    if let Ok(mut guard) = last.lock() {
                        if guard.elapsed() >= debounce {
                            *guard = Instant::now();
                            cb();
                        }
                    }
                }
            }
        })
        .map_err(|e| anyhow!("创建插件目录监听失败: {e}"))?;

        watcher
            .watch(dir, RecursiveMode::Recursive)
            .map_err(|e| anyhow!("监听插件目录失败: {e}"))?;
        Ok(Self { _watcher: watcher })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_entry() -> SourceEntryV2 {
        SourceEntryV2 {
            id: "devkit.serial-url-relay".into(),
            name: "串口取数回传".into(),
            version: "1.1.0".into(),
            api_version: 2,
            min_host_version: Some("0.1.10".into()),
            sha256: "a".repeat(64),
            url: "https://example.com/plugin.devkit-plugin.json".into(),
            transports: vec!["serial".into()],
            deprecated: None,
            yanked: false,
        }
    }

    #[test]
    fn blocks_yanked_and_incompatible_entries_and_flags_deprecated() {
        let mut e = sample_entry();
        assert_eq!(
            evaluate_source_entry(&e, "0.3.4"),
            InstallPolicyVerdict::Allowed { deprecated: false }
        );

        e.deprecated = Some("请升级到 v2".into());
        assert_eq!(
            evaluate_source_entry(&e, "0.3.4"),
            InstallPolicyVerdict::Allowed { deprecated: true }
        );

        e.yanked = true;
        assert!(matches!(
            evaluate_source_entry(&e, "0.3.4"),
            InstallPolicyVerdict::Blocked(_)
        ));

        let mut old_host = sample_entry();
        old_host.min_host_version = Some("1.0.0".into());
        assert!(matches!(
            evaluate_source_entry(&old_host, "0.3.4"),
            InstallPolicyVerdict::Blocked(_)
        ));
    }

    #[test]
    fn parses_real_official_index_v2_json() {
        let raw = r#"{
            "version": 2,
            "plugins": [
                {
                    "id": "devkit.serial-url-relay",
                    "name": "串口取数回传",
                    "version": "1.1.0",
                    "apiVersion": 2,
                    "transports": ["serial"],
                    "url": "https://github.com/smallfishworld/DevKit-Plugins/releases/download/serial-url-relay/v1.1.0/devkit.serial-url-relay-1.1.0.devkit-plugin.json",
                    "sha256": "310fd51cfc94ca3a598e605aa2a83de46f6e3bcbd51dd778d3c4edcf92b3cca3"
                },
                {
                    "id": "devkit.text-hex-responder",
                    "name": "文本 / HEX 自动应答",
                    "version": "2.0.0",
                    "apiVersion": 2,
                    "transports": ["serial", "ssh", "net"],
                    "minHostVersion": "0.1.10",
                    "url": "https://github.com/smallfishworld/DevKit-Plugins/releases/download/text-hex-responder/v2.0.0/devkit.text-hex-responder-2.0.0.devkit-plugin.json",
                    "sha256": "8afb203466693d1773dc3673af9cf0d9be842252e317b2f23e369ee6316551f7"
                }
            ]
        }"#
        .as_bytes();
        let entries = parse_source_index_v2(raw, OFFICIAL_PLUGIN_SOURCE_URL).unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].id, "devkit.serial-url-relay");
        assert!(entries[0].min_host_version.is_none());
        assert_eq!(entries[1].id, "devkit.text-hex-responder");
        assert_eq!(entries[1].min_host_version.as_deref(), Some("0.1.10"));
    }
}
