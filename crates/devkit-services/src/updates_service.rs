use crate::config_store::ConfigStore;
use crate::{BoxFuture, EventSink, HostUiBridge, ToolEvent, ToolService};
use anyhow::{anyhow, Result};
use devkit_updater::github::{
    download_with_resume, is_newer_version, parse_fallback_redirect, parse_sha256_sidecar,
    sanitize_mirrors, ReleaseCandidate,
};
use devkit_updater::{DistributionKind, UpdateState};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::Mutex;

const REPO_API_LATEST: &str =
    "https://api.github.com/repos/smallfishworld/DevKit-Rust/releases/latest";
const REPO_WEB_BASE: &str = "https://github.com/smallfishworld/DevKit-Rust";
const RELEASE_HOME: &str = "https://github.com/smallfishworld/DevKit-Rust/releases";

pub struct AppUpdatesService {
    sink: Arc<dyn EventSink>,
    store: Arc<ConfigStore>,
    ui: Arc<dyn HostUiBridge>,
    client: reqwest::Client,
    state: Mutex<UpdateState>,
    downloaded_path: Mutex<Option<PathBuf>>,
}

impl AppUpdatesService {
    pub fn new(
        sink: Arc<dyn EventSink>,
        store: Arc<ConfigStore>,
        ui: Arc<dyn HostUiBridge>,
    ) -> Self {
        let format = if cfg!(target_os = "windows") {
            DistributionKind::Portable
        } else {
            DistributionKind::Unsupported
        };
        let client = reqwest::Client::builder()
            .user_agent(format!("DevKit-Rust/{}", env!("CARGO_PKG_VERSION")))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self {
            sink,
            store,
            ui,
            client,
            state: Mutex::new(UpdateState::idle(env!("CARGO_PKG_VERSION"), format)),
            downloaded_path: Mutex::new(None),
        }
    }

    async fn set_state(&self, next: UpdateState) {
        *self.state.lock().await = next.clone();
        self.sink.emit(ToolEvent {
            tool: "app-updates".into(),
            panel_id: "app-updates".into(),
            event_type: "state".into(),
            payload: serde_json::to_value(next).unwrap_or(Value::Null),
        });
    }

