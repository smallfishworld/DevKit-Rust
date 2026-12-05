use crate::config_store::ConfigStore;
use crate::{BoxFuture, EventSink, ToolEvent, ToolService};
use anyhow::{anyhow, Result};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::sync::{mpsc, Mutex};
use tokio::task::JoinHandle;

struct NetSession {
    tx: mpsc::UnboundedSender<Vec<u8>>,
    task: JoinHandle<()>,
    local_addr: String,
}

pub struct NetService {
    sink: Arc<dyn EventSink>,
    store: Arc<ConfigStore>,
    sessions: Mutex<HashMap<String, NetSession>>,
}

impl NetService {
    pub fn new(sink: Arc<dyn EventSink>, store: Arc<ConfigStore>) -> Self {
        Self {
            sink,
            store,
            sessions: Mutex::new(HashMap::new()),
        }
    }

    async fn stop_session(&self, panel_id: &str) {
        let mut map = self.sessions.lock().await;
        if panel_id == "*" {
            for (_, s) in map.drain() {
                s.task.abort();
            }
        } else if let Some(s) = map.remove(panel_id) {
            s.task.abort();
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
        let target = format!("{host}:{port}");
        let (tx, mut rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let sink = self.sink.clone();
        let pid = panel_id.to_string();

        let (local_addr, task) = match mode {
            "tcp-client" => {
                let stream = TcpStream::connect(&target).await?;
                let local = stream.local_addr()?.to_string();
                let (mut rd, mut wr) = stream.into_split();
                let task = tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    loop {
                        tokio::select! {
                            Some(data) = rx.recv() => {
                                if wr.write_all(&data).await.is_err() { break; }
                            }
                            res = rd.read(&mut buf) => {
                                match res {
                                    Ok(0) | Err(_) => break,
                                    Ok(n) => {
                                        sink.emit(ToolEvent {
                                            tool: "net".into(),
                                            panel_id: pid.clone(),
                                            event_type: "data".into(),
                                            payload: json!({
                                                "text": String::from_utf8_lossy(&buf[..n]),
                                                "bytes": &buf[..n]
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
                let listener = TcpListener::bind(&target).await?;
                let local = listener.local_addr()?.to_string();
                let task = tokio::spawn(async move {
                    if let Ok((stream, peer)) = listener.accept().await {
                        sink.emit(ToolEvent {
                            tool: "net".into(),
                            panel_id: pid.clone(),
                            event_type: "client".into(),
                            payload: json!({ "peer": peer.to_string(), "connected": true }),
                        });
                        let (mut rd, mut wr) = stream.into_split();
                        let mut buf = [0u8; 4096];
                        loop {
                            tokio::select! {
                                Some(data) = rx.recv() => {
                                    if wr.write_all(&data).await.is_err() { break; }
                                }
                                res = rd.read(&mut buf) => {
                                    match res {
                                        Ok(0) | Err(_) => break,
                                        Ok(n) => {
                                            sink.emit(ToolEvent {
                                                tool: "net".into(),
                                                panel_id: pid.clone(),
                                                event_type: "data".into(),
                                                payload: json!({
                                                    "peer": peer.to_string(),
                                                    "text": String::from_utf8_lossy(&buf[..n]),
                                                    "bytes": &buf[..n]
                                                }),
                                            });
                                        }
                                    }
                                }
                            }
                        }
                    }
                });
                (local, task)
            }
            "udp" => {
                let sock = UdpSocket::bind(&target).await?;
                let local = sock.local_addr()?.to_string();
                let peer_target = payload
                    .get("remoteHost")
                    .and_then(Value::as_str)
                    .zip(payload.get("remotePort").and_then(Value::as_u64))
                    .map(|(h, p)| format!("{h}:{p}"));
                let task = tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    loop {
                        tokio::select! {
                            Some(data) = rx.recv() => {
                                if let Some(ref dst) = peer_target {
                                    let _ = sock.send_to(&data, dst).await;
                                }
                            }
                            res = sock.recv_from(&mut buf) => {
                                match res {
                                    Ok((n, peer)) => {
                                        sink.emit(ToolEvent {
                                            tool: "net".into(),
                                            panel_id: pid.clone(),
                                            event_type: "data".into(),
                                            payload: json!({
                                                "peer": peer.to_string(),
                                                "text": String::from_utf8_lossy(&buf[..n]),
                                                "bytes": &buf[..n]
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
                    let config = self
                        .store
                        .get_section("net", json!({ "mode": "tcp-client", "host": "127.0.0.1", "port": 8080 }))
                        .await;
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
                "start" => self.start_session(panel_id, payload).await,
                "stop" => {
                    self.stop_session(panel_id).await;
                    Ok(json!({ "ok": true }))
                }
                "send" => {
                    let data = payload
                        .as_str()
                        .or_else(|| payload.get("data").and_then(Value::as_str))
                        .unwrap_or_default()
                        .as_bytes()
                        .to_vec();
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
        let svc = NetService::new(sink, store);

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
