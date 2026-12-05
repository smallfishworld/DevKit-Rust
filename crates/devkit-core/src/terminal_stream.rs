use serde::{Deserialize, Serialize};
use std::collections::VecDeque;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StreamFrame {
    pub seq: u64,
    pub text: String,
    pub bytes: usize,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OutputWindowStats {
    pub in_flight_bytes: usize,
    pub queued_bytes: usize,
    pub dropped_frames: u64,
    pub skipped: bool,
}

/// 终端显示输出有界 ACK 窗口：防止高频串口/SSH/PTY 输出无限积压撑爆前端内存
pub struct OutputWindow {
    max_in_flight_bytes: usize,
    max_queued_bytes: usize,
    next_seq: u64,
    in_flight: VecDeque<(u64, usize)>,
    in_flight_bytes: usize,
    queue: VecDeque<StreamFrame>,
    queued_bytes: usize,
    dropped_frames: u64,
}

impl OutputWindow {
    pub fn new(max_in_flight_bytes: usize, max_queued_bytes: usize) -> Self {
        Self {
            max_in_flight_bytes: max_in_flight_bytes.max(1024),
            max_queued_bytes: max_queued_bytes.max(1024),
            next_seq: 1,
            in_flight: VecDeque::new(),
            in_flight_bytes: 0,
            queue: VecDeque::new(),
            queued_bytes: 0,
            dropped_frames: 0,
        }
    }

    pub fn push(&mut self, text: String) -> Vec<StreamFrame> {
        let bytes = text.len();
        let frame = StreamFrame {
            seq: self.next_seq,
            text,
            bytes,
        };
        self.next_seq += 1;

        while self.queued_bytes + bytes > self.max_queued_bytes {
            let Some(old) = self.queue.pop_front() else {
                break;
            };
            self.queued_bytes = self.queued_bytes.saturating_sub(old.bytes);
            self.dropped_frames += 1;
        }
        self.queued_bytes += frame.bytes;
        self.queue.push_back(frame);
        self.drain_ready()
    }

    pub fn ack(&mut self, ack_seq: u64) -> Vec<StreamFrame> {
        while let Some(&(seq, bytes)) = self.in_flight.front() {
            if seq <= ack_seq {
                self.in_flight.pop_front();
                self.in_flight_bytes = self.in_flight_bytes.saturating_sub(bytes);
            } else {
                break;
            }
        }
        self.drain_ready()
    }

    pub fn clear(&mut self) {
        self.queue.clear();
        self.queued_bytes = 0;
        self.in_flight.clear();
        self.in_flight_bytes = 0;
        self.dropped_frames = 0;
    }

    pub fn stats(&self) -> OutputWindowStats {
        OutputWindowStats {
            in_flight_bytes: self.in_flight_bytes,
            queued_bytes: self.queued_bytes,
            dropped_frames: self.dropped_frames,
            skipped: self.dropped_frames > 0,
        }
    }

    fn drain_ready(&mut self) -> Vec<StreamFrame> {
        let mut out = Vec::new();
        while let Some(front) = self.queue.front() {
            if !self.in_flight.is_empty() && self.in_flight_bytes + front.bytes > self.max_in_flight_bytes {
                break;
            }
            let frame = self.queue.pop_front().unwrap();
            self.queued_bytes = self.queued_bytes.saturating_sub(frame.bytes);
            self.in_flight_bytes += frame.bytes;
            self.in_flight.push_back((frame.seq, frame.bytes));
            out.push(frame);
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enforces_ack_backpressure_and_drops_oldest_on_queue_overflow() {
        let mut win = OutputWindow::new(1024, 2048);
        let first = win.push("a".repeat(1024));
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].seq, 1);

        // in-flight 已满，后续入队并触发丢旧保护
        assert!(win.push("b".repeat(1200)).is_empty());
        assert!(win.push("c".repeat(1200)).is_empty());
        assert!(win.stats().skipped);
        assert_eq!(win.stats().dropped_frames, 1);

        // ACK 后释放窗口并下发最新帧
        let next = win.ack(1);
        assert_eq!(next.len(), 1);
        assert_eq!(next[0].seq, 3);
    }
}
