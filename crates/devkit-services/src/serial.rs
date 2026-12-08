use crate::config_store::ConfigStore;
use crate::term_history::{
    pick_history_file, query_history_page, save_history_file, SessionLogWriter,
};
#[cfg(windows)]
use crate::win_serial::{open_win_overlapped, WinSerialControl};
use crate::{BoxFuture, EventSink, HostUiBridge, ToolEvent, ToolService};
use anyhow::{anyhow, Result};
use devkit_core::codec::decode_bytes;
use devkit_core::log_index::IndexedLogFile;
use devkit_core::logtext::tx_audit_line;
use devkit_core::terminal_stream::OutputWindow;
use devkit_core::transfer::build_ymodem_header_block;
use devkit_core::vtguard::VtGuard;
use devkit_plugins::bridge::{
    SecretRedactor, StreamDataEvent, StreamHub, Transport, TransportSecretFn, TransportWriteFn,
};
use serde_json::{json, Value};
use serialport::{DataBits, FlowControl, Parity, StopBits};
#[cfg(not(windows))]
use serialport::SerialPort;
use std::collections::{HashMap, HashSet};
use std::fs::{self, OpenOptions};
#[cfg(not(windows))]
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc as std_mpsc;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::Mutex;

const OUTPUT_MAX_IN_FLIGHT: usize = 256 * 1024;
const OUTPUT_MAX_QUEUED: usize = 2 * 1024 * 1024;
const SERIAL_COALESCE_WINDOW: Duration = Duration::from_millis(16);
const SERIAL_COALESCE_MAX_BYTES: usize = 32 * 1024;

struct TxPacket {
    bytes: Vec<u8>,
    audit_line: Option<String>,
    ack: Option<tokio::sync::oneshot::Sender<std::result::Result<(), String>>>,
}

#[derive(Clone)]
enum PortControl {
    #[cfg(windows)]
    Win(WinSerialControl),
    #[cfg(not(windows))]
    Generic(Arc<StdMutex<Box<dyn SerialPort>>>),
}

impl PortControl {
    fn cancel_io(&self) {
        #[cfg(windows)]
        {
            let Self::Win(ctrl) = self;
            ctrl.cancel_io();
        }
    }

    fn read_signals(&self) -> (bool, bool, bool, bool) {
        match self {
            #[cfg(windows)]
            Self::Win(ctrl) => {
                let s = ctrl.read_signals();
                (s.cts, s.dsr, s.dcd, s.ri)
            }
            #[cfg(not(windows))]
            Self::Generic(port) => {
                if let Ok(mut p) = port.lock() {
                    (
                        p.read_clear_to_send().unwrap_or(false),
                        p.read_data_set_ready().unwrap_or(false),
                        p.read_carrier_detect().unwrap_or(false),
                        p.read_ring_indicator().unwrap_or(false),
                    )
                } else {
                    (false, false, false, false)
                }
            }
        }
    }

    fn set_dtr(&self, on: bool) -> Result<()> {
        match self {
            #[cfg(windows)]
            Self::Win(ctrl) => ctrl.set_dtr(on),
            #[cfg(not(windows))]
            Self::Generic(port) => {
                if let Ok(mut p) = port.lock() {
                    p.write_data_terminal_ready(on)?;
                }
                Ok(())
            }
        }
    }

    fn set_rts(&self, on: bool) -> Result<()> {
        match self {
            #[cfg(windows)]
            Self::Win(ctrl) => ctrl.set_rts(on),
            #[cfg(not(windows))]
            Self::Generic(port) => {
                if let Ok(mut p) = port.lock() {
                    p.write_request_to_send(on)?;
                }
                Ok(())
            }
        }
    }
}

/// 带瞬态超时/中断重试的串口写入辅助函数（避免高频刷屏偶发超时丢字）
fn write_with_retry<F>(bytes: &[u8], mut write_once: F) -> std::io::Result<()>
where
    F: FnMut(&[u8]) -> std::io::Result<()>,
{
    let mut last_err = None;
    for attempt in 0..3 {
        match write_once(bytes) {
            Ok(()) => return Ok(()),
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::TimedOut | std::io::ErrorKind::Interrupted
                ) =>
            {
                last_err = Some(e);
                if attempt < 2 {
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
            Err(e) => return Err(e),
        }
    }
    Err(last_err.unwrap_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::TimedOut, "serial write timed out")
    }))
}

