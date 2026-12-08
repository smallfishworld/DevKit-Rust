use crate::config_store::ConfigStore;
use crate::{BoxFuture, EventSink, HostUiBridge, ToolEvent, ToolService};
use anyhow::{anyhow, Result};
use devkit_core::log_index::{FilterOptions, IndexedLogFile};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, UNIX_EPOCH};
use tokio::sync::Mutex;
use tokio::task::JoinHandle;

pub struct LogViewerService {
    sink: Arc<dyn EventSink>,
    store: Arc<ConfigStore>,
    ui: Arc<dyn HostUiBridge>,
    sessions: Arc<Mutex<HashMap<String, Arc<IndexedLogFile>>>>,
    watchers: Mutex<HashMap<String, JoinHandle<()>>>,
}

impl LogViewerService {
    pub fn new(
        sink: Arc<dyn EventSink>,
        store: Arc<ConfigStore>,
        ui: Arc<dyn HostUiBridge>,
    ) -> Self {
        Self {
            sink,
            store,
            ui,
            sessions: Arc::new(Mutex::new(HashMap::new())),
            watchers: Mutex::new(HashMap::new()),
        }
    }

    async fn stop_watcher(&self, panel_id: &str) {
        let mut map = self.watchers.lock().await;
        if panel_id == "*" {
            for (_, h) in map.drain() {
                h.abort();
            }
        } else if let Some(h) = map.remove(panel_id) {
            h.abort();
        }
    }

