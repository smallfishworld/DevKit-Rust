use crate::HostUiBridge;
use anyhow::Result;
use devkit_core::log_index::IndexedLogFile;
use devkit_core::logtext::{clean_log_body, split_terminal_lines};
use serde_json::{json, Value};
use std::fs::{self, File, OpenOptions};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc as std_mpsc;
use std::time::{SystemTime, UNIX_EPOCH};

const PAGE_LIMIT: usize = 200;
const SCAN_LIMIT: usize = 4000;
const LOG_BUF_CAPACITY: usize = 64 * 1024;
const LOG_DRAIN_BATCH: usize = 64;

enum LogMsg {
    SerialChunk { text: String, rx_ts: String },
    TerminalChunk { text: String, ts_ms: u128 },
    RawLine(String),
    Flush(std_mpsc::SyncSender<()>),
}

/// 终端会话后台异步缓冲日志写入器：
/// 将正则清洗、跨批断行拼接与磁盘写盘全部卸载到独立后台线程（64KB BufWriter），
/// 使串口 / PTY / SSH 热路径零阻塞、零正则开销、零磁盘 syscall。
#[derive(Clone)]
pub struct SessionLogWriter {
    tx: std_mpsc::Sender<LogMsg>,
}

fn format_host_ts() -> String {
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

impl SessionLogWriter {
    pub fn spawn(file: File) -> Self {
        let (tx, rx) = std_mpsc::channel::<LogMsg>();
        std::thread::spawn(move || {
            let mut writer = BufWriter::with_capacity(LOG_BUF_CAPACITY, file);
            let mut serial_carry = String::new();

            let handle_msg = |msg: LogMsg,
                              writer: &mut BufWriter<File>,
                              serial_carry: &mut String| {
                match msg {
                    LogMsg::SerialChunk { text, rx_ts } => {
                        let clean = clean_log_body(&text);
                        if !clean.is_empty() {
                            let mut combined =
                                String::with_capacity(serial_carry.len() + clean.len());
                            combined.push_str(serial_carry);
                            combined.push_str(&clean);
                            let (lines, next_carry) = split_terminal_lines(&combined);
                            *serial_carry = next_carry;
                            for line in lines {
                                let _ = writeln!(writer, "{rx_ts} {line}");
                            }
                        }
                    }
                    LogMsg::TerminalChunk { text, ts_ms } => {
                        let clean = clean_log_body(&text);
                        if !clean.is_empty() {
                            for line in clean.lines() {
                                if !line.trim().is_empty() {
                                    let _ = writeln!(writer, "[{ts_ms}] {line}");
                                }
                            }
                        }
                    }
                    LogMsg::RawLine(line) => {
                        let _ = writeln!(writer, "{line}");
                    }
                    LogMsg::Flush(ack) => {
                        let _ = writer.flush();
                        let _ = ack.send(());
                    }
                }
            };

            while let Ok(first) = rx.recv() {
                handle_msg(first, &mut writer, &mut serial_carry);
                let mut drained = 0usize;
                while drained < LOG_DRAIN_BATCH {
                    match rx.try_recv() {
                        Ok(next) => {
                            handle_msg(next, &mut writer, &mut serial_carry);
                            drained += 1;
                        }
                        Err(_) => break,
                    }
                }
                let _ = writer.flush();
            }

            if !serial_carry.trim().is_empty() {
                let _ = writeln!(writer, "{} {}", format_host_ts(), serial_carry);
            }
            let _ = writer.flush();
        });
        Self { tx }
    }

    pub fn push_serial_chunk(&self, text: String, rx_ts: String) {
        if !text.is_empty() {
            let _ = self.tx.send(LogMsg::SerialChunk { text, rx_ts });
        }
    }

    pub fn push_terminal_chunk(&self, text: String) {
        if text.is_empty() {
            return;
        }
        let ts_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0);
        let _ = self.tx.send(LogMsg::TerminalChunk { text, ts_ms });
    }

    pub fn push_raw_line(&self, line: String) {
        let _ = self.tx.send(LogMsg::RawLine(line));
    }

    pub fn push_terminal_marker(&self, line: &str) {
        let ts_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0);
        let _ = self.tx.send(LogMsg::RawLine(format!("[{ts_ms}] {line}")));
    }

    /// 等待后台日志线程把当前已入队的所有内容落盘，保证历史查询/导出立即可见
    pub fn flush_sync(&self) {
        let (ack_tx, ack_rx) = std_mpsc::sync_channel(1);
        if self.tx.send(LogMsg::Flush(ack_tx)).is_ok() {
            let _ = ack_rx.recv();
        }
    }
}

pub fn create_session_log(log_dir: &Path, prefix: &str, panel_id: &str) -> Result<(PathBuf, File)> {
    fs::create_dir_all(log_dir)?;
    let safe_id: String = panel_id
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
        .take(32)
        .collect();
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let path = log_dir.join(format!("{prefix}-{safe_id}-{ts}.log"));
    let file = OpenOptions::new().create(true).append(true).open(&path)?;
    Ok((path, file))
}

pub fn append_log_line(file: &mut File, line: &str) {
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let _ = writeln!(file, "[{ts}] {line}");
    let _ = file.flush();
}

