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

/// 单文件便携版原位重命名自更新（Windows/macOS/Linux 通用）：
/// 1. 将下载好的新版本拷贝到同目录 `*.new`（同分区保证原子 rename）
/// 2. 将当前正在运行的 `current_exe` 重命名为 `*.old`（Windows 允许重命名运行中的 exe）
/// 3. 将 `*.new` 重命名为 `current_exe`（失败立即把 `*.old` 改回原名实现无损回滚）
/// 4. 新版拉起后在启动时清理 `*.old`
pub fn replace_single_executable_in_place(
    current_exe: &Path,
    downloaded_new_exe: &Path,
) -> Result<PathBuf> {
    if !downloaded_new_exe.is_file() {
        return Err(anyhow!(
            "待替换的新版本文件不存在: {}",
            downloaded_new_exe.display()
        ));
    }
    let exe_name = current_exe
        .file_name()
        .ok_or_else(|| anyhow!("无法确定当前可执行文件名"))?
        .to_string_lossy();
    let new_path = current_exe.with_file_name(format!("{exe_name}.new"));
    let old_path = current_exe.with_file_name(format!("{exe_name}.old"));

    let _ = fs::remove_file(&new_path);
    let _ = fs::remove_file(&old_path);

    fs::copy(downloaded_new_exe, &new_path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&new_path, fs::Permissions::from_mode(0o755));
    }

    if let Err(err) = fs::rename(current_exe, &old_path) {
        let _ = fs::remove_file(&new_path);
        return Err(anyhow!("重命名旧版可执行文件失败: {err}"));
    }

    if let Err(err) = fs::rename(&new_path, current_exe) {
        let _ = fs::rename(&old_path, current_exe);
        let _ = fs::remove_file(&new_path);
        return Err(anyhow!("写入新版可执行文件失败（已自动回滚）: {err}"));
    }

    Ok(old_path)
}