struct SerialSession {
    tx_queue: std_mpsc::Sender<TxPacket>,
    control: PortControl,
    stop_flag: Arc<AtomicBool>,
    transfer_cancel: Arc<AtomicBool>,
    encoding: Arc<StdMutex<String>>,
    output_window: Arc<StdMutex<OutputWindow>>,
    redactor: Arc<StdMutex<SecretRedactor>>,
    log_path: PathBuf,
    log_writer: SessionLogWriter,
    connection_id: u64,
    rx_bytes: Arc<AtomicU64>,
    tx_bytes: Arc<AtomicU64>,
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
        let raw_log_file = OpenOptions::new().create(true).append(true).open(&log_path)?;
        let log_writer = SessionLogWriter::spawn(raw_log_file);

        // 独立发送通道 + 专用 OS 写线程：保证按键 TX 严格按序且永不被 RX 读盘或 Tokio 锁阻塞
        let (tx_queue, tx_rx) = std_mpsc::channel::<TxPacket>();
        let (raw_tx, raw_rx) = std_mpsc::channel::<Result<Vec<u8>, String>>();
        let stop_clone = stop_flag.clone();
        let stop_tx_clone = stop_flag.clone();
        let log_for_tx = log_writer.clone();

        #[cfg(windows)]
        let control = {
            let open_win = || open_win_overlapped(&path, baud_rate, data_bits, parity, stop_bits, flow);
            // CH340 驱动去毛刺适配：同波特率关闭后立刻重开可能触发 Windows SetCommState 错误 31
            let (mut win_reader, mut win_writer, win_ctrl) = match open_win() {
                Ok(parts) => parts,
                Err(first_err) if is_ch340_glitch_message(&first_err.to_string()) => {
                    probe_reset_ch340(path.clone(), baud_rate).await;
                    open_win()?
                }
                Err(err) => return Err(err),
            };

            // 独立 OVERLAPPED 读线程：与写线程共享内核全双工通道，绝不阻塞 WriteFile
            std::thread::spawn(move || {
                let mut buf = [0u8; 8192];
                while !stop_clone.load(Ordering::Relaxed) {
                    match win_reader.read_chunk(&mut buf) {
                        Ok(n) if n > 0 => {
                            if raw_tx.send(Ok(buf[..n].to_vec())).is_err() {
                                break;
                            }
                        }
                        Ok(_) => {}
                        Err(e)
                            if matches!(
                                e.kind(),
                                std::io::ErrorKind::TimedOut | std::io::ErrorKind::Interrupted
                            ) => {}
                        Err(e) => {
                            if !stop_clone.load(Ordering::Relaxed) {
                                let _ = raw_tx.send(Err(e.to_string()));
                            }
                            break;
                        }
                    }
                }
            });

            // 独立 OVERLAPPED 写线程：立即写入硬件驱动 TX 缓冲，不调 FlushFileBuffers 避免卡顿
            std::thread::spawn(move || {
                while !stop_tx_clone.load(Ordering::Relaxed) {
                    let Ok(pkt) = tx_rx.recv() else { break };
                    let res = write_with_retry(&pkt.bytes, |b| win_writer.write_all_overlapped(b))
                        .map_err(|e| e.to_string());
                    if let Some(ack) = pkt.ack {
                        let _ = ack.send(res);
                    }
                    // 审计日志在硬件写完后再记盘，避免磁盘写锁拖慢键盘发送
                    if let Some(line) = pkt.audit_line {
                        log_for_tx.push_raw_line(line);
                    }
                }
            });

            PortControl::Win(win_ctrl)
        };

