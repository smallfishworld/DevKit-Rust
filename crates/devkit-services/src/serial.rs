use crate::config_store::ConfigStore;
use crate::{BoxFuture, EventSink, ToolEvent, ToolService};
use anyhow::{anyhow, Result};
use devkit_core::codec::decode_bytes;
use devkit_core::vtguard::VtGuard;
use serde_json::{json, Value};
use serialport::{DataBits, FlowControl, Parity, SerialPort, StopBits};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;
use tokio::sync::Mutex;

struct SerialSession {
    port: Arc<StdMutex<Box<dyn SerialPort>>>,
    stop_flag: Arc<AtomicBool>,
    encoding: Arc<StdMutex<String>>,
}

pub struct SerialService {
    sink: Arc<dyn EventSink>,
    store: Arc<ConfigStore>,
    sessions: Mutex<HashMap<String, SerialSession>>,
}

impl SerialService {
    pub fn new(sink: Arc<dyn EventSink>, store: Arc<ConfigStore>) -> Self {
        Self {
            sink,
            store,
            sessions: Mutex::new(HashMap::new()),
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

        let stop_clone = stop_flag.clone();
        let enc_clone = encoding.clone();
        let sink = self.sink.clone();
        let pid = panel_id.to_string();

        std::thread::spawn(move || {
            let mut buf = [0u8; 4096];
            let mut vt_guard = VtGuard::new();
            while !stop_clone.load(Ordering::Relaxed) {
                match reader.read(&mut buf) {
                    Ok(n) if n > 0 => {
                        let enc = enc_clone
                            .lock()
                            .map(|g| g.clone())
                            .unwrap_or_else(|_| "utf8".into());
                        let decoded = decode_bytes(&buf[..n], &enc);
                        let guarded = vt_guard.push(&decoded);
                        if !guarded.out.is_empty() {
                            sink.emit(ToolEvent {
                                tool: "serial".into(),
                                panel_id: pid.clone(),
                                event_type: "data".into(),
                                payload: json!({
                                    "text": guarded.out,
                                    "bytes": &buf[..n],
                                    "vtStats": guarded.stats
                                }),
                            });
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
                encoding,
            },
        );

        Ok(json!({ "ok": true, "open": true, "path": path, "baudRate": baud_rate }))
    }

    async fn close_port(&self, panel_id: &str) {
        let mut map = self.sessions.lock().await;
        if panel_id == "*" {
            for (_, s) in map.drain() {
                s.stop_flag.store(true, Ordering::Relaxed);
            }
        } else if let Some(s) = map.remove(panel_id) {
            s.stop_flag.store(true, Ordering::Relaxed);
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
                    let data = payload
                        .as_str()
                        .or_else(|| payload.get("data").and_then(Value::as_str))
                        .unwrap_or_default()
                        .as_bytes()
                        .to_vec();
                    let map = self.sessions.lock().await;
                    let Some(s) = map.get(panel_id) else {
                        return Err(anyhow!("串口未打开"));
                    };
                    if let Ok(mut p) = s.port.lock() {
                        p.write_all(&data)?;
                        p.flush()?;
                    }
                    Ok(json!({ "ok": true, "bytes": data.len() }))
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
                    let dir = self.store.data_dir().join("serial-logs");
                    Ok(json!({ "dir": dir.to_string_lossy() }))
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
                "output:clear" | "view:visible" | "file:cancel" | "log:note" => {
                    Ok(json!({ "ok": true }))
                }
                "history:available" => Ok(json!({ "available": false, "totalLines": 0 })),
                "history:tail" => Ok(json!({ "lines": [], "totalLines": 0 })),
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
