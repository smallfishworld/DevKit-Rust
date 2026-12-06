use crate::config_store::ConfigStore;
use crate::{BoxFuture, HostUiBridge, ToolService};
use anyhow::{anyhow, Result};
use devkit_core::log_index::IndexedLogFile;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;
use tokio::sync::Mutex;

pub struct LogViewerService {
    store: Arc<ConfigStore>,
    ui: Arc<dyn HostUiBridge>,
    sessions: Mutex<HashMap<String, IndexedLogFile>>,
}

impl LogViewerService {
    pub fn new(store: Arc<ConfigStore>, ui: Arc<dyn HostUiBridge>) -> Self {
        Self {
            store,
            ui,
            sessions: Mutex::new(HashMap::new()),
        }
    }

    async fn record_recent(&self, path: &str, size: u64, total_lines: usize) {
        let mut list = self
            .store
            .get_section("recentLogs", json!([]))
            .await
            .as_array()
            .cloned()
            .unwrap_or_default();
        list.retain(|x| x.get("path").and_then(Value::as_str) != Some(path));
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        list.insert(
            0,
            json!({
                "path": path,
                "size": size,
                "totalLines": total_lines,
                "openedAt": now
            }),
        );
        list.truncate(15);
        let _ = self.store.set_section("recentLogs", Value::Array(list)).await;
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
                "pick" => {
                    if let Some(path) = self
                        .ui
                        .pick_file(
                            "选择日志文件",
                            vec![("Log Files".into(), vec!["log".into(), "txt".into(), "*".into()])],
                        )
                        .await
                    {
                        Ok(json!({ "ok": true, "path": path }))
                    } else {
                        Ok(json!({ "ok": false, "canceled": true }))
                    }
                }
                "recent" => {
                    let list = self.store.get_section("recentLogs", json!([])).await;
                    if list.is_array() {
                        Ok(list)
                    } else {
                        Ok(json!([]))
                    }
                }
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
                    self.record_recent(path, size, total_lines).await;
                    Ok(json!({
                        "ok": true,
                        "path": path,
                        "encoding": encoding,
                        "totalLines": total_lines,
                        "size": size
                    }))
                }
                "slice" => {
                    let start = payload
                        .get("startLine")
                        .and_then(Value::as_u64)
                        .map(|n| n.saturating_sub(1) as usize)
                        .or_else(|| payload.get("start").and_then(Value::as_u64).map(|n| n as usize))
                        .unwrap_or(0);
                    let count = payload.get("count").and_then(Value::as_u64).unwrap_or(200) as usize;
                    let map = self.sessions.lock().await;
                    let idx = map.get(panel_id).ok_or_else(|| anyhow!("未打开日志文件"))?;
                    let items = idx.read_slice(start, count.min(2000))?;
                    let mapped: Vec<Value> = items
                        .into_iter()
                        .map(|it| json!({ "lineNo": it.line, "line": it.line, "text": it.text }))
                        .collect();
                    Ok(json!({
                        "ok": true,
                        "lines": mapped,
                        "items": mapped,
                        "totalLines": idx.total_lines()
                    }))
                }
                "batch" => {
                    let line_nos: Vec<usize> = payload
                        .get("lineNos")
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
                    let mut lines = Vec::with_capacity(line_nos.len());
                    for ln in line_nos {
                        if ln == 0 {
                            continue;
                        }
                        if let Ok(slice) = idx.read_slice(ln - 1, 1) {
                            if let Some(item) = slice.into_iter().next() {
                                lines.push(json!({
                                    "lineNo": item.line,
                                    "line": item.line,
                                    "text": item.text
                                }));
                            }
                        }
                    }
                    Ok(json!({ "ok": true, "lines": lines }))
                }
                "filter" => {
                    let started = Instant::now();
                    let raw_query = payload
                        .get("query")
                        .or_else(|| payload.get("pattern"))
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    let is_regex = payload
                        .get("isRegex")
                        .and_then(Value::as_bool)
                        .unwrap_or(true);
                    let case_sensitive = payload
                        .get("caseSensitive")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    let max_matches = payload
                        .get("maxMatches")
                        .and_then(Value::as_u64)
                        .unwrap_or(0) as usize;
                    let pattern = if is_regex {
                        raw_query.to_string()
                    } else {
                        regex::escape(raw_query)
                    };
                    let map = self.sessions.lock().await;
                    let idx = map.get(panel_id).ok_or_else(|| anyhow!("未打开日志文件"))?;
                    let summary = idx.filter_regex(&pattern, case_sensitive, max_matches)?;
                    Ok(json!({
                        "ok": true,
                        "matches": summary.matches,
                        "totalMatches": summary.total_matches,
                        "truncated": summary.truncated,
                        "elapsedMs": started.elapsed().as_millis() as u64
                    }))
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
                "watch" => Ok(json!({ "ok": true })),
                "export" => {
                    let out_path = if let Some(p) = payload.get("outPath").and_then(Value::as_str) {
                        PathBuf::from(p)
                    } else {
                        let Some(dir) = self.ui.pick_directory("选择过滤日志导出目录").await else {
                            return Ok(json!({ "ok": false, "canceled": true }));
                        };
                        let ts = std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .map(|d| d.as_secs())
                            .unwrap_or(0);
                        PathBuf::from(&dir).join(format!("filtered-log-{ts}.log"))
                    };
                    let lines: Vec<usize> = payload
                        .get("lineNos")
                        .or_else(|| payload.get("lines"))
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
                    let mut out = std::fs::File::create(&out_path)?;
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
                    Ok(json!({
                        "ok": true,
                        "path": out_path.to_string_lossy(),
                        "exported": exported
                    }))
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