pub fn query_history_page(path: Option<&Path>, offset: usize, query: &str) -> Result<Value> {
    let Some(p) = path else {
        return Ok(json!({
            "path": "",
            "rows": [],
            "size": 0,
            "nextOffset": 0,
            "eof": true
        }));
    };
    if !p.is_file() {
        return Ok(json!({
            "path": p.to_string_lossy(),
            "rows": [],
            "size": 0,
            "nextOffset": 0,
            "eof": true
        }));
    }
    let idx = IndexedLogFile::open(p, "utf8")?;
    let total = idx.total_lines();
    let start = offset.min(total);
    let q_lower = query.trim().to_lowercase();
    let mut rows = Vec::new();
    let mut cursor = start;

    if q_lower.is_empty() {
        let count = PAGE_LIMIT.min(total.saturating_sub(start));
        let lines = idx.read_slice(start, count)?;
        for (i, item) in lines.into_iter().enumerate() {
            rows.push(json!({ "offset": start + i, "text": item.text }));
        }
        cursor = start + count;
    } else {
        let mut scanned = 0usize;
        while cursor < total && rows.len() < PAGE_LIMIT && scanned < SCAN_LIMIT {
            let chunk_len = 512.min(total - cursor).min(SCAN_LIMIT - scanned);
            let lines = idx.read_slice(cursor, chunk_len)?;
            for (i, item) in lines.into_iter().enumerate() {
                let line_no = cursor + i;
                if item.text.to_lowercase().contains(&q_lower) {
                    rows.push(json!({ "offset": line_no, "text": item.text }));
                    if rows.len() >= PAGE_LIMIT {
                        cursor = line_no + 1;
                        break;
                    }
                }
            }
            if rows.len() < PAGE_LIMIT {
                cursor += chunk_len;
            }
            scanned += chunk_len;
        }
    }

    Ok(json!({
        "path": p.to_string_lossy(),
        "rows": rows,
        "size": total,
        "nextOffset": cursor,
        "eof": cursor >= total
    }))
}

pub async fn pick_history_file(ui: &dyn HostUiBridge) -> Option<PathBuf> {
    ui.pick_file(
        "选择终端历史日志文件",
        vec![("Log Files".into(), vec!["log".into(), "txt".into(), "*".into()])],
    )
    .await
    .map(PathBuf::from)
}

pub async fn save_history_file(ui: &dyn HostUiBridge, src: Option<&Path>) -> Result<Value> {
    let Some(src_path) = src else {
        return Ok(json!({ "ok": false, "error": "当前会话暂无可导出的历史日志" }));
    };
    if !src_path.is_file() {
        return Ok(json!({ "ok": false, "error": "当前会话日志文件不存在" }));
    }
    let Some(dir) = ui.pick_directory("选择导出历史日志目录").await else {
        return Ok(json!({ "ok": false, "code": "CANCELLED" }));
    };
    let name = src_path
        .file_name()
        .map(|n| format!("export-{}", n.to_string_lossy()))
        .unwrap_or_else(|| "export-terminal.log".into());
    let dst = PathBuf::from(&dir).join(name);
    fs::copy(src_path, &dst)?;
    Ok(json!({ "ok": true, "path": dst.to_string_lossy() }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queries_and_filters_history_pages() {
        let dir = std::env::temp_dir().join(format!("devkit_hist_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let (path, mut file) = create_session_log(&dir, "lt", "p1").unwrap();
        append_log_line(&mut file, "hello world");
        append_log_line(&mut file, "ERROR: voltage low");
        append_log_line(&mut file, "normal line");
        append_log_line(&mut file, "error: retry ok");

        let all = query_history_page(Some(&path), 0, "").unwrap();
        assert_eq!(all["size"], 4);
        assert_eq!(all["rows"].as_array().unwrap().len(), 4);
        assert_eq!(all["eof"], true);

        let filtered = query_history_page(Some(&path), 0, "ERROR").unwrap();
        assert_eq!(filtered["rows"].as_array().unwrap().len(), 2);
        assert_eq!(filtered["rows"][0]["offset"], 1);
        assert_eq!(filtered["rows"][1]["offset"], 3);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn async_session_log_writer_buffers_and_flushes_cleanly() {
        let dir = std::env::temp_dir().join(format!("devkit_async_log_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let (path, file) = create_session_log(&dir, "ser", "p2").unwrap();
        let writer = SessionLogWriter::spawn(file);

        // 模拟跨批断行 + ANSI 转义序列 + 批量刷屏
        writer.push_serial_chunk("\x1b[32mboot ".into(), "[10:00:00.001]".into());
        writer.push_serial_chunk("ready\x1b[0m\r\nline2\r\n".into(), "[10:00:00.002]".into());
        writer.push_raw_line("[10:00:00.003] [TX] ls".into());
        writer.flush_sync();

        let page = query_history_page(Some(&path), 0, "").unwrap();
        assert_eq!(page["size"], 3);
        let rows = page["rows"].as_array().unwrap();
        assert!(rows[0]["text"].as_str().unwrap().contains("boot ready"));
        assert!(rows[1]["text"].as_str().unwrap().contains("line2"));
        assert!(rows[2]["text"].as_str().unwrap().contains("[TX] ls"));

        drop(writer);
        let _ = fs::remove_dir_all(&dir);
    }
}
