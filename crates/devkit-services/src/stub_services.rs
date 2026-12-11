use crate::config_store::ConfigStore;
use crate::{BoxFuture, HostUiBridge, ToolService};
use anyhow::{anyhow, Result};
use devkit_core::codec::decode_bytes;
use devkit_core::diff_engine::{diff_folders, diff_hex, diff_text, DEFAULT_MAX_DIFF_ROWS};
use devkit_core::macro_codec::{import_devkit_macros_json, import_moba_macros};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub struct QuickCmdsService {
    store: Arc<ConfigStore>,
    ui: Arc<dyn HostUiBridge>,
}

impl QuickCmdsService {
    pub fn new(store: Arc<ConfigStore>, ui: Arc<dyn HostUiBridge>) -> Self {
        Self { store, ui }
    }
}

impl ToolService for QuickCmdsService {
    fn invoke<'a>(
        &'a self,
        _panel_id: &'a str,
        action: &'a str,
        payload: Value,
    ) -> BoxFuture<'a, Result<Value>> {
        Box::pin(async move {
            match action {
                "config:get" => {
                    let cur = self
                        .store
                        .get_section("quickcmds", json!({ "groups": [], "list": [] }))
                        .await;
                    let has_list = cur
                        .get("list")
                        .and_then(Value::as_array)
                        .map(|a| !a.is_empty())
                        .unwrap_or(false);
                    let has_groups = cur
                        .get("groups")
                        .and_then(Value::as_array)
                        .map(|a| !a.is_empty())
                        .unwrap_or(false);
                    if !has_list && !has_groups {
                        // 兼容旧版 Electron config.json 的 camelCase 节名 `quickCmds`
                        let legacy = self.store.get_section("quickCmds", Value::Null).await;
                        if legacy.is_object() {
                            return Ok(legacy);
                        }
                    }
                    Ok(cur)
                }
                "config:set" => {
                    self.store.set_section("quickcmds", payload.clone()).await?;
                    Ok(payload)
                }
                "export" => {
                    let mut list = payload
                        .get("list")
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default();
                    if list.is_empty() {
                        let saved = self
                            .store
                            .get_section("quickcmds", json!({ "groups": [], "list": [] }))
                            .await;
                        list = saved
                            .get("list")
                            .and_then(Value::as_array)
                            .cloned()
                            .unwrap_or_default();
                    }
                    if list.is_empty() {
                        return Ok(json!({ "ok": false, "code": "EMPTY", "error": "当前没有可导出的快捷命令" }));
                    }
                    let Some(dir) = self.ui.pick_directory("选择快捷命令导出目录").await else {
                        return Ok(json!({ "ok": false, "code": "CANCELLED" }));
                    };
                    let ts = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_secs())
                        .unwrap_or(0);
                    let dst = PathBuf::from(&dir).join(format!("devkit-quickcmds-{ts}.json"));
                    let serialized = serde_json::to_string_pretty(&json!({
                        "version": 1,
                        "list": list
                    }))?;
                    tokio::fs::write(&dst, serialized).await?;
                    Ok(json!({ "ok": true, "count": list.len(), "path": dst.to_string_lossy() }))
                }
                "import" => {
                    let (raw, format) = if let Some(content) =
                        payload.get("content").and_then(Value::as_str)
                    {
                        let fmt = payload
                            .get("format")
                            .and_then(Value::as_str)
                            .unwrap_or("json")
                            .to_string();
                        (content.to_string(), fmt)
                    } else {
                        let Some(path) = self
                            .ui
                            .pick_file(
                                "导入快捷命令（DevKit JSON / MobaXterm 宏）",
                                vec![(
                                    "Macro Files".into(),
                                    vec!["json".into(), "mxtmacros".into(), "ini".into(), "txt".into()],
                                )],
                            )
                            .await
                        else {
                            return Ok(json!({ "ok": false, "code": "CANCELLED" }));
                        };
                        let bytes = match tokio::fs::read(&path).await {
                            Ok(b) => b,
                            Err(e) => {
                                return Ok(json!({ "ok": false, "error": format!("读取文件失败: {e}") }));
                            }
                        };
                        let utf8_text = String::from_utf8_lossy(&bytes);
                        let trimmed = utf8_text.trim_start_matches('\u{feff}').trim_start();
                        let looks_json = !path.to_lowercase().ends_with(".mxtmacros")
                            && (trimmed.starts_with('{') || trimmed.starts_with('['));
                        if looks_json {
                            (utf8_text.into_owned(), "json".to_string())
                        } else {
                            // MobaXterm 宏文件常为 GBK 编码
                            (decode_bytes(&bytes, "gbk"), "moba".to_string())
                        }
                    };
                    if format == "moba" {
                        let macros = import_moba_macros(&raw);
                        if macros.is_empty() {
                            return Ok(json!({ "ok": false, "error": "未识别出有效的快捷命令（不支持的文件格式）" }));
                        }
                        Ok(json!({
                            "ok": true,
                            "list": macros,
                            "macros": macros,
                            "source": "mobaxterm",
                            "droppedLegacySteps": 0
                        }))
                    } else {
                        match import_devkit_macros_json(&raw) {
                            Ok(res) => Ok(json!({
                                "ok": true,
                                "list": res.macros,
                                "macros": res.macros,
                                "source": "devkit",
                                "droppedLegacySteps": res.dropped_legacy_steps
                            })),
                            Err(e) => Ok(json!({ "ok": false, "error": e })),
                        }
                    }
                }
                _ => Ok(json!({ "ok": true })),
            }
        })
    }
}

