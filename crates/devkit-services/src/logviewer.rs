use crate::{BoxFuture, ToolService};
use anyhow::{anyhow, Result};
use devkit_core::log_index::IndexedLogFile;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::Write;
use tokio::sync::Mutex;

pub struct LogViewerService {
    sessions: Mutex<HashMap<String, IndexedLogFile>>,
}

impl Default for LogViewerService {
    fn default() -> Self {
        Self::new()
    }
}

impl LogViewerService {
    pub fn new() -> Self {
        Self {
            sessions: Mutex::new(HashMap::new()),
        }
    }
}

impl ToolService for LogViewerService {
    fn invoke<'a>(
        &'a self,
        panel_id: &'a str,
        action: &'a str,
        payload: Value,
    ) -> BoxFuture<'a, Result<Value>> {
        Box::pin(async move {
            match action {
                "open" => {
                    let path = payload
                        .get("path")
                        .and_then(Value::as_str)
                        .ok_or_else(|| anyhow!("缺少日志文件路径"))?;
                    let encoding = payload
                        .get("encoding")
                        .and_then(Value::as_str)
                        .unwrap_or("utf8");
                    let indexed = IndexedLogFile::open(path, encoding)?;
                    let total_lines = indexed.total_lines();
                    let size = indexed.size();
                    self.sessions.lock().await.insert(panel_id.to_string(), indexed);
                    Ok(json!({
                        "ok": true,
                        "path": path,
                        "encoding": encoding,
                        "totalLines": total_lines,
                        "size": size
                    }))
                }
                "slice" => {
                    let start = payload.get("start").and_then(Value::as_u64).unwrap_or(0) as usize;
                    let count = payload.get("count").and_then(Value::as_u64).unwrap_or(200) as usize;
                    let map = self.sessions.lock().await;
                    let idx = map.get(panel_id).ok_or_else(|| anyhow!("未打开日志文件"))?;
                    let items = idx.read_slice(start, count.min(2000))?;
                    Ok(json!({ "ok": true, "items": items, "totalLines": idx.total_lines() }))
                }
                "filter" => {
                    let pattern = payload
                        .get("pattern")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    let case_sensitive = payload
                        .get("caseSensitive")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    let max_matches = payload
                        .get("maxMatches")
                        .and_then(Value::as_u64)
                        .unwrap_or(0) as usize;
                    let map = self.sessions.lock().await;
                    let idx = map.get(panel_id).ok_or_else(|| anyhow!("未打开日志文件"))?;
                    let summary = idx.filter_regex(pattern, case_sensitive, max_matches)?;
                    Ok(serde_json::to_value(summary)?)
                }
                "refresh" => {
                    let mut map = self.sessions.lock().await;
                    let idx = map.get_mut(panel_id).ok_or_else(|| anyhow!("未打开日志文件"))?;
                    let added = idx.refresh()?;
                    Ok(json!({
                        "ok": true,
                        "addedLines": added,
                        "totalLines": idx.total_lines(),
                        "size": idx.size()
                    }))
                }
                "export" => {
                    let out_path = payload
                        .get("outPath")
                        .and_then(Value::as_str)
                        .ok_or_else(|| anyhow!("缺少导出路径"))?;
                    let lines: Vec<usize> = payload
                        .get("lines")
                        .and_then(Value::as_array)
                        .map(|arr| {
                            arr.iter()
                                .filter_map(Value::as_u64)
                                .map(|n| n as usize)
                                .collect()
                        })
                        .unwrap_or_default();
                    let map = self.sessions.lock().await;
                    let idx = map.get(panel_id).ok_or_else(|| anyhow!("未打开日志文件"))?;
                    let mut out = std::fs::File::create(out_path)?;
                    let mut exported = 0usize;
                    for line_no in lines {
                        if line_no == 0 {
                            continue;
                        }
                        if let Ok(slice) = idx.read_slice(line_no - 1, 1) {
                            if let Some(item) = slice.first() {
                                writeln!(out, "{}", item.text)?;
                                exported += 1;
                            }
                        }
                    }
                    Ok(json!({ "ok": true, "exported": exported }))
                }
                "close" => {
                    self.sessions.lock().await.remove(panel_id);
                    Ok(json!({ "ok": true }))
                }
                _ => Err(anyhow!("logviewer 服务未知操作: {action}")),
            }
        })
    }

    fn dispose<'a>(&'a self, panel_id: &'a str) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let mut map = self.sessions.lock().await;
            if panel_id == "*" {
                map.clear();
            } else {
                map.remove(panel_id);
            }
            Ok(())
        })
    }
}
