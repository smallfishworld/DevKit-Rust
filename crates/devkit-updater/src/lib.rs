pub mod github;
pub mod swapper;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DistributionKind {
    Installer,
    Portable,
    Unsupported,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateState {
    pub phase: String,
    pub current_version: String,
    pub supported: bool,
    pub format: DistributionKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub release: Option<github::ReleaseCandidate>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mirror: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub received: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub speed: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub installable: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message_code: Option<String>,
}

impl UpdateState {
    pub fn idle(current_version: &str, format: DistributionKind) -> Self {
        Self {
            phase: "idle".into(),
            current_version: current_version.into(),
            supported: format != DistributionKind::Unsupported,
            format,
            release: None,
            mirror: None,
            source: None,
            received: None,
            speed: None,
            installable: None,
            message: None,
            message_code: None,
        }
    }
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hasher
        .finalize()
        .iter()
        .map(|b| format!("{:02x}", b))
        .collect()
}

pub fn verify_sha256(bytes: &[u8], expected_hex: &str) -> bool {
    sha256_hex(bytes).eq_ignore_ascii_case(expected_hex.trim())
}

/// 便携版单文件自更新执行入口：由主程序复制自身到临时目录并以 `--devkit-apply-update` 拉起，
/// 等待主进程释放文件锁后完成原子替换、用户文件迁回与失败自动回滚，最后重拉新版主程序。
pub fn run_apply_update_from_args(args: &[String]) -> anyhow::Result<()> {
    use anyhow::anyhow;
    use std::collections::HashSet;
    use std::path::PathBuf;
    use std::process::Command;

    let get_arg = |flag: &str| -> anyhow::Result<String> {
        args.windows(2)
            .find(|w| w[0] == flag)
            .map(|w| w[1].clone())
            .ok_or_else(|| anyhow!("缺少参数: {flag}"))
    };

    let app_dir = PathBuf::from(get_arg("--app-dir")?);
    let staging_dir = PathBuf::from(get_arg("--staging-dir")?);
    let backup_dir = PathBuf::from(get_arg("--backup-dir")?);
    let old_manifest: HashSet<String> = serde_json::from_str(&std::fs::read_to_string(
        get_arg("--old-manifest")?,
    )?)?;
    let new_manifest: HashSet<String> = serde_json::from_str(&std::fs::read_to_string(
        get_arg("--new-manifest")?,
    )?)?;
    let relaunch = get_arg("--relaunch").ok();
    let wait_ms = get_arg("--wait-ms")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(0);
    if wait_ms > 0 {
        std::thread::sleep(std::time::Duration::from_millis(wait_ms.min(10_000)));
    }

    let mut report = None;
    let mut last_err = None;
    for attempt in 0..10 {
        match swapper::apply_portable_update(
            &app_dir,
            &staging_dir,
            &backup_dir,
            &old_manifest,
            &new_manifest,
        ) {
            Ok(r) => {
                report = Some(r);
                break;
            }
            Err(e) => {
                last_err = Some(e);
                if attempt < 9 {
                    std::thread::sleep(std::time::Duration::from_millis(300));
                }
            }
        }
    }
    let report = match report {
        Some(r) => r,
        None => return Err(last_err.unwrap_or_else(|| anyhow!("便携更新失败"))),
    };

    if let Some(leftover_dir) = report.leftover_backup_dir {
        let marker = app_dir.join(".devkit-leftover-backup");
        let _ = std::fs::write(marker, leftover_dir.to_string_lossy().as_bytes());
    }

    if let Some(exe) = relaunch {
        let _ = Command::new(exe)
            .env("DEVKIT_UPDATE_HANDOFF", "1")
            .spawn();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verifies_sha256_checksum() {
        let hex = sha256_hex(b"devkit-rust");
        assert!(verify_sha256(b"devkit-rust", &hex));
        assert!(!verify_sha256(b"devkit-rust!", &hex));
    }
}
