use crate::config_store::ConfigStore;
#[cfg(windows)]
use crate::win_serial::{open_win_overlapped, WinSerialControl};
use crate::{BoxFuture, EventSink, ToolEvent, ToolService};
use anyhow::{anyhow, Result};
use devkit_core::bridge_proto::{pack_json_line, split_json_lines, TelnetEvent, TelnetIacFilter};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use serialport::{DataBits, FlowControl, Parity, StopBits};
#[cfg(not(windows))]
use serialport::SerialPort;
use std::collections::HashMap;
#[cfg(not(windows))]
use std::io::{Read, Write};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc as std_mpsc;
use std::sync::Arc;
#[cfg(not(windows))]
use std::sync::Mutex as StdMutex;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{broadcast, mpsc, Mutex};
use tokio::task::JoinHandle;

pub const MAX_BRIDGE_CHANNELS: usize = 8;
const TELNET_CMD_BREAK: u8 = 0xF3;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BridgeChannelConfig {
    pub id: String,
    pub cid: u8,
    pub serial_path: String,
    pub baud_rate: u32,
    pub tcp_port: u16,
    #[serde(default = "default_true")]
    pub telnet_iac: bool,
    #[serde(default = "default_true")]
    pub allow_multi: bool,
    #[serde(default = "default_data_bits")]
    pub data_bits: u8,
    #[serde(default = "default_parity")]
    pub parity: String,
    #[serde(default = "default_stop_bits")]
    pub stop_bits: u8,
    #[serde(default = "default_flow_ctrl")]
    pub flow_ctrl: String,
}

fn default_true() -> bool {
    true
}
fn default_data_bits() -> u8 {
    8
}
fn default_parity() -> String {
    "none".into()
}
fn default_stop_bits() -> u8 {
    1
}
fn default_flow_ctrl() -> String {
    "none".into()
}

/// 按运行模式派生配置身份（与前端 `shared/bridge-protocol.ts` 的 `makeIdentity` 保持一致）
pub fn make_identity(mode: &str, host: &str, port: u16) -> String {
    let raw = if mode == "client" {
        format!("{host}_{port}")
    } else {
        format!("server_{port}")
    };
    let bad = [':', '/', '\\', '*', '?', '"', '<', '>', '|'];
    let mut cleaned: String = raw
        .chars()
        .map(|c| if bad.contains(&c) { '_' } else { c })
        .collect();
    cleaned = cleaned.trim().trim_matches('.').to_string();
    if cleaned.is_empty() || cleaned.chars().all(|c| c == '_') {
        "default".into()
    } else {
        cleaned
    }
}

/// 剥离显示名后缀（例如 `COM3 (USB-Serial)` -> `COM3`）
pub fn port_device_of(display: &str) -> String {
    let trimmed = display.trim();
    if let Some(idx) = trimmed.rfind(" (") {
        if trimmed.ends_with(')') {
            return trimmed[..idx].trim().to_string();
        }
    }
    trimmed.to_string()
}

#[derive(Clone)]
enum BridgePortControl {
    #[cfg(windows)]
    Win(WinSerialControl),
    #[cfg(not(windows))]
    Generic(Arc<StdMutex<Box<dyn SerialPort>>>),
}

impl BridgePortControl {
    fn cancel_io(&self) {
        #[cfg(windows)]
        {
            let Self::Win(ctrl) = self;
            ctrl.cancel_io();
        }
    }

    fn send_break(&self) -> Result<()> {
        match self {
            #[cfg(windows)]
            Self::Win(ctrl) => ctrl.send_break(250),
            #[cfg(not(windows))]
            Self::Generic(port) => {
                if let Ok(p) = port.lock() {
                    p.set_break()?;
                    std::thread::sleep(Duration::from_millis(250));
                    p.clear_break()?;
                }
                Ok(())
            }
        }
    }
}

struct ActiveChannel {
    config: BridgeChannelConfig,
    stop_flag: Arc<AtomicBool>,
    control: BridgePortControl,
    tcp_task: JoinHandle<()>,
    clients: Arc<AtomicUsize>,
    rx_bytes: Arc<AtomicU64>,
    tx_bytes: Arc<AtomicU64>,
}

impl ActiveChannel {
    fn stop(self) {
        self.stop_flag.store(true, Ordering::Relaxed);
        self.control.cancel_io();
        self.tcp_task.abort();
    }
}

struct RemoteServerHandle {
    task: JoinHandle<()>,
}

struct RemoteClientHandle {
    tx: mpsc::UnboundedSender<Vec<u8>>,
    task: JoinHandle<()>,
}

pub struct BridgeService {
    sink: Arc<dyn EventSink>,
    store: Arc<ConfigStore>,
    channels: Arc<Mutex<HashMap<String, ActiveChannel>>>,
    remote_server: Mutex<Option<RemoteServerHandle>>,
    remote_client: Mutex<Option<RemoteClientHandle>>,
    current_identity: Mutex<String>,
}

