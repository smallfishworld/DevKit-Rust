pub mod github;
pub mod swapper;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DistributionKind {
    Installer,
    Zip,
    Portable,
    Unsupported,
}

/// 根据程序所在目录的标识文件或卸载程序识别当前 Windows 分发形态（安装版 / 解压版 / 便携单文件版）
pub fn detect_distribution_kind_in_dir(app_dir: &std::path::Path) -> DistributionKind {
    let marker = app_dir.join(".devkit-distribution");
    if let Ok(raw) = std::fs::read_to_string(&marker) {
        match raw.trim().to_ascii_lowercase().as_str() {
            "installer" => return DistributionKind::Installer,
            "zip" => return DistributionKind::Zip,
            "portable" => return DistributionKind::Portable,
            _ => {}
        }
    }
    // NSIS 安装版固定在安装目录生成 uninstall.exe（大小写不敏感检查）
    if app_dir.join("uninstall.exe").is_file() || app_dir.join("Uninstall.exe").is_file() {
        return DistributionKind::Installer;
    }
    DistributionKind::Portable
}

/// 识别当前运行实例的分发形态（Windows 自动识别安装版 / 解压版 / 便携版；非 Windows 为 Unsupported）
pub fn detect_distribution_kind(current_exe: &std::path::Path) -> DistributionKind {
    if !cfg!(target_os = "windows") {
        return DistributionKind::Unsupported;
    }
    let Some(dir) = current_exe.parent() else {
        return DistributionKind::Portable;
    };
    detect_distribution_kind_in_dir(dir)
}

/// 各 Windows 分发形态对应的固定发布包名（不带版本号，避免升级后解压目录名变动）
pub fn expected_windows_asset_name(kind: DistributionKind) -> &'static str {
    match kind {
        DistributionKind::Installer => "DevKit-setup-win-x64.exe",
        DistributionKind::Zip => "DevKit-win-x64.zip",
        DistributionKind::Portable | DistributionKind::Unsupported => "DevKit-portable.exe",
    }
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

    #[test]
    fn detects_installer_zip_and_portable_distributions() {
        let root = std::env::temp_dir().join(format!("devkit_dist_detect_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);

        let portable_dir = root.join("portable");
        std::fs::create_dir_all(&portable_dir).unwrap();
        assert_eq!(
            detect_distribution_kind_in_dir(&portable_dir),
            DistributionKind::Portable
        );

        let zip_dir = root.join("zip");
        std::fs::create_dir_all(&zip_dir).unwrap();
        std::fs::write(zip_dir.join(".devkit-distribution"), "zip\n").unwrap();
        assert_eq!(
            detect_distribution_kind_in_dir(&zip_dir),
            DistributionKind::Zip
        );

        let inst_dir = root.join("installer");
        std::fs::create_dir_all(&inst_dir).unwrap();
        std::fs::write(inst_dir.join("uninstall.exe"), b"stub").unwrap();
        assert_eq!(
            detect_distribution_kind_in_dir(&inst_dir),
            DistributionKind::Installer
        );

        assert_eq!(
            expected_windows_asset_name(DistributionKind::Installer),
            "DevKit-setup-win-x64.exe"
        );
        assert_eq!(
            expected_windows_asset_name(DistributionKind::Zip),
            "DevKit-win-x64.zip"
        );
        assert_eq!(
            expected_windows_asset_name(DistributionKind::Portable),
            "DevKit-portable.exe"
        );

        let _ = std::fs::remove_dir_all(&root);
    }
}