pub struct DiffService {
    ui: Arc<dyn HostUiBridge>,
}

impl DiffService {
    pub fn new(ui: Arc<dyn HostUiBridge>) -> Self {
        Self { ui }
    }

    fn text_diff_aligned(a: &[String], b: &[String], ignore_case: bool, ignore_space: bool) -> Value {
        let norm = |s: &str| -> String {
            let mut out = if ignore_space {
                s.split_whitespace().collect::<Vec<_>>().join(" ")
            } else {
                s.trim_end_matches(&[' ', '\t', '\r'][..]).to_string()
            };
            if ignore_case {
                out = out.to_lowercase();
            }
            out
        };
        let mut rows = Vec::new();
        let mut add = 0usize;
        let mut del = 0usize;
        let mut same = 0usize;
        let mut minor = 0usize;
        let mut blocks = 0usize;
        let mut in_block = false;
        let max_len = a.len().max(b.len());
        for i in 0..max_len {
            match (a.get(i), b.get(i)) {
                (Some(l), Some(r)) => {
                    if l == r {
                        in_block = false;
                        same += 1;
                        rows.push(json!({
                            "op": "same",
                            "block": Value::Null,
                            "left": { "no": i + 1, "segs": [{ "text": l, "changed": false }] },
                            "right": { "no": i + 1, "segs": [{ "text": r, "changed": false }] }
                        }));
                    } else if norm(l) == norm(r) {
                        if !in_block {
                            blocks += 1;
                            in_block = true;
                        }
                        minor += 1;
                        rows.push(json!({
                            "op": "minor",
                            "block": blocks - 1,
                            "left": { "no": i + 1, "segs": [{ "text": l, "changed": false }] },
                            "right": { "no": i + 1, "segs": [{ "text": r, "changed": false }] }
                        }));
                    } else {
                        if !in_block {
                            blocks += 1;
                            in_block = true;
                        }
                        add += 1;
                        del += 1;
                        rows.push(json!({
                            "op": "changed",
                            "block": blocks - 1,
                            "left": { "no": i + 1, "segs": [{ "text": l, "changed": true }] },
                            "right": { "no": i + 1, "segs": [{ "text": r, "changed": true }] }
                        }));
                    }
                }
                (Some(l), None) => {
                    if !in_block {
                        blocks += 1;
                        in_block = true;
                    }
                    del += 1;
                    rows.push(json!({
                        "op": "only-left",
                        "block": blocks - 1,
                        "left": { "no": i + 1, "segs": [{ "text": l, "changed": true }] }
                    }));
                }
                (None, Some(r)) => {
                    if !in_block {
                        blocks += 1;
                        in_block = true;
                    }
                    add += 1;
                    rows.push(json!({
                        "op": "only-right",
                        "block": blocks - 1,
                        "right": { "no": i + 1, "segs": [{ "text": r, "changed": true }] }
                    }));
                }
                (None, None) => {}
            }
        }
        json!({
            "rows": rows,
            "blocks": blocks,
            "add": add,
            "del": del,
            "same": same,
            "minor": minor,
            "identical": add == 0 && del == 0 && minor == 0
        })
    }

