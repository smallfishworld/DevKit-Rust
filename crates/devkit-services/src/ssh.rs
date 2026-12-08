use crate::config_store::ConfigStore;
use crate::term_history::{
    create_session_log, pick_history_file, query_history_page, save_history_file, SessionLogWriter,
};
use crate::{BoxFuture, EventSink, HostUiBridge, ToolEvent, ToolService};
use anyhow::{anyhow, Result};
use devkit_plugins::bridge::{StreamDataEvent, StreamHub, Transport, TransportWriteFn};
use russh::client::{self, Handle};
use russh::keys::{load_secret_key, PrivateKeyWithHashAlg};
use russh::{ChannelMsg, Disconnect};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, Mutex};
use tokio::task::JoinHandle;
use tokio::time::Instant;

const SSH_COALESCE_WINDOW: Duration = Duration::from_millis(16);
const SSH_COALESCE_MAX_BYTES: usize = 32 * 1024;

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
    log_path: PathBuf,
    log_writer: SessionLogWriter,
}

pub struct SshService {
    sink: Arc<dyn EventSink>,
    store: Arc<ConfigStore>,
    ui: Arc<dyn HostUiBridge>,
    stream_hub: Arc<Mutex<StreamHub>>,
    sessions: Mutex<HashMap<String, SshSession>>,
    picked_history: Mutex<HashMap<String, PathBuf>>,
}

impl SshService {
    pub fn new(
        sink: Arc<dyn EventSink>,
        store: Arc<ConfigStore>,
        ui: Arc<dyn HostUiBridge>,
        stream_hub: Arc<Mutex<StreamHub>>,
    ) -> Self {
        Self {
            sink,
            store,
            ui,
            stream_hub,
            sessions: Mutex::new(HashMap::new()),
            picked_history: Mutex::new(HashMap::new()),
        }
    }

    fn default_config() -> Value {
        json!({
            "last": {
                "host": "",
                "port": 22,
                "username": "root",
                "authType": "password",
                "password": "",
                "privateKeyPath": ""
            },
            "sessions": [],
            "termFont": "Consolas",
            "termFontSize": 13,
            "autoLog": true,
            "showTime": false
        })
    }

