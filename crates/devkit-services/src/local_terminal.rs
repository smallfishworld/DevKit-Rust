use crate::config_store::ConfigStore;
use crate::term_history::{
    create_session_log, pick_history_file, query_history_page, save_history_file, SessionLogWriter,
};
use crate::{BoxFuture, EventSink, HostUiBridge, ToolEvent, ToolService};
use anyhow::{anyhow, Result};
use devkit_core::terminal_stream::OutputWindow;
use devkit_core::vtguard::VtGuard;
use portable_pty::{native_pty_system, Child, CommandBuilder, MasterPty, PtySize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc as std_mpsc;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};
use tokio::sync::Mutex;

const COALESCE_WINDOW: Duration = Duration::from_millis(16);
const COALESCE_MAX_BYTES: usize = 32 * 1024;

struct PtySession {
    master: Box<dyn MasterPty + Send>,
    child: Box<dyn Child + Send + Sync>,
    generation: String,
    output_window: Arc<StdMutex<OutputWindow>>,
    log_path: PathBuf,
    log_writer: SessionLogWriter,
}

static GEN_COUNTER: AtomicU64 = AtomicU64::new(1);

pub struct LocalTerminalService {
    sink: Arc<dyn EventSink>,
    store: Arc<ConfigStore>,
    ui: Arc<dyn HostUiBridge>,
    sessions: Mutex<HashMap<String, PtySession>>,
    writers: StdMutex<HashMap<String, std_mpsc::Sender<Vec<u8>>>>,
    picked_history: Mutex<HashMap<String, PathBuf>>,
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
            writers: StdMutex::new(HashMap::new()),
            picked_history: Mutex::new(HashMap::new()),
        }
    }

    fn detect_profiles() -> Vec<Value> {
        #[cfg(target_os = "windows")]
        {
            let mut list = vec![
                json!({ "id": "powershell", "name": "PowerShell", "label": "PowerShell", "kind": "windows", "command": "powershell.exe", "args": ["-NoLogo"], "available": true }),
                json!({ "id": "cmd", "name": "Command Prompt", "label": "Command Prompt", "kind": "windows", "command": "cmd.exe", "args": [], "available": true }),
            ];
            let pwsh_candidates = [
                r"C:\Program Files\PowerShell\7\pwsh.exe",
                r"C:\Program Files (x86)\PowerShell\7\pwsh.exe",
            ];
            if let Some(p) = pwsh_candidates.iter().find(|p| std::path::Path::new(p).is_file()) {
                list.insert(
                    0,
                    json!({ "id": "pwsh", "name": "PowerShell 7", "label": "PowerShell 7", "kind": "windows", "command": p, "args": ["-NoLogo"], "available": true }),
                );
            }
            let git_bash = std::env::var_os("PATH")
                .into_iter()
                .flat_map(|p| std::env::split_paths(&p).collect::<Vec<_>>())
                .find_map(|dir| {
                    let parent = dir.parent()?;
                    let bash = parent.join("bin").join("bash.exe");
                    if bash.is_file() { Some(bash) } else { None }
                });
            if let Some(bash) = git_bash {
                list.push(json!({
                    "id": "git-bash",
                    "name": "Git Bash",
                    "label": "Git Bash",
                    "kind": "windows",
                    "command": bash.to_string_lossy(),
                    "args": ["--login", "-i"],
                    "available": true
                }));
            }
            list
        }
        #[cfg(not(target_os = "windows"))]
        {
            let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/zsh".into());
            vec![
                json!({ "id": "default", "name": shell, "label": shell, "kind": "unix", "command": shell, "args": ["-l"], "available": true }),
                json!({ "id": "sh", "name": "/bin/sh", "label": "/bin/sh", "kind": "unix", "command": "/bin/sh", "args": [], "available": true }),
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
        cmd.env("TERM", "xterm-256color");
        cmd.env("COLORTERM", "truecolor");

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
        let mut pty_writer = pair.master.take_writer()?;

        // 独立串行写线程：write 无需争抢 tokio sessions 大锁，且保证按键严格 FIFO
        let (write_tx, write_rx) = std_mpsc::channel::<Vec<u8>>();
        std::thread::spawn(move || {
            while let Ok(bytes) = write_rx.recv() {
                if pty_writer.write_all(&bytes).is_err() {
                    break;
                }
                let _ = pty_writer.flush();
            }
        });
        if let Ok(mut wmap) = self.writers.lock() {
            wmap.insert(panel_id.to_string(), write_tx.clone());
        }

        let (log_path, raw_log_file) =
            create_session_log(&self.store.data_dir().join("terminal-logs"), "pty", panel_id)?;
        let log_writer = SessionLogWriter::spawn(raw_log_file);
        let log_for_thread = log_writer.clone();

        let sink = self.sink.clone();
        let pid = panel_id.to_string();
        let generation = format!("lt-{}", GEN_COUNTER.fetch_add(1, Ordering::Relaxed));
        let gen_for_thread = generation.clone();
        let output_window = Arc::new(StdMutex::new(OutputWindow::new(256 * 1024, 2 * 1024 * 1024)));
        let win_for_thread = output_window.clone();
        #[cfg(windows)]
        let writer_for_dsr = write_tx;

        // 读线程只做纯内核 read，避免被合帧/日志写盘阻塞导致 PTY 缓冲积压
        let (raw_tx, raw_rx) = std_mpsc::channel::<Result<Vec<u8>, ()>>();
        std::thread::spawn(move || {
            let mut buf = [0u8; 16384];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) => {
                        let _ = raw_tx.send(Ok(Vec::new()));
                        break;
                    }
                    Ok(n) => {
                        if raw_tx.send(Ok(buf[..n].to_vec())).is_err() {
                            break;
                        }
                    }
                    Err(_) => {
                        let _ = raw_tx.send(Err(()));
                        break;
                    }
                }
            }
        });

        // 前沿零延迟 + 16ms/32KB 批量合帧线程：交互敲键即时回显，刷屏输出平滑 60fps 合帧
        std::thread::spawn(move || {
            let mut vt_guard = VtGuard::new();
            let mut pending: Vec<u8> = Vec::with_capacity(COALESCE_MAX_BYTES);
            let mut last_emit = Instant::now() - COALESCE_WINDOW;
            let mut exit_code: Option<i32> = None;

            let mut flush_pending = |pending: &mut Vec<u8>| {
                if pending.is_empty() {
                    return;
                }
                #[allow(unused_mut)]
                let mut raw = String::from_utf8_lossy(pending).into_owned();
                pending.clear();
                #[cfg(windows)]
                if raw.contains("\x1b[6n") {
                    let _ = writer_for_dsr.send(b"\x1b[1;1R".to_vec());
                    raw = raw.replace("\x1b[6n", "");
                }
                let guarded = vt_guard.push(&raw);
                if !guarded.out.is_empty() {
                    let frames = win_for_thread
                        .lock()
                        .map(|mut w| w.push(guarded.out))
                        .unwrap_or_default();
                    for frame in frames {
                        sink.emit(ToolEvent {
                            tool: "local-terminal".into(),
                            panel_id: pid.clone(),
                            event_type: "data".into(),
                            payload: json!({
                                "generation": gen_for_thread,
                                "sequence": frame.seq,
                                "text": frame.text
                            }),
                        });
                    }
                }
                // 先推渲染，再将原始日志异步投递给后台 BufWriter 线程，热路径零正则/零磁盘 I/O
                log_for_thread.push_terminal_chunk(raw);
            };

            loop {
                match raw_rx.recv() {
                    Ok(Ok(chunk)) if chunk.is_empty() => {
                        exit_code = Some(0);
                        break;
                    }
                    Ok(Ok(chunk)) => {
                        pending.extend_from_slice(&chunk);
                        // 顺手捞光此刻已在队列里的就绪块
                        while pending.len() < COALESCE_MAX_BYTES {
                            match raw_rx.try_recv() {
                                Ok(Ok(c)) if c.is_empty() => {
                                    exit_code = Some(0);
                                    break;
                                }
                                Ok(Ok(c)) => pending.extend_from_slice(&c),
                                Ok(Err(())) => {
                                    exit_code = Some(-1);
                                    break;
                                }
                                Err(_) => break,
                            }
                        }
                        // 如果距上次发射不足 16ms 且未达 32KB，等待窗口合并突发输出
                        if exit_code.is_none()
                            && pending.len() < COALESCE_MAX_BYTES
                            && last_emit.elapsed() < COALESCE_WINDOW
                        {
                            let deadline = last_emit + COALESCE_WINDOW;
                            while pending.len() < COALESCE_MAX_BYTES {
                                let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                                    break;
                                };
                                match raw_rx.recv_timeout(rem) {
                                    Ok(Ok(c)) if c.is_empty() => {
                                        exit_code = Some(0);
                                        break;
                                    }
                                    Ok(Ok(c)) => pending.extend_from_slice(&c),
                                    Ok(Err(())) => {
                                        exit_code = Some(-1);
                                        break;
                                    }
                                    Err(std_mpsc::RecvTimeoutError::Timeout) => break,
                                    Err(std_mpsc::RecvTimeoutError::Disconnected) => {
                                        exit_code = Some(0);
                                        break;
                                    }
                                }
                            }
                        }
                        flush_pending(&mut pending);
                        last_emit = Instant::now();
                        if exit_code.is_some() {
                            break;
                        }
                    }
                    Ok(Err(())) => {
                        exit_code = Some(-1);
                        break;
                    }
                    Err(_) => {
                        exit_code = Some(0);
                        break;
                    }
                }
            }

            flush_pending(&mut pending);
            sink.emit(ToolEvent {
                tool: "local-terminal".into(),
                panel_id: pid,
                event_type: "exit".into(),
                payload: json!({ "exitCode": exit_code.unwrap_or(0) }),
            });
        });

        let session = PtySession {
            master: pair.master,
            child,
            generation,
            output_window,
            log_path,
            log_writer,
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
        if let Ok(mut wmap) = self.writers.lock() {
            if panel_id == "*" {
                wmap.clear();
            } else {
                wmap.remove(panel_id);
            }
        }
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
                        .or_else(|| payload.get("text").and_then(Value::as_str))
                        .or_else(|| payload.get("data").and_then(Value::as_str))
                        .unwrap_or_default()
                        .to_string();
                    let sent = self
                        .writers
                        .lock()
                        .ok()
                        .and_then(|map| map.get(panel_id).cloned())
                        .map(|tx| tx.send(data.into_bytes()).is_ok())
                        .unwrap_or(false);
                    Ok(json!({ "ok": sent }))
                }
                "output:ack" => {
                    let seq = payload
                        .as_u64()
                        .or_else(|| payload.get("sequence").and_then(Value::as_u64))
                        .or_else(|| payload.get("seq").and_then(Value::as_u64))
                        .unwrap_or(0);
                    let pending_emit = {
                        let map = self.sessions.lock().await;
                        map.get(panel_id).and_then(|s| {
                            s.output_window
                                .lock()
                                .ok()
                                .map(|mut w| (s.generation.clone(), w.ack(seq)))
                        })
                    };
                    if let Some((generation, frames)) = pending_emit {
                        for frame in frames {
                            self.sink.emit(ToolEvent {
                                tool: "local-terminal".into(),
                                panel_id: panel_id.to_string(),
                                event_type: "data".into(),
                                payload: json!({
                                    "generation": generation,
                                    "sequence": frame.seq,
                                    "text": frame.text
                                }),
                            });
                        }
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
                "output:reset" => {
                    {
                        let map = self.sessions.lock().await;
                        if let Some(s) = map.get(panel_id) {
                            if let Ok(mut w) = s.output_window.lock() {
                                w.clear();
                            }
                            s.log_writer.push_terminal_marker("[CLEAR]");
                        }
                    }
                    self.sink.emit(ToolEvent {
                        tool: "local-terminal".into(),
                        panel_id: panel_id.to_string(),
                        event_type: "output:reset".into(),
                        payload: Value::Null,
                    });
                    Ok(json!({ "ok": true }))
                }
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
                "history:save" => {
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
                "cwd:pick" => {
                    if let Some(dir) = self.ui.pick_directory("选择本地终端工作目录").await {
                        Ok(json!({ "ok": true, "path": dir, "cwd": dir }))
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::NoopHostUiBridge;

    struct CaptureSink(Arc<StdMutex<Vec<ToolEvent>>>);
    impl EventSink for CaptureSink {
        fn emit(&self, event: ToolEvent) {
            self.0.lock().unwrap().push(event);
        }
    }

    #[tokio::test]
    async fn local_terminal_spawns_shell_and_emits_output_frame() {
        let events = Arc::new(StdMutex::new(Vec::new()));
        let sink = Arc::new(CaptureSink(events.clone()));
        let store = Arc::new(ConfigStore::new(std::env::temp_dir().join("devkit-lt-test.json")));
        let svc = LocalTerminalService::new(sink, store, Arc::new(NoopHostUiBridge));
        let res = svc
            .invoke("lt1", "start", json!({ "cols": 80, "rows": 24 }))
            .await
            .unwrap();
        assert_eq!(res["ok"], true);
        tokio::time::sleep(std::time::Duration::from_millis(800)).await;
        svc.invoke("lt1", "write", json!({ "text": "echo DEVKIT_PTY_OK\r" }))
            .await
            .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(1200)).await;
        svc.dispose("lt1").await.unwrap();
        let captured = events.lock().unwrap();
        let joined: String = captured
            .iter()
            .filter(|e| e.event_type == "data")
            .filter_map(|e| e.payload.get("text").and_then(Value::as_str))
            .collect();
        assert!(
            joined.contains("DEVKIT_PTY_OK"),
            "expected PTY output to contain DEVKIT_PTY_OK, got: {:?}",
            &joined[..joined.len().min(300)]
        );
    }
}
