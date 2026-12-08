use anyhow::{anyhow, Result};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::broadcast;

pub const MAX_HOLD_BYTES: usize = 1_048_576;
pub const MAX_HOLD_DURATION: Duration = Duration::from_secs(300);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Transport {
    Serial,
    Ssh,
    Net,
    Pty,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SessionKey {
    pub transport: Transport,
    pub panel_id: String,
}

#[derive(Debug, Clone)]
pub struct StreamDataEvent {
    pub transport: Transport,
    pub panel_id: String,
    pub connection_id: u64,
    pub text: String,
    pub bytes: Vec<u8>,
    pub received_at: u64,
}

#[derive(Debug, Clone)]
pub struct StreamDisconnectEvent {
    pub transport: Transport,
    pub panel_id: String,
    pub connection_id: u64,
}

pub type TransportWriteFn = Arc<dyn Fn(Vec<u8>, bool) -> Result<()> + Send + Sync>;
pub type TransportSecretFn = Arc<dyn Fn(String) + Send + Sync>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamLease {
    pub lease_id: String,
    pub owner_id: String,
    pub key: SessionKey,
    pub connection_id: u64,
}

struct HeldInput {
    lease_id: String,
    owner_id: String,
    started_at: Instant,
    max_bytes: usize,
    max_duration: Duration,
    chunks: Vec<Vec<u8>>,
    total_bytes: usize,
}

struct SessionState {
    connection_id: u64,
    connected: bool,
    exclusive: Option<StreamLease>,
    held_input: Option<HeldInput>,
    subscribers: HashMap<String, u64>,
    write_fn: Option<TransportWriteFn>,
    secret_fn: Option<TransportSecretFn>,
}

/// 跨传输流会话桥接与连接代际租约仲裁器
pub struct StreamHub {
    sessions: HashMap<SessionKey, SessionState>,
    next_lease_seq: u64,
    rx_tx: broadcast::Sender<StreamDataEvent>,
    disconnect_tx: broadcast::Sender<StreamDisconnectEvent>,
}

impl Default for StreamHub {
    fn default() -> Self {
        let (rx_tx, _) = broadcast::channel(512);
        let (disconnect_tx, _) = broadcast::channel(128);
        Self {
            sessions: HashMap::new(),
            next_lease_seq: 0,
            rx_tx,
            disconnect_tx,
        }
    }
}

impl StreamHub {
    pub fn new() -> Self {
        Self::default()
    }

    /// 供传输层 RX 线程缓存的零锁广播发送端（绝不在 RX 热路径争抢 StreamHub 锁）
    pub fn rx_publisher(&self) -> broadcast::Sender<StreamDataEvent> {
        self.rx_tx.clone()
    }

    pub fn subscribe_rx(&self) -> broadcast::Receiver<StreamDataEvent> {
        self.rx_tx.subscribe()
    }

    pub fn subscribe_disconnects(&self) -> broadcast::Receiver<StreamDisconnectEvent> {
        self.disconnect_tx.subscribe()
    }

    pub fn publish_rx(&self, event: StreamDataEvent) {
        let _ = self.rx_tx.send(event);
    }

    /// 每次打开/重连会话时递增连接代际，自动失效全部旧租约、旧订阅与暂存扣留输入
    pub fn on_connected(&mut self, transport: Transport, panel_id: &str) -> u64 {
        self.register_session(transport, panel_id, None, None)
    }

    /// 注册活跃传输会话并绑定底层写函数与可选脱敏回调
    pub fn register_session(
        &mut self,
        transport: Transport,
        panel_id: &str,
        write_fn: Option<TransportWriteFn>,
        secret_fn: Option<TransportSecretFn>,
    ) -> u64 {
        let key = SessionKey {
            transport,
            panel_id: panel_id.to_string(),
        };
        let entry = self.sessions.entry(key).or_insert_with(|| SessionState {
            connection_id: 0,
            connected: false,
            exclusive: None,
            held_input: None,
            subscribers: HashMap::new(),
            write_fn: None,
            secret_fn: None,
        });
        entry.connection_id += 1;
        entry.connected = true;
        entry.exclusive = None;
        entry.held_input = None;
        entry.subscribers.clear();
        entry.write_fn = write_fn;
        entry.secret_fn = secret_fn;
        entry.connection_id
    }

    pub fn active_connection_id(&self, transport: Transport, panel_id: &str) -> Option<u64> {
        let key = SessionKey {
            transport,
            panel_id: panel_id.to_string(),
        };
        self.sessions
            .get(&key)
            .filter(|s| s.connected)
            .map(|s| s.connection_id)
    }

    pub fn on_disconnected(&mut self, transport: Transport, panel_id: &str) {
        let key = SessionKey {
            transport,
            panel_id: panel_id.to_string(),
        };
        if let Some(s) = self.sessions.get_mut(&key) {
            let old_conn = s.connection_id;
            s.connection_id += 1;
            s.connected = false;
            s.exclusive = None;
            s.held_input = None;
            s.subscribers.clear();
            s.write_fn = None;
            s.secret_fn = None;
            let _ = self.disconnect_tx.send(StreamDisconnectEvent {
                transport,
                panel_id: panel_id.to_string(),
                connection_id: old_conn,
            });
        }
    }

    pub fn write_to_session(
        &self,
        transport: Transport,
        panel_id: &str,
        connection_id: u64,
        lease_id: Option<&str>,
        bytes: Vec<u8>,
        secret: bool,
    ) -> Result<()> {
        self.validate_write(transport, panel_id, connection_id, lease_id)?;
        let key = SessionKey {
            transport,
            panel_id: panel_id.to_string(),
        };
        let state = self
            .sessions
            .get(&key)
            .ok_or_else(|| anyhow!("会话不存在"))?;
        if secret {
            if let Some(secret_fn) = &state.secret_fn {
                let text = String::from_utf8_lossy(&bytes);
                let trimmed = text.trim_matches(|c| c == '\r' || c == '\n');
                if !trimmed.is_empty() {
                    secret_fn(trimmed.to_string());
                }
            }
        }
        let write_fn = state
            .write_fn
            .as_ref()
            .ok_or_else(|| anyhow!("当前传输会话未注册写入通道"))?;
        write_fn(bytes, secret)
    }

    pub fn subscribe(
        &mut self,
        transport: Transport,
        panel_id: &str,
        connection_id: u64,
        subscriber_id: &str,
        capabilities: &HashSet<String>,
    ) -> Result<()> {
        if !capabilities.contains("stream.read") {
            return Err(anyhow!("插件未声明 stream.read 能力，拒绝订阅"));
        }
        let key = SessionKey {
            transport,
            panel_id: panel_id.to_string(),
        };
        let state = self
            .sessions
            .get_mut(&key)
            .ok_or_else(|| anyhow!("会话未建立"))?;
        if !state.connected || state.connection_id != connection_id {
            return Err(anyhow!("连接代际已失效，拒绝订阅"));
        }
        state
            .subscribers
            .insert(subscriber_id.to_string(), connection_id);
        Ok(())
    }

    pub fn acquire_exclusive(
        &mut self,
        transport: Transport,
        panel_id: &str,
        connection_id: u64,
        owner_id: &str,
        capabilities: &HashSet<String>,
    ) -> Result<StreamLease> {
        if !capabilities.contains("stream.exclusive") || !capabilities.contains("stream.write") {
            return Err(anyhow!("插件须同时声明 stream.exclusive 与 stream.write 才能获取独占租约"));
        }
        let key = SessionKey {
            transport,
            panel_id: panel_id.to_string(),
        };
        let state = self
            .sessions
            .get_mut(&key)
            .ok_or_else(|| anyhow!("会话未建立"))?;
        if !state.connected || state.connection_id != connection_id {
            return Err(anyhow!("连接代际已变化，无法获取租约"));
        }
        if let Some(existing) = &state.exclusive {
            if existing.owner_id != owner_id {
                return Err(anyhow!("当前会话已被其他插件独占"));
            }
            return Ok(existing.clone());
        }
        self.next_lease_seq += 1;
        let lease = StreamLease {
            lease_id: format!("lease-{}", self.next_lease_seq),
            owner_id: owner_id.to_string(),
            key: key.clone(),
            connection_id,
        };
        state.exclusive = Some(lease.clone());
        Ok(lease)
    }

    pub fn validate_write(
        &self,
        transport: Transport,
        panel_id: &str,
        connection_id: u64,
        lease_id: Option<&str>,
    ) -> Result<()> {
        let key = SessionKey {
            transport,
            panel_id: panel_id.to_string(),
        };
        let state = self
            .sessions
            .get(&key)
            .ok_or_else(|| anyhow!("会话不存在"))?;
        if !state.connected || state.connection_id != connection_id {
            return Err(anyhow!("旧连接代际写入被拦截"));
        }
        if let Some(exclusive) = &state.exclusive {
            if lease_id != Some(exclusive.lease_id.as_str()) {
                return Err(anyhow!("会话处于独占租约期间，拒绝非租约写入"));
            }
        }
        Ok(())
    }

    pub fn release_exclusive(&mut self, lease: &StreamLease) {
        if let Some(state) = self.sessions.get_mut(&lease.key) {
            if state
                .exclusive
                .as_ref()
                .is_some_and(|cur| cur.lease_id == lease.lease_id)
            {
                state.exclusive = None;
                state.held_input = None;
            }
        }
    }

    pub fn release_exclusive_by_id(&mut self, transport: Transport, panel_id: &str, lease_id: &str) {
        let key = SessionKey {
            transport,
            panel_id: panel_id.to_string(),
        };
        if let Some(state) = self.sessions.get_mut(&key) {
            if state
                .exclusive
                .as_ref()
                .is_some_and(|cur| cur.lease_id == lease_id)
            {
                state.exclusive = None;
            }
        }
    }

    /// 串口专属：在独占租约期间开启有界用户输入扣留
    pub fn begin_hold_input(&mut self, lease: &StreamLease) -> Result<()> {
        if lease.key.transport != Transport::Serial {
            return Err(anyhow!("仅串口传输支持用户输入扣留"));
        }
        let state = self
            .sessions
            .get_mut(&lease.key)
            .ok_or_else(|| anyhow!("会话不存在"))?;
        if state.connection_id != lease.connection_id
            || state
                .exclusive
                .as_ref()
                .is_none_or(|cur| cur.lease_id != lease.lease_id)
        {
            return Err(anyhow!("独占租约已失效，无法开启输入扣留"));
        }
        state.held_input = Some(HeldInput {
            lease_id: lease.lease_id.clone(),
            owner_id: lease.owner_id.clone(),
            started_at: Instant::now(),
            max_bytes: MAX_HOLD_BYTES,
            max_duration: MAX_HOLD_DURATION,
            chunks: Vec::new(),
            total_bytes: 0,
        });
        Ok(())
    }

    /// 插件按会话开启有界用户输入扣留（支持在获取独占租约前预扣留，如 serial-url-relay 触发词）
    pub fn begin_session_hold(
        &mut self,
        transport: Transport,
        panel_id: &str,
        connection_id: u64,
        owner_id: &str,
        max_bytes: usize,
        max_ms: u64,
    ) -> Result<()> {
        if transport != Transport::Serial {
            return Err(anyhow!("仅串口传输支持用户输入扣留"));
        }
        let key = SessionKey {
            transport,
            panel_id: panel_id.to_string(),
        };
        let state = self
            .sessions
            .get_mut(&key)
            .ok_or_else(|| anyhow!("会话不存在"))?;
        if !state.connected || state.connection_id != connection_id {
            return Err(anyhow!("会话连接已变化，无法开启输入扣留"));
        }
        if let Some(existing) = &state.held_input {
            if existing.owner_id != owner_id {
                return Err(anyhow!("当前串口输入已被其他插件扣留"));
            }
            return Ok(());
        }
        state.held_input = Some(HeldInput {
            lease_id: String::new(),
            owner_id: owner_id.to_string(),
            started_at: Instant::now(),
            max_bytes: max_bytes.clamp(256, MAX_HOLD_BYTES),
            max_duration: Duration::from_millis(max_ms.clamp(1_000, 300_000)),
            chunks: Vec::new(),
            total_bytes: 0,
        });
        Ok(())
    }

    pub fn release_session_hold(
        &mut self,
        transport: Transport,
        panel_id: &str,
        connection_id: u64,
        owner_id: &str,
        replay: bool,
    ) -> Result<()> {
        let key = SessionKey {
            transport,
            panel_id: panel_id.to_string(),
        };
        let Some(state) = self.sessions.get_mut(&key) else {
            return Ok(());
        };
        if state.connection_id != connection_id {
            state.held_input = None;
            return Ok(());
        }
        let should_take = state
            .held_input
            .as_ref()
            .is_some_and(|h| h.owner_id == owner_id);
        if !should_take {
            return Ok(());
        }
        let Some(held) = state.held_input.take() else {
            return Ok(());
        };
        if replay && !held.chunks.is_empty() {
            if let Some(write_fn) = state.write_fn.clone() {
                for chunk in held.chunks {
                    let _ = write_fn(chunk, false);
                }
            }
        }
        Ok(())
    }

    pub fn push_held_input(&mut self, panel_id: &str, data: Vec<u8>) -> Result<bool> {
        let key = SessionKey {
            transport: Transport::Serial,
            panel_id: panel_id.to_string(),
        };
        let Some(state) = self.sessions.get_mut(&key) else {
            return Ok(false);
        };
        let Some(held) = state.held_input.as_mut() else {
            return Ok(false);
        };
        if held.started_at.elapsed() > held.max_duration
            || held.total_bytes + data.len() > held.max_bytes
        {
            state.held_input = None;
            return Err(anyhow!("输入扣留超出上限，已丢弃暂存数据"));
        }
        held.total_bytes += data.len();
        held.chunks.push(data);
        Ok(true)
    }

    pub fn flush_held_input(&mut self, lease: &StreamLease) -> Result<Vec<Vec<u8>>> {
        let state = self
            .sessions
            .get_mut(&lease.key)
            .ok_or_else(|| anyhow!("会话不存在"))?;
        if state.connection_id != lease.connection_id {
            state.held_input = None;
            return Err(anyhow!("连接代际变化，已丢弃暂存输入"));
        }
        let Some(held) = state.held_input.take() else {
            return Ok(Vec::new());
        };
        if held.lease_id != lease.lease_id {
            return Err(anyhow!("非同一独占租约，拒绝补发"));
        }
        Ok(held.chunks)
    }

    pub fn cleanup_owner(&mut self, transport: Transport, panel_id: &str, owner_id: &str) {
        let key = SessionKey {
            transport,
            panel_id: panel_id.to_string(),
        };
        if let Some(state) = self.sessions.get_mut(&key) {
            if state
                .exclusive
                .as_ref()
                .is_some_and(|l| l.owner_id == owner_id)
            {
                state.exclusive = None;
            }
            if state
                .held_input
                .as_ref()
                .is_some_and(|h| h.owner_id == owner_id)
            {
                state.held_input = None;
            }
            state.subscribers.remove(owner_id);
        }
    }
}

/// 跨批秘密值脱敏器：防止通过秘密选项发送的口令在立即、跨批或延迟回显中泄露到日志与无关订阅
#[derive(Default)]
pub struct SecretRedactor {
    secrets: Vec<String>,
    tail: String,
}

impl SecretRedactor {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register_secret(&mut self, secret: impl Into<String>) {
        let s = secret.into();
        if !s.is_empty() && !self.secrets.contains(&s) {
            self.secrets.push(s);
        }
    }

    pub fn redact_chunk(&mut self, chunk: &str) -> String {
        if self.secrets.is_empty() {
            return chunk.to_string();
        }
        let mut combined = String::with_capacity(self.tail.len() + chunk.len());
        combined.push_str(&self.tail);
        combined.push_str(chunk);
        self.tail.clear();

        for secret in &self.secrets {
            combined = combined.replace(secret, "[REDACTED]");
        }

        let max_keep = self
            .secrets
            .iter()
            .map(|s| s.len().saturating_sub(1))
            .max()
            .unwrap_or(0);
        if max_keep == 0 || combined.is_empty() {
            return combined;
        }

        // 保留尾部可能构成秘密前缀的最短字符切片，等待下一批拼接
        let mut keep_bytes = 0usize;
        for secret in &self.secrets {
            let max_prefix = secret.len().saturating_sub(1).min(combined.len());
            for len in (1..=max_prefix).rev() {
                if combined.is_char_boundary(combined.len() - len)
                    && secret.starts_with(&combined[combined.len() - len..])
                {
                    keep_bytes = keep_bytes.max(len);
                    break;
                }
            }
        }

        let emit_len = combined.len() - keep_bytes;
        self.tail.push_str(&combined[emit_len..]);
        combined[..emit_len].to_string()
    }

    pub fn flush(&mut self) -> String {
        std::mem::take(&mut self.tail)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enforces_generation_fencing_and_serial_input_hold() {
        let mut hub = StreamHub::new();
        let gen1 = hub.on_connected(Transport::Serial, "p1");
        let caps: HashSet<String> = ["stream.read", "stream.write", "stream.exclusive"]
            .into_iter()
            .map(String::from)
            .collect();

        let lease = hub
            .acquire_exclusive(Transport::Serial, "p1", gen1, "plugin-a", &caps)
            .unwrap();
        assert!(hub.validate_write(Transport::Serial, "p1", gen1, None).is_err());
        assert!(hub
            .validate_write(Transport::Serial, "p1", gen1, Some(&lease.lease_id))
            .is_ok());

        hub.begin_hold_input(&lease).unwrap();
        assert!(hub.push_held_input("p1", b"ls\n".to_vec()).unwrap());
        assert!(hub.push_held_input("p1", b"pwd\n".to_vec()).unwrap());
        let flushed = hub.flush_held_input(&lease).unwrap();
        assert_eq!(flushed, vec![b"ls\n".to_vec(), b"pwd\n".to_vec()]);

        // 重连后旧代际租约立即被拦截
        let gen2 = hub.on_connected(Transport::Serial, "p1");
        assert!(gen2 > gen1);
        assert!(hub
            .validate_write(Transport::Serial, "p1", gen1, Some(&lease.lease_id))
            .is_err());
    }

    #[test]
    fn redacts_secret_across_split_chunks() {
        let mut redactor = SecretRedactor::new();
        redactor.register_secret("S3cr3tPass");

        let out1 = redactor.redact_chunk("Password: S3cr3");
        let out2 = redactor.redact_chunk("tPass\r\nWelcome");
        let out3 = redactor.flush();
        let full = format!("{out1}{out2}{out3}");
        assert!(!full.contains("S3cr3tPass"));
        assert_eq!(full, "Password: [REDACTED]\r\nWelcome");
    }
}