fn validate_channel_conflicts(
    existing: &[BridgeChannelConfig],
    cfg: &BridgeChannelConfig,
) -> Result<()> {
    if existing.len() >= MAX_BRIDGE_CHANNELS && !existing.iter().any(|c| c.id == cfg.id) {
        return Err(anyhow!(
            "桥接通道数量已达上限（最多 {MAX_BRIDGE_CHANNELS} 路）"
        ));
    }
    for active in existing {
        if active.id != cfg.id {
            if active.serial_path.eq_ignore_ascii_case(&cfg.serial_path) {
                return Err(anyhow!("串口 {} 已被通道 {} 占用", cfg.serial_path, active.id));
            }
            if active.tcp_port == cfg.tcp_port {
                return Err(anyhow!(
                    "TCP 端口 {} 已被通道 {} 占用",
                    cfg.tcp_port,
                    active.id
                ));
            }
        }
    }
    Ok(())
}

impl BridgeService {
    pub fn new(sink: Arc<dyn EventSink>, store: Arc<ConfigStore>) -> Self {
        Self {
            sink,
            store,
            channels: Arc::new(Mutex::new(HashMap::new())),
            remote_server: Mutex::new(None),
            remote_client: Mutex::new(None),
            current_identity: Mutex::new("server_9999".into()),
        }
    }

    fn emit(&self, panel_id: &str, event_type: &str, payload: Value) {
        self.sink.emit(ToolEvent {
            tool: "bridge".into(),
            panel_id: panel_id.to_string(),
            event_type: event_type.to_string(),
            payload,
        });
    }

    fn emit_log(&self, panel_id: &str, cid: u8, level: &str, text: impl Into<String>) {
        self.emit(
            panel_id,
            "log",
            json!({ "cid": cid, "level": level, "text": text.into() }),
        );
    }

    fn default_identity() -> Value {
        let channels: Vec<Value> = (1..=8)
            .map(|cid| {
                json!({
                    "cid": cid,
                    "port": "",
                    "baudRate": 115200,
                    "tcpPort": 10000 + cid
                })
            })
            .collect();
        json!({
            "mode": "server",
            "remoteHost": "127.0.0.1",
            "remotePort": 9999,
            "remoteOn": false,
            "shared": { "dataBits": 8, "parity": "none", "stopBits": 1, "flowCtrl": "none" },
            "allowMulti": true,
            "telnetMode": true,
            "channels": channels
        })
    }

    async fn load_bridge_store(&self) -> (serde_json::Map<String, Value>, String) {
        let saved = self.store.get_section("bridge", Value::Null).await;
        if let Some(obj) = saved.as_object() {
            if let Some(ids) = obj.get("identities").and_then(Value::as_object) {
                let mut map = ids.clone();
                if map.is_empty() {
                    map.insert("server_9999".into(), Self::default_identity());
                }
                let last = obj
                    .get("lastIdentity")
                    .and_then(Value::as_str)
                    .filter(|k| map.contains_key(*k))
                    .map(str::to_string)
                    .unwrap_or_else(|| map.keys().next().cloned().unwrap_or_else(|| "server_9999".into()));
                return (map, last);
            }
            // 兼容旧扁平格式迁移
            if obj.get("mode").is_some() && obj.get("channels").is_some() {
                let mode = obj.get("mode").and_then(Value::as_str).unwrap_or("server");
                let host = obj.get("remoteHost").and_then(Value::as_str).unwrap_or("127.0.0.1");
                let port = obj.get("remotePort").and_then(Value::as_u64).unwrap_or(9999) as u16;
                let key = make_identity(mode, host, port);
                let mut map = serde_json::Map::new();
                map.insert(key.clone(), Value::Object(obj.clone()));
                return (map, key);
            }
        }
        let mut map = serde_json::Map::new();
        map.insert("server_9999".into(), Self::default_identity());
        (map, "server_9999".into())
    }

    async fn save_bridge_store(
        &self,
        identities: serde_json::Map<String, Value>,
        last_identity: &str,
    ) -> Result<()> {
        *self.current_identity.lock().await = last_identity.to_string();
        self.store
            .set_section(
                "bridge",
                json!({
                    "identities": identities,
                    "lastIdentity": last_identity
                }),
            )
            .await
    }

    async fn current_identity_config(&self) -> Value {
        let (identities, last) = self.load_bridge_store().await;
        let active_key = self.current_identity.lock().await.clone();
        identities
            .get(&active_key)
            .or_else(|| identities.get(&last))
            .cloned()
            .unwrap_or_else(Self::default_identity)
    }

