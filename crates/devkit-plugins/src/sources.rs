use anyhow::{anyhow, Result};
use devkit_core::plugin_contract::satisfies_min_version;
use notify::{Event, RecommendedWatcher, RecursiveMode, Watcher};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SourceEntryV2 {
    pub id: String,
    pub version: String,
    pub api_version: u32,
    pub min_host_version: String,
    pub sha256: String,
    pub url: String,
    #[serde(default)]
    pub transports: Vec<String>,
    #[serde(default)]
    pub deprecated: bool,
    #[serde(default)]
    pub yanked: bool,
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
    if !satisfies_min_version(host_version, &entry.min_host_version) {
        return InstallPolicyVerdict::Blocked(format!(
            "当前宿主版本 {} 低于插件要求的最低版本 {}",
            host_version, entry.min_host_version
        ));
    }
    if entry.sha256.trim().len() != 64 || !entry.sha256.chars().all(|c| c.is_ascii_hexdigit()) {
        return InstallPolicyVerdict::Blocked("扩展源条目缺少合法的 SHA-256 校验和".into());
    }
    InstallPolicyVerdict::Allowed {
        deprecated: entry.deprecated,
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
            id: "serial-url-relay".into(),
            version: "2.0.0".into(),
            api_version: 2,
            min_host_version: "0.1.0".into(),
            sha256: "a".repeat(64),
            url: "https://example.com/plugin.zip".into(),
            transports: vec!["serial".into()],
            deprecated: false,
            yanked: false,
        }
    }

    #[test]
    fn blocks_yanked_and_incompatible_entries_and_flags_deprecated() {
        let mut e = sample_entry();
        assert_eq!(
            evaluate_source_entry(&e, "0.2.0"),
            InstallPolicyVerdict::Allowed { deprecated: false }
        );

        e.deprecated = true;
        assert_eq!(
            evaluate_source_entry(&e, "0.2.0"),
            InstallPolicyVerdict::Allowed { deprecated: true }
        );

        e.yanked = true;
        assert!(matches!(
            evaluate_source_entry(&e, "0.2.0"),
            InstallPolicyVerdict::Blocked(_)
        ));

        let mut old_host = sample_entry();
        old_host.min_host_version = "1.0.0".into();
        assert!(matches!(
            evaluate_source_entry(&old_host, "0.2.0"),
            InstallPolicyVerdict::Blocked(_)
        ));
    }
}