    fn normalize_config(mut cfg: Value) -> Value {
        if !cfg.is_object() {
            return Self::default_config();
        }
        let obj = cfg.as_object_mut().unwrap();
        if !obj.contains_key("sessions") || !obj["sessions"].is_array() {
            obj.insert("sessions".into(), json!([]));
        }
        if !obj.contains_key("last") || !obj["last"].is_object() {
            obj.insert(
                "last".into(),
                json!({
                    "host": obj.get("host").and_then(Value::as_str).unwrap_or(""),
                    "port": obj.get("port").and_then(Value::as_u64).unwrap_or(22),
                    "username": obj.get("username").and_then(Value::as_str).unwrap_or("root"),
                    "authType": obj.get("authType").and_then(Value::as_str).unwrap_or("password"),
                    "password": "",
                    "privateKeyPath": ""
                }),
            );
        }
        cfg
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
        let mut closed_panels = Vec::new();
        {
            let mut map = self.sessions.lock().await;
            if panel_id == "*" {
                for (pid, s) in map.drain() {
                    let _ = s.tx.send(SshCommand::Close);
                    s.task.abort();
                    closed_panels.push(pid);
                }
            } else if let Some(s) = map.remove(panel_id) {
                let _ = s.tx.send(SshCommand::Close);
                s.task.abort();
                closed_panels.push(panel_id.to_string());
            }
        }
        let mut hub = self.stream_hub.lock().await;
        for pid in closed_panels {
            hub.on_disconnected(Transport::Ssh, &pid);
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

        let auth_type = payload
            .get("authType")
            .and_then(Value::as_str)
            .unwrap_or("password");
        let use_key = auth_type == "privateKey"
            || (auth_type.is_empty()
                && payload
                    .get("privateKeyPath")
                    .and_then(Value::as_str)
                    .is_some_and(|s| !s.trim().is_empty()));

        let auth_ok = if use_key {
            let key_path = payload
                .get("privateKeyPath")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| anyhow!("请选择私钥文件"))?;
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

        let (log_path, raw_log_file) =
            create_session_log(&self.store.data_dir().join("ssh-logs"), "ssh", panel_id)?;
        let log_writer = SessionLogWriter::spawn(raw_log_file);
        let log_for_task = log_writer.clone();

        let (tx, mut rx) = mpsc::unbounded_channel::<SshCommand>();
        let tx_for_hub = tx.clone();
        let write_fn: TransportWriteFn = Arc::new(move |bytes: Vec<u8>, _secret: bool| {
            tx_for_hub
                .send(SshCommand::Write(bytes))
                .map_err(|_| anyhow!("SSH 写入通道已关闭"))
        });
        let (connection_id, rx_pub) = {
            let mut hub = self.stream_hub.lock().await;
            let cid = hub.register_session(Transport::Ssh, panel_id, Some(write_fn), None);
            (cid, hub.rx_publisher())
        };
        let hub_for_eof = self.stream_hub.clone();
        let sink = self.sink.clone();
        let pid = panel_id.to_string();
        let gen_id = format!(
            "ssh-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis())
                .unwrap_or(0)
        );

        let rx_bytes = Arc::new(AtomicU64::new(0));
        let tx_bytes = Arc::new(AtomicU64::new(0));
        let rx_for_task = rx_bytes.clone();
        let tx_for_task = tx_bytes.clone();

        let task = tokio::spawn(async move {
            let mut seq: u64 = 0;
            let mut pending: Vec<u8> = Vec::with_capacity(SSH_COALESCE_MAX_BYTES);
            let mut last_emit = Instant::now() - SSH_COALESCE_WINDOW;
            let flush_sleep = tokio::time::sleep(SSH_COALESCE_WINDOW);
            tokio::pin!(flush_sleep);
            let mut flush_armed = false;

            let flush_pending = |pending: &mut Vec<u8>,
                                 seq: &mut u64,
                                 last_emit: &mut Instant,
                                 flush_armed: &mut bool| {
                if pending.is_empty() {
                    *flush_armed = false;
                    return;
                }
                *seq += 1;
                let bytes_len = pending.len();
                let total_rx = rx_for_task.fetch_add(bytes_len as u64, Ordering::Relaxed)
                    + bytes_len as u64;
                let total_tx = tx_for_task.load(Ordering::Relaxed);
                let text = String::from_utf8_lossy(pending).into_owned();
                let raw_bytes = if rx_pub.receiver_count() > 0 {
                    Some(pending.clone())
                } else {
                    None
                };
                pending.clear();
                if let Some(bytes) = raw_bytes {
                    let received_at = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_millis() as u64)
                        .unwrap_or(0);
                    let _ = rx_pub.send(StreamDataEvent {
                        transport: Transport::Ssh,
                        panel_id: pid.clone(),
                        connection_id,
                        text: text.clone(),
                        bytes,
                        received_at,
                    });
                }
                sink.emit(ToolEvent {
                    tool: "ssh".into(),
                    panel_id: pid.clone(),
                    event_type: "data".into(),
                    payload: json!({
                        "generation": gen_id,
                        "sequence": *seq,
                        "text": text,
                        "bytes": bytes_len,
                        "rxBytes": total_rx,
                        "txBytes": total_tx
                    }),
                });
                // 异步投递后台日志线程，绝不在 Tokio worker 线程上执行正则清洗和同步文件写盘
                log_for_task.push_terminal_chunk(text);
                *last_emit = Instant::now();
                *flush_armed = false;
            };

            loop {
                tokio::select! {
                    biased;
                    Some(cmd) = rx.recv() => {
                        match cmd {
                            SshCommand::Write(bytes) => {
                                if channel.data(&bytes[..]).await.is_err() {
                                    break;
                                }
                                let total_tx = tx_for_task.fetch_add(bytes.len() as u64, Ordering::Relaxed) + bytes.len() as u64;
                                let total_rx = rx_for_task.load(Ordering::Relaxed);
                                sink.emit(ToolEvent {
                                    tool: "ssh".into(),
                                    panel_id: pid.clone(),
                                    event_type: "tx".into(),
                                    payload: json!({
                                        "bytes": bytes.len(),
                                        "rxBytes": total_rx,
                                        "txBytes": total_tx
                                    }),
                                });
                            }
                            SshCommand::Resize { cols, rows } => {
                                let _ = channel.window_change(cols.max(10), rows.max(4), 0, 0).await;
                            }
                            SshCommand::Close => {
                                flush_pending(&mut pending, &mut seq, &mut last_emit, &mut flush_armed);
                                let _ = channel.eof().await;
                                let _ = handle.disconnect(Disconnect::ByApplication, "", "").await;
                                break;
                            }
                        }
                    }
                    _ = &mut flush_sleep, if flush_armed => {
                        flush_pending(&mut pending, &mut seq, &mut last_emit, &mut flush_armed);
                    }
                    msg = channel.wait() => {
                        match msg {
                            Some(ChannelMsg::Data { data }) | Some(ChannelMsg::ExtendedData { data, .. }) => {
                                pending.extend_from_slice(&data);
                                if pending.len() >= SSH_COALESCE_MAX_BYTES || last_emit.elapsed() >= SSH_COALESCE_WINDOW {
                                    flush_pending(&mut pending, &mut seq, &mut last_emit, &mut flush_armed);
                                } else if !flush_armed {
                                    flush_sleep.as_mut().reset(last_emit + SSH_COALESCE_WINDOW);
                                    flush_armed = true;
                                }
                            }
                            Some(ChannelMsg::Eof) | None => {
                                flush_pending(&mut pending, &mut seq, &mut last_emit, &mut flush_armed);
                                hub_for_eof.lock().await.on_disconnected(Transport::Ssh, &pid);
                                sink.emit(ToolEvent {
                                    tool: "ssh".into(),
                                    panel_id: pid.clone(),
                                    event_type: "status".into(),
                                    payload: json!({ "open": false }),
                                });
                                break;
                            }
                            _ => {}
                        }
                    }
                }
            }
        });

        self.sessions.lock().await.insert(
            panel_id.to_string(),
            SshSession {
                tx,
                task,
                log_path,
                log_writer,
            },
        );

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
                    let raw = self.store.get_section("ssh", Self::default_config()).await;
                    let config = Self::normalize_config(raw);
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
                "connect" => match self.connect_session(panel_id, payload).await {
                    Ok(v) => Ok(v),
                    Err(e) => Ok(json!({ "ok": false, "error": e.to_string() })),
                },
                "close" => {
                    self.close_session(panel_id).await;
                    Ok(json!({ "ok": true }))
                }
                "write" => {
                    let data = payload
                        .as_str()
                        .or_else(|| payload.get("text").and_then(Value::as_str))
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
                "output:reset" => {
                    self.sink.emit(ToolEvent {
                        tool: "ssh".into(),
                        panel_id: panel_id.to_string(),
                        event_type: "output:reset".into(),
                        payload: Value::Null,
                    });
                    Ok(json!({ "ok": true }))
                }
                "output:ack" => Ok(json!({ "ok": true })),
                "history:query" => {
                    let offset = payload.get("offset").and_then(Value::as_u64).unwrap_or(0) as usize;
                    let query = payload.get("query").and_then(Value::as_str).unwrap_or("");
                    let selected = payload.get("selected").and_then(Value::as_bool).unwrap_or(false);
                    let path = if selected {
                        self.picked_history.lock().await.get(panel_id).cloned()
                    } else {
                        let target = self
                            .sessions
                            .lock()
                            .await
                            .get(panel_id)
                            .map(|s| (s.log_path.clone(), s.log_writer.clone()));
                        if let Some((p, writer)) = target {
                            writer.flush_sync();
                            Some(p)
                        } else {
                            None
                        }
                    };
                    query_history_page(path.as_deref(), offset, query)
                }
                "history:pick" => {
                    if let Some(path) = pick_history_file(self.ui.as_ref()).await {
                        let s = path.to_string_lossy().into_owned();
                        self.picked_history.lock().await.insert(panel_id.to_string(), path);
                        Ok(json!({ "ok": true, "path": s }))
                    } else {
                        Ok(json!({ "ok": false, "code": "CANCELLED" }))
                    }
                }
                "history:save" | "log:mem-save" => {
                    let target = self
                        .sessions
                        .lock()
                        .await
                        .get(panel_id)
                        .map(|s| (s.log_path.clone(), s.log_writer.clone()));
                    let path = target.map(|(p, writer)| {
                        writer.flush_sync();
                        p
                    });
                    save_history_file(self.ui.as_ref(), path.as_deref()).await
                }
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
