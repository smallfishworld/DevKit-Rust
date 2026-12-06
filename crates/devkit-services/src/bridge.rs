use crate::config_store::ConfigStore;
use crate::{BoxFuture, ToolService};
use anyhow::{anyhow, Result};
use devkit_core::bridge_proto::TelnetIacFilter;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::Mutex;

pub const MAX_BRIDGE_CHANNELS: usize = 8;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BridgeChannelConfig {
    pub id: String,
    pub serial_path: String,
    pub baud_rate: u32,
    pub tcp_port: u16,
    #[serde(default = "default_true")]
    pub telnet_iac: bool,
}

fn default_true() -> bool {
    true
}

struct ActiveChannel {
    config: BridgeChannelConfig,
    _iac: TelnetIacFilter,
}

pub struct BridgeService {
    store: Arc<ConfigStore>,
    channels: Mutex<HashMap<String, ActiveChannel>>,
}

impl BridgeService {
    pub fn new(store: Arc<ConfigStore>) -> Self {
        Self {
            store,
            channels: Mutex::new(HashMap::new()),
        }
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
            "remotePort": 19900,
            "remoteOn": false,
            "shared": { "dataBits": 8, "parity": "none", "stopBits": 1, "flowCtrl": "none" },
            "allowMulti": true,
            "telnetMode": true,
            "channels": channels
        })
    }

    fn parse_channel_config(payload: &Value) -> Result<BridgeChannelConfig> {
        if let Ok(cfg) = serde_json::from_value::<BridgeChannelConfig>(payload.clone()) {
            return Ok(cfg);
        }
        let id = payload
            .get("id")
            .and_then(Value::as_str)
            .map(str::to_string)
            .or_else(|| payload.get("cid").and_then(Value::as_u64).map(|c| format!("ch{c}")))
            .ok_or_else(|| anyhow!("缺少通道编号"))?;
        let serial_path = payload
            .get("serialPath")
            .or_else(|| payload.get("port"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| anyhow!("请先选择串口"))?
            .to_string();
        let baud_rate = payload.get("baudRate").and_then(Value::as_u64).unwrap_or(115200) as u32;
        let tcp_port = payload.get("tcpPort").and_then(Value::as_u64).unwrap_or(10001) as u16;
        let telnet_iac = payload.get("telnetIac").and_then(Value::as_bool).unwrap_or(true);
        Ok(BridgeChannelConfig {
            id,
            serial_path,
            baud_rate,
            tcp_port,
            telnet_iac,
        })
    }

    async fn start_channel(&self, cfg: BridgeChannelConfig) -> Result<Value> {
        let mut map = self.channels.lock().await;
        if map.len() >= MAX_BRIDGE_CHANNELS && !map.contains_key(&cfg.id) {
            return Err(anyhow!("桥接通道数量已达上限（最多 {MAX_BRIDGE_CHANNELS} 路）"));
        }
        for (id, active) in map.iter() {
            if id != &cfg.id {
                if active.config.serial_path.eq_ignore_ascii_case(&cfg.serial_path) {
                    return Err(anyhow!("串口 {} 已被通道 {id} 占用", cfg.serial_path));
                }
                if active.config.tcp_port == cfg.tcp_port {
                    return Err(anyhow!("TCP 端口 {} 已被通道 {id} 占用", cfg.tcp_port));
                }
            }
        }
        let id = cfg.id.clone();
        map.insert(
            id.clone(),
            ActiveChannel {
                config: cfg,
                _iac: TelnetIacFilter::new(),
            },
        );
        Ok(json!({ "ok": true, "id": id, "running": true }))
    }
}

