use crate::config_store::ConfigStore;
use crate::{BoxFuture, EventSink, HostUiBridge, ToolEvent, ToolService};
use anyhow::{anyhow, Result};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::net::UdpSocket;
use tokio::sync::Mutex;
use tokio::task::JoinHandle;

const OP_RRQ: u16 = 1;
const OP_WRQ: u16 = 2;
const OP_DATA: u16 = 3;
const OP_ACK: u16 = 4;
const OP_ERROR: u16 = 5;

struct TftpInstance {
    task: JoinHandle<()>,
    root_dir: PathBuf,
}

pub struct TftpService {
    sink: Arc<dyn EventSink>,
    store: Arc<ConfigStore>,
    ui: Arc<dyn HostUiBridge>,
    instances: Mutex<HashMap<String, TftpInstance>>,
}

impl TftpService {
    pub fn new(
        sink: Arc<dyn EventSink>,
        store: Arc<ConfigStore>,
        ui: Arc<dyn HostUiBridge>,
    ) -> Self {
        Self {
            sink,
            store,
            ui,
            instances: Mutex::new(HashMap::new()),
        }
    }

    /// 严格限制请求路径位于 TFTP 根目录内，防止 `../` 路径穿越
    pub fn safe_resolve_path(root: &Path, req_name: &str) -> Result<PathBuf> {
        let cleaned = req_name.trim_start_matches(&['/', '\\'][..]);
        if cleaned.is_empty() || cleaned.contains("..") || cleaned.contains('\0') {
            return Err(anyhow!("非法的 TFTP 文件名: {req_name}"));
        }
        let canon_root = std::fs::canonicalize(root)?;
        let candidate = canon_root.join(cleaned);
        if !candidate.starts_with(&canon_root) {
            return Err(anyhow!("TFTP 请求路径越出根目录"));
        }
        Ok(candidate)
    }

    async fn stop_instance(&self, panel_id: &str) {
        let mut map = self.instances.lock().await;
        if panel_id == "*" {
            for (_, inst) in map.drain() {
                inst.task.abort();
            }
        } else if let Some(inst) = map.remove(panel_id) {
            inst.task.abort();
        }
    }

    async fn start_instance(&self, panel_id: &str, payload: Value) -> Result<Value> {
        self.stop_instance(panel_id).await;
        let host = payload
            .get("address")
            .or_else(|| payload.get("host"))
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("0.0.0.0");
        let port = payload.get("port").and_then(Value::as_u64).unwrap_or(69) as u16;
        let root_str = payload
            .get("root")
            .or_else(|| payload.get("rootDir"))
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| anyhow!("缺少 TFTP 根目录"))?;
        let root_dir = PathBuf::from(root_str);
        if !root_dir.is_dir() {
            return Err(anyhow!("TFTP 根目录不存在: {root_str}"));
        }

        let sock = UdpSocket::bind(format!("{host}:{port}")).await?;
        let local_addr = sock.local_addr()?.to_string();
        let sink = self.sink.clone();
        let pid = panel_id.to_string();
        let root_clone = root_dir.clone();

        let task = tokio::spawn(async move {
            let mut buf = [0u8; 1500];
            while let Ok((n, peer)) = sock.recv_from(&mut buf).await {
                if n < 4 {
                    continue;
                }
                let opcode = u16::from_be_bytes([buf[0], buf[1]]);
                let parts: Vec<&[u8]> = buf[2..n].split(|&b| b == 0).collect();
                let filename = parts
                    .first()
                    .map(|s| String::from_utf8_lossy(s).into_owned())
                    .unwrap_or_default();
                let root_for_req = root_clone.clone();
                let sink_for_req = sink.clone();
                let pid_for_req = pid.clone();
                match opcode {
                    OP_RRQ => {
                        tokio::spawn(async move {
                            let _ = handle_rrq(peer, &root_for_req, &filename, sink_for_req, pid_for_req).await;
                        });
                    }
                    OP_WRQ => {
                        tokio::spawn(async move {
                            let _ = handle_wrq(peer, &root_for_req, &filename, sink_for_req, pid_for_req).await;
                        });
                    }
                    _ => {}
                }
            }
        });

        self.instances.lock().await.insert(
            panel_id.to_string(),
            TftpInstance {
                task,
                root_dir,
            },
        );
        Ok(json!({ "ok": true, "running": true, "address": host, "localAddr": local_addr }))
    }
}

async fn send_tftp_error(sock: &UdpSocket, peer: SocketAddr, code: u16, msg: &str) {
    let mut pkt = Vec::with_capacity(5 + msg.len());
    pkt.extend_from_slice(&OP_ERROR.to_be_bytes());
    pkt.extend_from_slice(&code.to_be_bytes());
    pkt.extend_from_slice(msg.as_bytes());
    pkt.push(0);
    let _ = sock.send_to(&pkt, peer).await;
}

