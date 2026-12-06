use crate::config_store::ConfigStore;
use crate::{BoxFuture, EventSink, HostUiBridge, ToolEvent, ToolService};
use anyhow::{anyhow, Result};
use russh::client;
use russh::keys::{load_secret_key, PrivateKeyWithHashAlg};
use russh_sftp::client::SftpSession;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::Mutex;

struct SftpClientHandler;

impl client::Handler for SftpClientHandler {
    type Error = russh::Error;

    async fn check_server_key(
        &mut self,
        _server_public_key: &russh::keys::PublicKey,
    ) -> std::result::Result<bool, Self::Error> {
        Ok(true)
    }
}

/// 校验单段目录/文件名，拒绝空串、`.`、`..` 及路径分隔符
pub fn is_valid_entry_name(name: &str) -> bool {
    let n = name.trim();
    if n.is_empty() || n == "." || n == ".." {
        return false;
    }
    !n.contains('/') && !n.contains('\\') && !n.contains('\0')
}

/// 符号链接递归环检测器
#[derive(Default)]
pub struct SymlinkCycleGuard {
    visited: HashSet<PathBuf>,
}

impl SymlinkCycleGuard {
    pub fn enter(&mut self, path: &Path) -> Result<bool> {
        let canon = std::fs::canonicalize(path)?;
        Ok(self.visited.insert(canon))
    }
}

/// 断线或取消时自动清理未完成的半截目标文件
pub struct PartialFileGuard {
    path: PathBuf,
    committed: bool,
}

impl PartialFileGuard {
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            committed: false,
        }
    }

    pub fn commit(&mut self) {
        self.committed = true;
    }
}

impl Drop for PartialFileGuard {
    fn drop(&mut self) {
        if !self.committed {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

struct ActiveSftp {
    sftp: SftpSession,
}

pub struct SftpService {
    sink: Arc<dyn EventSink>,
    store: Arc<ConfigStore>,
    ui: Arc<dyn HostUiBridge>,
    sessions: Mutex<HashMap<String, ActiveSftp>>,
}

impl SftpService {
    pub fn new(
        sink: Arc<dyn EventSink>,
        store: Arc<ConfigStore>,
        ui: Arc<dyn HostUiBridge>,
    ) -> Self {
        Self {
            sink,
            store,
            ui,
            sessions: Mutex::new(HashMap::new()),
        }
    }

    fn format_permissions(mode: u32) -> String {
        if mode == 0 {
            return "---------".into();
        }
        let bits = mode & 0o777;
        let tri = |shift: u32| -> String {
            format!(
                "{}{}{}",
                if bits & (4 << shift) != 0 { 'r' } else { '-' },
                if bits & (2 << shift) != 0 { 'w' } else { '-' },
                if bits & (1 << shift) != 0 { 'x' } else { '-' },
            )
        };
        format!("{}{}{}", tri(6), tri(3), tri(0))
    }

    fn posix_join(base: &str, name: &str) -> String {
        let clean = name.trim_start_matches('/');
        if base.is_empty() || base == "/" {
            format!("/{clean}")
        } else {
            format!("{}/{clean}", base.trim_end_matches('/'))
        }
    }

    fn list_local(dir: &str) -> Result<Value> {
        let resolved = if dir.trim().is_empty() {
            dirs::home_dir()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_else(|| ".".into())
        } else {
            dir.to_string()
        };
        let mut entries = Vec::new();
        for entry in std::fs::read_dir(&resolved)? {
            let Ok(entry) = entry else { continue };
            let Ok(meta) = entry.metadata() else { continue };
            let is_symlink = std::fs::symlink_metadata(entry.path())
                .map(|m| m.file_type().is_symlink())
                .unwrap_or(false);
            let mtime = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0);
            entries.push(json!({
                "name": entry.file_name().to_string_lossy(),
                "path": entry.path().to_string_lossy(),
                "isDir": meta.is_dir(),
                "isSymlink": is_symlink,
                "size": meta.len(),
                "mtimeMs": mtime,
                "mtime": mtime,
                "mode": 0,
                "permissions": "---------"
            }));
        }
        Ok(json!({ "ok": true, "dir": resolved, "entries": entries }))
    }

    async fn connect(&self, panel_id: &str, payload: Value) -> Result<Value> {
        self.sessions.lock().await.remove(panel_id);
        let params = payload.get("params").unwrap_or(&payload);
        let host = params
            .get("host")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| anyhow!("缺少 SFTP 主机地址"))?;
        let port = params.get("port").and_then(Value::as_u64).unwrap_or(22) as u16;
        let username = params
            .get("username")
            .and_then(Value::as_str)
            .unwrap_or("root");

        let config = Arc::new(client::Config::default());
        let mut handle = client::connect(config, (host, port), SftpClientHandler).await?;

        let auth_type = params
            .get("authType")
            .and_then(Value::as_str)
            .unwrap_or("password");
        let use_key = auth_type == "privateKey"
            || (auth_type.is_empty()
                && params
                    .get("privateKeyPath")
                    .and_then(Value::as_str)
                    .is_some_and(|s| !s.trim().is_empty()));

        let auth_ok = if use_key {
            let key_path = params
                .get("privateKeyPath")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| anyhow!("请选择私钥文件"))?;
            let pass = params
                .get("passphrase")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty());
            let key = load_secret_key(key_path, pass)?;
            let best_hash = handle.best_supported_rsa_hash().await?.flatten();
            handle
                .authenticate_publickey(
                    username,
                    PrivateKeyWithHashAlg::new(Arc::new(key), best_hash),
                )
                .await?
                .success()
        } else {
            let password = params
                .get("password")
                .and_then(Value::as_str)
                .unwrap_or_default();
            handle
                .authenticate_password(username, password)
                .await?
                .success()
        };
        if !auth_ok {
            return Err(anyhow!("SFTP 认证失败"));
        }

