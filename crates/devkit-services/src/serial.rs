use crate::config_store::ConfigStore;
use crate::term_history::{
    pick_history_file, query_history_page, save_history_file, SessionLogWriter,
};
#[cfg(windows)]
use crate::win_serial::{open_win_overlapped, WinSerialControl};
use crate::{BoxFuture, EventSink, HostUiBridge, ToolEvent, ToolService};
use anyhow::{anyhow, Result};
use devkit_core::log_index::IndexedLogFile;
use devkit_core::logtext::tx_audit_line;
use devkit_core::serial_rx::SerialRxRedactor;
use devkit_core::terminal_stream::OutputWindow;
use devkit_core::transfer::{
    build_ymodem_block, build_ymodem_header_block, build_zmodem_bin_header,
    build_zmodem_cancel_seq, build_zmodem_hex_header, build_zmodem_subpacket, crc16_xmodem,
    crc16_xmodem_update, crc32_zmodem, crc32_zmodem_with_end, verify_ymodem_block, ZmodemHeader,
    ACK, CAN, CRC_REQ, EOT, NAK, SOH, STX, ZACK, ZBIN, ZBIN32, ZCAN, ZCRCE, ZCRCG, ZCRCQ, ZCRCW,
    ZDATA, ZDLE, ZEOF, ZFILE, ZFIN, ZHEX, ZMODEM_CANFC32, ZMODEM_CANFDX, ZMODEM_CANOVIO, ZNAK,
    ZPAD, ZRINIT, ZRPOS, ZRQINIT, ZRUB0, ZRUB1, ZSINIT, ZSKIP,
};
use devkit_core::vtguard::VtGuard;
use devkit_plugins::bridge::{
    StreamDataEvent, StreamHub, Transport, TransportWriteFn,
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

const HEX_IDLE_BREAK: Duration = Duration::from_millis(120);

struct SerialSession {
    tx_queue: std_mpsc::Sender<TxPacket>,
    control: PortControl,
    stop_flag: Arc<AtomicBool>,
    transfer_cancel: Arc<AtomicBool>,
    encoding: Arc<StdMutex<String>>,
    /// HEX RX display; disk logs still receive redacted text.
    hex_view: Arc<AtomicBool>,
    output_window: Arc<StdMutex<OutputWindow>>,
    redactor: Arc<StdMutex<SerialRxRedactor>>,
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
            "last": {
                "path": "",
                "baudRate": 115200,
                "dataBits": 8,
                "stopBits": 1,
                "parity": "none",
                "rtscts": false
            },
            "sessions": [],
            "termFont": "Consolas",
            "termFontSize": 13,
            "xferProtocol": "ymodem",
            "logDir": "",
            "autoLog": true,
            "showTime": false,
            "sidebarWidth": 210,
            "sidebarHidden": false,
            "encoding": "utf8"
        })
    }

    fn normalize_config(mut cfg: Value) -> Value {
        if !cfg.is_object() {
            return Self::default_config();
        }
        let defaults = Self::default_config();
        let obj = cfg.as_object_mut().unwrap();

        // 兼容旧扁平配置：把顶层 path/baudRate 等字段迁移进 `last`
        if !obj.get("last").is_some_and(Value::is_object) {
            let last = json!({
                "path": obj.get("path").and_then(Value::as_str).unwrap_or(""),
                "baudRate": obj.get("baudRate").and_then(Value::as_u64).unwrap_or(115200),
                "dataBits": obj.get("dataBits").and_then(Value::as_u64).unwrap_or(8),
                "stopBits": obj.get("stopBits").and_then(Value::as_u64).unwrap_or(1),
                "parity": obj.get("parity").and_then(Value::as_str).unwrap_or("none"),
                "rtscts": obj.get("rtscts").and_then(Value::as_bool).unwrap_or(false)
            });
            obj.insert("last".into(), last);
        }

        // 兼容旧字段 `presets` -> `sessions`，并确保 `sessions` 恒为数组
        if !obj.get("sessions").is_some_and(Value::is_array) {
            let migrated = obj
                .get("presets")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            obj.insert("sessions".into(), Value::Array(migrated));
        }
        obj.remove("presets");

        if let Some(def_map) = defaults.as_object() {
            for (k, v) in def_map {
                if !obj.contains_key(k) {
                    obj.insert(k.clone(), v.clone());
                }
            }
        }
        cfg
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

        let hex_view = Arc::new(AtomicBool::new(
            payload
                .get("hexView")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        ));
        let stop_flag = Arc::new(AtomicBool::new(false));
        let transfer_cancel = Arc::new(AtomicBool::new(false));
        let output_window = Arc::new(StdMutex::new(OutputWindow::new(
            OUTPUT_MAX_IN_FLIGHT,
            OUTPUT_MAX_QUEUED,
        )));
        let redactor = Arc::new(StdMutex::new(SerialRxRedactor::default()));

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
                redactor_for_hub
                    .lock()
                    .map_err(|_| anyhow!("serial secret redactor unavailable"))?
                    .register_transport(&bytes);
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
        let (connection_id, rx_pub) = {
            let mut hub = self.stream_hub.lock().await;
            let cid = hub.register_session(Transport::Serial, panel_id, Some(write_fn), None);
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
        let hex_clone = hex_view.clone();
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
            let mut hex_col: usize = 0;
            let mut last_rx_at = Instant::now();

            let mut flush_pending = |pending: &mut Vec<u8>, finish: bool| {
                if pending.is_empty() && !finish {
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
                let safe = match red_clone.lock() {
                    Ok(mut r) => {
                        if finish {
                            r.finish()
                        } else {
                            r.redact(pending)
                        }
                    }
                    Err(_) => {
                        pending.clear();
                        sink.emit(ToolEvent {
                            tool: "serial".into(),
                            panel_id: pid.clone(),
                            event_type: "error".into(),
                            payload: json!({"message": "serial secret redactor unavailable; RX dropped"}),
                        });
                        return;
                    }
                };
                if finish && safe.is_empty() {
                    return;
                }
                let safe_text = safe.text(&enc);
                let hex_text = if hex_clone.load(Ordering::Relaxed) {
                    let mut prefix = String::new();
                    if !safe.is_empty() && hex_col > 0 && last_rx_at.elapsed() >= HEX_IDLE_BREAK {
                        prefix.push_str("\r\n");
                        hex_col = 0;
                    }
                    let body = safe.hex(&mut hex_col);
                    Some(prefix + &body)
                } else {
                    hex_col = 0;
                    None
                };
                last_rx_at = Instant::now();
                drop(safe);
                // Protocol readers still require the exact original bytes.
                let raw_bytes_for_plugin = if !pending.is_empty() && rx_pub.receiver_count() > 0 {
                    Some(pending.clone())
                } else {
                    None
                };
                pending.clear();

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
                let (render_text, vt_stats) = match hex_text {
                    Some(h) => (h, Value::Null),
                    None => {
                        let guarded = vt_guard.push(&safe_text);
                        (guarded.out, json!(guarded.stats))
                    }
                };
                if !render_text.is_empty() {
                    let (frames, stats) = win_clone
                        .lock()
                        .map(|mut w| (w.push(render_text), w.stats()))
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
                                "vtStats": vt_stats,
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
                        flush_pending(&mut pending, false);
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

            flush_pending(&mut pending, false);
            flush_pending(&mut pending, true);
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
                hex_view,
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
                    let raw_config = self
                        .store
                        .get_section("serial", Self::default_config())
                        .await;
                    let config = Self::normalize_config(raw_config);
                    let open = self.sessions.lock().await.contains_key(panel_id);
                    Ok(json!({
                        "config": config,
                        "ports": Self::list_ports(),
                        "open": open
                    }))
                }
                "config:set" => {
                    let normalized = Self::normalize_config(payload);
                    self.store.set_section("serial", normalized.clone()).await?;
                    Ok(normalized)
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
                    let hex_mode = mode.eq_ignore_ascii_case("hex");
                    let bytes = if hex_mode {
                        devkit_core::hexutil::parse_hex(raw_text)
                            .map_err(|e| anyhow!("HEX 发送内容无效: {e}"))?
                    } else {
                        let mut full = raw_text.to_string();
                        if !newline_suffix.is_empty() && !full.ends_with(newline_suffix) {
                            full.push_str(newline_suffix);
                        }
                        full.into_bytes()
                    };
                    let audit_line = if is_secret {
                        let mut r = redactor
                            .lock()
                            .map_err(|_| anyhow!("serial secret redactor unavailable"))?;
                        if hex_mode {
                            r.register_bytes(&bytes);
                        } else {
                            r.register_text(raw_text.trim_end_matches(['\r', '\n']));
                        }
                        None
                    } else if hex_mode {
                        Some(format!("{} [TX HEX] {}", host_timestamp(), raw_text.trim()))
                    } else {
                        Some(format!(
                            "{} [TX] {}",
                            host_timestamp(),
                            tx_audit_line(&String::from_utf8_lossy(&bytes))
                        ))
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
                "hex:set" => {
                    let enabled = payload
                        .as_bool()
                        .or_else(|| payload.get("enabled").and_then(Value::as_bool))
                        .unwrap_or(false);
                    let map = self.sessions.lock().await;
                    if let Some(s) = map.get(panel_id) {
                        s.hex_view.store(enabled, Ordering::Relaxed);
                    }
                    Ok(json!({ "ok": true, "hexView": enabled }))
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
                    let enabled = saved
                        .get("enabled")
                        .and_then(Value::as_bool)
                        .unwrap_or(true);
                    let months = saved
                        .get("months")
                        .and_then(Value::as_u64)
                        .unwrap_or(12)
                        .clamp(1, 120);
                    Ok(json!({
                        "settings": { "enabled": enabled, "months": months },
                        "enabled": enabled,
                        "months": months
                    }))
                }
                "log:retention:set" => {
                    let enabled = payload
                        .get("enabled")
                        .and_then(Value::as_bool)
                        .unwrap_or(true);
                    let months = payload
                        .get("months")
                        .and_then(Value::as_u64)
                        .unwrap_or(12)
                        .clamp(1, 120);
                    let settings = json!({ "enabled": enabled, "months": months });
                    self.store
                        .set_section("serialLogRetention", settings.clone())
                        .await?;
                    Ok(json!({ "ok": true, "settings": settings }))
                }
                "file:pick" => {
                    if let Some(path) = self
                        .ui
                        .pick_file("选择待发送文件", vec![("All Files".into(), vec!["*".into()])])
                        .await
                    {
                        Ok(json!({ "ok": true, "path": path }))
                    } else {
                        Ok(json!({ "ok": false, "canceled": true }))
                    }
                }
                "file:pick-dir" => {
                    if let Some(dir) = self.ui.pick_directory("选择文件接收目录").await {
                        Ok(json!({ "ok": true, "path": dir }))
                    } else {
                        Ok(json!({ "ok": false, "canceled": true }))
                    }
                }
                "file:send" => {
                    let protocol = payload
                        .get("protocol")
                        .and_then(Value::as_str)
                        .unwrap_or("ymodem")
                        .to_lowercase();
                    let file_path = payload
                        .get("path")
                        .and_then(Value::as_str)
                        .ok_or_else(|| anyhow!("缺少待发送文件路径"))?
                        .to_string();
                    let data = tokio::fs::read(&file_path).await?;
                    let filename = Path::new(&file_path)
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("firmware.bin")
                        .to_string();
                    let (tx_queue, transfer_cancel, connection_id) = {
                        let map = self.sessions.lock().await;
                        let Some(s) = map.get(panel_id) else {
                            return Err(anyhow!("串口未打开"));
                        };
                        (s.tx_queue.clone(), s.transfer_cancel.clone(), s.connection_id)
                    };
                    if protocol != "ymodem" && protocol != "zmodem" {
                        return Err(anyhow!("不支持的传输协议: {protocol}"));
                    }
                    transfer_cancel.store(false, Ordering::Relaxed);
                    let rx_sub = self.stream_hub.lock().await.rx_publisher().subscribe();
                    let sink = self.sink.clone();
                    let pid = panel_id.to_string();
                    tokio::spawn(async move {
                        if protocol == "zmodem" {
                            run_zmodem_send(
                                sink,
                                pid,
                                connection_id,
                                filename,
                                data,
                                tx_queue,
                                rx_sub,
                                transfer_cancel,
                            )
                            .await;
                        } else {
                            run_ymodem_send(
                                sink,
                                pid,
                                connection_id,
                                filename,
                                data,
                                tx_queue,
                                rx_sub,
                                transfer_cancel,
                            )
                            .await;
                        }
                    });
                    Ok(json!({ "ok": true }))
                }
                "file:recv" => {
                    let protocol = payload
                        .get("protocol")
                        .and_then(Value::as_str)
                        .unwrap_or("ymodem")
                        .to_lowercase();
                    let dir_path = payload
                        .get("dir")
                        .and_then(Value::as_str)
                        .ok_or_else(|| anyhow!("缺少接收保存目录"))?
                        .to_string();
                    if !Path::new(&dir_path).is_dir() {
                        return Err(anyhow!("接收目录不存在: {dir_path}"));
                    }
                    let (tx_queue, transfer_cancel, connection_id) = {
                        let map = self.sessions.lock().await;
                        let Some(s) = map.get(panel_id) else {
                            return Err(anyhow!("串口未打开"));
                        };
                        (s.tx_queue.clone(), s.transfer_cancel.clone(), s.connection_id)
                    };
                    if protocol != "ymodem" && protocol != "zmodem" {
                        return Err(anyhow!("不支持的传输协议: {protocol}"));
                    }
                    transfer_cancel.store(false, Ordering::Relaxed);
                    let rx_sub = self.stream_hub.lock().await.rx_publisher().subscribe();
                    let sink = self.sink.clone();
                    let pid = panel_id.to_string();
                    tokio::spawn(async move {
                        if protocol == "zmodem" {
                            run_zmodem_recv(
                                sink,
                                pid,
                                connection_id,
                                PathBuf::from(dir_path),
                                tx_queue,
                                rx_sub,
                                transfer_cancel,
                            )
                            .await;
                        } else {
                            run_ymodem_recv(
                                sink,
                                pid,
                                connection_id,
                                PathBuf::from(dir_path),
                                tx_queue,
                                rx_sub,
                                transfer_cancel,
                            )
                            .await;
                        }
                    });
                    Ok(json!({ "ok": true }))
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

struct YmodemRxReader {
    panel_id: String,
    connection_id: u64,
    rx: tokio::sync::broadcast::Receiver<StreamDataEvent>,
    buf: std::collections::VecDeque<u8>,
}

impl YmodemRxReader {
    fn new(
        panel_id: String,
        connection_id: u64,
        rx: tokio::sync::broadcast::Receiver<StreamDataEvent>,
    ) -> Self {
        Self {
            panel_id,
            connection_id,
            rx,
            buf: std::collections::VecDeque::new(),
        }
    }

    async fn read_byte(&mut self, timeout: Duration, cancel: &AtomicBool) -> Result<Option<u8>> {
        let deadline = Instant::now() + timeout;
        loop {
            if cancel.load(Ordering::Relaxed) {
                return Err(anyhow!("CANCELLED"));
            }
            if let Some(b) = self.buf.pop_front() {
                return Ok(Some(b));
            }
            let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                return Ok(None);
            };
            let slice = rem.min(Duration::from_millis(100));
            match tokio::time::timeout(slice, self.rx.recv()).await {
                Ok(Ok(ev)) => {
                    if ev.transport == Transport::Serial
                        && ev.panel_id == self.panel_id
                        && ev.connection_id == self.connection_id
                    {
                        self.buf.extend(ev.bytes);
                    }
                }
                Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => continue,
                Ok(Err(tokio::sync::broadcast::error::RecvError::Closed)) => {
                    return Err(anyhow!("串口接收通道已关闭"));
                }
                Err(_) => {}
            }
        }
    }

    async fn read_exact(
        &mut self,
        len: usize,
        timeout: Duration,
        cancel: &AtomicBool,
    ) -> Result<Option<Vec<u8>>> {
        let mut out = Vec::with_capacity(len);
        let deadline = Instant::now() + timeout;
        while out.len() < len {
            let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                return Ok(None);
            };
            match self.read_byte(rem, cancel).await? {
                Some(b) => out.push(b),
                None => return Ok(None),
            }
        }
        Ok(Some(out))
    }
}

async fn send_serial_raw(tx_queue: &std_mpsc::Sender<TxPacket>, bytes: Vec<u8>) -> Result<()> {
    let (ack_tx, ack_rx) = tokio::sync::oneshot::channel();
    tx_queue
        .send(TxPacket {
            bytes,
            audit_line: None,
            ack: Some(ack_tx),
        })
        .map_err(|_| anyhow!("串口发送通道已关闭"))?;
    match ack_rx.await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(e)) => Err(anyhow!("串口写入失败: {e}")),
        Err(_) => Err(anyhow!("串口发送线程已退出")),
    }
}

#[allow(clippy::too_many_arguments)]
fn emit_transfer_evt_proto(
    sink: &Arc<dyn EventSink>,
    panel_id: &str,
    protocol: &str,
    state: &str,
    dir: &str,
    name: &str,
    bytes: u64,
    total: u64,
    error: Option<String>,
) {
    let mut payload = json!({
        "state": state,
        "protocol": protocol,
        "dir": dir,
        "name": name,
        "bytes": bytes,
        "total": total
    });
    if let Some(err) = error {
        payload["error"] = Value::String(err);
    }
    sink.emit(ToolEvent {
        tool: "serial".into(),
        panel_id: panel_id.to_string(),
        event_type: "transfer".into(),
        payload,
    });
}

#[allow(clippy::too_many_arguments)]
fn emit_transfer_evt(
    sink: &Arc<dyn EventSink>,
    panel_id: &str,
    state: &str,
    dir: &str,
    name: &str,
    bytes: u64,
    total: u64,
    error: Option<String>,
) {
    emit_transfer_evt_proto(sink, panel_id, "ymodem", state, dir, name, bytes, total, error);
}

#[allow(clippy::too_many_arguments)]
async fn run_ymodem_send(
    sink: Arc<dyn EventSink>,
    panel_id: String,
    connection_id: u64,
    filename: String,
    data: Vec<u8>,
    tx_queue: std_mpsc::Sender<TxPacket>,
    rx_sub: tokio::sync::broadcast::Receiver<StreamDataEvent>,
    cancel: Arc<AtomicBool>,
) {
    let total = data.len() as u64;
    emit_transfer_evt(&sink, &panel_id, "start", "send", &filename, 0, total, None);
    let mut reader = YmodemRxReader::new(panel_id.clone(), connection_id, rx_sub);

    let res: Result<()> = async {
        // 1. 等待接收端发出 'C'（最长 30 秒）
        let deadline = Instant::now() + Duration::from_secs(30);
        let mut got_c = false;
        while Instant::now() < deadline {
            if let Some(b) = reader.read_byte(Duration::from_millis(500), &cancel).await? {
                if b == CRC_REQ {
                    got_c = true;
                    break;
                }
                if b == CAN {
                    return Err(anyhow!("对端取消传输"));
                }
            }
        }
        if !got_c {
            return Err(anyhow!("等待接收端 YMODEM 启动信号 ('C') 超时"));
        }

        // 2. 发送 Block 0 文件头，等待 ACK + 'C'
        let header = build_ymodem_header_block(&filename, total);
        let mut hdr_acked = false;
        for _ in 0..6 {
            send_serial_raw(&tx_queue, header.clone()).await?;
            if let Some(b) = reader.read_byte(Duration::from_secs(5), &cancel).await? {
                if b == ACK {
                    hdr_acked = true;
                    break;
                }
                if b == CAN {
                    return Err(anyhow!("对端取消传输"));
                }
            }
        }
        if !hdr_acked {
            return Err(anyhow!("YMODEM 文件头确认超时"));
        }
        // 等待接收端发送数据阶段的 'C'
        let mut ready_for_data = false;
        let data_c_deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < data_c_deadline {
            if let Some(b) = reader.read_byte(Duration::from_millis(500), &cancel).await? {
                if b == CRC_REQ {
                    ready_for_data = true;
                    break;
                }
                if b == CAN {
                    return Err(anyhow!("对端取消传输"));
                }
            }
        }
        if !ready_for_data {
            return Err(anyhow!("等待接收端数据启动信号 ('C') 超时"));
        }

        // 3. 分块发送文件内容（默认 1024B STX，尾块 <= 128B 用 128B SOH）
        let mut offset = 0usize;
        let mut seq: u8 = 1;
        while offset < data.len() {
            let remaining = data.len() - offset;
            let use_1k = remaining > 128;
            let chunk_size = if use_1k { 1024 } else { 128 };
            let end = (offset + chunk_size).min(data.len());
            let frame = build_ymodem_block(seq, &data[offset..end], use_1k, 0x1A);
            let mut blk_acked = false;
            for _ in 0..8 {
                send_serial_raw(&tx_queue, frame.clone()).await?;
                if let Some(b) = reader.read_byte(Duration::from_secs(5), &cancel).await? {
                    if b == ACK {
                        blk_acked = true;
                        break;
                    }
                    if b == CAN {
                        return Err(anyhow!("对端取消传输"));
                    }
                }
            }
            if !blk_acked {
                return Err(anyhow!("YMODEM 数据块 #{seq} 确认失败"));
            }
            offset = end;
            seq = seq.wrapping_add(1);
            emit_transfer_evt(
                &sink,
                &panel_id,
                "progress",
                "send",
                &filename,
                offset as u64,
                total,
                None,
            );
        }

        // 4. EOT 结束握手（兼容双 EOT 与单 EOT 接收器）
        let mut eot_done = false;
        for _ in 0..5 {
            send_serial_raw(&tx_queue, vec![EOT]).await?;
            if let Some(b) = reader.read_byte(Duration::from_secs(5), &cancel).await? {
                if b == ACK {
                    eot_done = true;
                    break;
                }
                if b == NAK {
                    continue;
                }
                if b == CAN {
                    return Err(anyhow!("对端取消传输"));
                }
            }
        }
        if !eot_done {
            return Err(anyhow!("YMODEM EOT 确认超时"));
        }

        // 5. 等待批次结束 'C' 并发送空 Block 0
        let _ = reader.read_byte(Duration::from_secs(3), &cancel).await?;
        let empty_end = build_ymodem_block(0, &[], false, 0x00);
        send_serial_raw(&tx_queue, empty_end).await?;
        let _ = reader.read_byte(Duration::from_secs(3), &cancel).await?;
        Ok(())
    }
    .await;

    match res {
        Ok(()) => emit_transfer_evt(&sink, &panel_id, "done", "send", &filename, total, total, None),
        Err(e) if e.to_string() == "CANCELLED" => {
            let _ = send_serial_raw(&tx_queue, vec![CAN, CAN, CAN, CAN, CAN]).await;
            emit_transfer_evt(&sink, &panel_id, "cancel", "send", &filename, 0, total, None);
        }
        Err(e) => {
            emit_transfer_evt(
                &sink,
                &panel_id,
                "error",
                "send",
                &filename,
                0,
                total,
                Some(e.to_string()),
            );
        }
    }
}

fn parse_ymodem_header(block: &[u8]) -> (String, Option<u64>) {
    let name_end = block.iter().position(|&b| b == 0).unwrap_or(block.len());
    let raw_name = String::from_utf8_lossy(&block[..name_end]).trim().to_string();
    let safe_name = Path::new(&raw_name)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let size = if name_end + 1 < block.len() {
        let rest = &block[name_end + 1..];
        let meta_end = rest.iter().position(|&b| b == 0).unwrap_or(rest.len());
        let meta_str = String::from_utf8_lossy(&rest[..meta_end]);
        meta_str
            .split_whitespace()
            .next()
            .and_then(|s| s.parse::<u64>().ok())
    } else {
        None
    };
    (safe_name, size)
}

#[allow(clippy::too_many_arguments)]
async fn run_ymodem_recv(
    sink: Arc<dyn EventSink>,
    panel_id: String,
    connection_id: u64,
    dir: PathBuf,
    tx_queue: std_mpsc::Sender<TxPacket>,
    rx_sub: tokio::sync::broadcast::Receiver<StreamDataEvent>,
    cancel: Arc<AtomicBool>,
) {
    emit_transfer_evt(&sink, &panel_id, "start", "recv", "", 0, 0, None);
    let mut reader = YmodemRxReader::new(panel_id.clone(), connection_id, rx_sub);
    let mut last_name = String::new();
    let mut last_total = 0u64;

    let res: Result<(String, u64)> = async {
        // 1. 周期发送 'C' 等待 Block 0
        let mut header_block = None;
        for _ in 0..30 {
            send_serial_raw(&tx_queue, vec![CRC_REQ]).await?;
            if let Some(first) = reader.read_byte(Duration::from_secs(1), &cancel).await? {
                if first == SOH || first == STX {
                    let body_len = if first == STX { 1024 + 4 } else { 128 + 4 };
                    if let Some(rest) = reader
                        .read_exact(body_len, Duration::from_secs(5), &cancel)
                        .await?
                    {
                        let mut frame = Vec::with_capacity(1 + body_len);
                        frame.push(first);
                        frame.extend_from_slice(&rest);
                        if let Ok((0, payload)) = verify_ymodem_block(&frame) {
                            header_block = Some(payload.to_vec());
                            break;
                        }
                        let _ = send_serial_raw(&tx_queue, vec![NAK]).await;
                    }
                } else if first == CAN {
                    return Err(anyhow!("对端取消传输"));
                }
            }
        }
        let Some(hdr_bytes) = header_block else {
            return Err(anyhow!("等待发送端 YMODEM 文件头超时"));
        };
        let (filename, declared_size) = parse_ymodem_header(&hdr_bytes);
        if filename.is_empty() {
            send_serial_raw(&tx_queue, vec![ACK]).await?;
            return Ok((String::new(), 0));
        }
        last_name = filename.clone();
        last_total = declared_size.unwrap_or(0);
        emit_transfer_evt(
            &sink,
            &panel_id,
            "start",
            "recv",
            &filename,
            0,
            last_total,
            None,
        );

        // 确认文件头并请求数据块
        send_serial_raw(&tx_queue, vec![ACK, CRC_REQ]).await?;

        let mut received = Vec::new();
        let mut expected_seq: u8 = 1;
        let mut eot_seen = 0u8;
        let mut retries = 0u8;

        loop {
            let Some(first) = reader.read_byte(Duration::from_secs(10), &cancel).await? else {
                retries += 1;
                if retries >= 6 {
                    return Err(anyhow!("YMODEM 接收数据超时"));
                }
                send_serial_raw(&tx_queue, vec![NAK]).await?;
                continue;
            };
            match first {
                SOH | STX => {
                    let body_len = if first == STX { 1024 + 4 } else { 128 + 4 };
                    let Some(rest) = reader
                        .read_exact(body_len, Duration::from_secs(5), &cancel)
                        .await?
                    else {
                        send_serial_raw(&tx_queue, vec![NAK]).await?;
                        continue;
                    };
                    let mut frame = Vec::with_capacity(1 + body_len);
                    frame.push(first);
                    frame.extend_from_slice(&rest);
                    match verify_ymodem_block(&frame) {
                        Ok((seq, payload)) if seq == expected_seq => {
                            retries = 0;
                            received.extend_from_slice(payload);
                            expected_seq = expected_seq.wrapping_add(1);
                            send_serial_raw(&tx_queue, vec![ACK]).await?;
                            let shown = declared_size
                                .map(|t| (received.len() as u64).min(t))
                                .unwrap_or(received.len() as u64);
                            emit_transfer_evt(
                                &sink,
                                &panel_id,
                                "progress",
                                "recv",
                                &filename,
                                shown,
                                last_total.max(shown),
                                None,
                            );
                        }
                        Ok((seq, _)) if seq == expected_seq.wrapping_sub(1) => {
                            // 重复帧：回 ACK
                            send_serial_raw(&tx_queue, vec![ACK]).await?;
                        }
                        _ => {
                            retries += 1;
                            if retries >= 10 {
                                return Err(anyhow!("YMODEM CRC 连续校验失败"));
                            }
                            send_serial_raw(&tx_queue, vec![NAK]).await?;
                        }
                    }
                }
                EOT => {
                    eot_seen += 1;
                    if eot_seen == 1 {
                        send_serial_raw(&tx_queue, vec![NAK]).await?;
                    } else {
                        send_serial_raw(&tx_queue, vec![ACK, CRC_REQ]).await?;
                        // 读取结束空 Block 0 并回 ACK
                        if let Some(end_head) =
                            reader.read_byte(Duration::from_secs(3), &cancel).await?
                        {
                            if end_head == SOH || end_head == STX {
                                let body_len = if end_head == STX { 1024 + 4 } else { 128 + 4 };
                                let _ = reader
                                    .read_exact(body_len, Duration::from_secs(3), &cancel)
                                    .await?;
                                let _ = send_serial_raw(&tx_queue, vec![ACK]).await;
                            }
                        }
                        break;
                    }
                }
                CAN => return Err(anyhow!("对端取消传输")),
                _ => {}
            }
        }

        if let Some(sz) = declared_size {
            if (received.len() as u64) > sz {
                received.truncate(sz as usize);
            }
        }
        let final_len = received.len() as u64;
        let target_path = dir.join(&filename);
        tokio::fs::write(&target_path, &received).await?;
        Ok((filename, final_len))
    }
    .await;

    match res {
        Ok((name, sz)) => emit_transfer_evt(&sink, &panel_id, "done", "recv", &name, sz, sz, None),
        Err(e) if e.to_string() == "CANCELLED" => {
            let _ = send_serial_raw(&tx_queue, vec![CAN, CAN, CAN, CAN, CAN]).await;
            emit_transfer_evt(&sink, &panel_id, "cancel", "recv", &last_name, 0, last_total, None);
        }
        Err(e) => {
            emit_transfer_evt(
                &sink,
                &panel_id,
                "error",
                "recv",
                &last_name,
                0,
                last_total,
                Some(e.to_string()),
            );
        }
    }
}

enum ZdleByte {
    Data(u8),
    FrameEnd(u8),
    CanAbort,
}

async fn read_zdle_byte(
    reader: &mut YmodemRxReader,
    timeout: Duration,
    cancel: &AtomicBool,
) -> Result<Option<ZdleByte>> {
    let deadline = Instant::now() + timeout;
    let mut can_count = 0u8;
    loop {
        let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
            return Ok(None);
        };
        let Some(b) = reader.read_byte(rem, cancel).await? else {
            return Ok(None);
        };
        // 忽略软件流控 XON/XOFF
        if b == 0x11 || b == 0x13 || b == 0x91 || b == 0x93 {
            continue;
        }
        if b != ZDLE {
            return Ok(Some(ZdleByte::Data(b)));
        }
        can_count += 1;
        loop {
            let Some(rem2) = deadline.checked_duration_since(Instant::now()) else {
                return Ok(None);
            };
            let Some(next) = reader.read_byte(rem2, cancel).await? else {
                return Ok(None);
            };
            if next == ZDLE {
                can_count += 1;
                if can_count >= 5 {
                    return Ok(Some(ZdleByte::CanAbort));
                }
                continue;
            }
            if next == 0x11 || next == 0x13 || next == 0x91 || next == 0x93 {
                continue;
            }
            return match next {
                ZCRCE | ZCRCG | ZCRCQ | ZCRCW => Ok(Some(ZdleByte::FrameEnd(next))),
                ZRUB0 => Ok(Some(ZdleByte::Data(0x7F))),
                ZRUB1 => Ok(Some(ZdleByte::Data(0xFF))),
                other => Ok(Some(ZdleByte::Data(other ^ 0x40))),
            };
        }
    }
}

async fn read_zmodem_header(
    reader: &mut YmodemRxReader,
    timeout: Duration,
    cancel: &AtomicBool,
) -> Result<Option<ZmodemHeader>> {
    let deadline = Instant::now() + timeout;
    let mut can_count = 0u8;
    let mut saw_zpad = false;

    loop {
        let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
            return Ok(None);
        };
        let Some(b) = reader.read_byte(rem, cancel).await? else {
            return Ok(None);
        };
        if b == ZPAD {
            saw_zpad = true;
            can_count = 0;
            continue;
        }
        if b == ZDLE {
            can_count += 1;
            if can_count >= 5 {
                return Ok(Some(ZmodemHeader {
                    frame_type: ZCAN,
                    data: [0; 4],
                    use_crc32: false,
                }));
            }
            if !saw_zpad {
                continue;
            }
            let Some(rem2) = deadline.checked_duration_since(Instant::now()) else {
                return Ok(None);
            };
            let Some(kind) = reader.read_byte(rem2, cancel).await? else {
                return Ok(None);
            };
            if kind == ZDLE {
                can_count += 1;
                if can_count >= 5 {
                    return Ok(Some(ZmodemHeader {
                        frame_type: ZCAN,
                        data: [0; 4],
                        use_crc32: false,
                    }));
                }
                continue;
            }
            saw_zpad = false;
            can_count = 0;

            match kind {
                ZHEX => {
                    let Some(rem3) = deadline.checked_duration_since(Instant::now()) else {
                        return Ok(None);
                    };
                    let Some(hex_bytes) = reader.read_exact(14, rem3, cancel).await? else {
                        return Ok(None);
                    };
                    let hex_str = String::from_utf8_lossy(&hex_bytes);
                    let mut raw = [0u8; 7];
                    let mut ok = true;
                    for i in 0..7 {
                        if let Ok(v) = u8::from_str_radix(&hex_str[i * 2..i * 2 + 2], 16) {
                            raw[i] = v;
                        } else {
                            ok = false;
                            break;
                        }
                    }
                    if !ok {
                        continue;
                    }
                    let got_crc = u16::from_be_bytes([raw[5], raw[6]]);
                    if got_crc != crc16_xmodem(&raw[..5]) {
                        continue;
                    }
                    return Ok(Some(ZmodemHeader {
                        frame_type: raw[0],
                        data: [raw[1], raw[2], raw[3], raw[4]],
                        use_crc32: false,
                    }));
                }
                ZBIN => {
                    let mut raw = [0u8; 7];
                    let mut ok = true;
                    for slot in &mut raw {
                        let Some(rem3) = deadline.checked_duration_since(Instant::now()) else {
                            return Ok(None);
                        };
                        match read_zdle_byte(reader, rem3, cancel).await? {
                            Some(ZdleByte::Data(v)) => *slot = v,
                            Some(ZdleByte::CanAbort) => {
                                return Ok(Some(ZmodemHeader {
                                    frame_type: ZCAN,
                                    data: [0; 4],
                                    use_crc32: false,
                                }));
                            }
                            _ => {
                                ok = false;
                                break;
                            }
                        }
                    }
                    if !ok {
                        continue;
                    }
                    let got_crc = u16::from_be_bytes([raw[5], raw[6]]);
                    if got_crc != crc16_xmodem(&raw[..5]) {
                        continue;
                    }
                    return Ok(Some(ZmodemHeader {
                        frame_type: raw[0],
                        data: [raw[1], raw[2], raw[3], raw[4]],
                        use_crc32: false,
                    }));
                }
                ZBIN32 => {
                    let mut raw = [0u8; 9];
                    let mut ok = true;
                    for slot in &mut raw {
                        let Some(rem3) = deadline.checked_duration_since(Instant::now()) else {
                            return Ok(None);
                        };
                        match read_zdle_byte(reader, rem3, cancel).await? {
                            Some(ZdleByte::Data(v)) => *slot = v,
                            Some(ZdleByte::CanAbort) => {
                                return Ok(Some(ZmodemHeader {
                                    frame_type: ZCAN,
                                    data: [0; 4],
                                    use_crc32: true,
                                }));
                            }
                            _ => {
                                ok = false;
                                break;
                            }
                        }
                    }
                    if !ok {
                        continue;
                    }
                    let got_crc = u32::from_le_bytes([raw[5], raw[6], raw[7], raw[8]]);
                    if got_crc != crc32_zmodem(&raw[..5]) {
                        continue;
                    }
                    return Ok(Some(ZmodemHeader {
                        frame_type: raw[0],
                        data: [raw[1], raw[2], raw[3], raw[4]],
                        use_crc32: true,
                    }));
                }
                _ => {}
            }
        } else {
            saw_zpad = false;
            can_count = 0;
        }
    }
}

async fn read_zmodem_subpacket(
    reader: &mut YmodemRxReader,
    use_crc32: bool,
    timeout: Duration,
    cancel: &AtomicBool,
) -> Result<(Vec<u8>, u8)> {
    let deadline = Instant::now() + timeout;
    let mut data = Vec::with_capacity(1024);
    let frame_end = loop {
        let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
            return Err(anyhow!("ZMODEM 子包读取超时"));
        };
        match read_zdle_byte(reader, rem, cancel).await? {
            Some(ZdleByte::Data(b)) => {
                if data.len() > 65536 {
                    return Err(anyhow!("ZMODEM 子包超过长度上限"));
                }
                data.push(b);
            }
            Some(ZdleByte::FrameEnd(end)) => break end,
            Some(ZdleByte::CanAbort) => return Err(anyhow!("对端取消传输")),
            None => return Err(anyhow!("ZMODEM 子包读取超时")),
        }
    };

    if use_crc32 {
        let mut crc_bytes = [0u8; 4];
        for slot in &mut crc_bytes {
            let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                return Err(anyhow!("ZMODEM CRC-32 读取超时"));
            };
            match read_zdle_byte(reader, rem, cancel).await? {
                Some(ZdleByte::Data(b)) => *slot = b,
                Some(ZdleByte::CanAbort) => return Err(anyhow!("对端取消传输")),
                _ => return Err(anyhow!("ZMODEM CRC-32 帧截断")),
            }
        }
        let got = u32::from_le_bytes(crc_bytes);
        let calc = crc32_zmodem_with_end(&data, frame_end);
        if got != calc {
            return Err(anyhow!("ZMODEM CRC-32 校验失败"));
        }
    } else {
        let mut crc_bytes = [0u8; 2];
        for slot in &mut crc_bytes {
            let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                return Err(anyhow!("ZMODEM CRC-16 读取超时"));
            };
            match read_zdle_byte(reader, rem, cancel).await? {
                Some(ZdleByte::Data(b)) => *slot = b,
                Some(ZdleByte::CanAbort) => return Err(anyhow!("对端取消传输")),
                _ => return Err(anyhow!("ZMODEM CRC-16 帧截断")),
            }
        }
        let got = u16::from_be_bytes(crc_bytes);
        let calc = crc16_xmodem_update(crc16_xmodem(&data), &[frame_end]);
        if got != calc {
            return Err(anyhow!("ZMODEM CRC-16 校验失败"));
        }
    }
    Ok((data, frame_end))
}