async fn handle_rrq(
    peer: SocketAddr,
    root: &Path,
    filename: &str,
    sink: Arc<dyn EventSink>,
    panel_id: String,
) -> Result<()> {
    let sock = UdpSocket::bind("0.0.0.0:0").await?;
    let path = match TftpService::safe_resolve_path(root, filename) {
        Ok(p) => p,
        Err(e) => {
            send_tftp_error(&sock, peer, 2, &e.to_string()).await;
            return Err(e);
        }
    };
    let data = match tokio::fs::read(&path).await {
        Ok(d) => d,
        Err(_) => {
            send_tftp_error(&sock, peer, 1, "File not found").await;
            return Err(anyhow!("File not found"));
        }
    };

    let blksize = 512usize;
    let mut block_no: u16 = 1;
    let mut offset = 0usize;
    let mut ack_buf = [0u8; 64];

    loop {
        let end = (offset + blksize).min(data.len());
        let chunk = &data[offset..end];
        let mut pkt = Vec::with_capacity(4 + chunk.len());
        pkt.extend_from_slice(&OP_DATA.to_be_bytes());
        pkt.extend_from_slice(&block_no.to_be_bytes());
        pkt.extend_from_slice(chunk);
        sock.send_to(&pkt, peer).await?;

        let (n, _) = tokio::time::timeout(std::time::Duration::from_secs(5), sock.recv_from(&mut ack_buf)).await??;
        if n < 4 || u16::from_be_bytes([ack_buf[0], ack_buf[1]]) != OP_ACK {
            return Err(anyhow!("TFTP RRQ ACK 无效"));
        }
        if chunk.len() < blksize {
            break;
        }
        offset = end;
        block_no = block_no.wrapping_add(1);
    }

    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    sink.emit(ToolEvent {
        tool: "tftp".into(),
        panel_id: panel_id.clone(),
        event_type: "transfer".into(),
        payload: json!({
            "id": now_ms,
            "peer": peer.to_string(),
            "dir": "get",
            "direction": "rrq",
            "filename": filename,
            "file": filename,
            "totalBytes": data.len(),
            "transferred": data.len(),
            "bytes": data.len(),
            "done": true,
            "ok": true,
            "error": Value::Null,
            "startedAt": now_ms
        }),
    });
    sink.emit(ToolEvent {
        tool: "tftp".into(),
        panel_id,
        event_type: "log".into(),
        payload: json!({ "line": format!("RRQ {filename} -> {peer} ({} B)", data.len()), "time": now_ms }),
    });
    Ok(())
}

async fn handle_wrq(
    peer: SocketAddr,
    root: &Path,
    filename: &str,
    sink: Arc<dyn EventSink>,
    panel_id: String,
) -> Result<()> {
    let sock = UdpSocket::bind("0.0.0.0:0").await?;
    let path = match TftpService::safe_resolve_path(root, filename) {
        Ok(p) => p,
        Err(e) => {
            send_tftp_error(&sock, peer, 2, &e.to_string()).await;
            return Err(e);
        }
    };
    let mut ack0 = [0u8; 4];
    ack0[0..2].copy_from_slice(&OP_ACK.to_be_bytes());
    ack0[2..4].copy_from_slice(&0u16.to_be_bytes());
    sock.send_to(&ack0, peer).await?;

    let mut collected = Vec::new();
    let mut buf = [0u8; 600];
    loop {
        let (n, _) = tokio::time::timeout(std::time::Duration::from_secs(5), sock.recv_from(&mut buf)).await??;
        if n < 4 || u16::from_be_bytes([buf[0], buf[1]]) != OP_DATA {
            return Err(anyhow!("TFTP WRQ 数据包无效"));
        }
        let blk = u16::from_be_bytes([buf[2], buf[3]]);
        let payload = &buf[4..n];
        collected.extend_from_slice(payload);

        let mut ack = [0u8; 4];
        ack[0..2].copy_from_slice(&OP_ACK.to_be_bytes());
        ack[2..4].copy_from_slice(&blk.to_be_bytes());
        sock.send_to(&ack, peer).await?;
        if payload.len() < 512 {
            break;
        }
    }

    tokio::fs::write(&path, &collected).await?;
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    sink.emit(ToolEvent {
        tool: "tftp".into(),
        panel_id: panel_id.clone(),
        event_type: "transfer".into(),
        payload: json!({
            "id": now_ms,
            "peer": peer.to_string(),
            "dir": "put",
            "direction": "wrq",
            "filename": filename,
            "file": filename,
            "totalBytes": collected.len(),
            "transferred": collected.len(),
            "bytes": collected.len(),
            "done": true,
            "ok": true,
            "error": Value::Null,
            "startedAt": now_ms
        }),
    });
    sink.emit(ToolEvent {
        tool: "tftp".into(),
        panel_id,
        event_type: "log".into(),
        payload: json!({ "line": format!("WRQ {filename} <- {peer} ({} B)", collected.len()), "time": now_ms }),
    });
    Ok(())
}