    async fn start_watcher(&self, panel_id: &str) {
        self.stop_watcher(panel_id).await;
        let sessions = self.sessions.clone();
        let sink = self.sink.clone();
        let pid = panel_id.to_string();
        let handle = tokio::spawn(async move {
            let mut ticker = tokio::time::interval(Duration::from_millis(250));
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                ticker.tick().await;
                let current = {
                    let map = sessions.lock().await;
                    map.get(&pid).cloned()
                };
                let Some(idx) = current else {
                    break;
                };
                let path = idx.path.clone();
                let prev_size = idx.size();
                let Ok(meta) = tokio::fs::metadata(&path).await else {
                    continue;
                };
                if meta.len() == prev_size {
                    continue;
                }
                let mut next_idx = (*idx).clone();
                let refreshed = tokio::task::spawn_blocking(move || {
                    let res = next_idx.refresh_state()?;
                    Ok::<(IndexedLogFile, usize, bool), anyhow::Error>((next_idx, res.0, res.1))
                })
                .await;
                if let Ok(Ok((updated, _added, truncated))) = refreshed {
                    let total_lines = updated.total_lines();
                    let size = updated.size();
                    let still_same = {
                        let mut map = sessions.lock().await;
                        match map.get(&pid) {
                            Some(cur) if cur.path == updated.path => {
                                map.insert(pid.clone(), Arc::new(updated));
                                true
                            }
                            _ => false,
                        }
                    };
                    if still_same {
                        sink.emit(ToolEvent {
                            tool: "logviewer".into(),
                            panel_id: pid.clone(),
                            event_type: "appended".into(),
                            payload: json!({
                                "totalLines": total_lines,
                                "size": size,
                                "truncated": truncated
                            }),
                        });
                    }
                }
            }
        });
        self.watchers.lock().await.insert(panel_id.to_string(), handle);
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
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        let name = Path::new(path)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.to_string());
        let source = infer_log_source(path);
        list.insert(
            0,
            json!({
                "path": path,
                "name": name,
                "source": source,
                "size": size,
                "totalLines": total_lines,
                "mtimeMs": now,
                "openedAt": now
            }),
        );
        list.truncate(20);
        let _ = self.store.set_section("recentLogs", Value::Array(list)).await;
    }

    async fn list_recent_logs(&self) -> Vec<Value> {
        let mut items: Vec<(u64, Value)> = Vec::new();
        let mut seen = HashSet::new();

        // 1. 扫描串口自动归档目录与 SSH 会话日志目录
        let serial_dir = self
            .store
            .get_section("serialLogDir", Value::Null)
            .await
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| self.store.data_dir().join("serial-logs"));
        let ssh_dir = self.store.data_dir().join("ssh-logs");

        for (dir, source) in [(serial_dir, "serial"), (ssh_dir, "ssh")] {
            if let Ok(entries) = std::fs::read_dir(&dir) {
                for entry in entries.flatten() {
                    let path = entry.path();
                    if !path.is_file() {
                        continue;
                    }
                    let Ok(meta) = entry.metadata() else { continue };
                    let mtime_ms = meta
                        .modified()
                        .ok()
                        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                        .map(|d| d.as_millis() as u64)
                        .unwrap_or(0);
                    let p_str = path.to_string_lossy().into_owned();
                    if !seen.insert(p_str.clone()) {
                        continue;
                    }
                    let name = entry.file_name().to_string_lossy().into_owned();
                    items.push((
                        mtime_ms,
                        json!({
                            "path": p_str,
                            "name": name,
                            "source": source,
                            "size": meta.len(),
                            "mtimeMs": mtime_ms
                        }),
                    ));
                }
            }
        }

        // 2. 合并历史手动打开的日志文件（过滤已不存在的文件并补全 name/source）
        let saved = self
            .store
            .get_section("recentLogs", json!([]))
            .await
            .as_array()
            .cloned()
            .unwrap_or_default();
        for entry in saved {
            let Some(p_str) = entry.get("path").and_then(Value::as_str) else {
                continue;
            };
            if seen.contains(p_str) {
                continue;
            }
            let p = Path::new(p_str);
            let Ok(meta) = std::fs::metadata(p) else {
                continue;
            };
            seen.insert(p_str.to_string());
            let name = entry
                .get("name")
                .and_then(Value::as_str)
                .map(str::to_string)
                .unwrap_or_else(|| {
                    p.file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_else(|| p_str.to_string())
                });
            let source = entry
                .get("source")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| infer_log_source(p_str));
            let mtime_ms = entry
                .get("mtimeMs")
                .or_else(|| entry.get("openedAt"))
                .and_then(Value::as_u64)
                .unwrap_or_else(|| {
                    meta.modified()
                        .ok()
                        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                        .map(|d| d.as_millis() as u64)
                        .unwrap_or(0)
                });
            items.push((
                mtime_ms,
                json!({
                    "path": p_str,
                    "name": name,
                    "source": source,
                    "size": meta.len(),
                    "mtimeMs": mtime_ms
                }),
            ));
        }

        items.sort_by_key(|a| std::cmp::Reverse(a.0));
        items.into_iter().take(30).map(|(_, v)| v).collect()
    }
}

