use anyhow::{anyhow, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PreflightReport {
    pub ok: bool,
    pub symlink_entries: Vec<String>,
    pub name_conflicts: Vec<String>,
    pub user_entries: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ApplyReport {
    pub restored_user_entries: Vec<String>,
    pub leftover_backup_dir: Option<PathBuf>,
    pub leftover_entries: Vec<String>,
}

/// 退出前预检：拦截符号链接与用户自建文件与新版内置文件同名冲突
pub fn preflight_check(
    app_dir: &Path,
    old_manifest: &HashSet<String>,
    new_manifest: &HashSet<String>,
) -> Result<PreflightReport> {
    if !app_dir.is_dir() {
        return Err(anyhow!("程序目录不存在: {}", app_dir.display()));
    }
    let mut symlink_entries = Vec::new();
    let mut name_conflicts = Vec::new();
    let mut user_entries = Vec::new();

    for entry in fs::read_dir(app_dir)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let meta = fs::symlink_metadata(entry.path())?;
        if meta.file_type().is_symlink() {
            symlink_entries.push(name.clone());
            continue;
        }
        if !old_manifest.contains(&name) {
            if new_manifest.contains(&name) {
                name_conflicts.push(name);
            } else {
                user_entries.push(name);
            }
        }
    }

    let ok = symlink_entries.is_empty() && name_conflicts.is_empty();
    Ok(PreflightReport {
        ok,
        symlink_entries,
        name_conflicts,
        user_entries,
    })
}

/// 便携版原子替换与失败回滚：保护程序目录中用户自建文件，任何步骤失败自动恢复旧版
pub fn apply_portable_update(
    app_dir: &Path,
    staging_dir: &Path,
    backup_root: &Path,
    old_manifest: &HashSet<String>,
    new_manifest: &HashSet<String>,
) -> Result<ApplyReport> {
    let pre = preflight_check(app_dir, old_manifest, new_manifest)?;
    if !pre.ok {
        return Err(anyhow!(
            "更新预检未通过：符号链接={:?}，用户文件同名冲突={:?}",
            pre.symlink_entries,
            pre.name_conflicts
        ));
    }

    let old_backup = backup_root.join("old-app");
    let user_backup = backup_root.join("user-files");
    fs::create_dir_all(&old_backup)?;
    fs::create_dir_all(&user_backup)?;

    let mut moved_old: Vec<String> = Vec::new();
    let mut moved_user: Vec<String> = Vec::new();
    let mut installed_new: Vec<String> = Vec::new();

    let result = (|| -> Result<()> {
        // 1. 备份用户自建文件与目录
        for name in &pre.user_entries {
            fs::rename(app_dir.join(name), user_backup.join(name))?;
            moved_user.push(name.clone());
        }
        // 2. 移出旧版内置文件至回滚区
        for name in old_manifest {
            let src = app_dir.join(name);
            if src.exists() {
                fs::rename(&src, old_backup.join(name))?;
                moved_old.push(name.clone());
            }
        }
        // 3. 原子迁入新版文件
        for name in new_manifest {
            let src = staging_dir.join(name);
            if !src.exists() {
                return Err(anyhow!("新版暂存包缺少清单文件: {name}"));
            }
            fs::rename(&src, app_dir.join(name))?;
            installed_new.push(name.clone());
        }
        Ok(())
    })();

    if let Err(err) = result {
        // 完整回滚：移回已安装的新文件，恢复旧版内置文件与全部用户文件
        for name in installed_new.into_iter().rev() {
            let _ = fs::rename(app_dir.join(&name), staging_dir.join(&name));
        }
        for name in moved_old.into_iter().rev() {
            let _ = fs::rename(old_backup.join(&name), app_dir.join(&name));
        }
        for name in moved_user.into_iter().rev() {
            let _ = fs::rename(user_backup.join(&name), app_dir.join(&name));
        }
        return Err(anyhow!("便携更新失败并已自动回滚原版本: {err}"));
    }

    // 4. 将用户自建文件放回原处；无法放回的原样留在备份目录绝不删除
    let mut restored_user_entries = Vec::new();
    let mut leftover_entries = Vec::new();
    for name in moved_user {
        let src = user_backup.join(&name);
        let dst = app_dir.join(&name);
        if fs::rename(&src, &dst).is_ok() {
            restored_user_entries.push(name);
        } else {
            leftover_entries.push(name);
        }
    }

    let _ = fs::remove_dir_all(&old_backup);
    let leftover_backup_dir = if leftover_entries.is_empty() {
        let _ = fs::remove_dir_all(&user_backup);
        None
    } else {
        Some(user_backup)
    };

    Ok(ApplyReport {
        restored_user_entries,
        leftover_backup_dir,
        leftover_entries,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_case_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("devkit_updater_{name}_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn harness_preserves_user_files_and_rolls_back_on_missing_staging_file() {
        let root = temp_case_dir("preserve_and_rollback");
        let app_dir = root.join("app");
        let staging = root.join("staging");
        let backup = root.join("backup");
        fs::create_dir_all(&app_dir).unwrap();
        fs::create_dir_all(&staging).unwrap();

        fs::write(app_dir.join("DevKit.exe"), b"old-bin").unwrap();
        fs::create_dir_all(app_dir.join("my-notes")).unwrap();
        fs::write(app_dir.join("my-notes/todo.txt"), b"keep-me").unwrap();

        let old_m: HashSet<String> = ["DevKit.exe".into()].into();
        let new_m: HashSet<String> = ["DevKit.exe".into(), "missing.dll".into()].into();
        fs::write(staging.join("DevKit.exe"), b"new-bin").unwrap();

        // 1. 故意缺少 missing.dll 触发失败并自动回滚
        let err = apply_portable_update(&app_dir, &staging, &backup, &old_m, &new_m);
        assert!(err.is_err());
        assert_eq!(fs::read(app_dir.join("DevKit.exe")).unwrap(), b"old-bin");
        assert_eq!(fs::read(app_dir.join("my-notes/todo.txt")).unwrap(), b"keep-me");

        // 2. 补齐 missing.dll 后正常完成原子替换，用户资料文件夹完好保留
        fs::write(staging.join("missing.dll"), b"dll").unwrap();
        let report = apply_portable_update(&app_dir, &staging, &backup, &old_m, &new_m).unwrap();
        assert_eq!(fs::read(app_dir.join("DevKit.exe")).unwrap(), b"new-bin");
        assert_eq!(fs::read(app_dir.join("my-notes/todo.txt")).unwrap(), b"keep-me");
        assert_eq!(report.restored_user_entries, vec!["my-notes".to_string()]);
        assert!(report.leftover_backup_dir.is_none());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn harness_blocks_user_file_name_conflict_before_exit() {
        let root = temp_case_dir("conflict");
        let app_dir = root.join("app");
        fs::create_dir_all(&app_dir).unwrap();
        fs::write(app_dir.join("DevKit.exe"), b"old").unwrap();
        fs::write(app_dir.join("new-plugin.dll"), b"user-own-file").unwrap();

        let old_m: HashSet<String> = ["DevKit.exe".into()].into();
        let new_m: HashSet<String> = ["DevKit.exe".into(), "new-plugin.dll".into()].into();
        let pre = preflight_check(&app_dir, &old_m, &new_m).unwrap();
        assert!(!pre.ok);
        assert_eq!(pre.name_conflicts, vec!["new-plugin.dll".to_string()]);

        let _ = fs::remove_dir_all(&root);
    }
}
