use crate::config_store::ConfigStore;
use crate::{BoxFuture, EventSink, HostUiBridge, ToolEvent, ToolService};
use anyhow::{anyhow, Result};
use russh::client::{self, Handle};
use russh::keys::{load_secret_key, PrivateKeyWithHashAlg};
use russh::{ChannelMsg, Disconnect};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::{mpsc, Mutex};
use tokio::task::JoinHandle;

struct ClientHandler;

impl client::Handler for ClientHandler {
    type Error = russh::Error;

    async fn check_server_key(
        &mut self,
        _server_public_key: &russh::keys::PublicKey,
    ) -> std::result::Result<bool, Self::Error> {
        Ok(true)
    }
}

enum SshCommand {
    Write(Vec<u8>),
    Resize { cols: u32, rows: u32 },
    Close,
}

struct SshSession {
    tx: mpsc::UnboundedSender<SshCommand>,
    task: JoinHandle<()>,
}

pub struct SshService {
    sink: Arc<dyn EventSink>,
    store: Arc<ConfigStore>,
    ui: Arc<dyn HostUiBridge>,
    sessions: Mutex<HashMap<String, SshSession>>,
}

impl SshService {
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

    fn default_config() -> Value {
        json!({
            "host": "",
            "port": 22,
            "username": "root",
            "authType": "password",
            "presets": []
        })
    }

    pub fn validate_preset(preset: &Value) -> Result<()> {
        let host = preset
            .get("host")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if host.is_empty() {
            return Err(anyhow!("请先填写主机地址后再保存预设"));
        }
        Ok(())
    }

    async fn close_session(&self, panel_id: &str) {
        let mut map = self.sessions.lock().await;
        if panel_id == "*" {
            for (_, s) in map.drain() {
                let _ = s.tx.send(SshCommand::Close);
                s.task.abort();
            }
        } else if let Some(s) = map.remove(panel_id) {
            let _ = s.tx.send(SshCommand::Close);
            s.task.abort();
        }
    }

    async fn connect_session(&self, panel_id: &str, payload: Value) -> Result<Value> {
        self.close_session(panel_id).await;

        let host = payload
            .get("host")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| anyhow!("缺少 SSH 主机地址"))?
            .to_string();
        let port = payload.get("port").and_then(Value::as_u64).unwrap_or(22) as u16;
        let username = payload
            .get("username")
            .and_then(Value::as_str)
            .unwrap_or("root")
            .to_string();
        let cols = payload.get("cols").and_then(Value::as_u64).unwrap_or(100) as u32;
        let rows = payload.get("rows").and_then(Value::as_u64).unwrap_or(30) as u32;

        let config = Arc::new(client::Config::default());
        let mut handle: Handle<ClientHandler> =
            client::connect(config, (host.as_str(), port), ClientHandler).await?;

        let auth_ok = if let Some(key_path) = payload
            .get("privateKeyPath")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
        {
            let passphrase = payload
                .get("passphrase")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty());
            let key = load_secret_key(key_path, passphrase)?;
            let best_hash = handle.best_supported_rsa_hash().await?.flatten();
            handle
                .authenticate_publickey(
                    &username,
                    PrivateKeyWithHashAlg::new(Arc::new(key), best_hash),
                )
                .await?
                .success()
        } else {
            let password = payload
                .get("password")
                .and_then(Value::as_str)
                .unwrap_or_default();
            handle
                .authenticate_password(&username, password)
                .await?
                .success()
        };

        if !auth_ok {
            let _ = handle.disconnect(Disconnect::ByApplication, "", "").await;
            return Err(anyhow!("SSH 认证失败，请检查用户名、密码或私钥"));
        }

        let mut channel = handle.channel_open_session().await?;
        channel
            .request_pty(false, "xterm-256color", cols.max(10), rows.max(4), 0, 0, &[])
            .await?;
        channel.request_shell(false).await?;

        let (tx, mut rx) = mpsc::unbounded_channel::<SshCommand>();
        let sink = self.sink.clone();
        let pid = panel_id.to_string();

        let task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    Some(cmd) = rx.recv() => {
                        match cmd {
                            SshCommand::Write(bytes) => {
                                if channel.data(&bytes[..]).await.is_err() {
                                    break;
                                }
                            }
                            SshCommand::Resize { cols, rows } => {
                                let _ = channel.window_change(cols.max(10), rows.max(4), 0, 0).await;
                            }
                            SshCommand::Close => {
                                let _ = channel.eof().await;
                                let _ = handle.disconnect(Disconnect::ByApplication, "", "").await;
                                break;
                            }
                        }
                    }
                    msg = channel.wait() => {
                        match msg {
                            Some(ChannelMsg::Data { data }) => {
                                sink.emit(ToolEvent {
                                    tool: "ssh".into(),
                                    panel_id: pid.clone(),
                                    event_type: "data".into(),
                                    payload: Value::String(String::from_utf8_lossy(&data).into_owned()),
                                });
                            }
                            Some(ChannelMsg::ExtendedData { data, .. }) => {
                                sink.emit(ToolEvent {
                                    tool: "ssh".into(),
                                    panel_id: pid.clone(),
                                    event_type: "data".into(),
                                    payload: Value::String(String::from_utf8_lossy(&data).into_owned()),
                                });
                            }
                            Some(ChannelMsg::Eof) | None => {
                                sink.emit(ToolEvent {
                                    tool: "ssh".into(),
                                    panel_id: pid.clone(),
                                    event_type: "close".into(),
                                    payload: json!({ "reason": "eof" }),
                                });
                                break;
                            }
                            _ => {}
                        }
                    }
                }
            }
        });

        self.sessions
            .lock()
            .await
            .insert(panel_id.to_string(), SshSession { tx, task });

        Ok(json!({ "ok": true, "connected": true, "host": host, "port": port }))
    }
}

