use crate::config_store::ConfigStore;
use crate::{BoxFuture, EventSink, HostUiBridge, ToolEvent, ToolService};
use anyhow::{anyhow, Result};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UdpSocket;
use tokio::sync::Mutex;
use tokio::task::JoinHandle;

const OP_RRQ: u16 = 1;
const OP_WRQ: u16 = 2;
const OP_DATA: u16 = 3;
const OP_ACK: u16 = 4;
const OP_ERROR: u16 = 5;
const OP_OACK: u16 = 6;

const DEFAULT_BLKSIZE: usize = 512;
const MIN_BLKSIZE: usize = 8;
const MAX_BLKSIZE: usize = 65464;
const DEFAULT_TIMEOUT_SECS: u64 = 5;
const MAX_RETRIES: usize = 5;

static NEXT_TRANSFER_ID: AtomicU64 = AtomicU64::new(1);

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn next_transfer_id() -> u64 {
    NEXT_TRANSFER_ID.fetch_add(1, Ordering::Relaxed)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TransferMode {
    Octet,
    Netascii,
}

#[derive(Debug, Clone)]
struct ParsedRequest {
    filename: String,
    mode: TransferMode,
    req_blksize: Option<usize>,
    req_timeout: Option<u64>,
    req_tsize: Option<u64>,
}

fn parse_request_packet(data: &[u8]) -> Result<ParsedRequest> {
    if data.len() < 4 {
        return Err(anyhow!("TFTP 请求包过短"));
    }
    let fields: Vec<&[u8]> = data[2..].split(|&b| b == 0).collect();
    if fields.len() < 2 {
        return Err(anyhow!("TFTP 请求缺少文件名或传输模式"));
    }
    let filename = String::from_utf8_lossy(fields[0]).trim().to_string();
    let mode_raw = String::from_utf8_lossy(fields[1]).trim().to_ascii_lowercase();
    let mode = match mode_raw.as_str() {
        "octet" | "binary" => TransferMode::Octet,
        "netascii" => TransferMode::Netascii,
        other => return Err(anyhow!("不支持的 TFTP 传输模式: {other}")),
    };

    let mut req_blksize = None;
    let mut req_timeout = None;
    let mut req_tsize = None;

    // RFC 2347/2348/2349 扩展选项：mode 之后成对出现 key\0value\0
    let mut idx = 2;
    while idx + 1 < fields.len() {
        let key = String::from_utf8_lossy(fields[idx]).trim().to_ascii_lowercase();
        let val = String::from_utf8_lossy(fields[idx + 1]).trim().to_string();
        if key.is_empty() {
            break;
        }
        match key.as_str() {
            "blksize" => {
                if let Ok(v) = val.parse::<usize>() {
                    req_blksize = Some(v.clamp(MIN_BLKSIZE, MAX_BLKSIZE));
                }
            }
            "timeout" => {
                if let Ok(v) = val.parse::<u64>() {
                    req_timeout = Some(v.clamp(1, 255));
                }
            }
            "tsize" => {
                if let Ok(v) = val.parse::<u64>() {
                    req_tsize = Some(v);
                }
            }
            _ => {}
        }
        idx += 2;
    }

    Ok(ParsedRequest {
        filename,
        mode,
        req_blksize,
        req_timeout,
        req_tsize,
    })
}

fn build_oack_packet(options: &[(&str, String)]) -> Vec<u8> {
    let mut pkt = Vec::with_capacity(64);
    pkt.extend_from_slice(&OP_OACK.to_be_bytes());
    for (k, v) in options {
        pkt.extend_from_slice(k.as_bytes());
        pkt.push(0);
        pkt.extend_from_slice(v.as_bytes());
        pkt.push(0);
    }
    pkt
}

fn encode_netascii(input: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(input.len() + input.len() / 16);
    let mut i = 0;
    while i < input.len() {
        match input[i] {
            b'\r' => {
                if i + 1 < input.len() && input[i + 1] == b'\n' {
                    out.push(b'\r');
                    out.push(b'\n');
                    i += 2;
                } else {
                    out.push(b'\r');
                    out.push(0);
                    i += 1;
                }
            }
            b'\n' => {
                out.push(b'\r');
                out.push(b'\n');
                i += 1;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    out
}

fn decode_netascii_chunk(input: &[u8], pending_cr: &mut bool) -> Vec<u8> {
    let mut out = Vec::with_capacity(input.len());
    for &b in input {
        if *pending_cr {
            *pending_cr = false;
            match b {
                b'\n' => out.push(b'\n'),
                0 => out.push(b'\r'),
                b'\r' => {
                    out.push(b'\r');
                    *pending_cr = true;
                }
                other => {
                    out.push(b'\r');
                    out.push(other);
                }
            }
        } else if b == b'\r' {
            *pending_cr = true;
        } else {
            out.push(b);
        }
    }
    out
}

/// Windows Winsock UDP 在收到对端 ICMP Port Unreachable 时，下次 recv_from 会返回 WSAECONNRESET(10054)；
/// 必须忽略此类瞬态错误，否则监听循环会静默退出导致服务假死。
fn is_ignorable_udp_error(err: &std::io::Error) -> bool {
    matches!(
        err.kind(),
        std::io::ErrorKind::ConnectionReset
            | std::io::ErrorKind::Interrupted
            | std::io::ErrorKind::WouldBlock
    ) || matches!(err.raw_os_error(), Some(10054 | 10040 | 10052))
}

struct TftpInstance {
    task: JoinHandle<()>,
    root_dir: PathBuf,
    address: String,
    port: u16,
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

    /// 严格限制请求路径位于 TFTP 根目录内，防止 `../`、绝对路径或 Windows 盘符穿越
    pub fn safe_resolve_path(root: &Path, req_name: &str) -> Result<PathBuf> {
        let normalized = req_name.replace('\\', "/");
        let cleaned = normalized.trim().trim_start_matches('/');
        if cleaned.is_empty() || cleaned.contains('\0') {
            return Err(anyhow!("非法的 TFTP 文件名: {req_name}"));
        }
        let mut rel = PathBuf::new();
        for comp in Path::new(cleaned).components() {
            match comp {
                Component::Normal(seg) => {
                    let s = seg.to_string_lossy();
                    if s.contains(':') {
                        return Err(anyhow!("非法的 TFTP 文件名: {req_name}"));
                    }
                    rel.push(seg);
                }
                Component::CurDir => {}
                Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                    return Err(anyhow!("TFTP 请求路径越出根目录: {req_name}"));
                }
            }
        }
        if rel.as_os_str().is_empty() {
            return Err(anyhow!("非法的 TFTP 文件名: {req_name}"));
        }
        let canon_root = std::fs::canonicalize(root)?;
        let candidate = canon_root.join(&rel);
        if !candidate.starts_with(&canon_root) {
            return Err(anyhow!("TFTP 请求路径越出根目录"));
        }
        Ok(candidate)
    }

    async fn stop_instance(&self, panel_id: &str) {
        let mut map = self.instances.lock().await;
        if panel_id == "*" {
            for (pid, inst) in map.drain() {
                inst.task.abort();
                emit_log(
                    &self.sink,
                    &pid,
                    format!("TFTP 服务已停止 ({}:{})", inst.address, inst.port),
                );
            }
        } else if let Some(inst) = map.remove(panel_id) {
            inst.task.abort();
            emit_log(
                &self.sink,
                panel_id,
                format!("TFTP 服务已停止 ({}:{})", inst.address, inst.port),
            );
        }
    }

    async fn start_instance(&self, panel_id: &str, payload: Value) -> Result<Value> {
        self.stop_instance(panel_id).await;
        let host = payload
            .get("address")
            .or_else(|| payload.get("host"))
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("0.0.0.0")
            .to_string();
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
        let local_socket_addr = sock.local_addr()?;
        let local_addr = local_socket_addr.to_string();
        let bind_ip = local_socket_addr.ip();
        let actual_port = local_socket_addr.port();

        let sink = self.sink.clone();
        let pid = panel_id.to_string();
        let root_clone = root_dir.clone();

        emit_log(
            &sink,
            &pid,
            format!("TFTP 服务已监听 {local_addr}，根目录: {}", root_dir.display()),
        );

        let task = tokio::spawn(async move {
            let mut buf = [0u8; 2048];
            loop {
                let (n, peer) = match sock.recv_from(&mut buf).await {
                    Ok(pair) => pair,
                    Err(e) if is_ignorable_udp_error(&e) => continue,
                    Err(e) => {
                        emit_log(&sink, &pid, format!("TFTP 监听异常: {e}"));
                        tokio::time::sleep(Duration::from_millis(100)).await;
                        continue;
                    }
                };
                if n < 4 {
                    continue;
                }
                let opcode = u16::from_be_bytes([buf[0], buf[1]]);
                if opcode != OP_RRQ && opcode != OP_WRQ {
                    continue;
                }
                let req = match parse_request_packet(&buf[..n]) {
                    Ok(r) => r,
                    Err(e) => {
                        emit_log(&sink, &pid, format!("无效请求 ({peer}): {e}"));
                        if let Ok(err_sock) = bind_transfer_socket(bind_ip).await {
                            send_tftp_error(&err_sock, peer, 4, &e.to_string()).await;
                        }
                        continue;
                    }
                };
                let root_for_req = root_clone.clone();
                let sink_for_req = sink.clone();
                let pid_for_req = pid.clone();
                match opcode {
                    OP_RRQ => {
                        tokio::spawn(async move {
                            handle_rrq(bind_ip, peer, &root_for_req, req, sink_for_req, pid_for_req)
                                .await;
                        });
                    }
                    OP_WRQ => {
                        tokio::spawn(async move {
                            handle_wrq(bind_ip, peer, &root_for_req, req, sink_for_req, pid_for_req)
                                .await;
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
                address: host.clone(),
                port: actual_port,
            },
        );
        Ok(json!({
            "ok": true,
            "running": true,
            "address": host,
            "port": actual_port,
            "localAddr": local_addr
        }))
    }
}

async fn bind_transfer_socket(bind_ip: IpAddr) -> Result<UdpSocket> {
    let target = SocketAddr::new(bind_ip, 0);
    Ok(UdpSocket::bind(target).await?)
}

fn emit_log(sink: &Arc<dyn EventSink>, panel_id: &str, line: String) {
    sink.emit(ToolEvent {
        tool: "tftp".into(),
        panel_id: panel_id.to_string(),
        event_type: "log".into(),
        payload: json!({ "line": line, "time": now_ms() }),
    });
}

#[allow(clippy::too_many_arguments)]
fn emit_transfer(
    sink: &Arc<dyn EventSink>,
    panel_id: &str,
    id: u64,
    peer: SocketAddr,
    dir: &str,
    filename: &str,
    total_bytes: u64,
    transferred: u64,
    done: bool,
    ok: bool,
    error: Option<String>,
    started_at: u64,
) {
    sink.emit(ToolEvent {
        tool: "tftp".into(),
        panel_id: panel_id.to_string(),
        event_type: "transfer".into(),
        payload: json!({
            "id": id,
            "peer": peer.to_string(),
            "dir": dir,
            "direction": dir,
            "filename": filename,
            "file": filename,
            "totalBytes": total_bytes,
            "transferred": transferred,
            "bytes": transferred,
            "done": done,
            "ok": ok,
            "error": error,
            "startedAt": started_at
        }),
    });
}

async fn send_tftp_error(sock: &UdpSocket, peer: SocketAddr, code: u16, msg: &str) {
    let mut pkt = Vec::with_capacity(5 + msg.len());
    pkt.extend_from_slice(&OP_ERROR.to_be_bytes());
    pkt.extend_from_slice(&code.to_be_bytes());
    pkt.extend_from_slice(msg.as_bytes());
    pkt.push(0);
    let _ = sock.send_to(&pkt, peer).await;
}

fn parse_error_packet(buf: &[u8]) -> (u16, String) {
    if buf.len() < 4 {
        return (0, "Unknown error".into());
    }
    let code = u16::from_be_bytes([buf[2], buf[3]]);
    let msg_bytes = buf[4..].split(|&b| b == 0).next().unwrap_or(&[]);
    let msg = String::from_utf8_lossy(msg_bytes).into_owned();
    (code, msg)
}

/// 等待来自指定 peer 的 UDP 包，自动忽略 Windows WSAECONNRESET 并对陌生 peer 回发 Unknown TID 错误
async fn recv_from_peer(
    sock: &UdpSocket,
    expected_peer: SocketAddr,
    buf: &mut [u8],
    timeout: Duration,
) -> Result<Option<usize>> {
    let deadline = Instant::now() + timeout;
    loop {
        let remain = deadline.saturating_duration_since(Instant::now());
        if remain.is_zero() {
            return Ok(None);
        }
        match tokio::time::timeout(remain, sock.recv_from(buf)).await {
            Ok(Ok((n, from))) => {
                if from == expected_peer {
                    return Ok(Some(n));
                }
                send_tftp_error(sock, from, 5, "Unknown transfer ID").await;
            }
            Ok(Err(e)) if is_ignorable_udp_error(&e) => continue,
            Ok(Err(e)) => return Err(e.into()),
            Err(_) => return Ok(None),
        }
    }
}

async fn wait_for_ack(
    sock: &UdpSocket,
    peer: SocketAddr,
    outbound: &[u8],
    expected_block: u16,
    timeout: Duration,
) -> Result<()> {
    let mut ack_buf = [0u8; 516];
    for attempt in 0..=MAX_RETRIES {
        sock.send_to(outbound, peer).await?;
        let deadline = Instant::now() + timeout;
        loop {
            let remain = deadline.saturating_duration_since(Instant::now());
            if remain.is_zero() {
                break;
            }
            let Some(n) = recv_from_peer(sock, peer, &mut ack_buf, remain).await? else {
                break;
            };
            if n < 4 {
                continue;
            }
            let op = u16::from_be_bytes([ack_buf[0], ack_buf[1]]);
            match op {
                OP_ACK => {
                    let blk = u16::from_be_bytes([ack_buf[2], ack_buf[3]]);
                    if blk == expected_block {
                        return Ok(());
                    }
                    // 忽略旧块重复 ACK，避免 Sorcerer's Apprentice 重复发包风暴
                }
                OP_ERROR => {
                    let (code, msg) = parse_error_packet(&ack_buf[..n]);
                    return Err(anyhow!("客户端返回错误 ({code}): {msg}"));
                }
                _ => {}
            }
        }
        if attempt == MAX_RETRIES {
            return Err(anyhow!(
                "等待客户端 ACK({expected_block}) 超时（重试 {MAX_RETRIES} 次）"
            ));
        }
    }
    unreachable!()
}

async fn handle_rrq(
    bind_ip: IpAddr,
    peer: SocketAddr,
    root: &Path,
    req: ParsedRequest,
    sink: Arc<dyn EventSink>,
    panel_id: String,
) {
    let tid = next_transfer_id();
    let started_at = now_ms();
    let filename = req.filename.clone();

    let sock = match bind_transfer_socket(bind_ip).await {
        Ok(s) => s,
        Err(e) => {
            emit_log(&sink, &panel_id, format!("RRQ {filename} 失败: 绑定数据端口失败: {e}"));
            return;
        }
    };

    let path = match TftpService::safe_resolve_path(root, &filename) {
        Ok(p) => p,
        Err(e) => {
            let msg = e.to_string();
            send_tftp_error(&sock, peer, 2, &msg).await;
            emit_transfer(&sink, &panel_id, tid, peer, "rrq", &filename, 0, 0, true, false, Some(msg.clone()), started_at);
            emit_log(&sink, &panel_id, format!("RRQ {filename} <- {peer} 被拒绝: {msg}"));
            return;
        }
    };

    let meta = match tokio::fs::metadata(&path).await {
        Ok(m) if m.is_file() => m,
        _ => {
            send_tftp_error(&sock, peer, 1, "File not found").await;
            emit_transfer(
                &sink,
                &panel_id,
                tid,
                peer,
                "rrq",
                &filename,
                0,
                0,
                true,
                false,
                Some("File not found".into()),
                started_at,
            );
            emit_log(&sink, &panel_id, format!("RRQ {filename} <- {peer} 失败: 文件不存在"));
            return;
        }
    };

    let netascii_buf = if req.mode == TransferMode::Netascii {
        match tokio::fs::read(&path).await {
            Ok(raw) => Some(encode_netascii(&raw)),
            Err(e) => {
                let msg = format!("读取文件失败: {e}");
                send_tftp_error(&sock, peer, 2, &msg).await;
                emit_transfer(&sink, &panel_id, tid, peer, "rrq", &filename, 0, 0, true, false, Some(msg.clone()), started_at);
                emit_log(&sink, &panel_id, format!("RRQ {filename} <- {peer} 失败: {msg}"));
                return;
            }
        }
    } else {
        None
    };

    let total_bytes = netascii_buf
        .as_ref()
        .map(|b| b.len() as u64)
        .unwrap_or_else(|| meta.len());

    let blksize = req.req_blksize.unwrap_or(DEFAULT_BLKSIZE);
    let timeout = Duration::from_secs(req.req_timeout.unwrap_or(DEFAULT_TIMEOUT_SECS));

    let mut oack_opts: Vec<(&str, String)> = Vec::new();
    if req.req_blksize.is_some() {
        oack_opts.push(("blksize", blksize.to_string()));
    }
    if req.req_timeout.is_some() {
        oack_opts.push(("timeout", timeout.as_secs().to_string()));
    }
    if req.req_tsize.is_some() {
        oack_opts.push(("tsize", total_bytes.to_string()));
    }

    emit_transfer(&sink, &panel_id, tid, peer, "rrq", &filename, total_bytes, 0, false, true, None, started_at);
    emit_log(
        &sink,
        &panel_id,
        format!("RRQ 开始 {filename} -> {peer} ({total_bytes} B, blksize={blksize})"),
    );

    // RFC 2347: 若客户端带扩展选项，先回 OACK 并等待客户端 ACK(0)
    if !oack_opts.is_empty() {
        let oack = build_oack_packet(&oack_opts);
        if let Err(e) = wait_for_ack(&sock, peer, &oack, 0, timeout).await {
            let msg = e.to_string();
            emit_transfer(&sink, &panel_id, tid, peer, "rrq", &filename, total_bytes, 0, true, false, Some(msg.clone()), started_at);
            emit_log(&sink, &panel_id, format!("RRQ {filename} -> {peer} OACK 协商失败: {msg}"));
            return;
        }
    }

    let mut file = if netascii_buf.is_none() {
        match tokio::fs::File::open(&path).await {
            Ok(f) => Some(f),
            Err(e) => {
                let msg = format!("打开文件失败: {e}");
                send_tftp_error(&sock, peer, 2, &msg).await;
                emit_transfer(&sink, &panel_id, tid, peer, "rrq", &filename, total_bytes, 0, true, false, Some(msg.clone()), started_at);
                emit_log(&sink, &panel_id, format!("RRQ {filename} -> {peer} 失败: {msg}"));
                return;
            }
        }
    } else {
        None
    };

    let mut block_no: u16 = 1;
    let mut transferred: u64 = 0;
    let mut netascii_offset: usize = 0;
    let mut chunk_buf = vec![0u8; blksize];
    let mut pkt = Vec::with_capacity(4 + blksize);
    let mut last_progress_emit = Instant::now();

    loop {
        let read_len = if let Some(ref data) = netascii_buf {
            let end = (netascii_offset + blksize).min(data.len());
            let slice = &data[netascii_offset..end];
            chunk_buf[..slice.len()].copy_from_slice(slice);
            netascii_offset = end;
            slice.len()
        } else if let Some(ref mut f) = file {
            let mut filled = 0;
            while filled < blksize {
                match f.read(&mut chunk_buf[filled..blksize]).await {
                    Ok(0) => break,
                    Ok(k) => filled += k,
                    Err(e) => {
                        let msg = format!("读取文件失败: {e}");
                        send_tftp_error(&sock, peer, 0, &msg).await;
                        emit_transfer(&sink, &panel_id, tid, peer, "rrq", &filename, total_bytes, transferred, true, false, Some(msg.clone()), started_at);
                        emit_log(&sink, &panel_id, format!("RRQ {filename} -> {peer} 失败: {msg}"));
                        return;
                    }
                }
            }
            filled
        } else {
            0
        };

        pkt.clear();
        pkt.extend_from_slice(&OP_DATA.to_be_bytes());
        pkt.extend_from_slice(&block_no.to_be_bytes());
        pkt.extend_from_slice(&chunk_buf[..read_len]);

        if let Err(e) = wait_for_ack(&sock, peer, &pkt, block_no, timeout).await {
            let msg = e.to_string();
            emit_transfer(&sink, &panel_id, tid, peer, "rrq", &filename, total_bytes, transferred, true, false, Some(msg.clone()), started_at);
            emit_log(&sink, &panel_id, format!("RRQ {filename} -> {peer} 失败: {msg}"));
            return;
        }

        transferred += read_len as u64;
        if last_progress_emit.elapsed() >= Duration::from_millis(150) {
            emit_transfer(&sink, &panel_id, tid, peer, "rrq", &filename, total_bytes, transferred, false, true, None, started_at);
            last_progress_emit = Instant::now();
        }

        if read_len < blksize {
            break;
        }
        block_no = block_no.wrapping_add(1);
    }

    emit_transfer(&sink, &panel_id, tid, peer, "rrq", &filename, total_bytes, transferred, true, true, None, started_at);
    emit_log(
        &sink,
        &panel_id,
        format!("RRQ 完成 {filename} -> {peer} ({transferred} B, blksize={blksize})"),
    );
}

async fn handle_wrq(
    bind_ip: IpAddr,
    peer: SocketAddr,
    root: &Path,
    req: ParsedRequest,
    sink: Arc<dyn EventSink>,
    panel_id: String,
) {
    let tid = next_transfer_id();
    let started_at = now_ms();
    let filename = req.filename.clone();

    let sock = match bind_transfer_socket(bind_ip).await {
        Ok(s) => s,
        Err(e) => {
            emit_log(&sink, &panel_id, format!("WRQ {filename} 失败: 绑定数据端口失败: {e}"));
            return;
        }
    };

    let path = match TftpService::safe_resolve_path(root, &filename) {
        Ok(p) => p,
        Err(e) => {
            let msg = e.to_string();
            send_tftp_error(&sock, peer, 2, &msg).await;
            emit_transfer(&sink, &panel_id, tid, peer, "wrq", &filename, 0, 0, true, false, Some(msg.clone()), started_at);
            emit_log(&sink, &panel_id, format!("WRQ {filename} <- {peer} 被拒绝: {msg}"));
            return;
        }
    };

    if let Some(parent) = path.parent() {
        if let Err(e) = tokio::fs::create_dir_all(parent).await {
            let msg = format!("创建目标目录失败: {e}");
            send_tftp_error(&sock, peer, 2, &msg).await;
            emit_transfer(&sink, &panel_id, tid, peer, "wrq", &filename, 0, 0, true, false, Some(msg.clone()), started_at);
            emit_log(&sink, &panel_id, format!("WRQ {filename} <- {peer} 失败: {msg}"));
            return;
        }
    }

    let tmp_path = path.with_extension(format!("devkit_tftp_{tid}.part"));
    let mut file = match tokio::fs::File::create(&tmp_path).await {
        Ok(f) => f,
        Err(e) => {
            let msg = format!("创建目标文件失败: {e}");
            send_tftp_error(&sock, peer, 2, &msg).await;
            emit_transfer(&sink, &panel_id, tid, peer, "wrq", &filename, 0, 0, true, false, Some(msg.clone()), started_at);
            emit_log(&sink, &panel_id, format!("WRQ {filename} <- {peer} 失败: {msg}"));
            return;
        }
    };

    let blksize = req.req_blksize.unwrap_or(DEFAULT_BLKSIZE);
    let timeout = Duration::from_secs(req.req_timeout.unwrap_or(DEFAULT_TIMEOUT_SECS));
    let total_bytes = req.req_tsize.unwrap_or(0);

    let mut oack_opts: Vec<(&str, String)> = Vec::new();
    if req.req_blksize.is_some() {
        oack_opts.push(("blksize", blksize.to_string()));
    }
    if req.req_timeout.is_some() {
        oack_opts.push(("timeout", timeout.as_secs().to_string()));
    }
    if let Some(ts) = req.req_tsize {
        oack_opts.push(("tsize", ts.to_string()));
    }

    // RFC 2347: WRQ 若带扩展选项，用 OACK 代替 ACK(0)
    let mut last_ack_pkt = if !oack_opts.is_empty() {
        build_oack_packet(&oack_opts)
    } else {
        let mut ack0 = Vec::with_capacity(4);
        ack0.extend_from_slice(&OP_ACK.to_be_bytes());
        ack0.extend_from_slice(&0u16.to_be_bytes());
        ack0
    };

    emit_transfer(&sink, &panel_id, tid, peer, "wrq", &filename, total_bytes, 0, false, true, None, started_at);
    emit_log(
        &sink,
        &panel_id,
        format!("WRQ 开始 {filename} <- {peer} (blksize={blksize})"),
    );

    if let Err(e) = sock.send_to(&last_ack_pkt, peer).await {
        let _ = tokio::fs::remove_file(&tmp_path).await;
        let msg = format!("发送初始确认失败: {e}");
        emit_transfer(&sink, &panel_id, tid, peer, "wrq", &filename, total_bytes, 0, true, false, Some(msg.clone()), started_at);
        emit_log(&sink, &panel_id, format!("WRQ {filename} <- {peer} 失败: {msg}"));
        return;
    }

    let mut buf = vec![0u8; 4 + blksize + 64];
    let mut expected_block: u16 = 1;
    let mut transferred: u64 = 0;
    let mut pending_cr = false;
    let mut last_progress_emit = Instant::now();

    let result: Result<()> = async {
        loop {
            let mut received_n = None;
            for attempt in 0..=MAX_RETRIES {
                if let Some(n) = recv_from_peer(&sock, peer, &mut buf, timeout).await? {
                    received_n = Some(n);
                    break;
                }
                if attempt == MAX_RETRIES {
                    return Err(anyhow!(
                        "等待客户端 DATA({expected_block}) 超时（重试 {MAX_RETRIES} 次）"
                    ));
                }
                // 超时重发上一次的 ACK / OACK
                sock.send_to(&last_ack_pkt, peer).await?;
            }
            let n = received_n.unwrap();
            if n < 4 {
                continue;
            }
            let op = u16::from_be_bytes([buf[0], buf[1]]);
            match op {
                OP_DATA => {
                    let blk = u16::from_be_bytes([buf[2], buf[3]]);
                    let payload = &buf[4..n];
                    if blk == expected_block {
                        if req.mode == TransferMode::Netascii {
                            let decoded = decode_netascii_chunk(payload, &mut pending_cr);
                            file.write_all(&decoded).await?;
                            transferred += decoded.len() as u64;
                        } else {
                            file.write_all(payload).await?;
                            transferred += payload.len() as u64;
                        }

                        last_ack_pkt.clear();
                        last_ack_pkt.extend_from_slice(&OP_ACK.to_be_bytes());
                        last_ack_pkt.extend_from_slice(&blk.to_be_bytes());
                        sock.send_to(&last_ack_pkt, peer).await?;

                        if last_progress_emit.elapsed() >= Duration::from_millis(150) {
                            emit_transfer(
                                &sink,
                                &panel_id,
                                tid,
                                peer,
                                "wrq",
                                &filename,
                                total_bytes,
                                transferred,
                                false,
                                true,
                                None,
                                started_at,
                            );
                            last_progress_emit = Instant::now();
                        }

                        if payload.len() < blksize {
                            if pending_cr {
                                file.write_all(b"\r").await?;
                                transferred += 1;
                            }
                            break;
                        }
                        expected_block = expected_block.wrapping_add(1);
                    } else if blk == expected_block.wrapping_sub(1) {
                        // 对端没收到上次 ACK 而重传了上一块：只重发 ACK，不重复写入
                        sock.send_to(&last_ack_pkt, peer).await?;
                    }
                }
                OP_ERROR => {
                    let (code, msg) = parse_error_packet(&buf[..n]);
                    return Err(anyhow!("客户端返回错误 ({code}): {msg}"));
                }
                _ => {}
            }
        }
        file.flush().await?;
        drop(file);
        if path.exists() {
            let _ = tokio::fs::remove_file(&path).await;
        }
        tokio::fs::rename(&tmp_path, &path).await?;
        Ok(())
    }
    .await;

    match result {
        Ok(()) => {
            emit_transfer(
                &sink,
                &panel_id,
                tid,
                peer,
                "wrq",
                &filename,
                transferred,
                transferred,
                true,
                true,
                None,
                started_at,
            );
            emit_log(
                &sink,
                &panel_id,
                format!("WRQ 完成 {filename} <- {peer} ({transferred} B, blksize={blksize})"),
            );
        }
        Err(e) => {
            let _ = tokio::fs::remove_file(&tmp_path).await;
            let msg = e.to_string();
            emit_transfer(
                &sink,
                &panel_id,
                tid,
                peer,
                "wrq",
                &filename,
                total_bytes,
                transferred,
                true,
                false,
                Some(msg.clone()),
                started_at,
            );
            emit_log(&sink, &panel_id, format!("WRQ {filename} <- {peer} 失败: {msg}"));
        }
    }
}

#[cfg(target_os = "windows")]
fn check_windows_firewall_status() -> Value {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    let exe = match std::env::current_exe() {
        Ok(p) => p.to_string_lossy().into_owned(),
        Err(_) => return json!({ "supported": true, "blocked": false, "allowed": false, "exe": "" }),
    };
    let ps_script = format!(
        "$exe = {}; \
         $rules = Get-NetFirewallApplicationFilter -ErrorAction SilentlyContinue | Where-Object {{ $_.Program -ieq $exe }} | Get-NetFirewallRule -ErrorAction SilentlyContinue | Where-Object {{ $_.Direction -eq 'Inbound' -and $_.Enabled -eq 'True' }}; \
         $blocked = @($rules | Where-Object {{ $_.Action -eq 'Block' }}).Count; \
         $allowed = @($rules | Where-Object {{ $_.Action -eq 'Allow' }}).Count; \
         Write-Output \"$blocked,$allowed\"",
        serde_json::to_string(&exe).unwrap_or_else(|_| "\"\"".into())
    );
    let out = std::process::Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", &ps_script])
        .creation_flags(CREATE_NO_WINDOW)
        .output();
    if let Ok(o) = out {
        let s = String::from_utf8_lossy(&o.stdout);
        let parts: Vec<&str> = s.trim().split(',').collect();
        if parts.len() == 2 {
            let blocked = parts[0].trim().parse::<u32>().unwrap_or(0) > 0;
            let allowed = parts[1].trim().parse::<u32>().unwrap_or(0) > 0;
            return json!({
                "supported": true,
                "blocked": blocked,
                "allowed": allowed,
                "exe": exe
            });
        }
    }
    json!({ "supported": true, "blocked": false, "allowed": false, "exe": exe })
}

#[cfg(not(target_os = "windows"))]
fn check_windows_firewall_status() -> Value {
    json!({ "supported": false, "blocked": false, "allowed": true, "exe": "" })
}

#[cfg(target_os = "windows")]
fn allow_windows_firewall() -> Result<Value> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    let exe = std::env::current_exe()?.to_string_lossy().into_owned();
    let escaped = exe.replace('\'', "''");
    // 通过标准 UAC 提权执行 netsh/PowerShell，移除本程序冲突的入站拦截规则并放行 DevKit-TFTP
    let inner = format!(
        "$exe = '{escaped}'; \
         Get-NetFirewallRule -Direction Inbound -ErrorAction SilentlyContinue | Where-Object {{ \
             $_.Action -eq 'Block' -and (($_ | Get-NetFirewallApplicationFilter).Program -ieq $exe) \
         }} | Remove-NetFirewallRule -ErrorAction SilentlyContinue; \
         netsh advfirewall firewall delete rule name=\"DevKit-TFTP\" | Out-Null; \
         netsh advfirewall firewall add rule name=\"DevKit-TFTP\" dir=in action=allow program=\"$exe\" enable=yes profile=any | Out-Null"
    );
    let inner_escaped = inner.replace('\'', "''");
    let launch = format!(
        "Start-Process powershell -Verb RunAs -Wait -WindowStyle Hidden -ArgumentList '-NoProfile','-Command','{inner_escaped}'"
    );
    let status = std::process::Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", &launch])
        .creation_flags(CREATE_NO_WINDOW)
        .status()?;
    if !status.success() {
        return Err(anyhow!("未完成管理员授权或防火墙配置被取消"));
    }
    Ok(check_windows_firewall_status())
}

#[cfg(not(target_os = "windows"))]
fn allow_windows_firewall() -> Result<Value> {
    Ok(json!({ "supported": false, "blocked": false, "allowed": true }))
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
                "list-ips" => {
                    let ips = crate::net_ifaces::list_local_ipv4();
                    Ok(json!({ "ips": ips }))
                }
                "firewall:status" => {
                    let st = tokio::task::spawn_blocking(check_windows_firewall_status).await?;
                    Ok(st)
                }
                "firewall:allow" => {
                    match tokio::task::spawn_blocking(allow_windows_firewall).await? {
                        Ok(st) => Ok(json!({ "ok": true, "status": st })),
                        Err(e) => Ok(json!({ "ok": false, "error": e.to_string() })),
                    }
                }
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
    use std::sync::Mutex as StdMutex;

    struct CaptureSink(Arc<StdMutex<Vec<ToolEvent>>>);
    impl EventSink for CaptureSink {
        fn emit(&self, event: ToolEvent) {
            self.0.lock().unwrap().push(event);
        }
    }

    #[tokio::test]
    async fn serves_rrq_and_blocks_path_traversal() {
        let dir = std::env::temp_dir().join(format!("devkit_tftp_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("boot.bin"), b"firmware-payload-123").unwrap();

        assert!(TftpService::safe_resolve_path(&dir, "../etc/passwd").is_err());
        assert!(TftpService::safe_resolve_path(&dir, "C:\\Windows\\win.ini").is_err());
        assert!(TftpService::safe_resolve_path(&dir, "firmware..v2.bin").is_ok());

        let events = Arc::new(StdMutex::new(Vec::new()));
        let store = Arc::new(ConfigStore::new(dir.join("cfg.json")));
        let svc = TftpService::new(
            Arc::new(CaptureSink(events.clone())),
            store,
            Arc::new(crate::NoopHostUiBridge),
        );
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
        let (n, tid_peer) = tokio::time::timeout(Duration::from_secs(3), client.recv_from(&mut buf))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(u16::from_be_bytes([buf[0], buf[1]]), OP_DATA);
        assert_eq!(&buf[4..n], b"firmware-payload-123");

        let mut ack = [0u8; 4];
        ack[0..2].copy_from_slice(&OP_ACK.to_be_bytes());
        ack[2..4].copy_from_slice(&1u16.to_be_bytes());
        client.send_to(&ack, tid_peer).await.unwrap();

        tokio::time::sleep(Duration::from_millis(80)).await;
        {
            let evs = events.lock().unwrap();
            assert!(evs.iter().any(|e| {
                e.event_type == "transfer"
                    && e.payload["dir"] == "rrq"
                    && e.payload["done"] == true
                    && e.payload["ok"] == true
            }));
        }

        svc.dispose("*").await.unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn negotiates_oack_blksize_tsize_for_rrq_and_wrq_with_duplicates() {
        let dir = std::env::temp_dir().join(format!("devkit_tftp_oack_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let payload_data: Vec<u8> = (0..3200u32).map(|i| (i % 251) as u8).collect();
        std::fs::write(dir.join("fw.img"), &payload_data).unwrap();

        let events = Arc::new(StdMutex::new(Vec::new()));
        let store = Arc::new(ConfigStore::new(dir.join("cfg.json")));
        let svc = TftpService::new(
            Arc::new(CaptureSink(events.clone())),
            store,
            Arc::new(crate::NoopHostUiBridge),
        );
        let started = svc
            .invoke(
                "t2",
                "start",
                json!({ "host": "127.0.0.1", "port": 0, "rootDir": dir.to_string_lossy() }),
            )
            .await
            .unwrap();
        let addr = started["localAddr"].as_str().unwrap();

        // 1) RRQ with blksize=1468 & tsize=0
        let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let mut rrq = Vec::new();
        rrq.extend_from_slice(&OP_RRQ.to_be_bytes());
        rrq.extend_from_slice(b"fw.img\x00octet\x00blksize\x001468\x00tsize\x000\x00");
        client.send_to(&rrq, addr).await.unwrap();

        let mut buf = vec![0u8; 2048];
        let (n, tid_peer) = tokio::time::timeout(Duration::from_secs(3), client.recv_from(&mut buf))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(u16::from_be_bytes([buf[0], buf[1]]), OP_OACK);
        let oack_text = String::from_utf8_lossy(&buf[2..n]);
        assert!(oack_text.contains("blksize\x001468\x00"));
        assert!(oack_text.contains("tsize\x003200\x00"));

        // Send ACK(0) to start DATA blocks
        let mut ack = [0u8; 4];
        ack[0..2].copy_from_slice(&OP_ACK.to_be_bytes());
        ack[2..4].copy_from_slice(&0u16.to_be_bytes());
        client.send_to(&ack, tid_peer).await.unwrap();

        let mut received = Vec::new();
        let mut expected_blk = 1u16;
        loop {
            let (n, _) = tokio::time::timeout(Duration::from_secs(3), client.recv_from(&mut buf))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(u16::from_be_bytes([buf[0], buf[1]]), OP_DATA);
            let blk = u16::from_be_bytes([buf[2], buf[3]]);
            assert_eq!(blk, expected_blk);
            let chunk = &buf[4..n];
            received.extend_from_slice(chunk);

            ack[2..4].copy_from_slice(&blk.to_be_bytes());
            client.send_to(&ack, tid_peer).await.unwrap();
            if chunk.len() < 1468 {
                break;
            }
            expected_blk += 1;
        }
        assert_eq!(received, payload_data);

        // 2) WRQ with blksize=1468 + simulated duplicate DATA(1)
        let client2 = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let mut wrq = Vec::new();
        wrq.extend_from_slice(&OP_WRQ.to_be_bytes());
        wrq.extend_from_slice(b"upload.img\x00octet\x00blksize\x001468\x00tsize\x003200\x00");
        client2.send_to(&wrq, addr).await.unwrap();

        let (n, tid_peer2) = tokio::time::timeout(Duration::from_secs(3), client2.recv_from(&mut buf))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(u16::from_be_bytes([buf[0], buf[1]]), OP_OACK);
        let oack2 = String::from_utf8_lossy(&buf[2..n]);
        assert!(oack2.contains("blksize\x001468\x00"));

        let mut offset = 0usize;
        let mut blk = 1u16;
        while offset <= payload_data.len() {
            let end = (offset + 1468).min(payload_data.len());
            let chunk = &payload_data[offset..end];
            let mut data_pkt = Vec::with_capacity(4 + chunk.len());
            data_pkt.extend_from_slice(&OP_DATA.to_be_bytes());
            data_pkt.extend_from_slice(&blk.to_be_bytes());
            data_pkt.extend_from_slice(chunk);
            client2.send_to(&data_pkt, tid_peer2).await.unwrap();
            let (an, _) = tokio::time::timeout(Duration::from_secs(3), client2.recv_from(&mut buf))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(an, 4);
            assert_eq!(u16::from_be_bytes([buf[0], buf[1]]), OP_ACK);
            assert_eq!(u16::from_be_bytes([buf[2], buf[3]]), blk);

            // Simulate duplicate DATA(1) packet and verify server re-ACKs without corrupting file
            if blk == 1 {
                client2.send_to(&data_pkt, tid_peer2).await.unwrap();
                let (an2, _) = tokio::time::timeout(Duration::from_secs(3), client2.recv_from(&mut buf))
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(an2, 4);
                assert_eq!(u16::from_be_bytes([buf[2], buf[3]]), 1);
            }

            if chunk.len() < 1468 {
                break;
            }
            offset = end;
            blk += 1;
        }

        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(std::fs::read(dir.join("upload.img")).unwrap(), payload_data);

        svc.dispose("*").await.unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