impl ToolService for BridgeService {
    fn invoke<'a>(
        &'a self,
        _panel_id: &'a str,
        action: &'a str,
        payload: Value,
    ) -> BoxFuture<'a, Result<Value>> {
        Box::pin(async move {
            match action {
                "attach" => {
                    let saved = self.store.get_section("bridge", Value::Null).await;
                    let identity = if saved.get("mode").is_some() && saved.get("channels").is_some() {
                        saved
                    } else {
                        Self::default_identity()
                    };
                    let id_key = "local:default".to_string();
                    let mut identities = serde_json::Map::new();
                    identities.insert(id_key.clone(), identity.clone());
                    Ok(json!({
                        "identity": identity,
                        "identities": identities,
                        "lastIdentity": id_key
                    }))
                }
                "status" => {
                    let map = self.channels.lock().await;
                    let channels: Vec<Value> = (1..=8)
                        .map(|cid| {
                            let key = format!("ch{cid}");
                            let running = map.contains_key(&key);
                            json!({
                                "cid": cid,
                                "running": running,
                                "clients": 0,
                                "rx": 0,
                                "tx": 0
                            })
                        })
                        .collect();
                    let active: Vec<Value> = map
                        .values()
                        .map(|c| json!({ "id": c.config.id, "serialPath": c.config.serial_path, "tcpPort": c.config.tcp_port, "running": true }))
                        .collect();
                    Ok(json!({
                        "channels": channels,
                        "active": active,
                        "remoteServerRunning": false,
                        "remoteClientRunning": false,
                        "identity": "local:default"
                    }))
                }
                "config:set" => {
                    self.store.set_section("bridge", payload.clone()).await?;
                    Ok(json!({ "ok": true }))
                }
                "config:list-identities" => Ok(json!({ "identities": ["local:default"] })),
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
                "list-ips" => Ok(json!({
                    "ips": [{ "address": "127.0.0.1", "name": "Loopback" }],
                    "egress": "127.0.0.1"
                })),
                "start" => {
                    let cfg = Self::parse_channel_config(&payload)?;
                    self.start_channel(cfg).await
                }
                "stop" => {
                    let id = payload
                        .get("id")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                        .or_else(|| payload.get("cid").and_then(Value::as_u64).map(|c| format!("ch{c}")))
                        .unwrap_or_default();
                    self.channels.lock().await.remove(&id);
                    Ok(json!({ "ok": true }))
                }
                "stop-all" => {
                    self.channels.lock().await.clear();
                    Ok(json!({ "ok": true }))
                }
                _ => Ok(json!({ "ok": true })),
            }
        })
    }

    fn dispose<'a>(&'a self, panel_id: &'a str) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            if panel_id == "*" {
                self.channels.lock().await.clear();
            }
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn blocks_duplicate_serial_and_tcp_port_and_enforces_max_8_channels() {
        let store = Arc::new(ConfigStore::new(std::env::temp_dir().join("devkit_bridge_test.json")));
        let svc = BridgeService::new(store);

        svc.invoke(
            "b1",
            "start",
            json!({ "id": "ch1", "serialPath": "COM1", "baudRate": 115200, "tcpPort": 9001 }),
        )
        .await
        .unwrap();

        // 串口冲突拦截
        assert!(svc
            .invoke(
                "b1",
                "start",
                json!({ "id": "ch2", "serialPath": "COM1", "baudRate": 115200, "tcpPort": 9002 }),
            )
            .await
            .is_err());

        // TCP 端口冲突拦截
        assert!(svc
            .invoke(
                "b1",
                "start",
                json!({ "id": "ch2", "serialPath": "COM2", "baudRate": 115200, "tcpPort": 9001 }),
            )
            .await
            .is_err());

        // 最多 8 路限制
        for i in 2..=8 {
            svc.invoke(
                "b1",
                "start",
                json!({ "id": format!("ch{i}"), "serialPath": format!("COM{i}"), "baudRate": 115200, "tcpPort": 9000 + i }),
            )
            .await
            .unwrap();
        }
        assert!(svc
            .invoke(
                "b1",
                "start",
                json!({ "id": "ch9", "serialPath": "COM9", "baudRate": 115200, "tcpPort": 9009 }),
            )
            .await
            .is_err());
    }
}
