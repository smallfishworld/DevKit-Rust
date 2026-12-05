use crate::config_store::ConfigStore;
use crate::{BoxFuture, EventSink, HostUiBridge, ToolEvent, ToolService};
use anyhow::{anyhow, Result};
use devkit_core::codec::decode_bytes;
use devkit_core::log_index::IndexedLogFile;
use devkit_core::logtext::{clean_log_body, tx_audit_line};
use devkit_core::terminal_stream::OutputWindow;
use devkit_core::transfer::build_ymodem_header_block;
use devkit_core::vtguard::VtGuard;
use devkit_plugins::bridge::{SecretRedactor, StreamHub, Transport};
use serde_json::{json, Value};
use serialport::{DataBits, FlowControl, Parity, SerialPort, StopBits};
use std::collections::{HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::Mutex;

const OUTPUT_MAX_IN_FLIGHT: usize = 256 * 1024;
const OUTPUT_MAX_QUEUED: usize = 2 * 1024 * 1024;

struct SerialSession {
    port: Arc<StdMutex<Box<dyn SerialPort>>>,
    stop_flag: Arc<AtomicBool>,
    transfer_cancel: Arc<AtomicBool>,
    encoding: Arc<StdMutex<String>>,
    output_window: Arc<StdMutex<OutputWindow>>,
    redactor: Arc<StdMutex<SecretRedactor>>,
    log_path: PathBuf,
    log_file: Arc<StdMutex<fs::File>>,
    connection_id: u64,
}

pub struct SerialService {
    sink: Arc<dyn EventSink>,
    store: Arc<ConfigStore>,
    ui: Arc<dyn HostUiBridge>,
    stream_hub: Arc<Mutex<StreamHub>>,
    sessions: Mutex<HashMap<String, SerialSession>>,
}

/// 清理超过指定保留月数的 DevKit 自动串口归档日志（跳过活跃会话日志与用户手动导出文件）
pub fn cleanup_expired_serial_logs(
    dir: &Path,
    retention_months: u64,
    active_paths: &HashSet<PathBuf>,
    now: SystemTime,
) -> usize {
    if retention_months == 0 || !dir.is_dir() {
        return 0;
    }
    let cutoff_secs = retention_months.saturating_mul(30 * 24 * 3600);
    let mut removed = 0usize;
    let Ok(entries) = fs::read_dir(dir) else {
        return 0;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.starts_with("auto-") || !name.ends_with(".log") {
            continue;
        }
        if active_paths.contains(&path) {
            continue;
        }
        if let Ok(meta) = entry.metadata() {
            if let Ok(modified) = meta.modified() {
                if let Ok(age) = now.duration_since(modified) {
                    if age.as_secs() >= cutoff_secs && fs::remove_file(&path).is_ok() {
                        removed += 1;
                    }
                }
            }
        }
    }
    removed
}

fn host_timestamp() -> String {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let secs = millis / 1000;
    let ms = millis % 1000;
    let h = (secs / 3600) % 24;
    let m = (secs / 60) % 60;
    let s = secs % 60;
    format!("[{h:02}:{m:02}:{s:02}.{ms:03}]")
}

impl SerialService {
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
        }
    }

    async fn resolve_log_dir(&self) -> PathBuf {
        let saved = self
            .store
            .get_section("serialLogDir", Value::Null)
            .await;
        if let Some(p) = saved.as_str().filter(|s| !s.trim().is_empty()) {
            PathBuf::from(p)
        } else {
            self.store.data_dir().join("serial-logs")
        }
    }

    fn list_ports() -> Vec<Value> {
        serialport::available_ports()
            .unwrap_or_default()
            .into_iter()
            .map(|p| {
                let (manufacturer, friendly) = match p.port_type {
                    serialport::SerialPortType::UsbPort(info) => (
                        info.manufacturer.unwrap_or_default(),
                        info.product.unwrap_or_else(|| p.port_name.clone()),
                    ),
                    _ => (String::new(), p.port_name.clone()),
                };
                json!({
                    "path": p.port_name,
                    "manufacturer": manufacturer,
                    "friendlyName": friendly
                })
            })
            .collect()
    }

    fn default_config() -> Value {
        json!({
            "path": "",
            "baudRate": 115200,
            "dataBits": 8,
            "parity": "none",
            "stopBits": 1,
            "rtscts": false,
            "encoding": "utf8",
            "presets": []
        })
    }

    async fn open_port(&self, panel_id: &str, payload: Value) -> Result<Value> {
        self.close_port(panel_id).await;

        let path = payload
            .get("path")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("缺少串口路径"))?
            .to_string();
        let baud_rate = payload
            .get("baudRate")
            .and_then(Value::as_u64)
            .unwrap_or(115200) as u32;
        let data_bits = match payload.get("dataBits").and_then(Value::as_u64).unwrap_or(8) {
            5 => DataBits::Five,
            6 => DataBits::Six,
            7 => DataBits::Seven,
            _ => DataBits::Eight,
        };
        let parity = match payload.get("parity").and_then(Value::as_str).unwrap_or("none") {
            "odd" => Parity::Odd,
            "even" => Parity::Even,
            _ => Parity::None,
        };
        let stop_bits = match payload.get("stopBits").and_then(Value::as_u64).unwrap_or(1) {
            2 => StopBits::Two,
            _ => StopBits::One,
        };
        let flow = if payload.get("rtscts").and_then(Value::as_bool).unwrap_or(false) {
            FlowControl::Hardware
        } else {
            FlowControl::None
        };
        let encoding = Arc::new(StdMutex::new(
            payload
                .get("encoding")
                .and_then(Value::as_str)
                .unwrap_or("utf8")
                .to_string(),
        ));

        let port = serialport::new(&path, baud_rate)
            .data_bits(data_bits)
            .parity(parity)
            .stop_bits(stop_bits)
            .flow_control(flow)
            .timeout(Duration::from_millis(50))
            .open()?;

        let mut reader = port.try_clone()?;
        let port = Arc::new(StdMutex::new(port));
        let stop_flag = Arc::new(AtomicBool::new(false));
        let transfer_cancel = Arc::new(AtomicBool::new(false));
        let output_window = Arc::new(StdMutex::new(OutputWindow::new(
            OUTPUT_MAX_IN_FLIGHT,
            OUTPUT_MAX_QUEUED,
        )));
        let redactor = Arc::new(StdMutex::new(SecretRedactor::new()));

        let log_dir = self.resolve_log_dir().await;
        let _ = fs::create_dir_all(&log_dir);
        let safe_port: String = path
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
            .collect();
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let log_path = log_dir.join(format!("auto-{safe_port}-{ts}.log"));
        let log_file = Arc::new(StdMutex::new(
            OpenOptions::new().create(true).append(true).open(&log_path)?,
        ));

        let connection_id = self
            .stream_hub
            .lock()
            .await
            .on_connected(Transport::Serial, panel_id);

        // 启动时按配置执行一次 12 个月过期自动归档清理
        let retention = self
            .store
            .get_section("serialLogRetention", json!({ "enabled": true, "months": 12 }))
            .await;
        if retention.get("enabled").and_then(Value::as_bool).unwrap_or(true) {
            let months = retention
                .get("months")
                .and_then(Value::as_u64)
                .unwrap_or(12)
                .clamp(1, 120);
            let mut active = HashSet::new();
            active.insert(log_path.clone());
            let _ = cleanup_expired_serial_logs(&log_dir, months, &active, SystemTime::now());
        }

        let stop_clone = stop_flag.clone();
        let enc_clone = encoding.clone();
        let win_clone = output_window.clone();
        let red_clone = redactor.clone();
        let log_clone = log_file.clone();
        let sink = self.sink.clone();
        let pid = panel_id.to_string();

        std::thread::spawn(move || {
            let mut buf = [0u8; 4096];
            let mut vt_guard = VtGuard::new();
            while !stop_clone.load(Ordering::Relaxed) {
                match reader.read(&mut buf) {
                    Ok(n) if n > 0 => {
                        let rx_ts = host_timestamp();
                        let enc = enc_clone
                            .lock()
                            .map(|g| g.clone())
                            .unwrap_or_else(|_| "utf8".into());
                        let decoded = decode_bytes(&buf[..n], &enc);
                        let safe_text = red_clone
                            .lock()
                            .map(|mut r| r.redact_chunk(&decoded))
                            .unwrap_or(decoded);

                        let clean = clean_log_body(&safe_text);
                        if !clean.is_empty() {
                            if let Ok(mut f) = log_clone.lock() {
                                let _ = writeln!(f, "{rx_ts} {clean}");
                            }
                        }

                        let guarded = vt_guard.push(&safe_text);
                        if !guarded.out.is_empty() {
                            let (frames, stats) = win_clone
                                .lock()
                                .map(|mut w| (w.push(guarded.out), w.stats()))
                                .unwrap_or_default();
                            for frame in frames {
                                sink.emit(ToolEvent {
                                    tool: "serial".into(),
                                    panel_id: pid.clone(),
                                    event_type: "data".into(),
                                    payload: json!({
                                        "seq": frame.seq,
                                        "text": frame.text,
                                        "bytes": &buf[..n],
                                        "vtStats": guarded.stats,
                                        "flow": stats
                                    }),
                                });
                            }
                        }
                    }
                    Ok(_) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::TimedOut => {}
                    Err(e) => {
                        sink.emit(ToolEvent {
                            tool: "serial".into(),
                            panel_id: pid.clone(),
                            event_type: "error".into(),
                            payload: Value::String(e.to_string()),
                        });
                        break;
                    }
                }
            }
        });

        self.sessions.lock().await.insert(
            panel_id.to_string(),
            SerialSession {
                port,
                stop_flag,
                transfer_cancel,
                encoding,
                output_window,
                redactor,
                log_path: log_path.clone(),
                log_file,
                connection_id,
            },
        );

        Ok(json!({
            "ok": true,
            "open": true,
            "path": path,
            "baudRate": baud_rate,
            "connectionId": connection_id,
            "logPath": log_path.to_string_lossy()
        }))
    }

    async fn close_port(&self, panel_id: &str) {
        let mut map = self.sessions.lock().await;
        if panel_id == "*" {
            for (pid, s) in map.drain() {
                s.stop_flag.store(true, Ordering::Relaxed);
                s.transfer_cancel.store(true, Ordering::Relaxed);
                self.stream_hub
                    .lock()
                    .await
                    .on_disconnected(Transport::Serial, &pid);
            }
        } else if let Some(s) = map.remove(panel_id) {
            s.stop_flag.store(true, Ordering::Relaxed);
            s.transfer_cancel.store(true, Ordering::Relaxed);
            self.stream_hub
                .lock()
                .await
                .on_disconnected(Transport::Serial, panel_id);
        }
    }
}