        let channel = handle.channel_open_session().await?;
        channel.request_subsystem(true, "sftp").await?;
        let sftp = SftpSession::new(channel.into_stream()).await?;
        let cwd = sftp.canonicalize(".").await.unwrap_or_else(|_| "/".into());

        self.sessions
            .lock()
            .await
            .insert(panel_id.to_string(), ActiveSftp { sftp });
        Ok(json!({ "ok": true, "homeDir": cwd, "cwd": cwd }))
    }
}

impl ToolService for SftpService {
    fn invoke<'a>(
        &'a self,
        panel_id: &'a str,
        action: &'a str,
        payload: Value,
    ) -> BoxFuture<'a, Result<Value>> {
        Box::pin(async move {
            match action {
                "presets" => {
                    let mut ssh = self
                        .store
                        .get_section("ssh", json!({ "sessions": [], "last": {} }))
                        .await;
                    if let Some(obj) = ssh.as_object_mut() {
                        if !obj.contains_key("sessions") {
                            obj.insert("sessions".into(), json!([]));
                        }
                    }
                    Ok(ssh)
                }
                "local:home" => {
                    let dir = dirs::home_dir()
                        .map(|p| p.to_string_lossy().into_owned())
                        .unwrap_or_else(|| ".".into());
                    Ok(json!({ "ok": true, "dir": dir }))
                }
                "local:list" => {
                    let dir = payload.get("dir").and_then(Value::as_str).unwrap_or(".");
                    Self::list_local(dir)
                }
                "local:mkdir" => {
                    let dir = payload.get("dir").and_then(Value::as_str).unwrap_or(".");
                    let name = payload.get("name").and_then(Value::as_str).unwrap_or("");
                    if !is_valid_entry_name(name) {
                        return Err(anyhow!("非法的目录名称: {name}"));
                    }
                    std::fs::create_dir(Path::new(dir).join(name.trim()))?;
                    Ok(json!({ "ok": true }))
                }
                "local:rename" => {
                    let old_path = payload
                        .get("oldPath")
                        .and_then(Value::as_str)
                        .ok_or_else(|| anyhow!("缺少原路径"))?;
                    let new_name = payload.get("newName").and_then(Value::as_str).unwrap_or("");
                    if !is_valid_entry_name(new_name) {
                        return Err(anyhow!("非法的新名称: {new_name}"));
                    }
                    let old = Path::new(old_path);
                    let parent = old.parent().ok_or_else(|| anyhow!("无法确定父目录"))?;
                    std::fs::rename(old, parent.join(new_name.trim()))?;
                    Ok(json!({ "ok": true }))
                }
                "local:delete" => {
                    let target = payload
                        .get("targetPath")
                        .and_then(Value::as_str)
                        .ok_or_else(|| anyhow!("缺少目标路径"))?;
                    let p = Path::new(target);
                    if p.is_dir() {
                        std::fs::remove_dir_all(p)?;
                    } else if p.exists() {
                        std::fs::remove_file(p)?;
                    }
                    Ok(json!({ "ok": true }))
                }
                "connect" => match self.connect(panel_id, payload).await {
                    Ok(v) => Ok(v),
                    Err(e) => Ok(json!({ "ok": false, "error": e.to_string() })),
                },
                "disconnect" => {
                    self.sessions.lock().await.remove(panel_id);
                    Ok(json!({ "ok": true }))
                }
                "remote:list" => {
                    let dir = payload.get("dir").and_then(Value::as_str).unwrap_or(".");
                    let map = self.sessions.lock().await;
                    let active = map.get(panel_id).ok_or_else(|| anyhow!("SFTP 未连接"))?;
                    let rd = active.sftp.read_dir(dir).await?;
                    let entries: Vec<Value> = rd
                        .filter_map(|e| {
                            let name = e.file_name();
                            if name == "." || name == ".." {
                                return None;
                            }
                            let meta = e.metadata();
                            let mode = meta.permissions.unwrap_or(0);
                            let mtime_ms = meta.mtime.map(|s| u64::from(s) * 1000).unwrap_or(0);
                            let full_path = Self::posix_join(dir, &name);
                            Some(json!({
                                "name": name,
                                "path": full_path,
                                "isDir": meta.is_dir(),
                                "isSymlink": meta.is_symlink(),
                                "size": meta.size.unwrap_or(0),
                                "mtimeMs": mtime_ms,
                                "mode": mode,
                                "permissions": Self::format_permissions(mode)
                            }))
                        })
                        .collect();
                    Ok(json!({ "ok": true, "dir": dir, "entries": entries }))
                }
                "remote:mkdir" => {
                    let dir = payload.get("dir").and_then(Value::as_str).unwrap_or(".");
                    let name = payload.get("name").and_then(Value::as_str).unwrap_or("");
                    if !is_valid_entry_name(name) {
                        return Err(anyhow!("非法的目录名称: {name}"));
                    }
                    let map = self.sessions.lock().await;
                    let active = map.get(panel_id).ok_or_else(|| anyhow!("SFTP 未连接"))?;
                    let target = Self::posix_join(dir, name.trim());
                    active.sftp.create_dir(&target).await?;
                    Ok(json!({ "ok": true }))
                }
                "remote:rename" => {
                    let old_path = payload
                        .get("oldPath")
                        .and_then(Value::as_str)
                        .ok_or_else(|| anyhow!("缺少远端原路径"))?;
                    let new_name = payload.get("newName").and_then(Value::as_str).unwrap_or("");
                    if !is_valid_entry_name(new_name) {
                        return Err(anyhow!("非法的新名称: {new_name}"));
                    }
                    let parent = old_path.rsplit_once('/').map(|(p, _)| p).unwrap_or("");
                    let target = Self::posix_join(parent, new_name.trim());
                    let map = self.sessions.lock().await;
                    let active = map.get(panel_id).ok_or_else(|| anyhow!("SFTP 未连接"))?;
                    active.sftp.rename(old_path, &target).await?;
                    Ok(json!({ "ok": true }))
                }
                "remote:chmod" => {
                    let target = payload
                        .get("targetPath")
                        .and_then(Value::as_str)
                        .ok_or_else(|| anyhow!("缺少远端目标路径"))?;
                    let mode = payload
                        .get("mode")
                        .and_then(Value::as_u64)
                        .ok_or_else(|| anyhow!("缺少权限值"))? as u32;
                    let map = self.sessions.lock().await;
                    let active = map.get(panel_id).ok_or_else(|| anyhow!("SFTP 未连接"))?;
                    let mut attrs = russh_sftp::protocol::FileAttributes::empty();
                    attrs.permissions = Some(mode);
                    active.sftp.set_metadata(target, attrs).await?;
                    Ok(json!({ "ok": true }))
                }
                "remote:delete" => {
                    let target = payload
                        .get("targetPath")
                        .and_then(Value::as_str)
                        .ok_or_else(|| anyhow!("缺少远端目标路径"))?;
                    let is_dir = payload
                        .get("isDir")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    let map = self.sessions.lock().await;
                    let active = map.get(panel_id).ok_or_else(|| anyhow!("SFTP 未连接"))?;
                    if is_dir {
                        active.sftp.remove_dir(target).await?;
                    } else {
                        active.sftp.remove_file(target).await?;
                    }
                    Ok(json!({ "ok": true }))
                }
                "upload" | "transfer:upload" => {
                    let local_path = payload
                        .get("localPath")
                        .and_then(Value::as_str)
                        .ok_or_else(|| anyhow!("缺少本地上传路径"))?;
                    let fname = Path::new(local_path)
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_else(|| "upload.bin".into());
                    let remote_path = if let Some(rp) =
                        payload.get("remotePath").and_then(Value::as_str)
                    {
                        rp.to_string()
                    } else if let Some(rdir) = payload.get("remoteDir").and_then(Value::as_str) {
                        Self::posix_join(rdir, &fname)
                    } else {
                        return Err(anyhow!("缺少远端目标路径"));
                    };
                    let mut cycles = SymlinkCycleGuard::default();
                    if !cycles.enter(Path::new(local_path))? {
                        return Err(anyhow!("检测到符号链接环，终止上传"));
                    }
                    let mut src = tokio::fs::File::open(local_path).await?;
                    let total = src.metadata().await?.len();
                    let tx_id = format!(
                        "up-{}",
                        std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .map(|d| d.as_nanos())
                            .unwrap_or(0)
                    );
                    let map = self.sessions.lock().await;
                    let active = map.get(panel_id).ok_or_else(|| anyhow!("SFTP 未连接"))?;
                    let mut dst = active.sftp.create(&remote_path).await?;
                    let mut buf = [0u8; 32 * 1024];
                    let mut sent = 0u64;
                    loop {
                        let n = src.read(&mut buf).await?;
                        if n == 0 {
                            break;
                        }
                        dst.write_all(&buf[..n]).await?;
                        sent += n as u64;
                        self.sink.emit(ToolEvent {
                            tool: "sftp".into(),
                            panel_id: panel_id.to_string(),
                            event_type: "progress".into(),
                            payload: json!({
                                "id": tx_id,
                                "direction": "upload",
                                "name": fname,
                                "localPath": local_path,
                                "remotePath": remote_path,
                                "totalBytes": total,
                                "transferredBytes": sent,
                                "status": "running"
                            }),
                        });
                    }
                    dst.flush().await?;
                    self.sink.emit(ToolEvent {
                        tool: "sftp".into(),
                        panel_id: panel_id.to_string(),
                        event_type: "progress".into(),
                        payload: json!({
                            "id": tx_id,
                            "direction": "upload",
                            "name": fname,
                            "localPath": local_path,
                            "remotePath": remote_path,
                            "totalBytes": total,
                            "transferredBytes": sent,
                            "status": "done"
                        }),
                    });
                    Ok(json!({ "ok": true, "bytes": sent }))
                }
                "download" | "transfer:download" => {
                    let remote_path = payload
                        .get("remotePath")
                        .and_then(Value::as_str)
                        .ok_or_else(|| anyhow!("缺少远端下载路径"))?;
                    let fname = remote_path
                        .rsplit('/')
                        .next()
                        .filter(|s| !s.is_empty())
                        .unwrap_or("download.bin")
                        .to_string();
                    let local_path = if let Some(lp) =
                        payload.get("localPath").and_then(Value::as_str)
                    {
                        PathBuf::from(lp)
                    } else if let Some(ldir) = payload.get("localDir").and_then(Value::as_str) {
                        PathBuf::from(ldir).join(&fname)
                    } else {
                        return Err(anyhow!("缺少本地保存路径"));
                    };
                    let mut guard = PartialFileGuard::new(local_path.clone());
                    let map = self.sessions.lock().await;
                    let active = map.get(panel_id).ok_or_else(|| anyhow!("SFTP 未连接"))?;
                    let meta = active.sftp.metadata(remote_path).await?;
                    let total = meta.size.unwrap_or(0);
                    let tx_id = format!(
                        "dn-{}",
                        std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .map(|d| d.as_nanos())
                            .unwrap_or(0)
                    );
                    let mut src = active.sftp.open(remote_path).await?;
                    let mut dst = tokio::fs::File::create(&local_path).await?;
                    let mut buf = [0u8; 32 * 1024];
                    let mut recvd = 0u64;
                    loop {
                        let n = src.read(&mut buf).await?;
                        if n == 0 {
                            break;
                        }
                        dst.write_all(&buf[..n]).await?;
                        recvd += n as u64;
                        self.sink.emit(ToolEvent {
                            tool: "sftp".into(),
                            panel_id: panel_id.to_string(),
                            event_type: "progress".into(),
                            payload: json!({
                                "id": tx_id,
                                "direction": "download",
                                "name": fname,
                                "localPath": local_path.to_string_lossy(),
                                "remotePath": remote_path,
                                "totalBytes": total,
                                "transferredBytes": recvd,
                                "status": "running"
                            }),
                        });
                    }
                    dst.flush().await?;
                    guard.commit();
                    self.sink.emit(ToolEvent {
                        tool: "sftp".into(),
                        panel_id: panel_id.to_string(),
                        event_type: "progress".into(),
                        payload: json!({
                            "id": tx_id,
                            "direction": "download",
                            "name": fname,
                            "localPath": local_path.to_string_lossy(),
                            "remotePath": remote_path,
                            "totalBytes": total,
                            "transferredBytes": recvd,
                            "status": "done"
                        }),
                    });
                    Ok(json!({ "ok": true, "bytes": recvd }))
                }
                "pickKey" => {
                    if let Some(path) = self
                        .ui
                        .pick_file("选择 SFTP 私钥文件", vec![("Private Key".into(), vec!["pem".into(), "key".into(), "ppk".into(), "*".into()])])
                        .await
                    {
                        Ok(json!({ "ok": true, "path": path }))
                    } else {
                        Ok(json!({ "ok": false, "canceled": true }))
                    }
                }
                "local:pickDir" => {
                    if let Some(dir) = self.ui.pick_directory("选择本地目录").await {
                        Ok(json!({ "ok": true, "path": dir, "dir": dir }))
                    } else {
                        Ok(json!({ "ok": false, "canceled": true }))
                    }
                }
                _ => Err(anyhow!("sftp 服务未知操作: {action}")),
            }
        })
    }

    fn dispose<'a>(&'a self, panel_id: &'a str) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let mut map = self.sessions.lock().await;
            if panel_id == "*" {
                map.clear();
            } else {
                map.remove(panel_id);
            }
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_entry_names_and_cleans_uncommitted_partial_files() {
        assert!(is_valid_entry_name("firmware.bin"));
        assert!(!is_valid_entry_name(""));
        assert!(!is_valid_entry_name("."));
        assert!(!is_valid_entry_name(".."));
        assert!(!is_valid_entry_name("a/b"));
        assert!(!is_valid_entry_name("a\\b"));

        let tmp = std::env::temp_dir().join(format!("devkit_sftp_part_{}.bin", std::process::id()));
        std::fs::write(&tmp, b"partial").unwrap();
        {
            let _guard = PartialFileGuard::new(tmp.clone());
        }
        assert!(!tmp.exists());

        let mut cycles = SymlinkCycleGuard::default();
        let dir = std::env::temp_dir();
        assert!(cycles.enter(&dir).unwrap());
        assert!(!cycles.enter(&dir).unwrap());
    }
}
