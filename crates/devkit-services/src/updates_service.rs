use crate::config_store::ConfigStore;
use crate::{BoxFuture, EventSink, HostUiBridge, ToolEvent, ToolService};
use anyhow::{anyhow, Result};
use devkit_updater::github::{
    download_with_resume_progress, extract_release_notes_from_tag_page, is_newer_version,
    parse_fallback_redirect, parse_sha256_sidecar, sanitize_mirrors, ReleaseCandidate,
};
use devkit_updater::{
    detect_distribution_kind, expected_windows_asset_name, DistributionKind, UpdateState,
};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Mutex;

const REPO_API_LATEST: &str =
    "https://api.github.com/repos/smallfishworld/DevKit-Rust/releases/latest";
const REPO_WEB_BASE: &str = "https://github.com/smallfishworld/DevKit-Rust";
const RELEASE_HOME: &str = "https://github.com/smallfishworld/DevKit-Rust/releases";
const APP_UPDATES_PANEL: &str = "workbench";
const API_FALLBACK_COOLDOWN: Duration = Duration::from_secs(15 * 60);

enum CheckOutcome {
    Available(ReleaseCandidate),
    Current,
    Publishing,
    Failed(String),
}

pub struct AppUpdatesService {
    sink: Arc<dyn EventSink>,
    store: Arc<ConfigStore>,
    ui: Arc<dyn HostUiBridge>,
    client: reqwest::Client,
    format: DistributionKind,
    state: Mutex<UpdateState>,
    downloaded_path: Mutex<Option<PathBuf>>,
    api_fallback_until: Mutex<Option<Instant>>,
}

impl AppUpdatesService {
    pub fn new(
        sink: Arc<dyn EventSink>,
        store: Arc<ConfigStore>,
        ui: Arc<dyn HostUiBridge>,
    ) -> Self {
        let format = std::env::current_exe()
            .map(|exe| detect_distribution_kind(&exe))
            .unwrap_or(if cfg!(target_os = "windows") {
                DistributionKind::Portable
            } else {
                DistributionKind::Unsupported
            });
        let client = reqwest::Client::builder()
            .user_agent(format!("DevKit-Rust/{}", env!("CARGO_PKG_VERSION")))
            .timeout(Duration::from_secs(20))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self {
            sink,
            store,
            ui,
            client,
            format,
            state: Mutex::new(UpdateState::idle(env!("CARGO_PKG_VERSION"), format)),
            downloaded_path: Mutex::new(None),
            api_fallback_until: Mutex::new(None),
        }
    }

    async fn set_state(&self, next: UpdateState) {
        *self.state.lock().await = next.clone();
        self.sink.emit(ToolEvent {
            tool: "app-updates".into(),
            panel_id: APP_UPDATES_PANEL.into(),
            event_type: "state".into(),
            payload: serde_json::to_value(next).unwrap_or(Value::Null),
        });
    }

