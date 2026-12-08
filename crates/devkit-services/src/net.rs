use crate::config_store::ConfigStore;
use crate::{BoxFuture, EventSink, ToolEvent, ToolService};
use anyhow::{anyhow, Result};
use devkit_core::hexutil::format_hex;
use devkit_plugins::bridge::{StreamDataEvent, StreamHub, Transport, TransportWriteFn};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::sync::{mpsc, Mutex};
use tokio::task::JoinHandle;

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

struct NetSession {
    tx: mpsc::UnboundedSender<Vec<u8>>,
    task: JoinHandle<()>,
    local_addr: String,
}

pub struct NetService {
    sink: Arc<dyn EventSink>,
    store: Arc<ConfigStore>,
    stream_hub: Arc<Mutex<StreamHub>>,
    sessions: Mutex<HashMap<String, NetSession>>,
}

impl NetService {
    pub fn new(
        sink: Arc<dyn EventSink>,
        store: Arc<ConfigStore>,
        stream_hub: Arc<Mutex<StreamHub>>,
    ) -> Self {
        Self {
            sink,
            store,
            stream_hub,
            sessions: Mutex::new(HashMap::new()),
        }
    }

    async fn stop_session(&self, panel_id: &str) {
        let mut closed = Vec::new();
        {
            let mut map = self.sessions.lock().await;
            if panel_id == "*" {
                for (pid, s) in map.drain() {
                    s.task.abort();
                    closed.push(pid);
                }
            } else if let Some(s) = map.remove(panel_id) {
                s.task.abort();
                closed.push(panel_id.to_string());
            }
        }
        let mut hub = self.stream_hub.lock().await;
        for pid in closed {
            hub.on_disconnected(Transport::Net, &pid);
        }
    }

