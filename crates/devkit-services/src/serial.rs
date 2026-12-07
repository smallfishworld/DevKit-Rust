use crate::config_store::ConfigStore;
use crate::term_history::{pick_history_file, query_history_page, save_history_file};
use crate::{BoxFuture, EventSink, HostUiBridge, ToolEvent, ToolService};
use anyhow::{anyhow, Result};
use devkit_core::codec::decode_bytes;
use devkit_core::log_index::IndexedLogFile;
use devkit_core::logtext::{clean_log_body, split_terminal_lines, tx_audit_line};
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
use std::sync::mpsc as std_mpsc;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::Mutex;

const OUTPUT_MAX_IN_FLIGHT: usize = 256 * 1024;
const OUTPUT_MAX_QUEUED: usize = 2 * 1024 * 1024;
const SERIAL_COALESCE_WINDOW: Duration = Duration::from_millis(16);
const SERIAL_COALESCE_MAX_BYTES: usize = 32 * 1024;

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
    rx_bytes: Arc<std::sync::atomic::AtomicU64>,
    tx_bytes: Arc<std::sync::atomic::AtomicU64>,
}

pub struct SerialService {
    sink: Arc<dyn EventSink>,
    store: Arc<ConfigStore>,
    ui: Arc<dyn HostUiBridge>,
    stream_hub: Arc<Mutex<StreamHub>>,
    sessions: Mutex<HashMap<String, SerialSession>>,
    picked_history: Mutex<HashMap<String, PathBuf>>,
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
            picked_history: Mutex::new(HashMap::new()),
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
            .and_then(|v| {
                v.as_u64()
                    .or_else(|| v.as_str().and_then(|s| s.trim().parse::<u64>().ok()))
            })
            .unwrap_or(115200) as u32;
        if baud_rate == 0 || baud_rate > 12_000_000 {
            return Err(anyhow!("波特率无效: {baud_rate}"));
        }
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

        let open_with_params = || {
            serialport::new(&path, baud_rate)
                .data_bits(data_bits)
                .parity(parity)
                .stop_bits(stop_bits)
                .flow_control(flow)
                .timeout(Duration::from_millis(50))
                .open()
        };

        // CH340 驱动去毛刺适配：同波特率关闭后立刻重开可能触发 Windows SetCommState 错误 31。
        // 先用不同波特率开关一次复位驱动内部状态，再按目标参数重试。
        let port = match open_with_params() {
            Ok(p) => p,
            Err(first_err) if is_ch340_glitch_error(&first_err) => {
                probe_reset_ch340(path.clone(), baud_rate).await;
                open_with_params()?
            }
            Err(err) => return Err(err.into()),
        };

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
        let rx_bytes = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let tx_bytes = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let rx_clone = rx_bytes.clone();
        let tx_clone = tx_bytes.clone();
        let sink = self.sink.clone();
        let pid = panel_id.to_string();

        // 读线程只做纯串口读取，避免被合帧/日志写盘拖慢导致硬件 FIFO 溢出
        let (raw_tx, raw_rx) = std_mpsc::channel::<Result<Vec<u8>, String>>();
        std::thread::spawn(move || {
            let mut buf = [0u8; 8192];
            while !stop_clone.load(Ordering::Relaxed) {
                match reader.read(&mut buf) {
                    Ok(n) if n > 0 => {
                        if raw_tx.send(Ok(buf[..n].to_vec())).is_err() {
                            break;
                        }
                    }
                    Ok(_) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::TimedOut => {}
                    Err(e) => {
                        let _ = raw_tx.send(Err(e.to_string()));
                        break;
                    }
                }
            }
        });