/// 解压版（ZIP）原位自更新：
/// 从已校验 SHA-256 的 `DevKit-win-x64.zip` 中提取主可执行文件，直接复用单文件原位重命名替换 `current_exe`。
/// 全程不删除、不覆写目录里的任何用户文件或子文件夹，彻底避免老版“覆盖目录误删用户资料”的问题。
pub fn replace_from_zip_archive(current_exe: &Path, zip_path: &Path) -> Result<PathBuf> {
    let file = fs::File::open(zip_path)
        .map_err(|e| anyhow!("无法打开 ZIP 更新包 {}: {e}", zip_path.display()))?;
    let mut archive = zip::ZipArchive::new(file)
        .map_err(|e| anyhow!("解析 ZIP 更新包失败: {e}"))?;

    let target_name = current_exe
        .file_name()
        .map(|n| n.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_else(|| "devkit.exe".into());

    // 优先找同名 exe，其次找 DevKit.exe / devkit.exe，最后兜底任意顶层/一级 .exe（跳过路径穿越）
    let mut best_index: Option<(u8, usize)> = None;
    for i in 0..archive.len() {
        let entry = archive.by_index(i)?;
        if entry.is_dir() {
            continue;
        }
        let Some(enclosed) = entry.enclosed_name() else {
            continue;
        };
        let Some(fname) = enclosed.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        let lower = fname.to_ascii_lowercase();
        let rank = if lower == target_name {
            Some(0)
        } else if lower == "devkit.exe" || lower == "devkit-portable.exe" {
            Some(1)
        } else if lower.ends_with(".exe") {
            Some(2)
        } else {
            None
        };
        if let Some(r) = rank {
            if best_index.map(|(cur, _)| r < cur).unwrap_or(true) {
                best_index = Some((r, i));
            }
        }
    }

    let (_, idx) = best_index
        .ok_or_else(|| anyhow!("ZIP 更新包中未找到 DevKit 可执行文件"))?;

    let exe_name = current_exe
        .file_name()
        .ok_or_else(|| anyhow!("无法确定当前可执行文件名"))?
        .to_string_lossy();
    let extracted_tmp = current_exe.with_file_name(format!("{exe_name}.zip-extract.tmp"));
    let _ = fs::remove_file(&extracted_tmp);

    {
        let mut entry = archive.by_index(idx)?;
        let mut out = fs::File::create(&extracted_tmp)?;
        std::io::copy(&mut entry, &mut out)?;
        out.sync_all()?;
    }

    let swap_res = replace_single_executable_in_place(current_exe, &extracted_tmp);
    let _ = fs::remove_file(&extracted_tmp);
    let old_path = swap_res?;

    // 确保解压版目录标记保留
    if let Some(app_dir) = current_exe.parent() {
        let _ = fs::write(app_dir.join(".devkit-distribution"), "zip\n");
    }
    Ok(old_path)
}

/// 启动时清理上次原位自更新遗留的 `*.old` / `*.new` 文件（Windows 句柄释放短暂重试）
pub fn cleanup_stale_old_executable(current_exe: &Path) {
    let Some(exe_name) = current_exe.file_name().map(|n| n.to_string_lossy()) else {
        return;
    };
    let old_path = current_exe.with_file_name(format!("{exe_name}.old"));
    let new_path = current_exe.with_file_name(format!("{exe_name}.new"));
    let tmp_path = current_exe.with_file_name(format!("{exe_name}.zip-extract.tmp"));
    let _ = fs::remove_file(&new_path);
    let _ = fs::remove_file(&tmp_path);
    if !old_path.exists() {
        return;
    }
    for attempt in 0..8 {
        if fs::remove_file(&old_path).is_ok() || !old_path.exists() {
            break;
        }
        if attempt < 7 {
            std::thread::sleep(std::time::Duration::from_millis(250));
        }
    }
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

    #[test]
    fn in_place_single_exe_replace_and_cleanup_works() {
        let root = temp_case_dir("in_place");
        let app_dir = root.join("app");
        let dl_dir = root.join("dl");
        fs::create_dir_all(&app_dir).unwrap();
        fs::create_dir_all(&dl_dir).unwrap();

        let current = app_dir.join("DevKit-portable.exe");
        let downloaded = dl_dir.join("DevKit-portable.exe");
        fs::write(&current, b"v1-binary").unwrap();
        fs::write(&downloaded, b"v2-binary").unwrap();

        let old_path = replace_single_executable_in_place(&current, &downloaded).unwrap();
        assert_eq!(fs::read(&current).unwrap(), b"v2-binary");
        assert_eq!(fs::read(&old_path).unwrap(), b"v1-binary");

        cleanup_stale_old_executable(&current);
        assert!(!old_path.exists());
        assert_eq!(fs::read(&current).unwrap(), b"v2-binary");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn zip_update_replaces_exe_and_preserves_all_user_files() {
        use std::io::Write;

        let root = temp_case_dir("zip_in_place");
        let app_dir = root.join("DevKit-win-x64");
        fs::create_dir_all(app_dir.join("my-scripts")).unwrap();

        let current = app_dir.join("DevKit.exe");
        fs::write(&current, b"old-zip-exe").unwrap();
        fs::write(app_dir.join(".devkit-distribution"), "zip\n").unwrap();
        fs::write(app_dir.join("my-scripts/flash.bat"), b"keep-my-script").unwrap();

        let zip_path = root.join("DevKit-win-x64.zip");
        {
            let f = fs::File::create(&zip_path).unwrap();
            let mut zw = zip::ZipWriter::new(f);
            let opts = zip::write::SimpleFileOptions::default();
            zw.start_file("DevKit.exe", opts).unwrap();
            zw.write_all(b"new-zip-exe").unwrap();
            zw.start_file(".devkit-distribution", opts).unwrap();
            zw.write_all(b"zip\n").unwrap();
            zw.finish().unwrap();
        }

        let old_path = replace_from_zip_archive(&current, &zip_path).unwrap();
        assert_eq!(fs::read(&current).unwrap(), b"new-zip-exe");
        assert_eq!(fs::read(&old_path).unwrap(), b"old-zip-exe");
        assert_eq!(
            fs::read(app_dir.join("my-scripts/flash.bat")).unwrap(),
            b"keep-my-script"
        );
        assert_eq!(
            fs::read_to_string(app_dir.join(".devkit-distribution")).unwrap(),
            "zip\n"
        );

        cleanup_stale_old_executable(&current);
        assert!(!old_path.exists());

        let _ = fs::remove_dir_all(&root);
    }
}
