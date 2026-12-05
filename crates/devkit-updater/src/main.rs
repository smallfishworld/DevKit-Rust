use anyhow::{anyhow, Result};
use devkit_updater::swapper::apply_portable_update;
use std::collections::HashSet;
use std::path::PathBuf;
use std::process::Command;

/// 便携版独立更新器辅助二进制（`devkit-updater-helper`）：
/// 主进程退出后由本进程完成原子替换、用户文件迁回与失败自动回滚，再拉起新版本。
fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let get_arg = |flag: &str| -> Result<String> {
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

    let report = apply_portable_update(
        &app_dir,
        &staging_dir,
        &backup_dir,
        &old_manifest,
        &new_manifest,
    )?;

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