    fn parse_channel_config(payload: &Value, identity_cfg: &Value) -> Result<BridgeChannelConfig> {
        let cid = payload
            .get("cid")
            .and_then(Value::as_u64)
            .or_else(|| {
                payload
                    .get("id")
                    .and_then(Value::as_str)
                    .and_then(|s| s.strip_prefix("ch"))
                    .and_then(|s| s.parse::<u64>().ok())
            })
            .unwrap_or(1)
            .clamp(1, MAX_BRIDGE_CHANNELS as u64) as u8;
        let id = payload
            .get("id")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| format!("ch{cid}"));
        let raw_port = payload
            .get("serialPath")
            .or_else(|| payload.get("port"))
            .and_then(Value::as_str)
            .map(port_device_of)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| anyhow!("请先选择串口"))?;
        let baud_rate = payload
            .get("baudRate")
            .or_else(|| payload.get("baudrate"))
            .and_then(Value::as_u64)
            .unwrap_or(115200) as u32;
        if baud_rate == 0 || baud_rate > 12_000_000 {
            return Err(anyhow!("无效波特率: {baud_rate}"));
        }
        let tcp_port = payload
            .get("tcpPort")
            .or_else(|| payload.get("tcp_port"))
            .and_then(Value::as_u64)
            .unwrap_or(10000 + u64::from(cid)) as u16;
        if tcp_port == 0 {
            return Err(anyhow!("无效 TCP 端口"));
        }

        let shared = identity_cfg.get("shared");
        let data_bits = shared
            .and_then(|s| s.get("dataBits"))
            .and_then(Value::as_u64)
            .unwrap_or(8) as u8;
        let parity = shared
            .and_then(|s| s.get("parity"))
            .and_then(Value::as_str)
            .unwrap_or("none")
            .to_string();
        let stop_bits = shared
            .and_then(|s| s.get("stopBits"))
            .and_then(Value::as_u64)
            .unwrap_or(1) as u8;
        let flow_ctrl = shared
            .and_then(|s| s.get("flowCtrl"))
            .and_then(Value::as_str)
            .unwrap_or("none")
            .to_string();
        let allow_multi = identity_cfg
            .get("allowMulti")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let telnet_iac = payload
            .get("telnetIac")
            .and_then(Value::as_bool)
            .or_else(|| identity_cfg.get("telnetMode").and_then(Value::as_bool))
            .unwrap_or(true);

        Ok(BridgeChannelConfig {
            id,
            cid,
            serial_path: raw_port,
            baud_rate,
            tcp_port,
            telnet_iac,
            allow_multi,
            data_bits,
            parity,
            stop_bits,
            flow_ctrl,
        })
    }

    async fn build_channels_status(&self) -> Vec<Value> {
        let id_cfg = self.current_identity_config().await;
        let configured = id_cfg
            .get("channels")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let map = self.channels.lock().await;
        (1..=MAX_BRIDGE_CHANNELS as u8)
            .map(|cid| {
                let key = format!("ch{cid}");
                let cfg_row = configured.get((cid - 1) as usize);
                if let Some(active) = map.get(&key) {
                    json!({
                        "cid": cid,
                        "port": active.config.serial_path,
                        "baudrate": active.config.baud_rate,
                        "tcp_port": active.config.tcp_port,
                        "running": true,
                        "clients": active.clients.load(Ordering::Relaxed),
                        "rx_bytes": active.rx_bytes.load(Ordering::Relaxed),
                        "tx_bytes": active.tx_bytes.load(Ordering::Relaxed)
                    })
                } else {
                    let port = cfg_row
                        .and_then(|r| r.get("port"))
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let baudrate = cfg_row
                        .and_then(|r| r.get("baudRate"))
                        .and_then(Value::as_u64)
                        .unwrap_or(115200);
                    let tcp_port = cfg_row
                        .and_then(|r| r.get("tcpPort"))
                        .and_then(Value::as_u64)
                        .unwrap_or(10000 + u64::from(cid));
                    json!({
                        "cid": cid,
                        "port": port,
                        "baudrate": baudrate,
                        "tcp_port": tcp_port,
                        "running": false,
                        "clients": 0,
                        "rx_bytes": 0,
                        "tx_bytes": 0
                    })
                }
            })
            .collect()
    }

    async fn start_channel(&self, panel_id: &str, cfg: BridgeChannelConfig) -> Result<()> {
        // 先检查端口冲突与上限
        {
            let map = self.channels.lock().await;
            let existing: Vec<BridgeChannelConfig> =
                map.values().map(|a| a.config.clone()).collect();
            validate_channel_conflicts(&existing, &cfg)?;
        }

        // 先停止同 ID 旧通道（如果存在）
        if let Some(old) = self.channels.lock().await.remove(&cfg.id) {
            old.stop();
        }

        // 绑定真实 TCP 监听端口
        let listener = TcpListener::bind(("0.0.0.0", cfg.tcp_port))
            .await
            .map_err(|e| anyhow!("TCP 端口 {} 绑定失败: {e}", cfg.tcp_port))?;

        let data_bits = match cfg.data_bits {
            5 => DataBits::Five,
            6 => DataBits::Six,
            7 => DataBits::Seven,
            _ => DataBits::Eight,
        };
        let parity = match cfg.parity.as_str() {
            "odd" => Parity::Odd,
            "even" => Parity::Even,
            _ => Parity::None,
        };
        let stop_bits = match cfg.stop_bits {
            2 => StopBits::Two,
            _ => StopBits::One,
        };
        let flow = match cfg.flow_ctrl.as_str() {
            "rtscts" => FlowControl::Hardware,
            "xonxoff" => FlowControl::Software,
            _ => FlowControl::None,
        };

        let stop_flag = Arc::new(AtomicBool::new(false));
        let clients = Arc::new(AtomicUsize::new(0));
        let rx_bytes = Arc::new(AtomicU64::new(0));
        let tx_bytes = Arc::new(AtomicU64::new(0));
        let (rx_bcast, _) = broadcast::channel::<Vec<u8>>(256);
        let (serial_tx_sender, serial_tx_rx) = std_mpsc::channel::<Vec<u8>>();

        let stop_r = stop_flag.clone();
        let stop_w = stop_flag.clone();
        let rx_bcast_for_reader = rx_bcast.clone();
        let rx_counter_for_reader = rx_bytes.clone();
        let serial_path = cfg.serial_path.clone();
        let baud_rate = cfg.baud_rate;

        #[cfg(windows)]
        let control = {
            let (mut reader, mut writer, win_ctrl) =
                open_win_overlapped(&serial_path, baud_rate, data_bits, parity, stop_bits, flow)
                    .map_err(|e| anyhow!("打开串口 {} 失败: {e}", serial_path))?;

            std::thread::spawn(move || {
                let mut buf = [0u8; 4096];
                while !stop_r.load(Ordering::Relaxed) {
                    match reader.read_chunk(&mut buf) {
                        Ok(n) if n > 0 => {
                            rx_counter_for_reader.fetch_add(n as u64, Ordering::Relaxed);
                            let _ = rx_bcast_for_reader.send(buf[..n].to_vec());
                        }
                        Ok(_) => {}
                        Err(e)
                            if matches!(
                                e.kind(),
                                std::io::ErrorKind::TimedOut | std::io::ErrorKind::Interrupted
                            ) => {}
                        Err(_) => break,
                    }
                }
            });

            std::thread::spawn(move || {
                while !stop_w.load(Ordering::Relaxed) {
                    let Ok(bytes) = serial_tx_rx.recv() else { break };
                    let _ = writer.write_all_overlapped(&bytes);
                }
            });

            BridgePortControl::Win(win_ctrl)
        };

        #[cfg(not(windows))]
        let control = {
            let port = serialport::new(&serial_path, baud_rate)
                .data_bits(data_bits)
                .parity(parity)
                .stop_bits(stop_bits)
                .flow_control(flow)
                .timeout(Duration::from_millis(50))
                .open()
                .map_err(|e| anyhow!("打开串口 {} 失败: {e}", serial_path))?;
            let mut reader = port.try_clone()?;
            let mut writer = port.try_clone()?;
            let ctrl = Arc::new(StdMutex::new(port));

            std::thread::spawn(move || {
                let mut buf = [0u8; 4096];
                while !stop_r.load(Ordering::Relaxed) {
                    match reader.read(&mut buf) {
                        Ok(n) if n > 0 => {
                            rx_counter_for_reader.fetch_add(n as u64, Ordering::Relaxed);
                            let _ = rx_bcast_for_reader.send(buf[..n].to_vec());
                        }
                        Ok(_) => {}
                        Err(e) if e.kind() == std::io::ErrorKind::TimedOut => {}
                        Err(_) => break,
                    }
                }
            });

            std::thread::spawn(move || {
                while !stop_w.load(Ordering::Relaxed) {
                    let Ok(bytes) = serial_tx_rx.recv() else { break };
                    let _ = writer.write_all(&bytes);
                }
            });

            BridgePortControl::Generic(ctrl)
        };

        let sink = self.sink.clone();
        let pid = panel_id.to_string();
        let cid = cfg.cid;
        let allow_multi = cfg.allow_multi;
        let telnet_iac = cfg.telnet_iac;
        let clients_clone = clients.clone();
        let tx_counter = tx_bytes.clone();
        let ctrl_for_break = control.clone();
        let stop_for_tcp = stop_flag.clone();

        let tcp_task = tokio::spawn(async move {
            loop {
                let Ok((stream, peer)) = listener.accept().await else {
                    break;
                };
                if stop_for_tcp.load(Ordering::Relaxed) {
                    break;
                }
                let prev = clients_clone.load(Ordering::Relaxed);
                if !allow_multi && prev >= 1 {
                    sink.emit(ToolEvent {
                        tool: "bridge".into(),
                        panel_id: pid.clone(),
                        event_type: "log".into(),
                        payload: json!({
                            "cid": cid,
                            "level": "info",
                            "text": format!("[CH{cid}] 拒绝多客户端连接 {peer}（已禁用共享连接）")
                        }),
                    });
                    drop(stream);
                    continue;
                }
                let _ = stream.set_nodelay(true);
                let now_count = clients_clone.fetch_add(1, Ordering::Relaxed) + 1;
                sink.emit(ToolEvent {
                    tool: "bridge".into(),
                    panel_id: pid.clone(),
                    event_type: "clients".into(),
                    payload: json!({ "cid": cid, "count": now_count }),
                });
                sink.emit(ToolEvent {
                    tool: "bridge".into(),
                    panel_id: pid.clone(),
                    event_type: "log".into(),
                    payload: json!({
                        "cid": cid,
                        "level": "info",
                        "text": format!("[CH{cid}] TCP 客户端已接入: {peer}")
                    }),
                });

                let mut rx_sub = rx_bcast.subscribe();
                let ser_tx = serial_tx_sender.clone();
                let tx_cnt = tx_counter.clone();
                let cli_cnt = clients_clone.clone();
                let sink_c = sink.clone();
                let pid_c = pid.clone();
                let brk_ctrl = ctrl_for_break.clone();
                let stop_c = stop_for_tcp.clone();

                tokio::spawn(async move {
                    let (mut rd, mut wr) = stream.into_split();
                    let writer_task = tokio::spawn(async move {
                        while !stop_c.load(Ordering::Relaxed) {
                            match rx_sub.recv().await {
                                Ok(chunk) => {
                                    if wr.write_all(&chunk).await.is_err() {
                                        break;
                                    }
                                }
                                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                                Err(broadcast::error::RecvError::Closed) => break,
                            }
                        }
                    });

                    let mut filter = TelnetIacFilter::new();
                    let mut buf = [0u8; 4096];
                    loop {
                        match rd.read(&mut buf).await {
                            Ok(0) | Err(_) => break,
                            Ok(n) => {
                                let payload = if telnet_iac {
                                    let (clean, events) = filter.feed(&buf[..n]);
                                    for ev in events {
                                        if matches!(
                                            ev,
                                            TelnetEvent::Command {
                                                cmd: TELNET_CMD_BREAK,
                                                ..
                                            }
                                        ) {
                                            let c = brk_ctrl.clone();
                                            tokio::task::spawn_blocking(move || {
                                                let _ = c.send_break();
                                            });
                                        }
                                    }
                                    clean
                                } else {
                                    buf[..n].to_vec()
                                };
                                if !payload.is_empty() {
                                    tx_cnt.fetch_add(payload.len() as u64, Ordering::Relaxed);
                                    if ser_tx.send(payload).is_err() {
                                        break;
                                    }
                                }
                            }
                        }
                    }

                    writer_task.abort();
                    let left = cli_cnt
                        .fetch_sub(1, Ordering::Relaxed)
                        .saturating_sub(1);
                    sink_c.emit(ToolEvent {
                        tool: "bridge".into(),
                        panel_id: pid_c.clone(),
                        event_type: "clients".into(),
                        payload: json!({ "cid": cid, "count": left }),
                    });
                    sink_c.emit(ToolEvent {
                        tool: "bridge".into(),
                        panel_id: pid_c,
                        event_type: "log".into(),
                        payload: json!({
                            "cid": cid,
                            "level": "info",
                            "text": format!("[CH{cid}] TCP 客户端已断开: {peer}")
                        }),
                    });
                });
            }
        });

        let id = cfg.id.clone();
        let summary = format!(
            "[CH{cid}] 已启动桥接: {} @ {} ⇄ TCP :{}",
            cfg.serial_path, cfg.baud_rate, cfg.tcp_port
        );
        self.channels.lock().await.insert(
            id,
            ActiveChannel {
                config: cfg,
                stop_flag,
                control,
                tcp_task,
                clients,
                rx_bytes,
                tx_bytes,
            },
        );
        self.emit(panel_id, "channel-status", json!({ "cid": cid, "text": "运行中" }));
        self.emit_log(panel_id, cid, "info", summary);
        Ok(())
    }

    async fn stop_channel(&self, panel_id: &str, id: &str, cid_hint: Option<u8>) {
        if let Some(ch) = self.channels.lock().await.remove(id) {
            let cid = ch.config.cid;
            ch.stop();
            self.emit(panel_id, "channel-status", json!({ "cid": cid, "text": "已停止" }));
            self.emit(panel_id, "clients", json!({ "cid": cid, "count": 0 }));
            self.emit_log(panel_id, cid, "info", format!("[CH{cid}] 通道已停止"));
        } else if let Some(cid) = cid_hint {
            self.emit(panel_id, "channel-status", json!({ "cid": cid, "text": "已停止" }));
            self.emit(panel_id, "clients", json!({ "cid": cid, "count": 0 }));
        }
    }

    async fn stop_all_channels(&self, panel_id: &str) {
        let drained: Vec<ActiveChannel> = self
            .channels
            .lock()
            .await
            .drain()
            .map(|(_, ch)| ch)
            .collect();
        for ch in drained {
            let cid = ch.config.cid;
            ch.stop();
            if panel_id != "*" {
                self.emit(panel_id, "channel-status", json!({ "cid": cid, "text": "已停止" }));
                self.emit(panel_id, "clients", json!({ "cid": cid, "count": 0 }));
            }
        }
    }

    async fn start_remote_server(&self, panel_id: &str, port: u16) -> Result<Value> {
        self.stop_remote_server().await;
        let listener = TcpListener::bind(("0.0.0.0", port))
            .await
            .map_err(|e| anyhow!("管理端口 {port} 启动失败: {e}"))?;
        let channels_ref = self.channels.clone();
        let sink = self.sink.clone();
        let pid = panel_id.to_string();

        let task = tokio::spawn(async move {
            loop {
                let Ok((stream, peer)) = listener.accept().await else {
                    break;
                };
                sink.emit(ToolEvent {
                    tool: "bridge".into(),
                    panel_id: pid.clone(),
                    event_type: "log".into(),
                    payload: json!({
                        "cid": 0,
                        "level": "info",
                        "text": format!("远端管理客户端已连接: {peer}")
                    }),
                });
                let chs = channels_ref.clone();
                tokio::spawn(async move {
                    let (mut rd, mut wr) = stream.into_split();
                    let mut acc = Vec::new();
                    let mut buf = [0u8; 4096];
                    loop {
                        let snapshot = {
                            let map = chs.lock().await;
                            let arr: Vec<Value> = (1..=MAX_BRIDGE_CHANNELS as u8)
                                .map(|cid| {
                                    let key = format!("ch{cid}");
                                    if let Some(a) = map.get(&key) {
                                        json!({
                                            "cid": cid,
                                            "port": a.config.serial_path,
                                            "baudrate": a.config.baud_rate,
                                            "tcp_port": a.config.tcp_port,
                                            "running": true,
                                            "clients": a.clients.load(Ordering::Relaxed),
                                            "rx_bytes": a.rx_bytes.load(Ordering::Relaxed),
                                            "tx_bytes": a.tx_bytes.load(Ordering::Relaxed)
                                        })
                                    } else {
                                        json!({
                                            "cid": cid,
                                            "port": "",
                                            "baudrate": 115200,
                                            "tcp_port": 10000 + u64::from(cid),
                                            "running": false,
                                            "clients": 0,
                                            "rx_bytes": 0,
                                            "tx_bytes": 0
                                        })
                                    }
                                })
                                .collect();
                            let mut extra = serde_json::Map::new();
                            extra.insert("channels".into(), Value::Array(arr));
                            extra.insert("shared".into(), json!({ "allow_multi": true }));
                            pack_json_line("channels_status", extra)
                        };
                        if wr.write_all(&snapshot).await.is_err() {
                            break;
                        }
                        match tokio::time::timeout(Duration::from_millis(500), rd.read(&mut buf))
                            .await
                        {
                            Ok(Ok(0)) | Ok(Err(_)) => break,
                            Ok(Ok(n)) => {
                                acc.extend_from_slice(&buf[..n]);
                                for line in split_json_lines(&mut acc) {
                                    let Ok(val) = serde_json::from_str::<Value>(&line) else {
                                        continue;
                                    };
                                    if val.get("cmd").and_then(Value::as_str) == Some("stop") {
                                        if let Some(cid) = val.get("cid").and_then(Value::as_u64) {
                                            if let Some(ch) =
                                                chs.lock().await.remove(&format!("ch{cid}"))
                                            {
                                                ch.stop();
                                            }
                                        }
                                    } else if val.get("cmd").and_then(Value::as_str)
                                        == Some("stop_all")
                                    {
                                        for (_, ch) in chs.lock().await.drain() {
                                            ch.stop();
                                        }
                                    }
                                }
                            }
                            Err(_) => {}
                        }
                    }
                });
            }
        });

        *self.remote_server.lock().await = Some(RemoteServerHandle { task });
        Ok(json!({ "ok": true }))
    }

    async fn stop_remote_server(&self) {
        if let Some(h) = self.remote_server.lock().await.take() {
            h.task.abort();
        }
    }

    async fn connect_remote_client(
        &self,
        panel_id: &str,
        host: &str,
        port: u16,
    ) -> Result<Value> {
        self.disconnect_remote_client(panel_id).await;
        let stream = TcpStream::connect((host, port))
            .await
            .map_err(|e| anyhow!("连接远端管理服务 {host}:{port} 失败: {e}"))?;
        let (mut rd, mut wr) = stream.into_split();
        let (tx, mut rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let sink = self.sink.clone();
        let pid = panel_id.to_string();

        self.emit(panel_id, "remote", json!({ "state": "connected" }));

        let task = tokio::spawn(async move {
            let write_task = tokio::spawn(async move {
                while let Some(data) = rx.recv().await {
                    if wr.write_all(&data).await.is_err() {
                        break;
                    }
                }
            });
            let mut acc = Vec::new();
            let mut buf = [0u8; 4096];
            loop {
                match rd.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        acc.extend_from_slice(&buf[..n]);
                        for line in split_json_lines(&mut acc) {
                            let Ok(val) = serde_json::from_str::<Value>(&line) else {
                                continue;
                            };
                            if val.get("cmd").and_then(Value::as_str) == Some("channels_status") {
                                sink.emit(ToolEvent {
                                    tool: "bridge".into(),
                                    panel_id: pid.clone(),
                                    event_type: "remote-status".into(),
                                    payload: json!({
                                        "channels": val.get("channels").cloned().unwrap_or_else(|| json!([])),
                                        "shared": val.get("shared").cloned().unwrap_or(Value::Null)
                                    }),
                                });
                            }
                        }
                    }
                }
            }
            write_task.abort();
            sink.emit(ToolEvent {
                tool: "bridge".into(),
                panel_id: pid,
                event_type: "remote".into(),
                payload: json!({ "state": "disconnected" }),
            });
        });

        *self.remote_client.lock().await = Some(RemoteClientHandle { tx, task });
        Ok(json!({ "ok": true }))
    }

    async fn disconnect_remote_client(&self, panel_id: &str) {
        if let Some(h) = self.remote_client.lock().await.take() {
            h.task.abort();
            if panel_id != "*" {
                self.emit(panel_id, "remote", json!({ "state": "disconnected" }));
            }
        }
    }
}