    fn hex_diff_ui(lb: &[u8], rb: &[u8], max_rows: usize) -> Value {
        let max_len = lb.len().max(rb.len());
        let mut rows = Vec::new();
        let mut diff_count = 0usize;
        let mut offset = 0usize;
        while offset < max_len && rows.len() < max_rows {
            let l_end = (offset + 16).min(lb.len());
            let r_end = (offset + 16).min(rb.len());
            let l_slice = if offset < lb.len() { &lb[offset..l_end] } else { &[] };
            let r_slice = if offset < rb.len() { &rb[offset..r_end] } else { &[] };
            let mut l_parts = Vec::with_capacity(16);
            let mut r_parts = Vec::with_capacity(16);
            let mut row_diff = false;
            for j in 0..16 {
                let lb_v = l_slice.get(j).copied();
                let rb_v = r_slice.get(j).copied();
                if lb_v != rb_v {
                    row_diff = true;
                }
                l_parts.push(lb_v.map(|b| format!("{b:02X}")).unwrap_or_else(|| "--".into()));
                r_parts.push(rb_v.map(|b| format!("{b:02X}")).unwrap_or_else(|| "--".into()));
            }
            if row_diff {
                diff_count += 1;
            }
            let rtype = if !row_diff {
                "same"
            } else if r_slice.is_empty() {
                "lt"
            } else if l_slice.is_empty() {
                "rt"
            } else {
                "left"
            };
            rows.push(json!({
                "offset": offset,
                "leftOffset": offset,
                "rightOffset": offset,
                "left": l_parts.join(" "),
                "right": r_parts.join(" "),
                "leftBytes": l_slice,
                "rightBytes": r_slice,
                "type": rtype
            }));
            offset += 16;
        }
        json!({
            "rows": rows,
            "leftSize": lb.len(),
            "rightSize": rb.len(),
            "diffCount": diff_count,
            "identical": diff_count == 0 && lb.len() == rb.len()
        })
    }
}