#[allow(clippy::too_many_arguments)]
async fn run_zmodem_send(
    sink: Arc<dyn EventSink>,
    panel_id: String,
    connection_id: u64,
    filename: String,
    data: Vec<u8>,
    tx_queue: std_mpsc::Sender<TxPacket>,
    rx_sub: tokio::sync::broadcast::Receiver<StreamDataEvent>,
    cancel: Arc<AtomicBool>,
) {
    let total = data.len() as u64;
    emit_transfer_evt_proto(
        &sink,
        &panel_id,
        "zmodem",
        "start",
        "send",
        &filename,
        0,
        total,
        None,
    );
    let mut reader = YmodemRxReader::new(panel_id.clone(), connection_id, rx_sub);

    let res: Result<()> = async {
        // 1. 发送 ZRQINIT 并等待接收端（如 rz）返回 ZRINIT
        let zrqinit = build_zmodem_hex_header(ZRQINIT, [0, 0, 0, 0]);
        let mut peer_crc32 = false;
        let mut got_rinit = false;
        for _ in 0..15 {
            send_serial_raw(&tx_queue, zrqinit.clone()).await?;
            if let Some(hdr) =
                read_zmodem_header(&mut reader, Duration::from_secs(2), &cancel).await?
            {
                match hdr.frame_type {
                    ZRINIT => {
                        peer_crc32 = hdr.supports_crc32();
                        got_rinit = true;
                        break;
                    }
                    ZCAN => return Err(anyhow!("对端取消传输")),
                    _ => {}
                }
            }
        }
        if !got_rinit {
            return Err(anyhow!("等待 ZMODEM 接收端（ZRINIT）超时"));
        }

        // 2. 发送 ZFILE + 文件信息子包（filename\0size 0 0 0 1 size\0）
        let mut file_info = Vec::new();
        file_info.extend_from_slice(filename.as_bytes());
        file_info.push(0);
        file_info.extend_from_slice(format!("{total} 0 0 0 1 {total}").as_bytes());
        file_info.push(0);

        let mut start_offset: usize = 0;
        let mut accepted = false;
        for _ in 0..5 {
            let mut pkt = build_zmodem_bin_header(ZFILE, [0, 0, 0, 0], peer_crc32);
            pkt.extend_from_slice(&build_zmodem_subpacket(&file_info, ZCRCW, peer_crc32));
            send_serial_raw(&tx_queue, pkt).await?;

            if let Some(hdr) =
                read_zmodem_header(&mut reader, Duration::from_secs(5), &cancel).await?
            {
                match hdr.frame_type {
                    ZRPOS => {
                        start_offset = (hdr.position() as usize).min(data.len());
                        accepted = true;
                        break;
                    }
                    ZSKIP => return Err(anyhow!("对端拒绝了文件（ZSKIP）")),
                    ZCAN => return Err(anyhow!("对端取消传输")),
                    ZRINIT => continue,
                    _ => {}
                }
            }
        }
        if !accepted {
            return Err(anyhow!("等待 ZMODEM 文件确认（ZRPOS）超时"));
        }

        // 3. 发送 ZDATA + 分块数据子包（每块 1024B，支持断点续传/重传）
        let mut offset = start_offset;
        let mut retries = 0u8;
        while offset < data.len() {
            let zdata =
                build_zmodem_bin_header(ZDATA, (offset as u32).to_le_bytes(), peer_crc32);
            send_serial_raw(&tx_queue, zdata).await?;

            while offset < data.len() {
                if cancel.load(Ordering::Relaxed) {
                    return Err(anyhow!("CANCELLED"));
                }
                let end = (offset + 1024).min(data.len());
                let is_last = end >= data.len();
                let frame_end = if is_last { ZCRCE } else { ZCRCG };
                let sub = build_zmodem_subpacket(&data[offset..end], frame_end, peer_crc32);
                send_serial_raw(&tx_queue, sub).await?;
                offset = end;
                emit_transfer_evt_proto(
                    &sink,
                    &panel_id,
                    "zmodem",
                    "progress",
                    "send",
                    &filename,
                    offset as u64,
                    total,
                    None,
                );
            }

            // 4. 发送 ZEOF，等待接收端返回 ZRINIT（或 ZRPOS 要求重传）
            let zeof =
                build_zmodem_hex_header(ZEOF, (data.len() as u32).to_le_bytes());
            send_serial_raw(&tx_queue, zeof).await?;

            match read_zmodem_header(&mut reader, Duration::from_secs(10), &cancel).await? {
                Some(hdr) if hdr.frame_type == ZRINIT => break,
                Some(hdr) if hdr.frame_type == ZRPOS => {
                    retries += 1;
                    if retries >= 8 {
                        return Err(anyhow!("ZMODEM 重传次数过多"));
                    }
                    offset = (hdr.position() as usize).min(data.len());
                }
                Some(hdr) if hdr.frame_type == ZCAN => return Err(anyhow!("对端取消传输")),
                _ => return Err(anyhow!("等待 ZMODEM 文件结束确认（ZRINIT）超时")),
            }
        }

        // 空文件场景仍需发 ZEOF -> 等 ZRINIT
        if data.is_empty() {
            let zeof = build_zmodem_hex_header(ZEOF, 0u32.to_le_bytes());
            send_serial_raw(&tx_queue, zeof).await?;
            let _ = read_zmodem_header(&mut reader, Duration::from_secs(5), &cancel).await?;
        }

        // 5. 发送 ZFIN -> 等对端 ZFIN -> 发 "OO"
        let zfin = build_zmodem_hex_header(ZFIN, [0, 0, 0, 0]);
        send_serial_raw(&tx_queue, zfin).await?;
        if let Some(hdr) =
            read_zmodem_header(&mut reader, Duration::from_secs(5), &cancel).await?
        {
            if hdr.frame_type == ZFIN {
                let _ = send_serial_raw(&tx_queue, b"OO".to_vec()).await;
            }
        }
        Ok(())
    }
    .await;

    match res {
        Ok(()) => emit_transfer_evt_proto(
            &sink,
            &panel_id,
            "zmodem",
            "done",
            "send",
            &filename,
            total,
            total,
            None,
        ),
        Err(e) if e.to_string() == "CANCELLED" => {
            let _ = send_serial_raw(&tx_queue, build_zmodem_cancel_seq()).await;
            emit_transfer_evt_proto(
                &sink,
                &panel_id,
                "zmodem",
                "cancel",
                "send",
                &filename,
                0,
                total,
                None,
            );
        }
        Err(e) => {
            let _ = send_serial_raw(&tx_queue, build_zmodem_cancel_seq()).await;
            emit_transfer_evt_proto(
                &sink,
                &panel_id,
                "zmodem",
                "error",
                "send",
                &filename,
                0,
                total,
                Some(e.to_string()),
            );
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_zmodem_recv(
    sink: Arc<dyn EventSink>,
    panel_id: String,
    connection_id: u64,
    dir: PathBuf,
    tx_queue: std_mpsc::Sender<TxPacket>,
    rx_sub: tokio::sync::broadcast::Receiver<StreamDataEvent>,
    cancel: Arc<AtomicBool>,
) {
    emit_transfer_evt_proto(&sink, &panel_id, "zmodem", "start", "recv", "", 0, 0, None);
    let mut reader = YmodemRxReader::new(panel_id.clone(), connection_id, rx_sub);
    let zrinit_frame = build_zmodem_hex_header(
        ZRINIT,
        [0, 0, 0, ZMODEM_CANFDX | ZMODEM_CANOVIO | ZMODEM_CANFC32],
    );
    let mut last_name = String::new();
    let mut last_total = 0u64;

    let res: Result<(String, u64)> = async {
        // 先广播一次 ZRINIT（兼容对端已先启动 sz 或等待 ZRINIT 的场景）
        send_serial_raw(&tx_queue, zrinit_frame.clone()).await?;
        let mut received_files: Vec<(String, u64)> = Vec::new();
        let mut idle_polls = 0u8;

        loop {
            let Some(hdr) =
                read_zmodem_header(&mut reader, Duration::from_secs(2), &cancel).await?
            else {
                idle_polls += 1;
                if idle_polls >= 15 {
                    return Err(anyhow!("等待 ZMODEM 发送端（sz）超时"));
                }
                send_serial_raw(&tx_queue, zrinit_frame.clone()).await?;
                continue;
            };
            idle_polls = 0;

            match hdr.frame_type {
                ZRQINIT => {
                    send_serial_raw(&tx_queue, zrinit_frame.clone()).await?;
                }
                ZSINIT => {
                    let _ = read_zmodem_subpacket(
                        &mut reader,
                        hdr.use_crc32,
                        Duration::from_secs(5),
                        &cancel,
                    )
                    .await;
                    let zack = build_zmodem_hex_header(ZACK, [0, 0, 0, 0]);
                    send_serial_raw(&tx_queue, zack).await?;
                }
                ZFILE => {
                    let (info_bytes, _end) = read_zmodem_subpacket(
                        &mut reader,
                        hdr.use_crc32,
                        Duration::from_secs(5),
                        &cancel,
                    )
                    .await?;
                    let (filename, declared_size) = parse_ymodem_header(&info_bytes);
                    if filename.is_empty() {
                        let skip = build_zmodem_hex_header(ZSKIP, [0, 0, 0, 0]);
                        send_serial_raw(&tx_queue, skip).await?;
                        continue;
                    }
                    last_name = filename.clone();
                    last_total = declared_size.unwrap_or(0);
                    emit_transfer_evt_proto(
                        &sink,
                        &panel_id,
                        "zmodem",
                        "start",
                        "recv",
                        &filename,
                        0,
                        last_total,
                        None,
                    );

                    let mut file_buf: Vec<u8> = Vec::new();
                    let mut pos: u32 = 0;
                    send_serial_raw(
                        &tx_queue,
                        build_zmodem_hex_header(ZRPOS, pos.to_le_bytes()),
                    )
                    .await?;

                    // 接收 ZDATA + 子包直到 ZEOF
                    loop {
                        let Some(dhdr) = read_zmodem_header(
                            &mut reader,
                            Duration::from_secs(10),
                            &cancel,
                        )
                        .await?
                        else {
                            send_serial_raw(
                                &tx_queue,
                                build_zmodem_hex_header(ZRPOS, pos.to_le_bytes()),
                            )
                            .await?;
                            continue;
                        };
                        match dhdr.frame_type {
                            ZDATA => {
                                let data_pos = dhdr.position();
                                if data_pos != pos {
                                    send_serial_raw(
                                        &tx_queue,
                                        build_zmodem_hex_header(ZRPOS, pos.to_le_bytes()),
                                    )
                                    .await?;
                                    continue;
                                }
                                loop {
                                    match read_zmodem_subpacket(
                                        &mut reader,
                                        dhdr.use_crc32,
                                        Duration::from_secs(10),
                                        &cancel,
                                    )
                                    .await
                                    {
                                        Ok((chunk, end)) => {
                                            file_buf.extend_from_slice(&chunk);
                                            pos = file_buf.len() as u32;
                                            let shown = declared_size
                                                .map(|t| u64::from(pos).min(t))
                                                .unwrap_or(u64::from(pos));
                                            emit_transfer_evt_proto(
                                                &sink,
                                                &panel_id,
                                                "zmodem",
                                                "progress",
                                                "recv",
                                                &filename,
                                                shown,
                                                last_total.max(shown),
                                                None,
                                            );
                                            if end == ZCRCQ || end == ZCRCW {
                                                let zack = build_zmodem_hex_header(
                                                    ZACK,
                                                    pos.to_le_bytes(),
                                                );
                                                send_serial_raw(&tx_queue, zack).await?;
                                            }
                                            if end == ZCRCE || end == ZCRCW {
                                                break;
                                            }
                                        }
                                        Err(e) if e.to_string() == "CANCELLED" => return Err(e),
                                        Err(_) => {
                                            send_serial_raw(
                                                &tx_queue,
                                                build_zmodem_hex_header(ZRPOS, pos.to_le_bytes()),
                                            )
                                            .await?;
                                            break;
                                        }
                                    }
                                }
                            }
                            ZEOF => {
                                let eof_pos = dhdr.position();
                                if eof_pos != pos {
                                    send_serial_raw(
                                        &tx_queue,
                                        build_zmodem_hex_header(ZRPOS, pos.to_le_bytes()),
                                    )
                                    .await?;
                                    continue;
                                }
                                if let Some(sz) = declared_size {
                                    if (file_buf.len() as u64) > sz {
                                        file_buf.truncate(sz as usize);
                                    }
                                }
                                let final_len = file_buf.len() as u64;
                                tokio::fs::write(dir.join(&filename), &file_buf).await?;
                                received_files.push((filename.clone(), final_len));
                                // 告知发送端本文件已完成，准备下一文件或 ZFIN
                                send_serial_raw(&tx_queue, zrinit_frame.clone()).await?;
                                break;
                            }
                            ZCAN => return Err(anyhow!("对端取消传输")),
                            _ => {}
                        }
                    }
                }
                ZFIN => {
                    let zfin = build_zmodem_hex_header(ZFIN, [0, 0, 0, 0]);
                    send_serial_raw(&tx_queue, zfin).await?;
                    // 读取对端发来的 "OO"（尽力而为）
                    let _ = reader.read_exact(2, Duration::from_millis(500), &cancel).await;
                    let summary_name = received_files
                        .iter()
                        .map(|(n, _)| n.as_str())
                        .collect::<Vec<_>>()
                        .join(", ");
                    let total_bytes: u64 = received_files.iter().map(|(_, s)| *s).sum();
                    return Ok((summary_name, total_bytes));
                }
                ZNAK => {
                    send_serial_raw(&tx_queue, zrinit_frame.clone()).await?;
                }
                ZCAN => return Err(anyhow!("对端取消传输")),
                _ => {}
            }
        }
    }
    .await;

    match res {
        Ok((name, sz)) => emit_transfer_evt_proto(
            &sink,
            &panel_id,
            "zmodem",
            "done",
            "recv",
            &name,
            sz,
            sz,
            None,
        ),
        Err(e) if e.to_string() == "CANCELLED" => {
            let _ = send_serial_raw(&tx_queue, build_zmodem_cancel_seq()).await;
            emit_transfer_evt_proto(
                &sink,
                &panel_id,
                "zmodem",
                "cancel",
                "recv",
                &last_name,
                0,
                last_total,
                None,
            );
        }
        Err(e) => {
            let _ = send_serial_raw(&tx_queue, build_zmodem_cancel_seq()).await;
            emit_transfer_evt_proto(
                &sink,
                &panel_id,
                "zmodem",
                "error",
                "recv",
                &last_name,
                0,
                last_total,
                Some(e.to_string()),
            );
        }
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

    #[tokio::test]
    async fn ymodem_send_and_recv_roundtrip_multi_block_file() {
        struct CollectSink(StdMutex<Vec<ToolEvent>>);
        impl EventSink for CollectSink {
            fn emit(&self, event: ToolEvent) {
                self.0.lock().unwrap().push(event);
            }
        }

        let sink = Arc::new(CollectSink(StdMutex::new(Vec::new())));
        let (rx_pub_a, _) = tokio::sync::broadcast::channel::<StreamDataEvent>(128);
        let (rx_pub_b, _) = tokio::sync::broadcast::channel::<StreamDataEvent>(128);
        let (tx_a, tx_a_rx) = std_mpsc::channel::<TxPacket>();
        let (tx_b, tx_b_rx) = std_mpsc::channel::<TxPacket>();

        // 交叉桥接：A 发 -> B 收，B 发 -> A 收
        let b_pub = rx_pub_b.clone();
        std::thread::spawn(move || {
            while let Ok(pkt) = tx_a_rx.recv() {
                let _ = b_pub.send(StreamDataEvent {
                    transport: Transport::Serial,
                    panel_id: "recv".into(),
                    connection_id: 2,
                    text: String::new(),
                    bytes: pkt.bytes,
                    received_at: 0,
                });
                if let Some(ack) = pkt.ack {
                    let _ = ack.send(Ok(()));
                }
            }
        });
        let a_pub = rx_pub_a.clone();
        std::thread::spawn(move || {
            while let Ok(pkt) = tx_b_rx.recv() {
                let _ = a_pub.send(StreamDataEvent {
                    transport: Transport::Serial,
                    panel_id: "send".into(),
                    connection_id: 1,
                    text: String::new(),
                    bytes: pkt.bytes,
                    received_at: 0,
                });
                if let Some(ack) = pkt.ack {
                    let _ = ack.send(Ok(()));
                }
            }
        });

        let payload: Vec<u8> = (0..2500u32).map(|i| (i % 251) as u8).collect();
        let recv_dir = std::env::temp_dir().join(format!("devkit_ymodem_rt_{}", std::process::id()));
        let _ = fs::remove_dir_all(&recv_dir);
        fs::create_dir_all(&recv_dir).unwrap();

        let send_task = tokio::spawn(run_ymodem_send(
            sink.clone(),
            "send".into(),
            1,
            "fw.bin".into(),
            payload.clone(),
            tx_a,
            rx_pub_a.subscribe(),
            Arc::new(AtomicBool::new(false)),
        ));
        let recv_task = tokio::spawn(run_ymodem_recv(
            sink.clone(),
            "recv".into(),
            2,
            recv_dir.clone(),
            tx_b,
            rx_pub_b.subscribe(),
            Arc::new(AtomicBool::new(false)),
        ));

        let (r1, r2) = tokio::join!(send_task, recv_task);
        r1.unwrap();
        r2.unwrap();

        let saved = fs::read(recv_dir.join("fw.bin")).unwrap();
        assert_eq!(saved, payload);
        let events = sink.0.lock().unwrap();
        assert!(events
            .iter()
            .any(|e| e.panel_id == "send" && e.payload["state"] == "done"));
        assert!(events
            .iter()
            .any(|e| e.panel_id == "recv" && e.payload["state"] == "done"));
        let _ = fs::remove_dir_all(&recv_dir);
    }

    #[test]
    fn formats_hex_stream_with_16_byte_lines_across_batches() {
        let mut col = 0usize;
        let mut redactor = SerialRxRedactor::default();
        let first = redactor.redact(&[0x48, 0x65, 0x6C]).hex(&mut col);
        assert_eq!(first, "48 65 6C ");
        assert_eq!(col, 3);
        let rest: Vec<u8> = (0..14).collect();
        let second = redactor.redact(&rest).hex(&mut col);
        // 3 + 14 = 17 \u5b57\u8282\uff1a\u7b2c 16 \u4e2a\u5b57\u8282\u540e\u6362\u884c\uff0c\u5269 1 \u5b57\u8282\u7559\u5728\u4e0b\u4e00\u884c
        assert_eq!(second, "00 01 02 03 04 05 06 07 08 09 0A 0B 0C\r\n0D ");
        assert_eq!(col, 1);
    }


    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn hex_secret_pty_roundtrip_switch_modes_and_export_log() {
        struct Capture(StdMutex<Vec<ToolEvent>>);
        impl EventSink for Capture {
            fn emit(&self, event: ToolEvent) {
                self.0.lock().unwrap().push(event);
            }
        }
        impl Capture {
            fn display(&self) -> String {
                self.0
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|e| e.event_type == "data")
                    .filter_map(|e| e.payload["text"].as_str())
                    .collect()
            }
            async fn wait_for(&self, expected: &str) {
                tokio::time::timeout(Duration::from_secs(5), async {
                    loop {
                        if self.display().contains(expected) {
                            break;
                        }
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                })
                .await
                .unwrap_or_else(|_| panic!("missing {expected:?} in {:?}", self.display()));
            }
        }
        struct ExportUi(String);
        impl HostUiBridge for ExportUi {
            fn pick_directory(&self, _: &str) -> BoxFuture<'_, Option<String>> {
                Box::pin(async { Some(self.0.clone()) })
            }
            fn pick_file(
                &self,
                _: &str,
                _: Vec<(String, Vec<String>)>,
            ) -> BoxFuture<'_, Option<String>> {
                Box::pin(async { None })
            }
            fn open_path(&self, _: &str) -> Result<()> {
                Ok(())
            }
        }
        let dir =
            std::env::temp_dir().join(format!("devkit_hex_secret_pty_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("export")).unwrap();
        let (mut master, mut slave) = serialport::TTYPort::pair().unwrap();
        master.set_timeout(Duration::from_secs(2)).unwrap();
        slave.set_exclusive(false).unwrap();
        let path = slave.name().unwrap();
        drop(slave);
        let capture = Arc::new(Capture(StdMutex::new(Vec::new())));
        let hub = Arc::new(Mutex::new(StreamHub::new()));
        let svc = SerialService::new(
            capture.clone(),
            Arc::new(ConfigStore::new(dir.join("config.json"))),
            Arc::new(ExportUi(dir.join("export").to_string_lossy().into_owned())),
            hub.clone(),
        );
        let opened = svc
            .invoke(
                "p",
                "open",
                json!({"path": path, "baudRate":115200, "hexView":true}),
            )
            .await
            .unwrap();
        let log_path = PathBuf::from(opened["logPath"].as_str().unwrap());
        let fake = b"DemoPass42";
        svc.invoke("p", "write", json!({"text":"DemoPass42", "secret":true}))
            .await
            .unwrap();
        let mut sent = [0u8; 10];
        master.read_exact(&mut sent).unwrap();
        assert_eq!(&sent, fake);

        master.write_all(b"RX: Demo").unwrap();
        capture.wait_for("52 58 3A 20 ").await;
        assert!(!capture.display().contains("44 65 6D 6F"));
        tokio::time::sleep(HEX_IDLE_BREAK + Duration::from_millis(30)).await;
        svc.invoke("p", "hex:set", json!(false)).await.unwrap();
        master.write_all(b"Pass42\r\nOK\n").unwrap();
        capture.wait_for("[REDACTED]\r\nOK").await;
        svc.invoke("p", "hex:set", json!(true)).await.unwrap();
        master.write_all(b"DemoPass42\n").unwrap();
        capture.wait_for("** ** ** ** ** ** ** ** ** ** 0A ").await;
        tokio::time::sleep(HEX_IDLE_BREAK + Duration::from_millis(30)).await;
        master.write_all(&[0xff, 0x00, 0x80, 0x7f]).unwrap();
        capture.wait_for("\r\nFF 00 80 7F ").await;

        // Actual secret HEX TX must not appear in the host log; normal TX must.
        svc.invoke(
            "p",
            "write",
            json!({"mode":"hex", "text":"CA FE F0 0D", "secret":true}),
        )
        .await
        .unwrap();
        let mut binary = [0u8; 4];
        master.read_exact(&mut binary).unwrap();
        assert_eq!(binary, [0xca, 0xfe, 0xf0, 0x0d]);
        master.write_all(&[0xca, 0xfe]).unwrap();
        tokio::time::sleep(Duration::from_millis(40)).await;
        master.write_all(&[0xf0, 0x0d, 0x0a]).unwrap();
        capture.wait_for("** ** ** ** 0A ").await;

        // Plugin-originated secret goes through the real StreamHub write callback.
        hub.lock()
            .await
            .write_to_session(
                Transport::Serial,
                "p",
                opened["connectionId"].as_u64().unwrap(),
                None,
                b"PluginFake77".to_vec(),
                true,
            )
            .unwrap();
        let mut plugin = [0u8; 12];
        master.read_exact(&mut plugin).unwrap();
        assert_eq!(&plugin, b"PluginFake77");
        svc.invoke("p", "hex:set", json!(false)).await.unwrap();
        master.write_all(b"PluginFake77\r\n").unwrap();
        svc.invoke("p", "write", json!({"mode":"hex", "text":"AB CD"}))
            .await
            .unwrap();
        let mut normal = [0u8; 2];
        master.read_exact(&mut normal).unwrap();
        assert_eq!(normal, [0xab, 0xcd]);

        let writer = svc.sessions.lock().await["p"].log_writer.clone();
        let log = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                writer.flush_sync();
                let text = fs::read_to_string(&log_path).unwrap();
                if text.contains("[TX HEX] AB CD") && text.matches("[REDACTED]").count() >= 4 {
                    break text;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("redacted RX and normal TX must reach disk");
        let displayed = capture.display();
        println!("IPC={displayed:?}\nDISK_LOG={log:?}");
        for forbidden in [
            "DemoPass42",
            "44 65 6D 6F",
            "50 61 73 73 34 32",
            "CA FE F0 0D",
            "CA FE",
            "F0 0D",
            "PluginFake77",
        ] {
            assert!(!displayed.contains(forbidden), "display leak: {forbidden}");
            assert!(!log.contains(forbidden), "log leak: {forbidden}");
        }
        let exported = svc.invoke("p", "log:mem-save", Value::Null).await.unwrap();
        let copy = fs::read_to_string(exported["path"].as_str().unwrap()).unwrap();
        assert_eq!(copy, log);
        println!("EXPORTED_LOG_IDENTICAL=true");
        // A final ambiguous prefix must never be emitted in clear, even on close.
        svc.invoke("p", "hex:set", json!(true)).await.unwrap();
        let rx = svc.sessions.lock().await["p"].rx_bytes.clone();
        let before = rx.load(Ordering::Relaxed);
        let display_before = capture.display().len();
        master.write_all(b"Demo").unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while rx.load(Ordering::Relaxed) < before + 4 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        svc.invoke("p", "close", Value::Null).await.unwrap();
        drop(master);
        drop(writer);
        let final_display = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let text = capture.display();
                if text[display_before..].contains("** ** ** ** ") {
                    break text;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("close must mask ambiguous prefix");
        assert!(!final_display[display_before..].contains("44 65 6D 6F"));
        let closed_log = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let text = fs::read_to_string(&log_path).unwrap();
                if text.matches("[REDACTED]").count() > log.matches("[REDACTED]").count() {
                    break text;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("close marker must reach disk");
        assert!(!closed_log.contains("Demo"));
        println!("CLOSE_PREFIX_MASKED=true");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn serial_config_normalizes_legacy_flat_presets_into_sessions_and_last() {
        let legacy = json!({
            "path": "COM7",
            "baudRate": 921600,
            "dataBits": 8,
            "parity": "none",
            "stopBits": 1,
            "rtscts": false,
            "encoding": "gbk",
            "presets": [{ "name": "DevBoard", "params": { "path": "COM7", "baudRate": 921600 } }]
        });
        let norm = SerialService::normalize_config(legacy);
        assert_eq!(norm["last"]["path"], "COM7");
        assert_eq!(norm["last"]["baudRate"], 921600);
        assert_eq!(norm["sessions"].as_array().unwrap().len(), 1);
        assert_eq!(norm["sessions"][0]["name"], "DevBoard");
        assert!(norm.get("presets").is_none());
        assert_eq!(norm["encoding"], "gbk");
    }

    #[tokio::test]
    async fn zmodem_send_and_recv_roundtrip_binary_file_with_all_zdle_bytes() {
        struct CollectSink(StdMutex<Vec<ToolEvent>>);
        impl EventSink for CollectSink {
            fn emit(&self, event: ToolEvent) {
                self.0.lock().unwrap().push(event);
            }
        }

        let sink = Arc::new(CollectSink(StdMutex::new(Vec::new())));
        let (rx_pub_a, _) = tokio::sync::broadcast::channel::<StreamDataEvent>(128);
        let (rx_pub_b, _) = tokio::sync::broadcast::channel::<StreamDataEvent>(128);
        let (tx_a, tx_a_rx) = std_mpsc::channel::<TxPacket>();
        let (tx_b, tx_b_rx) = std_mpsc::channel::<TxPacket>();

        let b_pub = rx_pub_b.clone();
        std::thread::spawn(move || {
            while let Ok(pkt) = tx_a_rx.recv() {
                let _ = b_pub.send(StreamDataEvent {
                    transport: Transport::Serial,
                    panel_id: "zrecv".into(),
                    connection_id: 22,
                    text: String::new(),
                    bytes: pkt.bytes,
                    received_at: 0,
                });
                if let Some(ack) = pkt.ack {
                    let _ = ack.send(Ok(()));
                }
            }
        });
        let a_pub = rx_pub_a.clone();
        std::thread::spawn(move || {
            while let Ok(pkt) = tx_b_rx.recv() {
                let _ = a_pub.send(StreamDataEvent {
                    transport: Transport::Serial,
                    panel_id: "zsend".into(),
                    connection_id: 11,
                    text: String::new(),
                    bytes: pkt.bytes,
                    received_at: 0,
                });
                if let Some(ack) = pkt.ack {
                    let _ = ack.send(Ok(()));
                }
            }
        });

        // 构造包含全部 0x00..=0xFF 字节及特殊序列 `@\r` 的多子包二进制文件
        let mut payload = Vec::with_capacity(4200);
        for _ in 0..16 {
            for b in 0u8..=255u8 {
                payload.push(b);
            }
            payload.extend_from_slice(b"@\r\x18\x11\x13\x7f\xff");
        }
        let recv_dir = std::env::temp_dir().join(format!("devkit_zmodem_rt_{}", std::process::id()));
        let _ = fs::remove_dir_all(&recv_dir);
        fs::create_dir_all(&recv_dir).unwrap();

        let send_task = tokio::spawn(run_zmodem_send(
            sink.clone(),
            "zsend".into(),
            11,
            "zfirmware.bin".into(),
            payload.clone(),
            tx_a,
            rx_pub_a.subscribe(),
            Arc::new(AtomicBool::new(false)),
        ));
        let recv_task = tokio::spawn(run_zmodem_recv(
            sink.clone(),
            "zrecv".into(),
            22,
            recv_dir.clone(),
            tx_b,
            rx_pub_b.subscribe(),
            Arc::new(AtomicBool::new(false)),
        ));

        let (r1, r2) = tokio::join!(send_task, recv_task);
        r1.unwrap();
        r2.unwrap();

        let saved = fs::read(recv_dir.join("zfirmware.bin")).unwrap();
        assert_eq!(saved, payload);
        let events = sink.0.lock().unwrap();
        assert!(events
            .iter()
            .any(|e| e.panel_id == "zsend" && e.payload["protocol"] == "zmodem" && e.payload["state"] == "done"));
        assert!(events
            .iter()
            .any(|e| e.panel_id == "zrecv" && e.payload["protocol"] == "zmodem" && e.payload["state"] == "done"));
        let _ = fs::remove_dir_all(&recv_dir);
    }
}