    async fn start_session(&self, panel_id: &str, payload: Value) -> Result<Value> {
        self.stop_session(panel_id).await;
        let mode = payload
            .get("mode")
            .and_then(Value::as_str)
            .unwrap_or("tcp-client");
        let host = payload
            .get("host")
            .and_then(Value::as_str)
            .unwrap_or("127.0.0.1");
        let port = payload.get("port").and_then(Value::as_u64).unwrap_or(0) as u16;
        let local_port = payload
            .get("localPort")
            .and_then(Value::as_u64)
            .map(|p| p as u16)
            .unwrap_or(port);
        let bind_host = payload
            .get("bindHost")
            .and_then(Value::as_str)
            .unwrap_or(if mode == "tcp-server" || mode == "udp" {
                if payload.get("localPort").is_some() { "0.0.0.0" } else { host }
            } else {
                host
            });
        let target = format!("{host}:{port}");
        let bind_addr = format!("{bind_host}:{local_port}");
        let (tx, mut rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let tx_for_hub = tx.clone();
        let write_fn: TransportWriteFn = Arc::new(move |bytes: Vec<u8>, _secret: bool| {
            tx_for_hub
                .send(bytes)
                .map_err(|_| anyhow!("网络发送通道已关闭"))
        });
        let (connection_id, rx_pub) = {
            let mut hub = self.stream_hub.lock().await;
            let cid = hub.register_session(Transport::Net, panel_id, Some(write_fn), None);
            (cid, hub.rx_publisher())
        };
        let sink = self.sink.clone();
        let pid = panel_id.to_string();
        let rx_bytes = Arc::new(AtomicU64::new(0));
        let tx_bytes = Arc::new(AtomicU64::new(0));

        let (local_addr, task) = match mode {
            "tcp-client" => {
                let stream = TcpStream::connect(&target).await?;
                let local = stream.local_addr()?.to_string();
                let peer_label = target.clone();
                let (mut rd, mut wr) = stream.into_split();
                let rxc = rx_bytes.clone();
                let txc = tx_bytes.clone();
                let task = tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    loop {
                        tokio::select! {
                            Some(data) = rx.recv() => {
                                if wr.write_all(&data).await.is_err() { break; }
                                let t = txc.fetch_add(data.len() as u64, Ordering::Relaxed) + data.len() as u64;
                                let r = rxc.load(Ordering::Relaxed);
                                sink.emit(ToolEvent {
                                    tool: "net".into(),
                                    panel_id: pid.clone(),
                                    event_type: "tx".into(),
                                    payload: json!({
                                        "target": peer_label,
                                        "text": String::from_utf8_lossy(&data),
                                        "hex": format_hex(&data),
                                        "time": now_ms(),
                                        "rxBytes": r,
                                        "txBytes": t
                                    }),
                                });
                            }
                            res = rd.read(&mut buf) => {
                                match res {
                                    Ok(0) | Err(_) => break,
                                    Ok(n) => {
                                        let r = rxc.fetch_add(n as u64, Ordering::Relaxed) + n as u64;
                                        let t = txc.load(Ordering::Relaxed);
                                        let text = String::from_utf8_lossy(&buf[..n]).into_owned();
                                        let ts = now_ms();
                                        if rx_pub.receiver_count() > 0 {
                                            let _ = rx_pub.send(StreamDataEvent {
                                                transport: Transport::Net,
                                                panel_id: pid.clone(),
                                                connection_id,
                                                text: text.clone(),
                                                bytes: buf[..n].to_vec(),
                                                received_at: ts,
                                            });
                                        }
                                        sink.emit(ToolEvent {
                                            tool: "net".into(),
                                            panel_id: pid.clone(),
                                            event_type: "data".into(),
                                            payload: json!({
                                                "peer": peer_label,
                                                "text": text,
                                                "hex": format_hex(&buf[..n]),
                                                "bytes": &buf[..n],
                                                "time": ts,
                                                "rxBytes": r,
                                                "txBytes": t
                                            }),
                                        });
                                    }
                                }
                            }
                        }
                    }
                });
                (local, task)
            }
            "tcp-server" => {
                let listener = TcpListener::bind(&bind_addr).await?;
                let local = listener.local_addr()?.to_string();
                let rxc = rx_bytes.clone();
                let txc = tx_bytes.clone();
                let task = tokio::spawn(async move {
                    if let Ok((stream, peer)) = listener.accept().await {
                        let peer_str = peer.to_string();
                        sink.emit(ToolEvent {
                            tool: "net".into(),
                            panel_id: pid.clone(),
                            event_type: "clients".into(),
                            payload: json!({ "clients": [{ "id": peer_str, "address": peer_str }] }),
                        });
                        let (mut rd, mut wr) = stream.into_split();
                        let mut buf = [0u8; 4096];
                        loop {
                            tokio::select! {
                                Some(data) = rx.recv() => {
                                    if wr.write_all(&data).await.is_err() { break; }
                                    let t = txc.fetch_add(data.len() as u64, Ordering::Relaxed) + data.len() as u64;
                                    let r = rxc.load(Ordering::Relaxed);
                                    sink.emit(ToolEvent {
                                        tool: "net".into(),
                                        panel_id: pid.clone(),
                                        event_type: "tx".into(),
                                        payload: json!({
                                            "target": peer_str,
                                            "text": String::from_utf8_lossy(&data),
                                            "hex": format_hex(&data),
                                            "time": now_ms(),
                                            "rxBytes": r,
                                            "txBytes": t
                                        }),
                                    });
                                }
                                res = rd.read(&mut buf) => {
                                    match res {
                                        Ok(0) | Err(_) => break,
                                        Ok(n) => {
                                            let r = rxc.fetch_add(n as u64, Ordering::Relaxed) + n as u64;
                                            let t = txc.load(Ordering::Relaxed);
                                            let text = String::from_utf8_lossy(&buf[..n]).into_owned();
                                            let ts = now_ms();
                                            if rx_pub.receiver_count() > 0 {
                                                let _ = rx_pub.send(StreamDataEvent {
                                                    transport: Transport::Net,
                                                    panel_id: pid.clone(),
                                                    connection_id,
                                                    text: text.clone(),
                                                    bytes: buf[..n].to_vec(),
                                                    received_at: ts,
                                                });
                                            }
                                            sink.emit(ToolEvent {
                                                tool: "net".into(),
                                                panel_id: pid.clone(),
                                                event_type: "data".into(),
                                                payload: json!({
                                                    "peer": peer_str,
                                                    "text": text,
                                                    "hex": format_hex(&buf[..n]),
                                                    "bytes": &buf[..n],
                                                    "time": ts,
                                                    "rxBytes": r,
                                                    "txBytes": t
                                                }),
                                            });
                                        }
                                    }
                                }
                            }
                        }
                        sink.emit(ToolEvent {
                            tool: "net".into(),
                            panel_id: pid.clone(),
                            event_type: "clients".into(),
                            payload: json!({ "clients": [] }),
                        });
                    }
                });
                (local, task)
            }
            "udp" => {
                let sock = UdpSocket::bind(&bind_addr).await?;
                let local = sock.local_addr()?.to_string();
                let peer_target = payload
                    .get("remoteHost")
                    .or_else(|| payload.get("host"))
                    .and_then(Value::as_str)
                    .zip(
                        payload
                            .get("remotePort")
                            .or_else(|| payload.get("port"))
                            .and_then(Value::as_u64),
                    )
                    .filter(|(h, p)| !h.is_empty() && *p > 0)
                    .map(|(h, p)| format!("{h}:{p}"));
                let rxc = rx_bytes.clone();
                let txc = tx_bytes.clone();
                let task = tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    loop {
                        tokio::select! {
                            Some(data) = rx.recv() => {
                                if let Some(ref dst) = peer_target {
                                    if sock.send_to(&data, dst).await.is_ok() {
                                        let t = txc.fetch_add(data.len() as u64, Ordering::Relaxed) + data.len() as u64;
                                        let r = rxc.load(Ordering::Relaxed);
                                        sink.emit(ToolEvent {
                                            tool: "net".into(),
                                            panel_id: pid.clone(),
                                            event_type: "tx".into(),
                                            payload: json!({
                                                "target": dst,
                                                "text": String::from_utf8_lossy(&data),
                                                "hex": format_hex(&data),
                                                "time": now_ms(),
                                                "rxBytes": r,
                                                "txBytes": t
                                            }),
                                        });
                                    }
                                }
                            }
                            res = sock.recv_from(&mut buf) => {
                                match res {
                                    Ok((n, peer)) => {
                                        let r = rxc.fetch_add(n as u64, Ordering::Relaxed) + n as u64;
                                        let t = txc.load(Ordering::Relaxed);
                                        let text = String::from_utf8_lossy(&buf[..n]).into_owned();
                                        let ts = now_ms();
                                        if rx_pub.receiver_count() > 0 {
                                            let _ = rx_pub.send(StreamDataEvent {
                                                transport: Transport::Net,
                                                panel_id: pid.clone(),
                                                connection_id,
                                                text: text.clone(),
                                                bytes: buf[..n].to_vec(),
                                                received_at: ts,
                                            });
                                        }
                                        sink.emit(ToolEvent {
                                            tool: "net".into(),
                                            panel_id: pid.clone(),
                                            event_type: "data".into(),
                                            payload: json!({
                                                "peer": peer.to_string(),
                                                "text": text,
                                                "hex": format_hex(&buf[..n]),
                                                "bytes": &buf[..n],
                                                "time": ts,
                                                "rxBytes": r,
                                                "txBytes": t
                                            }),
                                        });
                                    }
                                    Err(_) => break,
                                }
                            }
                        }
                    }
                });
                (local, task)
            }
            other => return Err(anyhow!("不支持的网络模式: {other}")),
        };

        self.sessions.lock().await.insert(
            panel_id.to_string(),
            NetSession {
                tx,
                task,
                local_addr: local_addr.clone(),
            },
        );

        Ok(json!({ "ok": true, "running": true, "localAddr": local_addr }))
    }
}