impl ToolService for DiffService {
    fn invoke<'a>(
        &'a self,
        _panel_id: &'a str,
        action: &'a str,
        payload: Value,
    ) -> BoxFuture<'a, Result<Value>> {
        Box::pin(async move {
            match action {
                "pick:file" => {
                    let title = payload.get("title").and_then(Value::as_str).unwrap_or("选择对比文件");
                    if let Some(path) = self.ui.pick_file(title, vec![("All Files".into(), vec!["*".into()])]).await {
                        Ok(json!({ "ok": true, "path": path }))
                    } else {
                        Ok(json!({ "ok": false, "canceled": true }))
                    }
                }
                "pick:dir" => {
                    let title = payload.get("title").and_then(Value::as_str).unwrap_or("选择对比目录");
                    if let Some(path) = self.ui.pick_directory(title).await {
                        Ok(json!({ "ok": true, "path": path }))
                    } else {
                        Ok(json!({ "ok": false, "canceled": true }))
                    }
                }
                "stat" => {
                    let p = payload.get("path").and_then(Value::as_str).unwrap_or("");
                    match std::fs::metadata(p) {
                        Ok(m) => Ok(json!({ "ok": true, "isDir": m.is_dir() })),
                        Err(e) => Ok(json!({ "ok": false, "error": e.to_string() })),
                    }
                }
                "read" => {
                    let p = payload.get("path").and_then(Value::as_str).unwrap_or("");
                    let enc = payload.get("encoding").and_then(Value::as_str).unwrap_or("auto");
                    let bytes = match tokio::fs::read(p).await {
                        Ok(b) => b,
                        Err(e) => return Ok(json!({ "ok": false, "path": p, "kind": "text", "encoding": "utf8", "size": 0, "error": e.to_string() })),
                    };
                    let is_bin = bytes.iter().take(4096).any(|&b| b == 0);
                    let hex = devkit_core::hexutil::format_hex(&bytes);
                    let (used_enc, text) = if enc.eq_ignore_ascii_case("gbk") || enc.eq_ignore_ascii_case("gb18030") {
                        let d = devkit_core::codec::gbk_decode(&hex);
                        (enc.to_string(), d.text.unwrap_or_default())
                    } else {
                        ("utf8".to_string(), String::from_utf8_lossy(&bytes).into_owned())
                    };
                    Ok(json!({
                        "ok": true,
                        "path": p,
                        "kind": if is_bin { "binary" } else { "text" },
                        "encoding": used_enc,
                        "size": bytes.len(),
                        "text": if is_bin { Value::Null } else { Value::String(text) },
                        "hex": hex
                    }))
                }
                "write" => {
                    let p = payload.get("path").and_then(Value::as_str).unwrap_or("");
                    let content = payload.get("content").and_then(Value::as_str).unwrap_or("");
                    match tokio::fs::write(p, content.as_bytes()).await {
                        Ok(()) => Ok(json!({ "ok": true })),
                        Err(e) => Ok(json!({ "ok": false, "error": e.to_string() })),
                    }
                }
                "write:hex" => {
                    let p = payload.get("path").and_then(Value::as_str).unwrap_or("");
                    let hex = payload.get("hex").and_then(Value::as_str).unwrap_or("");
                    let bytes = devkit_core::hexutil::parse_hex(hex).map_err(|e| anyhow!(e))?;
                    match tokio::fs::write(p, &bytes).await {
                        Ok(()) => Ok(json!({ "ok": true })),
                        Err(e) => Ok(json!({ "ok": false, "error": e.to_string() })),
                    }
                }
                "text" => {
                    let left = payload.get("left").and_then(Value::as_str).unwrap_or_default();
                    let right = payload.get("right").and_then(Value::as_str).unwrap_or_default();
                    let max_rows = payload
                        .get("maxRows")
                        .and_then(Value::as_u64)
                        .map(|n| n as usize)
                        .unwrap_or(DEFAULT_MAX_DIFF_ROWS);
                    Ok(serde_json::to_value(diff_text(left, right, max_rows))?)
                }
                "diff:text" => {
                    let a: Vec<String> = payload
                        .get("a")
                        .and_then(Value::as_array)
                        .map(|arr| arr.iter().filter_map(Value::as_str).map(str::to_string).collect())
                        .unwrap_or_default();
                    let b: Vec<String> = payload
                        .get("b")
                        .and_then(Value::as_array)
                        .map(|arr| arr.iter().filter_map(Value::as_str).map(str::to_string).collect())
                        .unwrap_or_default();
                    let opts = payload.get("opts").unwrap_or(&Value::Null);
                    let ignore_case = opts.get("ignoreCase").and_then(Value::as_bool).unwrap_or(false);
                    let ignore_space = opts.get("ignoreSpace").and_then(Value::as_bool).unwrap_or(false);
                    Ok(Self::text_diff_aligned(&a, &b, ignore_case, ignore_space))
                }
                "hex" => {
                    let left_path = payload
                        .get("leftPath")
                        .and_then(Value::as_str)
                        .ok_or_else(|| anyhow!("缺少左侧文件路径"))?;
                    let right_path = payload
                        .get("rightPath")
                        .and_then(Value::as_str)
                        .ok_or_else(|| anyhow!("缺少右侧文件路径"))?;
                    let max_rows = payload
                        .get("maxRows")
                        .and_then(Value::as_u64)
                        .map(|n| n as usize)
                        .unwrap_or(DEFAULT_MAX_DIFF_ROWS);
                    let lb = tokio::fs::read(left_path).await?;
                    let rb = tokio::fs::read(right_path).await?;
                    Ok(serde_json::to_value(diff_hex(&lb, &rb, max_rows))?)
                }
                "diff:hex" => {
                    let left_hex = payload.get("leftHex").and_then(Value::as_str).unwrap_or("");
                    let right_hex = payload.get("rightHex").and_then(Value::as_str).unwrap_or("");
                    let lb = devkit_core::hexutil::parse_hex(left_hex).unwrap_or_default();
                    let rb = devkit_core::hexutil::parse_hex(right_hex).unwrap_or_default();
                    Ok(Self::hex_diff_ui(&lb, &rb, DEFAULT_MAX_DIFF_ROWS))
                }
                "folder" => {
                    let left_dir = payload
                        .get("leftDir")
                        .and_then(Value::as_str)
                        .ok_or_else(|| anyhow!("缺少左侧文件夹路径"))?;
                    let right_dir = payload
                        .get("rightDir")
                        .and_then(Value::as_str)
                        .ok_or_else(|| anyhow!("缺少右侧文件夹路径"))?;
                    let entries = diff_folders(Path::new(left_dir), Path::new(right_dir))?;
                    Ok(json!({ "ok": true, "entries": entries }))
                }
                "folder:scan" => {
                    let left_dir = payload.get("left").and_then(Value::as_str).unwrap_or("");
                    let right_dir = payload.get("right").and_then(Value::as_str).unwrap_or("");
                    let raw_entries = match diff_folders(Path::new(left_dir), Path::new(right_dir)) {
                        Ok(e) => e,
                        Err(err) => {
                            return Ok(json!({
                                "ok": false,
                                "leftRoot": left_dir,
                                "rightRoot": right_dir,
                                "entries": [],
                                "counts": { "identical": 0, "only-left": 0, "only-right": 0, "differ": 0, "dir": 0, "ignored": 0 },
                                "error": err.to_string()
                            }));
                        }
                    };
                    let mut counts = json!({
                        "identical": 0u64,
                        "only-left": 0u64,
                        "only-right": 0u64,
                        "differ": 0u64,
                        "dir": 0u64,
                        "ignored": 0u64
                    });
                    let mut entries = Vec::new();
                    for item in raw_entries {
                        let status = match item.status.as_str() {
                            "equal" | "same" | "identical" => "identical",
                            "left-only" | "only_left" | "only-left" => "only-left",
                            "right-only" | "only_right" | "only-right" => "only-right",
                            "different" | "differ" | "modified" => "differ",
                            _ => "differ",
                        };
                        if let Some(c) = counts.get_mut(status) {
                            *c = json!(c.as_u64().unwrap_or(0) + 1);
                        }
                        let lp = Path::new(left_dir).join(&item.rel_path);
                        let rp = Path::new(right_dir).join(&item.rel_path);
                        let left_meta = std::fs::metadata(&lp).ok().map(|m| {
                            let ms = m.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_millis() as u64).unwrap_or(0);
                            json!({ "size": m.len(), "mtimeMs": ms })
                        });
                        let right_meta = std::fs::metadata(&rp).ok().map(|m| {
                            let ms = m.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_millis() as u64).unwrap_or(0);
                            json!({ "size": m.len(), "mtimeMs": ms })
                        });
                        entries.push(json!({
                            "rel": item.rel_path,
                            "isDir": false,
                            "status": status,
                            "left": left_meta,
                            "right": right_meta
                        }));
                    }
                    Ok(json!({
                        "ok": true,
                        "leftRoot": left_dir,
                        "rightRoot": right_dir,
                        "entries": entries,
                        "counts": counts
                    }))
                }
                "folder:sync" => {
                    let dir = payload.get("dir").and_then(Value::as_str).unwrap_or("left-to-right");
                    let op = payload.get("op").and_then(Value::as_str).unwrap_or("copy");
                    let rel = payload.get("rel").and_then(Value::as_str).unwrap_or("");
                    let left = payload.get("left").and_then(Value::as_str).unwrap_or("");
                    let right = payload.get("right").and_then(Value::as_str).unwrap_or("");
                    if rel.is_empty() || rel.contains("..") {
                        return Ok(json!({ "ok": false, "op": op, "error": "非法相对路径" }));
                    }
                    let (src_root, dst_root) = if dir == "right-to-left" {
                        (Path::new(right), Path::new(left))
                    } else {
                        (Path::new(left), Path::new(right))
                    };
                    let src = src_root.join(rel);
                    let dst = dst_root.join(rel);
                    let res = if op == "delete" {
                        if dst.is_dir() {
                            std::fs::remove_dir_all(&dst)
                        } else if dst.exists() {
                            std::fs::remove_file(&dst)
                        } else {
                            Ok(())
                        }
                    } else {
                        if let Some(p) = dst.parent() {
                            let _ = std::fs::create_dir_all(p);
                        }
                        std::fs::copy(&src, &dst).map(|_| ())
                    };
                    match res {
                        Ok(()) => Ok(json!({ "ok": true, "op": op })),
                        Err(e) => Ok(json!({ "ok": false, "op": op, "error": e.to_string() })),
                    }
                }
                _ => Err(anyhow!("diff 服务未知操作: {action}")),
            }
        })
    }
}
