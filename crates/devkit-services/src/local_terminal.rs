use crate::config_store::ConfigStore;
use crate::{BoxFuture, EventSink, HostUiBridge, ToolEvent, ToolService};
use anyhow::{anyhow, Result};
use portable_pty::{native_pty_system, Child, CommandBuilder, MasterPty, PtySize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::sync::{Arc, Mutex as StdMutex};
use tokio::sync::Mutex;

struct PtySession {
    master: Box<dyn MasterPty + Send>,
    writer: Arc<StdMutex<Box<dyn Write + Send>>>,
    child: Box<dyn Child + Send + Sync>,
}

pub struct LocalTerminalService {
    sink: Arc<dyn EventSink>,
    store: Arc<ConfigStore>,
    ui: Arc<dyn HostUiBridge>,
    sessions: Mutex<HashMap<String, PtySession>>,
}

impl LocalTerminalService {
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

    fn detect_profiles() -> Vec<Value> {
        #[cfg(target_os = "windows")]
        {
            vec![
                json!({ "id": "powershell", "label": "PowerShell", "command": "powershell.exe", "args": ["-NoLogo"], "available": true }),
                json!({ "id": "cmd", "label": "Command Prompt", "command": "cmd.exe", "args": [], "available": true }),
            ]
        }
        #[cfg(not(target_os = "windows"))]
        {
            let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/zsh".into());
            vec![
                json!({ "id": "default", "label": shell, "command": shell, "args": ["-l"], "available": true }),
                json!({ "id": "sh", "label": "/bin/sh", "command": "/bin/sh", "args": [], "available": true }),
            ]
        }
    }

    fn default_config() -> Value {
        let profiles = Self::detect_profiles();
        let default_id = profiles
            .first()
            .and_then(|p| p.get("id"))
            .and_then(Value::as_str)
            .unwrap_or("default");
        json!({
            "profileId": default_id,
            "cwd": dirs::home_dir().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default(),
            "fontSize": 14,
            "fontFamily": "Consolas, 'Cascadia Mono', monospace",
            "scrollback": 20000
        })
    }

    async fn start_session(&self, panel_id: &str, payload: Value) -> Result<Value> {
        self.kill_session(panel_id).await;

        let cols = payload.get("cols").and_then(Value::as_u64).unwrap_or(100) as u16;
        let rows = payload.get("rows").and_then(Value::as_u64).unwrap_or(30) as u16;
        let profile_id = payload
            .get("profileId")
            .and_then(Value::as_str)
            .unwrap_or("default")
            .to_string();
        let cwd = payload
            .get("cwd")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| {
                dirs::home_dir()
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or_else(|| ".".into())
            });

        let profiles = Self::detect_profiles();
        let chosen = profiles
            .iter()
            .find(|p| p.get("id").and_then(Value::as_str) == Some(profile_id.as_str()))
            .or_else(|| profiles.first())
            .ok_or_else(|| anyhow!("未找到可用的本地 Shell"))?;

        let cmd_str = chosen["command"].as_str().unwrap_or("/bin/sh");
        let mut cmd = CommandBuilder::new(cmd_str);
        if let Some(args) = chosen.get("args").and_then(Value::as_array) {
            for a in args.iter().filter_map(Value::as_str) {
                cmd.arg(a);
            }
        }
        cmd.cwd(&cwd);

        let pty_system = native_pty_system();
        let pair = pty_system.openpty(PtySize {
            rows: rows.max(4),
            cols: cols.max(10),
            pixel_width: 0,
            pixel_height: 0,
        })?;

        let child = pair.slave.spawn_command(cmd)?;
        drop(pair.slave);

        let mut reader = pair.master.try_clone_reader()?;
        let writer = Arc::new(StdMutex::new(pair.master.take_writer()?));

        let sink = self.sink.clone();
        let pid = panel_id.to_string();
        std::thread::spawn(move || {
            let mut buf = [0u8; 4096];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) => {
                        sink.emit(ToolEvent {
                            tool: "local-terminal".into(),
                            panel_id: pid.clone(),
                            event_type: "exit".into(),
                            payload: json!({ "exitCode": 0 }),
                        });
                        break;
                    }
                    Ok(n) => {
                        let text = String::from_utf8_lossy(&buf[..n]).into_owned();
                        sink.emit(ToolEvent {
                            tool: "local-terminal".into(),
                            panel_id: pid.clone(),
                            event_type: "data".into(),
                            payload: Value::String(text),
                        });
                    }
                    Err(_) => {
                        sink.emit(ToolEvent {
                            tool: "local-terminal".into(),
                            panel_id: pid.clone(),
                            event_type: "exit".into(),
                            payload: json!({ "exitCode": -1 }),
                        });
                        break;
                    }
                }
            }
        });

        let session = PtySession {
            master: pair.master,
            writer,
            child,
        };
        self.sessions.lock().await.insert(panel_id.to_string(), session);

        Ok(json!({
            "ok": true,
            "running": true,
            "profileId": profile_id,
            "cwd": cwd
        }))
    }

    async fn kill_session(&self, panel_id: &str) {
        let mut map = self.sessions.lock().await;
        if panel_id == "*" {
            for (_, mut s) in map.drain() {
                let _ = s.child.kill();
            }
        } else if let Some(mut s) = map.remove(panel_id) {
            let _ = s.child.kill();
        }
    }
}