impl ToolService for NetService {
    fn invoke<'a>(
        &'a self,
        panel_id: &'a str,
        action: &'a str,
        payload: Value,
    ) -> BoxFuture<'a, Result<Value>> {
        Box::pin(async move {
            match action {
                "attach" => {
                    let saved = self
                        .store
                        .get_section(
                            "net",
                            json!({
                                "last": { "mode": "tcp-server", "host": "127.0.0.1", "port": 8080, "localPort": 8080 },
                                "displayHex": false,
                                "showTimestamp": true
                            }),
                        )
                        .await;
                    let config = if saved.get("last").is_some() {
                        saved
                    } else {
                        json!({
                            "last": saved,
                            "displayHex": false,
                            "showTimestamp": true
                        })
                    };
                    let map = self.sessions.lock().await;
                    let local_addr = map.get(panel_id).map(|s| s.local_addr.clone());
                    Ok(json!({
                        "config": config,
                        "running": local_addr.is_some(),
                        "localAddr": local_addr
                    }))
                }
                "config:set" => {
                    self.store.set_section("net", payload.clone()).await?;
                    Ok(payload)
                }
                "start" => match self.start_session(panel_id, payload).await {
                    Ok(v) => Ok(v),
                    Err(e) => Ok(json!({ "ok": false, "error": e.to_string() })),
                },
                "stop" => {
                    self.stop_session(panel_id).await;
                    Ok(json!({ "ok": true }))
                }
                "send" => {
                    let raw = payload
                        .as_str()
                        .or_else(|| payload.get("text").and_then(Value::as_str))
                        .or_else(|| payload.get("data").and_then(Value::as_str))
                        .unwrap_or_default();
                    let mode = payload.get("mode").and_then(Value::as_str).unwrap_or("ascii");
                    let newline = match payload.get("newline").and_then(Value::as_str).unwrap_or("") {
                        "crlf" => "\r\n",
                        "lf" => "\n",
                        "cr" => "\r",
                        "none" | "" => "",
                        other => other,
                    };
                    let data = if mode.eq_ignore_ascii_case("hex") {
                        devkit_core::hexutil::parse_hex(raw)
                            .map_err(|e| anyhow!("HEX 发送内容无效: {e}"))?
                    } else {
                        let mut full = raw.to_string();
                        if !newline.is_empty() && !full.ends_with(newline) {
                            full.push_str(newline);
                        }
                        full.into_bytes()
                    };
                    let map = self.sessions.lock().await;
                    let Some(s) = map.get(panel_id) else {
                        return Err(anyhow!("网络会话未启动"));
                    };
                    s.tx.send(data)
                        .map_err(|_| anyhow!("网络发送通道已关闭"))?;
                    Ok(json!({ "ok": true }))
                }
                _ => Err(anyhow!("net 服务未知操作: {action}")),
            }
        })
    }

    fn dispose<'a>(&'a self, panel_id: &'a str) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            self.stop_session(panel_id).await;
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex as StdMutex;

    struct CaptureSink(Arc<StdMutex<Vec<ToolEvent>>>);
    impl EventSink for CaptureSink {
        fn emit(&self, event: ToolEvent) {
            self.0.lock().unwrap().push(event);
        }
    }

    #[tokio::test]
    async fn tcp_server_and_client_loopback_exchange() {
        let events = Arc::new(StdMutex::new(Vec::new()));
        let sink = Arc::new(CaptureSink(events.clone()));
        let store = Arc::new(ConfigStore::new(std::env::temp_dir().join("devkit_net_test.json")));
        let hub = Arc::new(Mutex::new(StreamHub::new()));
        let svc = NetService::new(sink, store, hub);

        let srv = svc
            .invoke("s1", "start", json!({ "mode": "tcp-server", "host": "127.0.0.1", "port": 0 }))
            .await
            .unwrap();
        let addr = srv["localAddr"].as_str().unwrap();
        let port: u16 = addr.rsplit(':').next().unwrap().parse().unwrap();

        svc.invoke("c1", "start", json!({ "mode": "tcp-client", "host": "127.0.0.1", "port": port }))
            .await
            .unwrap();
        svc.invoke("c1", "send", json!({ "data": "ping-rust" }))
            .await
            .unwrap();

        tokio::time::sleep(std::time::Duration::from_millis(80)).await;
        let received = events
            .lock()
            .unwrap()
            .iter()
            .any(|e| e.panel_id == "s1" && e.event_type == "data" && e.payload["text"] == "ping-rust");
        assert!(received);

        svc.dispose("*").await.unwrap();
    }
}