        // 前沿零延迟 + 16ms/32KB 批量合帧 + 跨批行拼接（消除落盘幻影空行）
        std::thread::spawn(move || {
            let mut vt_guard = VtGuard::new();
            let mut pending: Vec<u8> = Vec::with_capacity(SERIAL_COALESCE_MAX_BYTES);
            let mut log_carry = String::new();
            let mut last_emit = Instant::now() - SERIAL_COALESCE_WINDOW;
            let mut fatal_err: Option<String> = None;

            let mut flush_pending = |pending: &mut Vec<u8>, log_carry: &mut String| {
                if pending.is_empty() {
                    return;
                }
                let chunk_len = pending.len();
                let total_rx =
                    rx_clone.fetch_add(chunk_len as u64, Ordering::Relaxed) + chunk_len as u64;
                let total_tx = tx_clone.load(Ordering::Relaxed);
                let rx_ts = host_timestamp();
                let enc = enc_clone
                    .lock()
                    .map(|g| g.clone())
                    .unwrap_or_else(|_| "utf8".into());
                let decoded = decode_bytes(pending, &enc);
                pending.clear();
                let safe_text = red_clone
                    .lock()
                    .map(|mut r| r.redact_chunk(&decoded))
                    .unwrap_or(decoded);

                // 先推渲染，再写磁盘归档，避免磁盘 I/O 拖慢终端刷新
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
                                "generation": format!("ser-{}", connection_id),
                                "sequence": frame.seq,
                                "seq": frame.seq,
                                "text": frame.text,
                                "bytes": chunk_len,
                                "rxBytes": total_rx,
                                "txBytes": total_tx,
                                "vtStats": guarded.stats,
                                "flow": stats
                            }),
                        });
                    }
                }

                // 跨批行拼接：仅对完整换行写入时间戳，消除跨批幻影空行与断行
                let clean = clean_log_body(&safe_text);
                if !clean.is_empty() {
                    let mut combined = String::with_capacity(log_carry.len() + clean.len());
                    combined.push_str(log_carry);
                    combined.push_str(&clean);
                    let (lines, next_carry) = split_terminal_lines(&combined);
                    *log_carry = next_carry;
                    if !lines.is_empty() {
                        if let Ok(mut f) = log_clone.lock() {
                            for line in lines {
                                let _ = writeln!(f, "{rx_ts} {line}");
                            }
                        }
                    }
                }
            };

            loop {
                match raw_rx.recv() {
                    Ok(Ok(chunk)) => {
                        pending.extend_from_slice(&chunk);
                        while pending.len() < SERIAL_COALESCE_MAX_BYTES {
                            match raw_rx.try_recv() {
                                Ok(Ok(c)) => pending.extend_from_slice(&c),
                                Ok(Err(e)) => {
                                    fatal_err = Some(e);
                                    break;
                                }
                                Err(_) => break,
                            }
                        }
                        if fatal_err.is_none()
                            && pending.len() < SERIAL_COALESCE_MAX_BYTES
                            && last_emit.elapsed() < SERIAL_COALESCE_WINDOW
                        {
                            let deadline = last_emit + SERIAL_COALESCE_WINDOW;
                            while pending.len() < SERIAL_COALESCE_MAX_BYTES {
                                let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                                    break;
                                };
                                match raw_rx.recv_timeout(rem) {
                                    Ok(Ok(c)) => pending.extend_from_slice(&c),
                                    Ok(Err(e)) => {
                                        fatal_err = Some(e);
                                        break;
                                    }
                                    Err(std_mpsc::RecvTimeoutError::Timeout) => break,
                                    Err(std_mpsc::RecvTimeoutError::Disconnected) => break,
                                }
                            }
                        }
                        flush_pending(&mut pending, &mut log_carry);
                        last_emit = Instant::now();
                        if fatal_err.is_some() {
                            break;
                        }
                    }
                    Ok(Err(e)) => {
                        fatal_err = Some(e);
                        break;
                    }
                    Err(_) => break,
                }
            }

            flush_pending(&mut pending, &mut log_carry);
            if !log_carry.trim().is_empty() {
                if let Ok(mut f) = log_clone.lock() {
                    let _ = writeln!(f, "{} {}", host_timestamp(), log_carry);
                }
            }
            if let Some(err_msg) = fatal_err {
                sink.emit(ToolEvent {
                    tool: "serial".into(),
                    panel_id: pid,
                    event_type: "error".into(),
                    payload: json!({ "message": err_msg }),
                });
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
                rx_bytes,
                tx_bytes,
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
                    let raw_text = payload
                        .as_str()
                        .or_else(|| payload.get("text").and_then(Value::as_str))
                        .or_else(|| payload.get("data").and_then(Value::as_str))
                        .unwrap_or_default();
                    let mode = payload
                        .get("mode")
                        .and_then(Value::as_str)
                        .unwrap_or("text");
                    let newline = payload
                        .get("newline")
                        .and_then(Value::as_str)
                        .unwrap_or("");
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
                    let newline_suffix = match newline {
                        "crlf" => "\r\n",
                        "lf" => "\n",
                        "cr" => "\r",
                        "none" | "" => "",
                        other => other,
                    };
                    let bytes: Vec<u8> = if mode.eq_ignore_ascii_case("hex") {
                        devkit_core::hexutil::parse_hex(raw_text)
                            .map_err(|e| anyhow!("HEX 发送内容无效: {e}"))?
                    } else {
                        let mut full = raw_text.to_string();
                        if !newline_suffix.is_empty() && !full.ends_with(newline_suffix) {
                            full.push_str(newline_suffix);
                        }
                        if is_secret {
                            if let Ok(mut r) = s.redactor.lock() {
                                r.register_secret(raw_text.trim_end_matches(&['\r', '\n'][..]));
                            }
                        } else if let Ok(mut f) = s.log_file.lock() {
                            let _ = writeln!(f, "{} [TX] {}", host_timestamp(), tx_audit_line(&full));
                        }
                        full.into_bytes()
                    };
                    if mode.eq_ignore_ascii_case("hex") {
                        if let Ok(mut f) = s.log_file.lock() {
                            let _ = writeln!(f, "{} [TX HEX] {}", host_timestamp(), raw_text.trim());
                        }
                    }
                    if let Ok(mut p) = s.port.lock() {
                        p.write_all(&bytes)?;
                        p.flush()?;
                    }
                    let total_tx = s.tx_bytes.fetch_add(bytes.len() as u64, Ordering::Relaxed) + bytes.len() as u64;
                    let total_rx = s.rx_bytes.load(Ordering::Relaxed);
                    self.sink.emit(ToolEvent {
                        tool: "serial".into(),
                        panel_id: panel_id.to_string(),
                        event_type: "tx".into(),
                        payload: json!({ "rxBytes": total_rx, "txBytes": total_tx }),
                    });
                    Ok(json!({ "ok": true, "bytes": bytes.len(), "txBytes": total_tx }))
                }
                "output:ack" => {
                    let seq = payload
                        .as_u64()
                        .or_else(|| payload.get("sequence").and_then(Value::as_u64))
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
                                    payload: json!({
                                        "generation": format!("ser-{}", s.connection_id),
                                        "sequence": frame.seq,
                                        "seq": frame.seq,
                                        "text": frame.text,
                                        "flow": stats
                                    }),
                                });
                            }
                        }
                    }
                    Ok(json!({ "ok": true }))
                }
                "output:clear" | "output:reset" => {
                    {
                        let map = self.sessions.lock().await;
                        if let Some(s) = map.get(panel_id) {
                            if let Ok(mut w) = s.output_window.lock() {
                                w.clear();
                            }
                            if let Ok(mut f) = s.log_file.lock() {
                                let _ = writeln!(f, "{} [CLEAR]", host_timestamp());
                            }
                        }
                    }
                    self.sink.emit(ToolEvent {
                        tool: "serial".into(),
                        panel_id: panel_id.to_string(),
                        event_type: "output:reset".into(),
                        payload: Value::Null,
                    });
                    Ok(json!({ "ok": true }))
                }
                "history:available" => {
                    let truncated = payload
                        .get("truncated")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    if !truncated {
                        return Ok(Value::Bool(false));
                    }
                    let map = self.sessions.lock().await;
                    if let Some(s) = map.get(panel_id) {
                        if let Ok(idx) = IndexedLogFile::open(&s.log_path, "utf8") {
                            return Ok(Value::Bool(idx.total_lines() > 0));
                        }
                    }
                    Ok(Value::Bool(false))
                }
                "history:query" => {
                    let offset = payload.get("offset").and_then(Value::as_u64).unwrap_or(0) as usize;
                    let query = payload.get("query").and_then(Value::as_str).unwrap_or("");
                    let selected = payload.get("selected").and_then(Value::as_bool).unwrap_or(false);
                    let path = if selected {
                        self.picked_history.lock().await.get(panel_id).cloned()
                    } else {
                        self.sessions.lock().await.get(panel_id).map(|s| s.log_path.clone())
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
                    let path = self.sessions.lock().await.get(panel_id).map(|s| s.log_path.clone());
                    save_history_file(self.ui.as_ref(), path.as_deref()).await
                }
                "history:tail" => {
                    let count = payload
                        .get("lines")
                        .or_else(|| payload.get("count"))
                        .and_then(Value::as_u64)
                        .unwrap_or(200) as usize;
                    let map = self.sessions.lock().await;
                    if let Some(s) = map.get(panel_id) {
                        if let Ok(idx) = IndexedLogFile::open(&s.log_path, "utf8") {
                            let total = idx.total_lines();
                            let before = payload
                                .get("before")
                                .and_then(Value::as_u64)
                                .map(|n| (n as usize).min(total))
                                .unwrap_or(total);
                            let start = before.saturating_sub(count.min(2000));
                            let slice_len = before.saturating_sub(start);
                            let lines = idx.read_slice(start, slice_len)?;
                            let rows: Vec<Value> = lines
                                .iter()
                                .enumerate()
                                .map(|(i, item)| json!({ "offset": start + i, "text": item.text }))
                                .collect();
                            return Ok(json!({
                                "rows": rows,
                                "lines": lines,
                                "before": start,
                                "hasMore": start > 0,
                                "size": total,
                                "totalLines": total
                            }));
                        }
                    }
                    Ok(json!({ "rows": [], "lines": [], "before": 0, "hasMore": false, "size": 0, "totalLines": 0 }))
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
                "log:mem-save" => {
                    let src_path = {
                        let map = self.sessions.lock().await;
                        map.get(panel_id).map(|s| s.log_path.clone())
                    };
                    let Some(src) = src_path else {
                        return Ok(json!({ "ok": false, "error": "当前无活动串口日志" }));
                    };
                    if let Some(dir) = self.ui.pick_directory("选择导出串口日志目录").await {
                        let fname = src
                            .file_name()
                            .map(|n| format!("export-{}", n.to_string_lossy()))
                            .unwrap_or_else(|| "export-serial.log".into());
                        let dst = PathBuf::from(&dir).join(fname);
                        fs::copy(&src, &dst)?;
                        Ok(json!({ "ok": true, "path": dst.to_string_lossy() }))
                    } else {
                        Ok(json!({ "ok": false, "canceled": true }))
                    }
                }
                "view:visible" => Ok(json!({ "ok": true })),
                "log:note" => {
                    if let Some(text) = payload.get("text").and_then(Value::as_str) {
                        let map = self.sessions.lock().await;
                        if let Some(s) = map.get(panel_id) {
                            if let Ok(mut f) = s.log_file.lock() {
                                let _ = writeln!(f, "{} {text}", host_timestamp());
                            }
                        }
                    }
                    Ok(json!({ "ok": true }))
                }
                "signals" => {
                    let map = self.sessions.lock().await;
                    if let Some(s) = map.get(panel_id) {
                        if let Ok(mut p) = s.port.lock() {
                            return Ok(json!({
                                "cts": p.read_clear_to_send().unwrap_or(false),
                                "dsr": p.read_data_set_ready().unwrap_or(false),
                                "dcd": p.read_carrier_detect().unwrap_or(false),
                                "ri": p.read_ring_indicator().unwrap_or(false)
                            }));
                        }
                    }
                    Ok(json!({ "cts": false, "dsr": false, "dcd": false, "ri": false }))
                }
                "dtr" => {
                    let on = payload.get("on").and_then(Value::as_bool).unwrap_or(false);
                    let map = self.sessions.lock().await;
                    if let Some(s) = map.get(panel_id) {
                        if let Ok(mut p) = s.port.lock() {
                            p.write_data_terminal_ready(on)?;
                        }
                    }
                    Ok(json!({ "ok": true, "on": on }))
                }
                "rts" => {
                    let on = payload.get("on").and_then(Value::as_bool).unwrap_or(false);
                    let map = self.sessions.lock().await;
                    if let Some(s) = map.get(panel_id) {
                        if let Ok(mut p) = s.port.lock() {
                            p.write_request_to_send(on)?;
                        }
                    }
                    Ok(json!({ "ok": true, "on": on }))
                }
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

fn is_ch340_glitch_error(err: &serialport::Error) -> bool {
    let lower = err.description.to_lowercase();
    lower.contains("setcommstate")
        || lower.contains("os error 31")
        || lower.contains("error 31")
        || lower.contains("错误 31")
        || lower.contains("not functioning")
        || lower.contains("没有发挥作用")
}

/// CH340 驱动复位探测：用一个与目标不同的波特率打开后立即关闭（尽力而为，2 秒兜底）
async fn probe_reset_ch340(path: String, target_baud: u32) {
    let probe_baud = if target_baud == 9600 { 19200 } else { 9600 };
    let _ = tokio::time::timeout(
        Duration::from_secs(2),
        tokio::task::spawn_blocking(move || {
            if let Ok(port) = serialport::new(&path, probe_baud)
                .timeout(Duration::from_millis(200))
                .open()
            {
                drop(port);
                std::thread::sleep(Duration::from_millis(30));
            }
        }),
    )
    .await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_ch340_setcommstate_and_os_error_31_glitches() {
        let e1 = serialport::Error::new(
            serialport::ErrorKind::Io(std::io::ErrorKind::Other),
            "SetCommState failed: error 31",
        );
        let e2 = serialport::Error::new(
            serialport::ErrorKind::Io(std::io::ErrorKind::Other),
            "A device attached to the system is not functioning. (os error 31)",
        );
        let e3 = serialport::Error::new(
            serialport::ErrorKind::Io(std::io::ErrorKind::Other),
            "连到系统上的设备没有发挥作用。",
        );
        let e4 = serialport::Error::new(
            serialport::ErrorKind::NoDevice,
            "COM9 not found",
        );
        assert!(is_ch340_glitch_error(&e1));
        assert!(is_ch340_glitch_error(&e2));
        assert!(is_ch340_glitch_error(&e3));
        assert!(!is_ch340_glitch_error(&e4));
    }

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