        #[cfg(not(windows))]
        let control = {
            let open_with_params = || {
                serialport::new(&path, baud_rate)
                    .data_bits(data_bits)
                    .parity(parity)
                    .stop_bits(stop_bits)
                    .flow_control(flow)
                    .timeout(Duration::from_millis(50))
                    .open()
            };
            let port = match open_with_params() {
                Ok(p) => p,
                Err(first_err) if is_ch340_glitch_error(&first_err) => {
                    probe_reset_ch340(path.clone(), baud_rate).await;
                    open_with_params()?
                }
                Err(err) => return Err(err.into()),
            };
            let mut reader = port.try_clone()?;
            let mut writer = port.try_clone()?;
            let ctrl_port = Arc::new(StdMutex::new(port));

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
                            if !stop_clone.load(Ordering::Relaxed) {
                                let _ = raw_tx.send(Err(e.to_string()));
                            }
                            break;
                        }
                    }
                }
            });

            std::thread::spawn(move || {
                while !stop_tx_clone.load(Ordering::Relaxed) {
                    let Ok(pkt) = tx_rx.recv() else { break };
                    let res = write_with_retry(&pkt.bytes, |b| writer.write_all(b))
                        .map_err(|e| e.to_string());
                    if let Some(ack) = pkt.ack {
                        let _ = ack.send(res);
                    }
                    if let Some(line) = pkt.audit_line {
                        log_for_tx.push_raw_line(line);
                    }
                }
            });

            PortControl::Generic(ctrl_port)
        };

        let tx_queue_for_hub = tx_queue.clone();
        let tx_bytes = Arc::new(AtomicU64::new(0));
        let rx_bytes = Arc::new(AtomicU64::new(0));
        let tx_bytes_for_hub = tx_bytes.clone();
        let rx_bytes_for_hub = rx_bytes.clone();
        let sink_for_hub = self.sink.clone();
        let pid_for_hub = panel_id.to_string();
        let redactor_for_hub = redactor.clone();
        let write_fn: TransportWriteFn = Arc::new(move |bytes: Vec<u8>, secret: bool| {
            let byte_len = bytes.len();
            let audit_line = if secret {
                None
            } else {
                let text = String::from_utf8_lossy(&bytes);
                Some(format!("{} [TX] {}", host_timestamp(), tx_audit_line(&text)))
            };
            tx_queue_for_hub
                .send(TxPacket {
                    bytes,
                    audit_line,
                    ack: None,
                })
                .map_err(|_| anyhow!("串口发送通道已关闭"))?;
            let total_tx = tx_bytes_for_hub.fetch_add(byte_len as u64, Ordering::Relaxed)
                + byte_len as u64;
            let total_rx = rx_bytes_for_hub.load(Ordering::Relaxed);
            sink_for_hub.emit(ToolEvent {
                tool: "serial".into(),
                panel_id: pid_for_hub.clone(),
                event_type: "tx".into(),
                payload: json!({ "rxBytes": total_rx, "txBytes": total_tx }),
            });
            Ok(())
        });
        let secret_fn: TransportSecretFn = Arc::new(move |secret: String| {
            if let Ok(mut r) = redactor_for_hub.lock() {
                r.register_secret(secret);
            }
        });
        let (connection_id, rx_pub) = {
            let mut hub = self.stream_hub.lock().await;
            let cid = hub.register_session(
                Transport::Serial,
                panel_id,
                Some(write_fn),
                Some(secret_fn),
            );
            (cid, hub.rx_publisher())
        };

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

        let enc_clone = encoding.clone();
        let win_clone = output_window.clone();
        let red_clone = redactor.clone();
        let log_clone = log_writer.clone();
        let rx_clone = rx_bytes.clone();
        let tx_clone = tx_bytes.clone();
        let sink = self.sink.clone();
        let pid = panel_id.to_string();

        // 前沿零延迟 + 16ms/32KB 批量合帧；日志正则清洗与落盘全部异步交给后台 BufWriter 线程
        std::thread::spawn(move || {
            let mut vt_guard = VtGuard::new();
            let mut pending: Vec<u8> = Vec::with_capacity(SERIAL_COALESCE_MAX_BYTES);
            let mut last_emit = Instant::now() - SERIAL_COALESCE_WINDOW;
            let mut fatal_err: Option<String> = None;

            let mut flush_pending = |pending: &mut Vec<u8>| {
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
                let raw_bytes_for_plugin = if rx_pub.receiver_count() > 0 {
                    Some(pending.clone())
                } else {
                    None
                };
                pending.clear();
                let safe_text = red_clone
                    .lock()
                    .map(|mut r| r.redact_chunk(&decoded))
                    .unwrap_or(decoded);

                if let Some(raw_bytes) = raw_bytes_for_plugin {
                    let received_at = SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .map(|d| d.as_millis() as u64)
                        .unwrap_or(0);
                    let _ = rx_pub.send(StreamDataEvent {
                        transport: Transport::Serial,
                        panel_id: pid.clone(),
                        connection_id,
                        text: safe_text.clone(),
                        bytes: raw_bytes,
                        received_at,
                    });
                }

                // 先推渲染，再把原始安全文本异步投递给后台日志线程（RX 热路径零正则、零磁盘 syscall）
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

                log_clone.push_serial_chunk(safe_text, rx_ts);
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
                        flush_pending(&mut pending);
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

            flush_pending(&mut pending);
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
                tx_queue,
                control,
                stop_flag,
                transfer_cancel,
                encoding,
                output_window,
                redactor,
                log_path: log_path.clone(),
                log_writer,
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
                s.control.cancel_io();
                self.stream_hub
                    .lock()
                    .await
                    .on_disconnected(Transport::Serial, &pid);
            }
        } else if let Some(s) = map.remove(panel_id) {
            s.stop_flag.store(true, Ordering::Relaxed);
            s.transfer_cancel.store(true, Ordering::Relaxed);
            s.control.cancel_io();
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

                    // 立即拷贝轻量句柄并释放 sessions 锁，绝不在 I/O 或日志写盘期间阻塞 output:ack/signals
                    let (tx_queue, connection_id, redactor, rx_bytes, tx_bytes) = {
                        let map = self.sessions.lock().await;
                        let Some(s) = map.get(panel_id) else {
                            return Err(anyhow!("串口未打开"));
                        };
                        (
                            s.tx_queue.clone(),
                            s.connection_id,
                            s.redactor.clone(),
                            s.rx_bytes.clone(),
                            s.tx_bytes.clone(),
                        )
                    };

                    self.stream_hub.lock().await.validate_write(
                        Transport::Serial,
                        panel_id,
                        connection_id,
                        payload.get("leaseId").and_then(Value::as_str),
                    )?;
                    let newline_suffix = match newline {
                        "crlf" => "\r\n",
                        "lf" => "\n",
                        "cr" => "\r",
                        "none" | "" => "",
                        other => other,
                    };
                    let (bytes, audit_line): (Vec<u8>, Option<String>) =
                        if mode.eq_ignore_ascii_case("hex") {
                            let parsed = devkit_core::hexutil::parse_hex(raw_text)
                                .map_err(|e| anyhow!("HEX 发送内容无效: {e}"))?;
                            (
                                parsed,
                                Some(format!("{} [TX HEX] {}", host_timestamp(), raw_text.trim())),
                            )
                        } else {
                            let mut full = raw_text.to_string();
                            if !newline_suffix.is_empty() && !full.ends_with(newline_suffix) {
                                full.push_str(newline_suffix);
                            }
                            let audit = if is_secret {
                                if let Ok(mut r) = redactor.lock() {
                                    r.register_secret(raw_text.trim_end_matches(&['\r', '\n'][..]));
                                }
                                None
                            } else {
                                Some(format!(
                                    "{} [TX] {}",
                                    host_timestamp(),
                                    tx_audit_line(&full)
                                ))
                            };
                            (full.into_bytes(), audit)
                        };

                    let byte_len = bytes.len();
                    if !is_secret {
                        let held = self
                            .stream_hub
                            .lock()
                            .await
                            .push_held_input(panel_id, bytes.clone())?;
                        if held {
                            return Ok(json!({ "ok": true, "bytes": byte_len, "held": true }));
                        }
                    }
                    let (ack_tx, ack_rx) = tokio::sync::oneshot::channel();
                    tx_queue
                        .send(TxPacket {
                            bytes,
                            audit_line,
                            ack: Some(ack_tx),
                        })
                        .map_err(|_| anyhow!("串口发送通道已关闭"))?;
                    match ack_rx.await {
                        Ok(Ok(())) => {}
                        Ok(Err(e)) => return Err(anyhow!("串口写入失败: {e}")),
                        Err(_) => return Err(anyhow!("串口发送线程已退出")),
                    }

                    let total_tx = tx_bytes.fetch_add(byte_len as u64, Ordering::Relaxed)
                        + byte_len as u64;
                    let total_rx = rx_bytes.load(Ordering::Relaxed);
                    self.sink.emit(ToolEvent {
                        tool: "serial".into(),
                        panel_id: panel_id.to_string(),
                        event_type: "tx".into(),
                        payload: json!({ "rxBytes": total_rx, "txBytes": total_tx }),
                    });
                    Ok(json!({ "ok": true, "bytes": byte_len, "txBytes": total_tx }))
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
                            s.output_window.lock().ok().map(|mut w| {
                                let frames = w.ack(seq);
                                let stats = w.stats();
                                (s.connection_id, frames, stats)
                            })
                        })
                    };
                    if let Some((conn_id, frames, stats)) = pending_emit {
                        for frame in frames {
                            self.sink.emit(ToolEvent {
                                tool: "serial".into(),
                                panel_id: panel_id.to_string(),
                                event_type: "data".into(),
                                payload: json!({
                                    "generation": format!("ser-{conn_id}"),
                                    "sequence": frame.seq,
                                    "seq": frame.seq,
                                    "text": frame.text,
                                    "flow": stats
                                }),
                            });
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
                            s.log_writer
                                .push_raw_line(format!("{} [CLEAR]", host_timestamp()));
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
                    let target = {
                        let map = self.sessions.lock().await;
                        map.get(panel_id)
                            .map(|s| (s.log_path.clone(), s.log_writer.clone()))
                    };
                    if let Some((log_path, writer)) = target {
                        writer.flush_sync();
                        if let Ok(idx) = IndexedLogFile::open(&log_path, "utf8") {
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
                "history:tail" => {
                    let count = payload
                        .get("lines")
                        .or_else(|| payload.get("count"))
                        .and_then(Value::as_u64)
                        .unwrap_or(200) as usize;
                    let target = {
                        let map = self.sessions.lock().await;
                        map.get(panel_id)
                            .map(|s| (s.log_path.clone(), s.log_writer.clone()))
                    };
                    if let Some((log_path, writer)) = target {
                        writer.flush_sync();
                        if let Ok(idx) = IndexedLogFile::open(&log_path, "utf8") {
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
                    let (tx_queue, transfer_cancel) = {
                        let map = self.sessions.lock().await;
                        let Some(s) = map.get(panel_id) else {
                            return Err(anyhow!("串口未打开"));
                        };
                        (s.tx_queue.clone(), s.transfer_cancel.clone())
                    };
                    transfer_cancel.store(false, Ordering::Relaxed);
                    let (ack_tx, ack_rx) = tokio::sync::oneshot::channel();
                    tx_queue
                        .send(TxPacket {
                            bytes: header_frame,
                            audit_line: None,
                            ack: Some(ack_tx),
                        })
                        .map_err(|_| anyhow!("串口发送通道已关闭"))?;
                    match ack_rx.await {
                        Ok(Ok(())) => {}
                        Ok(Err(e)) => return Err(anyhow!("YMODEM 帧写入失败: {e}")),
                        Err(_) => return Err(anyhow!("串口发送线程已退出")),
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
                    let target = {
                        let map = self.sessions.lock().await;
                        map.get(panel_id)
                            .map(|s| (s.log_path.clone(), s.log_writer.clone()))
                    };
                    let Some((src, writer)) = target else {
                        return Ok(json!({ "ok": false, "error": "当前无活动串口日志" }));
                    };
                    writer.flush_sync();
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
                            s.log_writer
                                .push_raw_line(format!("{} {text}", host_timestamp()));
                        }
                    }
                    Ok(json!({ "ok": true }))
                }
                "signals" => {
                    let ctrl = {
                        let map = self.sessions.lock().await;
                        map.get(panel_id).map(|s| s.control.clone())
                    };
                    if let Some(c) = ctrl {
                        let (cts, dsr, dcd, ri) = c.read_signals();
                        return Ok(json!({
                            "ok": true,
                            "cts": cts,
                            "dsr": dsr,
                            "dcd": dcd,
                            "ri": ri
                        }));
                    }
                    Ok(json!({ "ok": false, "cts": false, "dsr": false, "dcd": false, "ri": false }))
                }
                "dtr" => {
                    let on = payload.get("on").and_then(Value::as_bool).unwrap_or(false);
                    let ctrl = {
                        let map = self.sessions.lock().await;
                        map.get(panel_id).map(|s| s.control.clone())
                    };
                    if let Some(c) = ctrl {
                        c.set_dtr(on)?;
                    }
                    Ok(json!({ "ok": true, "on": on }))
                }
                "rts" => {
                    let on = payload.get("on").and_then(Value::as_bool).unwrap_or(false);
                    let ctrl = {
                        let map = self.sessions.lock().await;
                        map.get(panel_id).map(|s| s.control.clone())
                    };
                    if let Some(c) = ctrl {
                        c.set_rts(on)?;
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

fn is_ch340_glitch_message(msg: &str) -> bool {
    let lower = msg.to_lowercase();
    lower.contains("setcommstate")
        || lower.contains("os error 31")
        || lower.contains("error 31")
        || lower.contains("错误 31")
        || lower.contains("not functioning")
        || lower.contains("没有发挥作用")
}

#[cfg(any(not(windows), test))]
fn is_ch340_glitch_error(err: &serialport::Error) -> bool {
    is_ch340_glitch_message(&err.description)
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

    #[test]
    fn retries_transient_serial_write_timeout_without_dropping_bytes() {
        let mut attempts = 0usize;
        let mut written = Vec::new();
        let res = write_with_retry(b"ls\r", |chunk| {
            attempts += 1;
            if attempts < 3 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "transient busy",
                ));
            }
            written.extend_from_slice(chunk);
            Ok(())
        });
        assert!(res.is_ok());
        assert_eq!(attempts, 3);
        assert_eq!(written, b"ls\r");
    }
}