fn infer_log_source(path: &str) -> &'static str {
    let lower = path.to_ascii_lowercase();
    if lower.contains("serial-logs") || lower.contains("serial_logs") {
        "serial"
    } else if lower.contains("ssh-logs") || lower.contains("ssh_logs") {
        "ssh"
    } else {
        "file"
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
                "recent" => Ok(Value::Array(self.list_recent_logs().await)),
                "open" => {
                    let path = payload
                        .get("path")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .ok_or_else(|| anyhow!("缺少日志文件路径"))?
                        .to_string();
                    let encoding = payload
                        .get("encoding")
                        .and_then(Value::as_str)
                        .unwrap_or("auto")
                        .to_string();
                    let path_for_open = path.clone();
                    let enc_for_open = encoding.clone();
                    let indexed = match tokio::task::spawn_blocking(move || {
                        IndexedLogFile::open(&path_for_open, &enc_for_open)
                    })
                    .await?
                    {
                        Ok(idx) => idx,
                        Err(e) => {
                            return Ok(json!({ "ok": false, "error": format!("打开日志失败: {e}") }));
                        }
                    };
                    let total_lines = indexed.total_lines();
                    let size = indexed.size();
                    let detected_encoding = indexed.detected_encoding().to_string();
                    let mtime_ms = std::fs::metadata(&path)
                        .ok()
                        .and_then(|m| m.modified().ok())
                        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                        .map(|d| d.as_millis() as u64)
                        .unwrap_or(0);
                    self.sessions
                        .lock()
                        .await
                        .insert(panel_id.to_string(), Arc::new(indexed));
                    self.record_recent(&path, size, total_lines).await;
                    Ok(json!({
                        "ok": true,
                        "path": path,
                        "encoding": detected_encoding,
                        "requestedEncoding": encoding,
                        "totalLines": total_lines,
                        "size": size,
                        "mtimeMs": mtime_ms
                    }))
                }
                "slice" => {
                    let start = payload
                        .get("startLine")
                        .and_then(Value::as_u64)
                        .map(|n| n.saturating_sub(1) as usize)
                        .or_else(|| payload.get("start").and_then(Value::as_u64).map(|n| n as usize))
                        .unwrap_or(0);
                    let count = payload
                        .get("count")
                        .and_then(Value::as_u64)
                        .unwrap_or(200)
                        .min(2000) as usize;
                    let idx = {
                        let map = self.sessions.lock().await;
                        map.get(panel_id)
                            .cloned()
                            .ok_or_else(|| anyhow!("未打开日志文件"))?
                    };
                    let total_lines = idx.total_lines();
                    let items = tokio::task::spawn_blocking(move || idx.read_slice(start, count))
                        .await??;
                    let mapped: Vec<Value> = items
                        .into_iter()
                        .map(|it| json!({ "lineNo": it.line, "line": it.line, "text": it.text }))
                        .collect();
                    Ok(json!({
                        "ok": true,
                        "lines": mapped,
                        "items": mapped,
                        "totalLines": total_lines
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
                    let idx = {
                        let map = self.sessions.lock().await;
                        map.get(panel_id)
                            .cloned()
                            .ok_or_else(|| anyhow!("未打开日志文件"))?
                    };
                    let items =
                        tokio::task::spawn_blocking(move || idx.read_batch(&line_nos)).await??;
                    let lines: Vec<Value> = items
                        .into_iter()
                        .map(|item| {
                            json!({
                                "lineNo": item.line,
                                "line": item.line,
                                "text": item.text
                            })
                        })
                        .collect();
                    Ok(json!({ "ok": true, "lines": lines }))
                }
                "filter" => {
                    let started = Instant::now();
                    let raw_query = payload
                        .get("query")
                        .or_else(|| payload.get("pattern"))
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    let opts = FilterOptions {
                        is_regex: payload
                            .get("isRegex")
                            .and_then(Value::as_bool)
                            .unwrap_or(false),
                        case_sensitive: payload
                            .get("caseSensitive")
                            .and_then(Value::as_bool)
                            .unwrap_or(false),
                        whole_word: payload
                            .get("wholeWord")
                            .and_then(Value::as_bool)
                            .unwrap_or(false),
                        invert: payload
                            .get("invert")
                            .and_then(Value::as_bool)
                            .unwrap_or(false),
                        max_matches: payload
                            .get("maxMatches")
                            .and_then(Value::as_u64)
                            .unwrap_or(0) as usize,
                    };
                    let idx = {
                        let map = self.sessions.lock().await;
                        map.get(panel_id)
                            .cloned()
                            .ok_or_else(|| anyhow!("未打开日志文件"))?
                    };
                    match tokio::task::spawn_blocking(move || idx.filter_query(&raw_query, opts))
                        .await?
                    {
                        Ok(summary) => Ok(json!({
                            "ok": true,
                            "matches": summary.matches,
                            "totalMatches": summary.total_matches,
                            "truncated": summary.truncated,
                            "elapsedMs": started.elapsed().as_millis() as u64
                        })),
                        Err(e) => Ok(json!({
                            "ok": false,
                            "matches": [],
                            "truncated": false,
                            "elapsedMs": started.elapsed().as_millis() as u64,
                            "error": format!("查询表达式无效: {e}")
                        })),
                    }
                }
                "refresh" => {
                    let current = {
                        let map = self.sessions.lock().await;
                        map.get(panel_id)
                            .cloned()
                            .ok_or_else(|| anyhow!("未打开日志文件"))?
                    };
                    let mut next_idx = (*current).clone();
                    let (updated, added, truncated) = tokio::task::spawn_blocking(move || {
                        let (a, t) = next_idx.refresh_state()?;
                        Ok::<(IndexedLogFile, usize, bool), anyhow::Error>((next_idx, a, t))
                    })
                    .await??;
                    let total_lines = updated.total_lines();
                    let size = updated.size();
                    self.sessions
                        .lock()
                        .await
                        .insert(panel_id.to_string(), Arc::new(updated));
                    Ok(json!({
                        "ok": true,
                        "addedLines": added,
                        "truncated": truncated,
                        "totalLines": total_lines,
                        "size": size
                    }))
                }
                "watch" => {
                    let enabled = payload
                        .get("enabled")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    if enabled {
                        self.start_watcher(panel_id).await;
                    } else {
                        self.stop_watcher(panel_id).await;
                    }
                    Ok(json!({ "ok": true, "watching": enabled }))
                }
                "export" => {
                    let include_line_nos = payload
                        .get("includeLineNumbers")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    let prefix = payload
                        .get("prefix")
                        .and_then(Value::as_str)
                        .filter(|s| !s.trim().is_empty())
                        .unwrap_or("filtered-log");
                    let out_path = if let Some(p) = payload.get("outPath").and_then(Value::as_str) {
                        PathBuf::from(p)
                    } else {
                        let Some(dir) = self.ui.pick_directory("选择日志导出目录").await else {
                            return Ok(json!({ "ok": false, "canceled": true }));
                        };
                        let ts = std::time::SystemTime::now()
                            .duration_since(UNIX_EPOCH)
                            .map(|d| d.as_secs())
                            .unwrap_or(0);
                        PathBuf::from(&dir).join(format!("{prefix}-{ts}.log"))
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
                    let idx = {
                        let map = self.sessions.lock().await;
                        map.get(panel_id)
                            .cloned()
                            .ok_or_else(|| anyhow!("未打开日志文件"))?
                    };
                    let out_for_write = out_path.clone();
                    let exported = tokio::task::spawn_blocking(move || -> Result<usize> {
                        let items = idx.read_batch(&lines)?;
                        let mut out = std::io::BufWriter::new(std::fs::File::create(&out_for_write)?);
                        for item in &items {
                            if include_line_nos {
                                writeln!(out, "{:>8} | {}", item.line, item.text)?;
                            } else {
                                writeln!(out, "{}", item.text)?;
                            }
                        }
                        out.flush()?;
                        Ok(items.len())
                    })
                    .await??;
                    Ok(json!({
                        "ok": true,
                        "path": out_path.to_string_lossy(),
                        "exported": exported
                    }))
                }
                "prefs:get" => {
                    let prefs = self
                        .store
                        .get_section("logViewerPrefs", json!({}))
                        .await;
                    Ok(prefs)
                }
                "prefs:set" => {
                    self.store
                        .set_section("logViewerPrefs", payload.clone())
                        .await?;
                    Ok(json!({ "ok": true }))
                }
                "close" => {
                    self.stop_watcher(panel_id).await;
                    self.sessions.lock().await.remove(panel_id);
                    Ok(json!({ "ok": true }))
                }
                _ => Err(anyhow!("logviewer 服务未知操作: {action}")),
            }
        })
    }

    fn dispose<'a>(&'a self, panel_id: &'a str) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            self.stop_watcher(panel_id).await;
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