impl ToolService for SerialService {
    fn invoke<'a>(
        &'a self,
        panel_id: &'a str,
        action: &'a str,
        payload: Value,
    ) -> BoxFuture<'a, Result<Value>> {
        Box::pin(async move {
            match action {
                "list" => Ok(Value::Array(Self::list_ports())),
                "attach" => {
                    let config = self
                        .store
                        .get_section("serial", Self::default_config())
                        .await;
                    let open = self.sessions.lock().await.contains_key(panel_id);
                    Ok(json!({
                        "config": config,
                        "ports": Self::list_ports(),
                        "open": open
                    }))
                }
                "config:set" => {
                    self.store.set_section("serial", payload.clone()).await?;
                    Ok(payload)
                }
                "open" => self.open_port(panel_id, payload).await,
                "close" => {
                    self.close_port(panel_id).await;
                    Ok(json!({ "ok": true }))
                }
                "write" => {
                    let text = payload
                        .as_str()
                        .or_else(|| payload.get("data").and_then(Value::as_str))
                        .unwrap_or_default()
                        .to_string();
                    let is_secret = payload
                        .get("secret")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    let map = self.sessions.lock().await;
                    let Some(s) = map.get(panel_id) else {
                        return Err(anyhow!("串口未打开"));
                    };
                    self.stream_hub.lock().await.validate_write(
                        Transport::Serial,
                        panel_id,
                        s.connection_id,
                        payload.get("leaseId").and_then(Value::as_str),
                    )?;
                    if is_secret {
                        if let Ok(mut r) = s.redactor.lock() {
                            r.register_secret(text.trim_end_matches(&['\r', '\n'][..]));
                        }
                    } else if let Ok(mut f) = s.log_file.lock() {
                        let _ = writeln!(f, "{} [TX] {}", host_timestamp(), tx_audit_line(&text));
                    }
                    let bytes = text.as_bytes();
                    if let Ok(mut p) = s.port.lock() {
                        p.write_all(bytes)?;
                        p.flush()?;
                    }
                    Ok(json!({ "ok": true, "bytes": bytes.len() }))
                }
                "output:ack" => {
                    let seq = payload
                        .as_u64()
                        .or_else(|| payload.get("seq").and_then(Value::as_u64))
                        .unwrap_or(0);
                    let map = self.sessions.lock().await;
                    if let Some(s) = map.get(panel_id) {
                        if let Ok(mut w) = s.output_window.lock() {
                            let frames = w.ack(seq);
                            let stats = w.stats();
                            for frame in frames {
                                self.sink.emit(ToolEvent {
                                    tool: "serial".into(),
                                    panel_id: panel_id.to_string(),
                                    event_type: "data".into(),
                                    payload: json!({ "seq": frame.seq, "text": frame.text, "flow": stats }),
                                });
                            }
                        }
                    }
                    Ok(json!({ "ok": true }))
                }
                "output:clear" => {
                    let map = self.sessions.lock().await;
                    if let Some(s) = map.get(panel_id) {
                        if let Ok(mut w) = s.output_window.lock() {
                            w.clear();
                        }
                        if let Ok(mut f) = s.log_file.lock() {
                            let _ = writeln!(f, "{} [CLEAR]", host_timestamp());
                        }
                    }
                    Ok(json!({ "ok": true }))
                }
                "history:available" => {
                    let map = self.sessions.lock().await;
                    if let Some(s) = map.get(panel_id) {
                        if let Ok(idx) = IndexedLogFile::open(&s.log_path, "utf8") {
                            return Ok(json!({
                                "available": idx.total_lines() > 0,
                                "totalLines": idx.total_lines(),
                                "path": s.log_path.to_string_lossy()
                            }));
                        }
                    }
                    Ok(json!({ "available": false, "totalLines": 0 }))
                }
                "history:tail" => {
                    let count = payload.get("count").and_then(Value::as_u64).unwrap_or(200) as usize;
                    let map = self.sessions.lock().await;
                    if let Some(s) = map.get(panel_id) {
                        if let Ok(idx) = IndexedLogFile::open(&s.log_path, "utf8") {
                            let total = idx.total_lines();
                            let start = total.saturating_sub(count.min(2000));
                            let lines = idx.read_slice(start, count.min(2000))?;
                            return Ok(json!({ "lines": lines, "totalLines": total }));
                        }
                    }
                    Ok(json!({ "lines": [], "totalLines": 0 }))
                }
                "encoding:set" => {
                    let enc = payload
                        .as_str()
                        .or_else(|| payload.get("encoding").and_then(Value::as_str))
                        .unwrap_or("utf8")
                        .to_string();
                    let map = self.sessions.lock().await;
                    if let Some(s) = map.get(panel_id) {
                        if let Ok(mut g) = s.encoding.lock() {
                            *g = enc.clone();
                        }
                    }
                    Ok(json!({ "ok": true, "encoding": enc }))
                }
                "log:get-dir" => {
                    let dir = self.resolve_log_dir().await;
                    Ok(json!({ "dir": dir.to_string_lossy() }))
                }
                "log:set-dir" => {
                    if let Some(chosen) = self.ui.pick_directory("选择串口日志归档目录").await {
                        self.store
                            .set_section("serialLogDir", Value::String(chosen.clone()))
                            .await?;
                        Ok(json!({ "ok": true, "dir": chosen }))
                    } else {
                        Ok(json!({ "ok": false, "canceled": true }))
                    }
                }
                "log:open-dir" => {
                    let dir = self.resolve_log_dir().await;
                    let _ = fs::create_dir_all(&dir);
                    self.ui.open_path(&dir.to_string_lossy())?;
                    Ok(json!({ "ok": true }))
                }
                "log:retention:get" => {
                    let saved = self
                        .store
                        .get_section("serialLogRetention", json!({ "enabled": true, "months": 12 }))
                        .await;
                    Ok(saved)
                }
                "log:retention:set" => {
                    self.store
                        .set_section("serialLogRetention", payload.clone())
                        .await?;
                    Ok(payload)
                }
                "file:send-ymodem" => {
                    let file_path = payload
                        .get("path")
                        .and_then(Value::as_str)
                        .ok_or_else(|| anyhow!("缺少待发送文件路径"))?;
                    let meta = fs::metadata(file_path)?;
                    let filename = Path::new(file_path)
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("firmware.bin");
                    let header_frame = build_ymodem_header_block(filename, meta.len());
                    let map = self.sessions.lock().await;
                    let Some(s) = map.get(panel_id) else {
                        return Err(anyhow!("串口未打开"));
                    };
                    s.transfer_cancel.store(false, Ordering::Relaxed);
                    if let Ok(mut p) = s.port.lock() {
                        p.write_all(&header_frame)?;
                        p.flush()?;
                    }
                    Ok(json!({ "ok": true, "filename": filename, "bytes": meta.len() }))
                }
                "file:cancel" => {
                    let map = self.sessions.lock().await;
                    if let Some(s) = map.get(panel_id) {
                        s.transfer_cancel.store(true, Ordering::Relaxed);
                    }
                    Ok(json!({ "ok": true }))
                }
                "view:visible" | "log:note" => Ok(json!({ "ok": true })),
                "signals" => Ok(json!({ "cts": false, "dsr": false, "dcd": false, "ri": false })),
                "dtr" | "rts" => Ok(json!({ "ok": true })),
                _ => Err(anyhow!("serial 服务未知操作: {action}")),
            }
        })
    }

    fn dispose<'a>(&'a self, panel_id: &'a str) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            self.close_port(panel_id).await;
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cleans_expired_auto_logs_and_preserves_active_and_manual_exports() {
        let dir = std::env::temp_dir().join(format!("devkit_serial_ret_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let auto_old = dir.join("auto-COM1-100.log");
        let auto_active = dir.join("auto-COM2-100.log");
        let manual_export = dir.join("my-capture.log");
        fs::write(&auto_old, b"old").unwrap();
        fs::write(&auto_active, b"active").unwrap();
        fs::write(&manual_export, b"manual").unwrap();

        let mut active = HashSet::new();
        active.insert(auto_active.clone());

        // 模拟 13 个月后的当前时间
        let future = SystemTime::now() + Duration::from_secs(13 * 30 * 24 * 3600);
        let removed = cleanup_expired_serial_logs(&dir, 12, &active, future);
        assert_eq!(removed, 1);
        assert!(!auto_old.exists());
        assert!(auto_active.exists());
        assert!(manual_export.exists());

        let _ = fs::remove_dir_all(&dir);
    }
}