    fn expected_asset_name(&self) -> &'static str {
        if cfg!(target_os = "windows") {
            expected_windows_asset_name(self.format)
        } else if cfg!(target_os = "macos") {
            "DevKit-macos-arm64.tar.gz"
        } else {
            "DevKit-linux-x64.tar.gz"
        }
    }

    /// 零配额 GitHub Releases 网页检查通道（首选，避免触发匿名 API 403/429 限流）
    async fn check_via_web_page(
        &self,
        current: &str,
        web_base: &str,
        asset_name: &str,
    ) -> Option<CheckOutcome> {
        let page_resp = self
            .client
            .get(format!("{}/releases/latest", web_base.trim_end_matches('/')))
            .send()
            .await
            .ok()?;
        if !page_resp.status().is_success() {
            return None;
        }
        let final_url = page_resp.url().to_string();
        let (tag, asset_url, sha_url) =
            parse_fallback_redirect(&final_url, web_base, asset_name).ok()?;
        let version = tag.trim_start_matches('v').to_string();
        if !is_newer_version(current, &version) {
            return Some(CheckOutcome::Current);
        }
        let html = page_resp.text().await.unwrap_or_default();
        let notes = extract_release_notes_from_tag_page(&html)
            .unwrap_or_else(|| "未能读取发布说明，请到 GitHub 发布页查看。".into());

        // 若新版本刚发布、CI 仍在上传附件（404），明确返回 publishing 而非报错
        let sha_resp = self.client.get(&sha_url).send().await.ok()?;
        if sha_resp.status() == reqwest::StatusCode::NOT_FOUND {
            return Some(CheckOutcome::Publishing);
        }
        if !sha_resp.status().is_success() {
            return None;
        }
        let sha_txt = sha_resp.text().await.ok()?;
        let sha256 = parse_sha256_sidecar(&sha_txt).ok()?;

        let head = self.client.head(&asset_url).send().await.ok()?;
        if head.status() == reqwest::StatusCode::NOT_FOUND {
            return Some(CheckOutcome::Publishing);
        }
        if !head.status().is_success() {
            return None;
        }
        let bytes = head
            .headers()
            .get(reqwest::header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0);
        if bytes == 0 {
            return Some(CheckOutcome::Publishing);
        }

        Some(CheckOutcome::Available(ReleaseCandidate {
            version,
            tag,
            asset_name: asset_name.into(),
            download_url: asset_url,
            bytes,
            sha256,
            notes,
            via_fallback: true,
        }))
    }

    /// GitHub API 兜底检查通道（仅当网页通道失败或测试显式覆盖 API URL 时调用）
    async fn check_via_api(
        &self,
        current: &str,
        api_url: &str,
        asset_name: &str,
    ) -> CheckOutcome {
        let resp = match self.client.get(api_url).send().await {
            Ok(r) => r,
            Err(e) => return CheckOutcome::Failed(format!("网络请求失败: {e}")),
        };
        if !resp.status().is_success() {
            return CheckOutcome::Failed(format!(
                "检查更新失败，服务器返回 HTTP {}",
                resp.status().as_u16()
            ));
        }
        let body: Value = match resp.json().await {
            Ok(v) => v,
            Err(e) => return CheckOutcome::Failed(format!("解析发布信息失败: {e}")),
        };
        if body.get("draft").and_then(Value::as_bool) == Some(true)
            || body.get("prerelease").and_then(Value::as_bool) == Some(true)
        {
            return CheckOutcome::Current;
        }
        let tag = body
            .get("tag_name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let version = tag.trim_start_matches('v').to_string();
        if !is_newer_version(current, &version) {
            return CheckOutcome::Current;
        }
        let raw_notes = body.get("body").and_then(Value::as_str).unwrap_or("");
        let notes = raw_notes
            .split("## 下载")
            .next()
            .unwrap_or(raw_notes)
            .trim()
            .chars()
            .take(24_000)
            .collect();
        let assets = body
            .get("assets")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let asset = assets
            .iter()
            .find(|a| a.get("name").and_then(Value::as_str) == Some(asset_name));
        let sha_asset = assets.iter().find(|a| {
            a.get("name").and_then(Value::as_str) == Some(format!("{asset_name}.sha256").as_str())
        });
        let Some(a) = asset else {
            return CheckOutcome::Publishing;
        };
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
        if dl.is_empty() || bytes == 0 || sha256.is_empty() {
            return CheckOutcome::Publishing;
        }
        CheckOutcome::Available(ReleaseCandidate {
            version,
            tag,
            asset_name: asset_name.into(),
            download_url: dl,
            bytes,
            sha256,
            notes,
            via_fallback: false,
        })
    }

    async fn check_latest(&self) -> Result<Value> {
        let current = env!("CARGO_PKG_VERSION");
        let asset_name = self.expected_asset_name();
        let custom_api = std::env::var("DEVKIT_UPDATE_API_URL")
            .ok()
            .filter(|s| !s.trim().is_empty());
        let web_base = std::env::var("DEVKIT_UPDATE_WEB_BASE")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| REPO_WEB_BASE.to_string());

        let mut checking = self.state.lock().await.clone();
        checking.phase = "checking".into();
        checking.message = None;
        checking.message_code = None;
        self.set_state(checking).await;

        // 策略对齐老版 9e62944：优先零配额 Releases 网页通道；仅网页失败时按 15 分钟冷却降级 API。
        // 若测试显式配置了 DEVKIT_UPDATE_API_URL，则直接走该地址。
        let outcome = if let Some(api_url) = custom_api {
            self.check_via_api(current, &api_url, asset_name).await
        } else if let Some(web_res) = self.check_via_web_page(current, &web_base, asset_name).await
        {
            web_res
        } else {
            let mut guard = self.api_fallback_until.lock().await;
            let now = Instant::now();
            if guard.map(|until| now < until).unwrap_or(false) {
                CheckOutcome::Failed("GitHub 发布页暂不可用，请稍后重试".into())
            } else {
                *guard = Some(now + API_FALLBACK_COOLDOWN);
                drop(guard);
                self.check_via_api(current, REPO_API_LATEST, asset_name)
                    .await
            }
        };

        let mut next = self.state.lock().await.clone();
        match outcome {
            CheckOutcome::Available(cand) => {
                next.phase = "available".into();
                next.release = Some(cand);
                next.installable = Some(self.format != DistributionKind::Unsupported);
                next.received = None;
                next.speed = None;
                next.message = None;
                next.message_code = None;
            }
            CheckOutcome::Current => {
                next.phase = "current".into();
                next.release = None;
                next.installable = None;
                next.received = None;
                next.speed = None;
                next.message = None;
                next.message_code = None;
            }
            CheckOutcome::Publishing => {
                next.phase = "publishing".into();
                next.release = None;
                next.installable = None;
                next.received = None;
                next.speed = None;
                next.message = Some("新版本安装包正在构建上传中，请稍后再试".into());
                next.message_code = None;
            }
            CheckOutcome::Failed(err) => {
                next.phase = "check-failed".into();
                next.release = None;
                next.message = Some(err);
                next.message_code = Some("UPDATE_CHECK_FAILED".into());
            }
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
        downloading.received = Some(0);
        downloading.speed = None;
        downloading.source = None;
        downloading.message = None;
        downloading.message_code = None;
        self.set_state(downloading).await;

        let mut sources = vec![(cand.download_url.clone(), None)];
        // 本地回环地址直连测试时不拼接第三方 GitHub 镜像
        if !cand.download_url.starts_with("http://127.0.0.1")
            && !cand.download_url.starts_with("http://localhost")
        {
            for m in mirrors {
                sources.push((format!("{m}{}", cand.download_url), Some(m)));
            }
        }

        let mut last_err = None;
        let mut used_mirror = None;
        for (url, mirror_label) in sources {
            let sink = self.sink.clone();
            let base_state = self.state.lock().await.clone();
            let started = Instant::now();
            let mut last_emit = Instant::now() - std::time::Duration::from_secs(1);
            let source_host = mirror_label.as_deref().and_then(|m| {
                reqwest::Url::parse(m)
                    .ok()
                    .and_then(|u| u.host_str().map(str::to_string))
            });
            match download_with_resume_progress(
                &self.client,
                &url,
                &part_path,
                cand.bytes,
                &cand.sha256,
                |received, total| {
                    let now = Instant::now();
                    if now.duration_since(last_emit).as_millis() >= 120 || received >= total {
                        last_emit = now;
                        let elapsed = started.elapsed().as_secs_f64().max(0.05);
                        let speed = (received as f64 / elapsed) as u64;
                        let mut prog = base_state.clone();
                        prog.phase = "downloading".into();
                        prog.received = Some(received);
                        prog.speed = if speed > 0 { Some(speed) } else { None };
                        prog.source = source_host.clone();
                        sink.emit(ToolEvent {
                            tool: "app-updates".into(),
                            panel_id: APP_UPDATES_PANEL.into(),
                            event_type: "state".into(),
                            payload: serde_json::to_value(prog).unwrap_or(Value::Null),
                        });
                    }
                },
            )
            .await
            {
                Ok(()) => {
                    if final_path.exists() {
                        let _ = tokio::fs::remove_file(&final_path).await;
                    }
                    tokio::fs::rename(&part_path, &final_path).await?;
                    used_mirror = source_host.or(mirror_label);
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
            failed.phase = "available".into();
            failed.received = None;
            failed.speed = None;
            failed.message = Some(e.to_string());
            failed.message_code = Some("UPDATE_DOWNLOAD_FAILED".into());
            self.set_state(failed).await;
            return Err(e);
        }

        *self.downloaded_path.lock().await = Some(final_path.clone());
        let mut ready = self.state.lock().await.clone();
        ready.phase = "ready".into();
        ready.received = Some(cand.bytes);
        ready.speed = None;
        ready.mirror = used_mirror.clone();
        ready.source = used_mirror;
        ready.message = None;
        ready.message_code = None;
        self.set_state(ready.clone()).await;
        Ok(serde_json::to_value(ready)?)
    }

    async fn restart_and_apply(&self) -> Result<Value> {
        let Some(downloaded) = self.downloaded_path.lock().await.clone() else {
            return Err(anyhow!("尚未下载更新包"));
        };
        if !downloaded.exists() {
            return Err(anyhow!("已下载的更新包不存在: {}", downloaded.display()));
        }

        let current_exe = std::env::current_exe()?;
        let mut preparing = self.state.lock().await.clone();
        preparing.phase = "preparing".into();
        preparing.message = None;
        self.set_state(preparing).await;

        if std::env::var("DEVKIT_UPDATE_DRY_RUN").ok().as_deref() == Some("1") {
            return Ok(json!({
                "ok": true,
                "handoff": format!("{:?}", self.format).to_ascii_lowercase(),
                "dryRun": true,
                "target": current_exe.to_string_lossy(),
                "downloaded": downloaded.to_string_lossy()
            }));
        }

        // 按 Windows 分发形态分别执行安全升级（全部已完成 SHA-256 校验）：
        // - Installer: 拉起官方 NSIS 安装包原位覆盖升级并维护开始菜单/注册表，主程序退出让出文件锁
        // - Zip: 从 ZIP 提取新 DevKit.exe 原位重命名替换，100% 保留目录内所有用户文件
        // - Portable: 单文件原位重命名替换（当前 exe -> *.old，新版 -> 当前 exe，失败自动回滚）
        match self.format {
            DistributionKind::Installer => {
                std::process::Command::new(&downloaded)
                    .env("DEVKIT_UPDATE_HANDOFF", "1")
                    .spawn()?;
                tokio::spawn(async {
                    tokio::time::sleep(std::time::Duration::from_millis(150)).await;
                    std::process::exit(0);
                });
                Ok(json!({ "ok": true, "handoff": "installer-setup" }))
            }
            DistributionKind::Zip => {
                let exe_for_swap = current_exe.clone();
                let dl_for_swap = downloaded.clone();
                tokio::task::spawn_blocking(move || {
                    devkit_updater::swapper::replace_from_zip_archive(&exe_for_swap, &dl_for_swap)
                })
                .await
                .map_err(|e| anyhow!("解压版更新替换任务异常: {e}"))??;

                let _ = tokio::fs::remove_file(&downloaded).await;
                std::process::Command::new(&current_exe)
                    .env("DEVKIT_UPDATE_HANDOFF", "1")
                    .spawn()?;
                tokio::spawn(async {
                    tokio::time::sleep(std::time::Duration::from_millis(120)).await;
                    std::process::exit(0);
                });
                Ok(json!({ "ok": true, "handoff": "zip-in-place" }))
            }
            DistributionKind::Portable => {
                let exe_for_swap = current_exe.clone();
                let dl_for_swap = downloaded.clone();
                tokio::task::spawn_blocking(move || {
                    devkit_updater::swapper::replace_single_executable_in_place(
                        &exe_for_swap,
                        &dl_for_swap,
                    )
                })
                .await
                .map_err(|e| anyhow!("便携版更新替换任务异常: {e}"))??;

                let _ = tokio::fs::remove_file(&downloaded).await;
                std::process::Command::new(&current_exe)
                    .env("DEVKIT_UPDATE_HANDOFF", "1")
                    .spawn()?;
                tokio::spawn(async {
                    tokio::time::sleep(std::time::Duration::from_millis(120)).await;
                    std::process::exit(0);
                });
                Ok(json!({ "ok": true, "handoff": "portable-in-place" }))
            }
            DistributionKind::Unsupported => {
                Err(anyhow!("当前平台不支持应用内自动替换，请前往 GitHub 发布页下载"))
            }
        }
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
                "restart" => self.restart_and_apply().await,
                _ => Err(anyhow!("app-updates 服务未知操作: {action}")),
            }
        })
    }
}