impl ToolService for BridgeService {
    fn invoke<'a>(
        &'a self,
        panel_id: &'a str,
        action: &'a str,
        payload: Value,
    ) -> BoxFuture<'a, Result<Value>> {
        Box::pin(async move {
            match action {
                "attach" => {
                    let (identities, last_key) = self.load_bridge_store().await;
                    *self.current_identity.lock().await = last_key.clone();
                    let identity = identities
                        .get(&last_key)
                        .cloned()
                        .unwrap_or_else(Self::default_identity);
                    Ok(json!({
                        "identity": identity,
                        "identities": identities,
                        "lastIdentity": last_key
                    }))
                }
                "status" => {
                    let channels = self.build_channels_status().await;
                    let active: Vec<Value> = {
                        let map = self.channels.lock().await;
                        map.values()
                            .map(|c| {
                                json!({
                                    "id": c.config.id,
                                    "cid": c.config.cid,
                                    "serialPath": c.config.serial_path,
                                    "tcpPort": c.config.tcp_port,
                                    "running": true
                                })
                            })
                            .collect()
                    };
                    let remote_server_running = self.remote_server.lock().await.is_some();
                    let remote_client_running = self.remote_client.lock().await.is_some();
                    let identity = self.current_identity.lock().await.clone();
                    Ok(json!({
                        "channels": channels,
                        "active": active,
                        "remoteServerRunning": remote_server_running,
                        "remoteClientRunning": remote_client_running,
                        "identity": identity
                    }))
                }
                "config:set" => {
                    let (mut identities, _) = self.load_bridge_store().await;
                    let mode = payload
                        .get("mode")
                        .and_then(Value::as_str)
                        .unwrap_or("server");
                    let host = payload
                        .get("remoteHost")
                        .and_then(Value::as_str)
                        .unwrap_or("127.0.0.1");
                    let port = payload
                        .get("remotePort")
                        .and_then(Value::as_u64)
                        .unwrap_or(9999) as u16;
                    let key = make_identity(mode, host, port);
                    identities.insert(key.clone(), payload);
                    self.save_bridge_store(identities, &key).await?;
                    Ok(json!({ "ok": true, "identity": key }))
                }
                "config:list-identities" => {
                    let (identities, _) = self.load_bridge_store().await;
                    let mut keys: Vec<String> = identities.keys().cloned().collect();
                    keys.sort();
                    Ok(json!({ "identities": keys }))
                }
                "config:switch-identity" => {
                    let target = payload
                        .get("identity")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .ok_or_else(|| anyhow!("缺少配置身份名称"))?
                        .to_string();
                    let (mut identities, _) = self.load_bridge_store().await;
                    let cfg = identities
                        .entry(target.clone())
                        .or_insert_with(Self::default_identity)
                        .clone();
                    self.save_bridge_store(identities, &target).await?;
                    self.emit(panel_id, "remote", json!({ "state": "identity-switched" }));
                    Ok(json!({ "ok": true, "identity": cfg }))
                }
                "config:delete-identity" => {
                    let target = payload
                        .get("identity")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let (mut identities, last) = self.load_bridge_store().await;
                    identities.remove(target);
                    let mut remaining: Vec<String> = identities.keys().cloned().collect();
                    remaining.sort();
                    let next_last = if identities.contains_key(&last) {
                        last
                    } else {
                        remaining
                            .first()
                            .cloned()
                            .unwrap_or_else(|| "server_9999".into())
                    };
                    self.save_bridge_store(identities, &next_last).await?;
                    Ok(json!({ "ok": true, "remaining": remaining }))
                }
                "list" => {
                    let ports: Vec<Value> = serialport::available_ports()
                        .unwrap_or_default()
                        .into_iter()
                        .map(|p| {
                            let friendly = match p.port_type {
                                serialport::SerialPortType::UsbPort(u) => u
                                    .product
                                    .unwrap_or_else(|| p.port_name.clone()),
                                _ => p.port_name.clone(),
                            };
                            json!({ "path": p.port_name, "friendlyName": friendly })
                        })
                        .collect();
                    Ok(Value::Array(ports))
                }
                "list-ips" => {
                    let ips = crate::net_ifaces::list_local_ipv4();
                    let egress = crate::net_ifaces::detect_egress_ipv4(&ips);
                    Ok(json!({ "ips": ips, "egress": egress }))
                }
                "start" => {
                    let id_cfg = self.current_identity_config().await;
                    let cfg = match Self::parse_channel_config(&payload, &id_cfg) {
                        Ok(c) => c,
                        Err(e) => return Ok(Value::String(e.to_string())),
                    };
                    match self.start_channel(panel_id, cfg).await {
                        Ok(()) => Ok(Value::Bool(true)),
                        Err(e) => Ok(Value::String(e.to_string())),
                    }
                }
                "start-all" => {
                    let id_cfg = self.current_identity_config().await;
                    let rows = id_cfg
                        .get("channels")
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default();
                    let mut errors = Vec::new();
                    for row in rows {
                        let port = row
                            .get("port")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .unwrap_or("");
                        if port.is_empty() {
                            continue;
                        }
                        match Self::parse_channel_config(&row, &id_cfg) {
                            Ok(cfg) => {
                                let cid = cfg.cid;
                                if let Err(e) = self.start_channel(panel_id, cfg).await {
                                    errors.push(format!("通道 {cid}: {e}"));
                                }
                            }
                            Err(e) => errors.push(e.to_string()),
                        }
                    }
                    Ok(json!({ "ok": errors.is_empty(), "errors": errors }))
                }
                "stop" => {
                    let cid_hint = payload
                        .get("cid")
                        .and_then(Value::as_u64)
                        .map(|c| c as u8);
                    let id = payload
                        .get("id")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                        .or_else(|| cid_hint.map(|c| format!("ch{c}")))
                        .unwrap_or_default();
                    self.stop_channel(panel_id, &id, cid_hint).await;
                    Ok(json!({ "ok": true }))
                }
                "stop-all" => {
                    self.stop_all_channels(panel_id).await;
                    Ok(json!({ "ok": true }))
                }
                "break" => {
                    let cid = payload.get("cid").and_then(Value::as_u64).unwrap_or(0) as u8;
                    let key = format!("ch{cid}");
                    let ctrl = {
                        let map = self.channels.lock().await;
                        map.get(&key).map(|c| c.control.clone())
                    };
                    if let Some(ctrl) = ctrl {
                        tokio::task::spawn_blocking(move || ctrl.send_break()).await??;
                        Ok(json!({ "ok": true }))
                    } else {
                        Ok(json!({ "ok": false }))
                    }
                }
                "remote-server:start" => {
                    let port = payload.get("port").and_then(Value::as_u64).unwrap_or(9999) as u16;
                    match self.start_remote_server(panel_id, port).await {
                        Ok(v) => Ok(v),
                        Err(e) => Ok(json!({ "ok": false, "error": e.to_string() })),
                    }
                }
                "remote-server:stop" => {
                    self.stop_remote_server().await;
                    Ok(json!({ "ok": true }))
                }
                "remote:connect" => {
                    let host = payload
                        .get("host")
                        .and_then(Value::as_str)
                        .unwrap_or("127.0.0.1");
                    let port = payload.get("port").and_then(Value::as_u64).unwrap_or(9999) as u16;
                    match self.connect_remote_client(panel_id, host, port).await {
                        Ok(v) => Ok(v),
                        Err(e) => Ok(json!({ "ok": false, "error": e.to_string() })),
                    }
                }
                "remote:disconnect" => {
                    self.disconnect_remote_client(panel_id).await;
                    Ok(json!({ "ok": true }))
                }
                "remote:send" => {
                    let cmd = payload
                        .get("cmd")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    let mut extra = payload.as_object().cloned().unwrap_or_default();
                    extra.remove("cmd");
                    let bytes = pack_json_line(&cmd, extra);
                    let guard = self.remote_client.lock().await;
                    if let Some(h) = guard.as_ref() {
                        Ok(json!({ "ok": h.tx.send(bytes).is_ok() }))
                    } else {
                        Ok(json!({ "ok": false }))
                    }
                }
                _ => Err(anyhow!("bridge 服务未知操作: {action}")),
            }
        })
    }

    fn dispose<'a>(&'a self, panel_id: &'a str) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            if panel_id == "*" {
                self.stop_all_channels("*").await;
                self.stop_remote_server().await;
                self.disconnect_remote_client("*").await;
            }
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct NoopSink;
    impl EventSink for NoopSink {
        fn emit(&self, _event: ToolEvent) {}
    }

    fn mk_cfg(i: u8, serial: &str, tcp_port: u16) -> BridgeChannelConfig {
        BridgeChannelConfig {
            id: format!("ch{i}"),
            cid: i,
            serial_path: serial.into(),
            baud_rate: 115200,
            tcp_port,
            telnet_iac: true,
            allow_multi: true,
            data_bits: 8,
            parity: "none".into(),
            stop_bits: 1,
            flow_ctrl: "none".into(),
        }
    }

    #[test]
    fn blocks_duplicate_serial_and_tcp_port_and_enforces_max_8_channels() {
        let mut active = vec![mk_cfg(1, "COM1", 9001)];
        // 串口冲突拦截
        assert!(validate_channel_conflicts(&active, &mk_cfg(2, "COM1", 9002)).is_err());
        // TCP 端口冲突拦截
        assert!(validate_channel_conflicts(&active, &mk_cfg(2, "COM2", 9001)).is_err());
        // 最多 8 路限制
        for i in 2..=8 {
            let cfg = mk_cfg(i, &format!("COM{i}"), 9000 + u16::from(i));
            assert!(validate_channel_conflicts(&active, &cfg).is_ok());
            active.push(cfg);
        }
        assert!(validate_channel_conflicts(&active, &mk_cfg(9, "COM9", 9009)).is_err());
    }

    #[tokio::test]
    async fn lists_real_ips_and_manages_identities() {
        let path = std::env::temp_dir().join(format!("devkit_bridge_id_{}.json", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let store = Arc::new(ConfigStore::new(path.clone()));
        let svc = BridgeService::new(Arc::new(NoopSink), store);

        let ips = svc.invoke("b1", "list-ips", Value::Null).await.unwrap();
        assert!(!ips["ips"].as_array().unwrap().is_empty());
        assert!(ips["egress"].as_str().is_some());

        svc.invoke(
            "b1",
            "config:set",
            json!({
                "mode": "client",
                "remoteHost": "192.168.1.50",
                "remotePort": 9999,
                "remoteOn": false,
                "channels": []
            }),
        )
        .await
        .unwrap();
        let list = svc
            .invoke("b1", "config:list-identities", Value::Null)
            .await
            .unwrap();
        let ids: Vec<&str> = list["identities"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .collect();
        assert!(ids.contains(&"192.168.1.50_9999"));

        let del = svc
            .invoke(
                "b1",
                "config:delete-identity",
                json!({ "identity": "192.168.1.50_9999" }),
            )
            .await
            .unwrap();
        assert_eq!(del["ok"], true);
        let _ = std::fs::remove_file(&path);
    }
}