    fn expected_asset_name() -> &'static str {
        if cfg!(target_os = "windows") {
            "DevKit-portable.exe"
        } else if cfg!(target_os = "macos") {
            "DevKit-macos-arm64.tar.gz"
        } else {
            "DevKit-linux-x64.tar.gz"
        }
    }

    async fn check_latest(&self) -> Result<Value> {
        let current = env!("CARGO_PKG_VERSION");
        let asset_name = Self::expected_asset_name();

        let resp = self.client.get(REPO_API_LATEST).send().await;
        let candidate = match resp {
            Ok(r) if r.status().is_success() => {
                let body: Value = r.json().await?;
                let tag = body
                    .get("tag_name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let version = tag.trim_start_matches('v').to_string();
                let notes = body
                    .get("body")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let assets = body
                    .get("assets")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let asset = assets
                    .iter()
                    .find(|a| a.get("name").and_then(Value::as_str) == Some(asset_name));
                let sha_asset = assets.iter().find(|a| {
                    a.get("name").and_then(Value::as_str)
                        == Some(format!("{asset_name}.sha256").as_str())
                });
                if let Some(a) = asset {
                    let dl = a
                        .get("browser_download_url")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    let bytes = a.get("size").and_then(Value::as_u64).unwrap_or(0);
                    let mut sha256 = String::new();
                    if let Some(sa) = sha_asset {
                        if let Some(surl) = sa.get("browser_download_url").and_then(Value::as_str) {
                            if let Ok(sr) = self.client.get(surl).send().await {
                                if let Ok(txt) = sr.text().await {
                                    sha256 = parse_sha256_sidecar(&txt).unwrap_or_default();
                                }
                            }
                        }
                    }
                    Some(ReleaseCandidate {
                        version,
                        tag,
                        asset_name: asset_name.into(),
                        download_url: dl,
                        bytes,
                        sha256,
                        notes,
                        via_fallback: false,
                    })
                } else {
                    None
                }
            }
            Ok(r) if r.status().as_u16() == 403 || r.status().as_u16() == 429 => {
                // GitHub API 匿名限流 -> 回退零配额发布页通道
                let page_resp = self
                    .client
                    .get(format!("{REPO_WEB_BASE}/releases/latest"))
                    .send()
                    .await?;
                let final_url = page_resp.url().to_string();
                let (tag, asset_url, sha_url) =
                    parse_fallback_redirect(&final_url, REPO_WEB_BASE, asset_name)?;
                let sha_txt = self.client.get(&sha_url).send().await?.text().await?;
                let sha256 = parse_sha256_sidecar(&sha_txt)?;
                let head = self.client.head(&asset_url).send().await?;
                let bytes = head
                    .headers()
                    .get(reqwest::header::CONTENT_LENGTH)
                    .and_then(|v| v.to_str().ok())
                    .and_then(|s| s.parse::<u64>().ok())
                    .unwrap_or(0);
                Some(ReleaseCandidate {
                    version: tag.trim_start_matches('v').to_string(),
                    tag,
                    asset_name: asset_name.into(),
                    download_url: asset_url,
                    bytes,
                    sha256,
                    notes: String::new(),
                    via_fallback: true,
                })
            }
            _ => None,
        };

        let mut next = self.state.lock().await.clone();
        if let Some(cand) = candidate {
            if is_newer_version(current, &cand.version) {
                next.phase = "available".into();
                next.release = Some(cand);
                next.message = None;
            } else {
                next.phase = "up-to-date".into();
                next.release = None;
                next.message = None;
            }
        } else {
            next.phase = "idle".into();
            next.message = Some("未检测到可用的新版本或当前处于离线状态".into());
        }
        self.set_state(next.clone()).await;
        Ok(serde_json::to_value(next)?)
    }

    async fn download_candidate(&self) -> Result<Value> {
        let state = self.state.lock().await.clone();
        let cand = state
            .release
            .ok_or_else(|| anyhow!("当前没有可下载的更新包"))?;
        if !cfg!(target_os = "windows") {
            let _ = self.ui.open_path(&format!("{RELEASE_HOME}/tag/{}", cand.tag));
            return Ok(json!({ "ok": true, "openedExternal": true }));
        }
        if cand.sha256.is_empty() || cand.bytes == 0 {
            return Err(anyhow!("发布包缺少官方 SHA-256 或大小元数据，请前往发布页手动下载"));
        }

        let mirrors_cfg = self.store.get_section("updates", json!({})).await;
        let custom: Option<Vec<String>> = mirrors_cfg
            .get("mirrors")
            .and_then(|v| serde_json::from_value(v.clone()).ok());
        let mirrors = sanitize_mirrors(custom.as_deref());

        let cache_dir = self.store.data_dir().join("updates-cache");
        tokio::fs::create_dir_all(&cache_dir).await?;
        let part_path = cache_dir.join(format!("{}.part", cand.asset_name));
        let final_path = cache_dir.join(&cand.asset_name);

        let mut downloading = self.state.lock().await.clone();
        downloading.phase = "downloading".into();
        self.set_state(downloading).await;

        let mut sources = vec![(cand.download_url.clone(), None)];
        for m in mirrors {
            sources.push((format!("{m}{}", cand.download_url), Some(m)));
        }

        let mut last_err = None;
        let mut used_mirror = None;
        for (url, mirror_label) in sources {
            match download_with_resume(&self.client, &url, &part_path, cand.bytes, &cand.sha256).await
            {
                Ok(()) => {
                    tokio::fs::rename(&part_path, &final_path).await?;
                    used_mirror = mirror_label;
                    last_err = None;
                    break;
                }
                Err(e) => {
                    last_err = Some(e);
                }
            }
        }
        if let Some(e) = last_err {
            let mut failed = self.state.lock().await.clone();
            failed.phase = "error".into();
            failed.message = Some(e.to_string());
            self.set_state(failed).await;
            return Err(e);
        }

        *self.downloaded_path.lock().await = Some(final_path.clone());
        let mut ready = self.state.lock().await.clone();
        ready.phase = "ready".into();
        ready.mirror = used_mirror;
        self.set_state(ready.clone()).await;
        Ok(serde_json::to_value(ready)?)
    }
}

impl ToolService for AppUpdatesService {
    fn invoke<'a>(
        &'a self,
        _panel_id: &'a str,
        action: &'a str,
        _payload: Value,
    ) -> BoxFuture<'a, Result<Value>> {
        Box::pin(async move {
            match action {
                "state" => {
                    let s = self.state.lock().await.clone();
                    Ok(serde_json::to_value(s)?)
                }
                "check" => self.check_latest().await,
                "download" => self.download_candidate().await,
                "release" => {
                    let tag = self
                        .state
                        .lock()
                        .await
                        .release
                        .as_ref()
                        .map(|r| r.tag.clone());
                    let url = match tag {
                        Some(t) => format!("{RELEASE_HOME}/tag/{t}"),
                        None => RELEASE_HOME.to_string(),
                    };
                    let _ = self.ui.open_path(&url);
                    Ok(json!({ "ok": true, "url": url }))
                }
                "save" => {
                    let Some(src) = self.downloaded_path.lock().await.clone() else {
                        return Err(anyhow!("尚未下载更新包"));
                    };
                    if let Some(dir) = self.ui.pick_directory("选择另存更新包目录").await {
                        let name = src
                            .file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or_else(|| "DevKit-update.bin".into());
                        let dst = PathBuf::from(&dir).join(name);
                        tokio::fs::copy(&src, &dst).await?;
                        Ok(json!({ "ok": true, "path": dst.to_string_lossy() }))
                    } else {
                        Ok(json!({ "ok": false, "canceled": true }))
                    }
                }
                "restart" => Ok(json!({ "ok": true, "handoff": "portable-helper" })),
                _ => Err(anyhow!("app-updates 服务未知操作: {action}")),
            }
        })
    }
}
