use crate::HostUiBridge;
use anyhow::Result;
use devkit_core::log_index::IndexedLogFile;
use serde_json::{json, Value};
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

const PAGE_LIMIT: usize = 200;
const SCAN_LIMIT: usize = 4000;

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
}