impl ToolService for SshService {
    fn invoke<'a>(
        &'a self,
        panel_id: &'a str,
        action: &'a str,
        payload: Value,
    ) -> BoxFuture<'a, Result<Value>> {
        Box::pin(async move {
            match action {
                "attach" => {
                    let config = self.store.get_section("ssh", Self::default_config()).await;
                    let connected = self.sessions.lock().await.contains_key(panel_id);
                    Ok(json!({ "config": config, "connected": connected }))
                }
                "config:set" => {
                    if let Some(presets) = payload.get("presets").and_then(Value::as_array) {
                        for p in presets {
                            Self::validate_preset(p)?;
                        }
                    }
                    self.store.set_section("ssh", payload.clone()).await?;
                    Ok(payload)
                }
                "connect" => self.connect_session(panel_id, payload).await,
                "close" => {
                    self.close_session(panel_id).await;
                    Ok(json!({ "ok": true }))
                }
                "write" => {
                    let data = payload
                        .as_str()
                        .or_else(|| payload.get("data").and_then(Value::as_str))
                        .unwrap_or_default()
                        .as_bytes()
                        .to_vec();
                    let map = self.sessions.lock().await;
                    let Some(s) = map.get(panel_id) else {
                        return Err(anyhow!("SSH 会话未连接"));
                    };
                    s.tx.send(SshCommand::Write(data))
                        .map_err(|_| anyhow!("SSH 写入通道已关闭"))?;
                    Ok(json!({ "ok": true }))
                }
                "resize" => {
                    let cols = payload.get("cols").and_then(Value::as_u64).unwrap_or(80) as u32;
                    let rows = payload.get("rows").and_then(Value::as_u64).unwrap_or(24) as u32;
                    let map = self.sessions.lock().await;
                    if let Some(s) = map.get(panel_id) {
                        let _ = s.tx.send(SshCommand::Resize { cols, rows });
                    }
                    Ok(json!({ "ok": true }))
                }
                "output:reset" => Ok(json!({ "ok": true })),
                "pick-key" => {
                    if let Some(path) = self
                        .ui
                        .pick_file("选择 SSH 私钥文件", vec![("Private Key".into(), vec!["pem".into(), "key".into(), "ppk".into(), "*".into()])])
                        .await
                    {
                        Ok(json!({ "ok": true, "path": path }))
                    } else {
                        Ok(json!({ "ok": false, "canceled": true }))
                    }
                }
                "log:set-dir" => {
                    if let Some(dir) = self.ui.pick_directory("选择 SSH 日志目录").await {
                        self.store.set_section("sshLogDir", Value::String(dir.clone())).await?;
                        Ok(json!({ "ok": true, "dir": dir }))
                    } else {
                        Ok(json!({ "ok": false, "canceled": true }))
                    }
                }
                "log:open-dir" => {
                    let saved = self.store.get_section("sshLogDir", Value::Null).await;
                    let dir = saved
                        .as_str()
                        .filter(|s| !s.trim().is_empty())
                        .map(std::path::PathBuf::from)
                        .unwrap_or_else(|| self.store.data_dir().join("ssh-logs"));
                    let _ = std::fs::create_dir_all(&dir);
                    self.ui.open_path(&dir.to_string_lossy())?;
                    Ok(json!({ "ok": true }))
                }
                _ => Err(anyhow!("ssh 服务未知操作: {action}")),
            }
        })
    }

    fn dispose<'a>(&'a self, panel_id: &'a str) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            self.close_session(panel_id).await;
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_empty_host_preset() {
        assert!(SshService::validate_preset(&json!({ "host": "  " })).is_err());
        assert!(SshService::validate_preset(&json!({ "host": "192.168.1.10" })).is_ok());
    }
}