impl ToolService for TftpService {
    fn invoke<'a>(
        &'a self,
        panel_id: &'a str,
        action: &'a str,
        payload: Value,
    ) -> BoxFuture<'a, Result<Value>> {
        Box::pin(async move {
            match action {
                "config:get" => {
                    let cfg = self
                        .store
                        .get_section("tftp", json!({ "address": "0.0.0.0", "port": 69, "root": "" }))
                        .await;
                    let running = self.instances.lock().await.contains_key(panel_id);
                    let port = cfg.get("port").and_then(Value::as_u64).unwrap_or(69);
                    let root = cfg
                        .get("root")
                        .or_else(|| cfg.get("rootDir"))
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let address = cfg
                        .get("address")
                        .or_else(|| cfg.get("host"))
                        .and_then(Value::as_str)
                        .unwrap_or("0.0.0.0");
                    Ok(json!({
                        "port": port,
                        "root": root,
                        "address": address,
                        "config": cfg,
                        "running": running
                    }))
                }
                "config:set" => {
                    self.store.set_section("tftp", payload.clone()).await?;
                    Ok(json!({ "ok": true }))
                }
                "list-ips" => Ok(json!({
                    "ips": [
                        { "address": "127.0.0.1", "name": "Loopback" }
                    ]
                })),
                "start" => match self.start_instance(panel_id, payload).await {
                    Ok(v) => Ok(v),
                    Err(e) => Ok(json!({ "ok": false, "error": e.to_string() })),
                },
                "stop" => {
                    self.stop_instance(panel_id).await;
                    Ok(json!({ "ok": true }))
                }
                "pick-dir" => {
                    if let Some(dir) = self.ui.pick_directory("选择 TFTP 根目录").await {
                        self.sink.emit(ToolEvent {
                            tool: "tftp".into(),
                            panel_id: panel_id.to_string(),
                            event_type: "dir-picked".into(),
                            payload: json!({ "root": dir }),
                        });
                        Ok(json!({ "ok": true, "dir": dir, "root": dir }))
                    } else {
                        Ok(json!({ "ok": false, "canceled": true }))
                    }
                }
                "open-dir" => {
                    if let Some(dir) = payload
                        .get("root")
                        .or_else(|| payload.get("dir"))
                        .and_then(Value::as_str)
                    {
                        self.ui.open_path(dir)?;
                        Ok(json!({ "ok": true }))
                    } else {
                        Ok(json!({ "ok": false, "canceled": true }))
                    }
                }
                _ => {
                    let _ = self.instances.lock().await.get(panel_id).map(|i| &i.root_dir);
                    Err(anyhow!("tftp 服务未知操作: {action}"))
                }
            }
        })
    }

    fn dispose<'a>(&'a self, panel_id: &'a str) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            self.stop_instance(panel_id).await;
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

    #[tokio::test]
    async fn serves_rrq_and_blocks_path_traversal() {
        let dir = std::env::temp_dir().join(format!("devkit_tftp_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("boot.bin"), b"firmware-payload-123").unwrap();

        assert!(TftpService::safe_resolve_path(&dir, "../etc/passwd").is_err());

        let store = Arc::new(ConfigStore::new(dir.join("cfg.json")));
        let svc = TftpService::new(Arc::new(NoopSink), store, Arc::new(crate::NoopHostUiBridge));
        let started = svc
            .invoke(
                "t1",
                "start",
                json!({ "host": "127.0.0.1", "port": 0, "rootDir": dir.to_string_lossy() }),
            )
            .await
            .unwrap();
        let addr = started["localAddr"].as_str().unwrap();

        let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let mut rrq = Vec::new();
        rrq.extend_from_slice(&OP_RRQ.to_be_bytes());
        rrq.extend_from_slice(b"boot.bin\0octet\0");
        client.send_to(&rrq, addr).await.unwrap();

        let mut buf = [0u8; 600];
        let (n, tid_peer) = tokio::time::timeout(std::time::Duration::from_secs(3), client.recv_from(&mut buf))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(u16::from_be_bytes([buf[0], buf[1]]), OP_DATA);
        assert_eq!(&buf[4..n], b"firmware-payload-123");

        let mut ack = [0u8; 4];
        ack[0..2].copy_from_slice(&OP_ACK.to_be_bytes());
        ack[2..4].copy_from_slice(&1u16.to_be_bytes());
        client.send_to(&ack, tid_peer).await.unwrap();

        svc.dispose("*").await.unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