impl ToolService for LocalTerminalService {
    fn invoke<'a>(
        &'a self,
        panel_id: &'a str,
        action: &'a str,
        payload: Value,
    ) -> BoxFuture<'a, Result<Value>> {
        Box::pin(async move {
            match action {
                "attach" => {
                    let config = self
                        .store
                        .get_section("localTerminal", Self::default_config())
                        .await;
                    let running = self.sessions.lock().await.contains_key(panel_id);
                    Ok(json!({
                        "config": config,
                        "profiles": Self::detect_profiles(),
                        "running": running
                    }))
                }
                "config:set" => {
                    self.store.set_section("localTerminal", payload.clone()).await?;
                    Ok(payload)
                }
                "start" => self.start_session(panel_id, payload).await,
                "write" => {
                    let data = payload
                        .as_str()
                        .or_else(|| payload.get("data").and_then(Value::as_str))
                        .unwrap_or_default()
                        .to_string();
                    let map = self.sessions.lock().await;
                    let Some(s) = map.get(panel_id) else {
                        return Ok(json!({ "ok": false }));
                    };
                    if let Ok(mut w) = s.writer.lock() {
                        let _ = w.write_all(data.as_bytes());
                        let _ = w.flush();
                    }
                    Ok(json!({ "ok": true }))
                }
                "resize" => {
                    let cols = payload.get("cols").and_then(Value::as_u64).unwrap_or(80) as u16;
                    let rows = payload.get("rows").and_then(Value::as_u64).unwrap_or(24) as u16;
                    let map = self.sessions.lock().await;
                    if let Some(s) = map.get(panel_id) {
                        let _ = s.master.resize(PtySize {
                            rows: rows.max(4),
                            cols: cols.max(10),
                            pixel_width: 0,
                            pixel_height: 0,
                        });
                    }
                    Ok(json!({ "ok": true }))
                }
                "kill" => {
                    self.kill_session(panel_id).await;
                    Ok(json!({ "ok": true }))
                }
                "output:reset" => Ok(json!({ "ok": true })),
                "cwd:pick" => {
                    if let Some(dir) = self.ui.pick_directory("选择本地终端工作目录").await {
                        Ok(json!({ "ok": true, "cwd": dir }))
                    } else {
                        Ok(json!({ "ok": false, "canceled": true }))
                    }
                }
                _ => Err(anyhow!("local-terminal 服务未知操作: {action}")),
            }
        })
    }

    fn dispose<'a>(&'a self, panel_id: &'a str) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            self.kill_session(panel_id).await;
            Ok(())
        })
    }
}
