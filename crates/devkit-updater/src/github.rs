use anyhow::{anyhow, Result};
use semver::Version;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::Path;
use std::time::Duration;
use tokio::io::{AsyncSeekExt, AsyncWriteExt};
use url::Url;

pub const DEFAULT_MIRRORS: &[&str] = &[
    "https://gh-proxy.com/",
    "https://ghfast.top/",
];

const CHUNK_IDLE_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_RESUME_ATTEMPTS: usize = 4;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct ReleaseCandidate {
    pub version: String,
    pub tag: String,
    pub asset_name: String,
    pub download_url: String,
    pub bytes: u64,
    pub sha256: String,
    pub notes: String,
    pub via_fallback: bool,
}

pub fn sanitize_mirrors(custom: Option<&[String]>) -> Vec<String> {
    let mut valid = Vec::new();
    if let Some(list) = custom {
        for raw in list {
            let trimmed = raw.trim();
            if let Ok(u) = Url::parse(trimmed) {
                if u.scheme() == "https" && u.username().is_empty() && u.password().is_none() {
                    let normalized = if trimmed.ends_with('/') {
                        trimmed.to_string()
                    } else {
                        format!("{trimmed}/")
                    };
                    if !valid.contains(&normalized) {
                        valid.push(normalized);
                    }
                }
            }
        }
    }
    if valid.is_empty() {
        DEFAULT_MIRRORS.iter().map(|s| (*s).to_string()).collect()
    } else {
        valid
    }
}

pub fn is_newer_version(current: &str, candidate: &str) -> bool {
    let Ok(cur) = Version::parse(current.trim_start_matches('v')) else {
        return false;
    };
    let Ok(next) = Version::parse(candidate.trim_start_matches('v')) else {
        return false;
    };
    next > cur
}

/// 解析 `<asset>.sha256` 边车文件内容（兼容 `sha256sum` 格式 `<hex>  <filename>` 或纯 64 位 hex）
pub fn parse_sha256_sidecar(content: &str) -> Result<String> {
    let token = content
        .split_whitespace()
        .next()
        .ok_or_else(|| anyhow!("sha256 边车文件为空"))?;
    if token.len() != 64 || !token.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(anyhow!("sha256 边车校验和格式无效"));
    }
    Ok(token.to_ascii_lowercase())
}

/// 从 `/releases/latest` 跳转后的最终 URL 提取 tag 并拼装直链与边车 URL（严格校验同源同仓库路径）
pub fn parse_fallback_redirect(
    redirected_url: &str,
    repo_base: &str,
    asset_name: &str,
) -> Result<(String, String, String)> {
    let base_url = Url::parse(repo_base).map_err(|_| anyhow!("无效的仓库基础地址"))?;
    let u = Url::parse(redirected_url).map_err(|_| anyhow!("无效的发布页跳转地址"))?;
    if u.scheme() != base_url.scheme() || u.host_str() != base_url.host_str() {
        return Err(anyhow!("发布页跳转域名与官方仓库不匹配"));
    }
    let expected_prefix = format!("{}/releases/tag/", base_url.path().trim_end_matches('/'));
    let Some(rest) = u.path().strip_prefix(&expected_prefix) else {
        return Err(anyhow!("发布页路径不匹配 {expected_prefix}<tag>"));
    };
    let tag = rest
        .split('/')
        .next()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow!("发布页地址缺少版本 tag"))?;

    let base = repo_base.trim_end_matches('/');
    let asset_url = format!("{base}/releases/download/{tag}/{asset_name}");
    let sha_url = format!("{asset_url}.sha256");
    Ok((tag.to_string(), asset_url, sha_url))
}

/// 从 GitHub Releases 标签页 HTML 中提取真实发布说明纯文本（避免网页通道只显示占位文案）
pub fn extract_release_notes_from_tag_page(html: &str) -> Option<String> {
    let anchor = html.find(r#"data-test-selector="body-content""#)?;
    let start = html[..anchor].rfind("<div")?;
    let slice = &html[start..];

    let mut depth: i32 = 0;
    let mut pos = 0usize;
    let mut end = None;
    while pos < slice.len() {
        let Some(rel) = slice[pos..].find('<') else {
            break;
        };
        let tag_start = pos + rel;
        let Some(rel_end) = slice[tag_start..].find('>') else {
            break;
        };
        let tag_end = tag_start + rel_end + 1;
        let tag = &slice[tag_start..tag_end];
        let lower = tag.to_ascii_lowercase();
        if lower.starts_with("<div") && !lower.ends_with("/>") {
            depth += 1;
        } else if lower.starts_with("</div") {
            depth -= 1;
            if depth == 0 {
                end = Some(tag_end);
                break;
            }
        }
        pos = tag_end;
    }
    let body_html = &slice[..end?];

    // HTML -> 纯文本
    let mut out = String::with_capacity(body_html.len());
    let mut in_tag = false;
    let mut tag_buf = String::new();
    for ch in body_html.chars() {
        if ch == '<' {
            in_tag = true;
            tag_buf.clear();
        } else if ch == '>' && in_tag {
            in_tag = false;
            let t = tag_buf.trim().to_ascii_lowercase();
            if t.starts_with("li") && !t.starts_with("link") {
                out.push_str("\n• ");
            } else if t.starts_with("br")
                || t.starts_with("/p")
                || t.starts_with("/li")
                || t.starts_with("/div")
                || t.starts_with("/ul")
                || t.starts_with("/ol")
                || t.starts_with("/h")
                || t.starts_with("/tr")
                || t.starts_with("/pre")
            {
                out.push('\n');
            }
        } else if in_tag {
            tag_buf.push(ch);
        } else {
            out.push(ch);
        }
    }

    let decoded = out
        .replace("&nbsp;", " ")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&apos;", "'")
        .replace("&amp;", "&");

    let mut lines: Vec<&str> = Vec::new();
    for line in decoded.lines() {
        let trimmed = line.trim();
        if trimmed == "下载" || trimmed == "## 下载" {
            break;
        }
        if trimmed.is_empty() && lines.last().map(|l| l.is_empty()).unwrap_or(true) {
            continue;
        }
        lines.push(trimmed);
    }
    let text = lines.join("\n").trim().to_string();
    if text.len() < 4 {
        None
    } else {
        Some(text.chars().take(24_000).collect())
    }
}

/// 根据官方直连实测吞吐与镜像吞吐决定下载来源（直连达标时绝不经过第三方镜像）
pub fn choose_download_source(
    official_url: &str,
    official_bps: u64,
    mirror_probes: &[(String, u64)],
    direct_threshold_bps: u64,
) -> (String, Option<String>) {
    if official_bps >= direct_threshold_bps {
        return (official_url.to_string(), None);
    }
    if let Some((best_mirror, best_bps)) = mirror_probes.iter().max_by_key(|(_, bps)| *bps) {
        if *best_bps > official_bps.saturating_mul(2) && *best_bps > 0 {
            let prefix = if best_mirror.ends_with('/') {
                best_mirror.clone()
            } else {
                format!("{best_mirror}/")
            };
            return (format!("{prefix}{official_url}"), Some(prefix));
        }
    }
    (official_url.to_string(), None)
}

/// 支持 HTTP Range 断点续传、单块 30s 空闲超时防假死、Content-Length 校验与 SHA-256 校验的流式下载
pub async fn download_with_resume_progress<F>(
    client: &reqwest::Client,
    url: &str,
    dest_part: &Path,
    expected_bytes: u64,
    expected_sha256: &str,
    mut on_progress: F,
) -> Result<()>
where
    F: FnMut(u64, u64),
{
    let mut last_err: Option<anyhow::Error> = None;

    for attempt in 0..MAX_RESUME_ATTEMPTS {
        let existing = tokio::fs::metadata(dest_part)
            .await
            .map(|m| m.len())
            .unwrap_or(0);
        let mut start = if existing < expected_bytes { existing } else { 0 };

        let mut req = client.get(url);
        if start > 0 {
            req = req.header("Range", format!("bytes={start}-"));
        }
        let resp = match tokio::time::timeout(CHUNK_IDLE_TIMEOUT, req.send()).await {
            Ok(Ok(r)) => r,
            Ok(Err(e)) => {
                last_err = Some(anyhow!("下载请求失败: {e}"));
                continue;
            }
            Err(_) => {
                last_err = Some(anyhow!("下载连接超时（30s 无响应）"));
                continue;
            }
        };
        if !resp.status().is_success() {
            return Err(anyhow!("下载请求失败，状态码: {}", resp.status()));
        }
        if start > 0 && resp.status() != reqwest::StatusCode::PARTIAL_CONTENT {
            start = 0;
        }
        if let Some(cl) = resp
            .headers()
            .get(reqwest::header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.parse::<u64>().ok())
        {
            if cl > 0 && start + cl != expected_bytes {
                return Err(anyhow!(
                    "更新包大小与发布信息不符：期望 {expected_bytes} 字节，响应 {} 字节",
                    start + cl
                ));
            }
        }

        let mut file = tokio::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(start == 0)
            .open(dest_part)
            .await?;
        if start > 0 {
            file.seek(std::io::SeekFrom::Start(start)).await?;
        }

        let mut received = start;
        on_progress(received, expected_bytes);
        let mut resp = resp;
        let mut stream_err = None;
        loop {
            match tokio::time::timeout(CHUNK_IDLE_TIMEOUT, resp.chunk()).await {
                Ok(Ok(Some(chunk))) => {
                    if received + chunk.len() as u64 > expected_bytes {
                        return Err(anyhow!("下载字节数超出预期，疑似损坏或被劫持"));
                    }
                    file.write_all(&chunk).await?;
                    received += chunk.len() as u64;
                    on_progress(received, expected_bytes);
                }
                Ok(Ok(None)) => break,
                Ok(Err(e)) => {
                    stream_err = Some(anyhow!("下载流中断: {e}"));
                    break;
                }
                Err(_) => {
                    stream_err = Some(anyhow!("下载超时（30s 无新数据）"));
                    break;
                }
            }
        }
        file.flush().await?;
        drop(file);

        if let Some(e) = stream_err {
            last_err = Some(e);
            if attempt + 1 < MAX_RESUME_ATTEMPTS {
                continue;
            }
            break;
        }
        if received == expected_bytes {
            last_err = None;
            break;
        }
        last_err = Some(anyhow!(
            "下载长度不匹配：期望 {expected_bytes} 字节，实际 {received} 字节"
        ));
    }

    if let Some(err) = last_err {
        return Err(err);
    }

    let full = tokio::fs::read(dest_part).await?;
    if full.len() as u64 != expected_bytes {
        return Err(anyhow!(
            "下载长度不匹配：期望 {expected_bytes} 字节，实际 {} 字节",
            full.len()
        ));
    }
    let mut hasher = Sha256::new();
    hasher.update(&full);
    let actual: String = hasher
        .finalize()
        .iter()
        .map(|b| format!("{:02x}", b))
        .collect();
    if !actual.eq_ignore_ascii_case(expected_sha256.trim()) {
        return Err(anyhow!("下载文件 SHA-256 校验失败"));
    }
    Ok(())
}

/// 支持 HTTP Range 断点续传的下载与流式 SHA-256 校验
pub async fn download_with_resume(
    client: &reqwest::Client,
    url: &str,
    dest_part: &Path,
    expected_bytes: u64,
    expected_sha256: &str,
) -> Result<()> {
    download_with_resume_progress(client, url, dest_part, expected_bytes, expected_sha256, |_, _| {})
        .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_fallback_redirect_and_sha256_sidecar() {
        let (tag, asset, sha) = parse_fallback_redirect(
            "https://github.com/smallfishworld/DevKit-Rust/releases/tag/v0.4.0",
            "https://github.com/smallfishworld/DevKit-Rust",
            "DevKit-win-x64.zip",
        )
        .unwrap();
        assert_eq!(tag, "v0.4.0");
        assert!(asset.ends_with("/releases/download/v0.4.0/DevKit-win-x64.zip"));
        assert!(sha.ends_with(".sha256"));

        let hex = "0123456789abcdef".repeat(4);
        assert_eq!(
            parse_sha256_sidecar(&format!("{hex}  DevKit-win-x64.zip\n")).unwrap(),
            hex
        );
    }

    #[test]
    fn prefers_official_direct_when_fast_and_switches_mirror_when_slow() {
        let url = "https://github.com/smallfishworld/DevKit-Rust/releases/download/v0.4.0/DevKit-win-x64.zip";
        let (chosen, mirror) = choose_download_source(
            url,
            2_000_000,
            &[("https://gh-proxy.com/".into(), 10_000_000)],
            1_000_000,
        );
        assert_eq!(chosen, url);
        assert!(mirror.is_none());

        let (chosen2, mirror2) = choose_download_source(
            url,
            50_000,
            &[("https://gh-proxy.com/".into(), 3_000_000)],
            1_000_000,
        );
        assert!(chosen2.starts_with("https://gh-proxy.com/https://github.com/"));
        assert_eq!(mirror2.as_deref(), Some("https://gh-proxy.com/"));
    }

    #[test]
    fn sanitizes_custom_mirror_prefixes() {
        let m = sanitize_mirrors(Some(&[
            "http://insecure.example.com".into(),
            "https://fast.mirror.example/p".into(),
        ]));
        assert_eq!(m, vec!["https://fast.mirror.example/p/"]);
    }

    #[test]
    fn extracts_release_notes_and_compares_prerelease_semver() {
        let html = r#"<html><div class="markdown-body" data-test-selector="body-content">
            <p>修复终端输入与 CH340 串口问题</p>
            <ul><li>新增解压版与安装版</li><li>支持单文件原位自更新</li></ul>
            <h2>下载</h2>
            <p>这里不应被包含</p>
        </div></html>"#;
        let notes = extract_release_notes_from_tag_page(html).unwrap();
        assert!(notes.contains("修复终端输入"));
        assert!(notes.contains("• 新增解压版与安装版"));
        assert!(!notes.contains("这里不应被包含"));

        assert!(is_newer_version("0.1.0-beta.1", "0.1.0-beta.2"));
        assert!(is_newer_version("0.1.0-beta.2", "0.1.0"));
        assert!(!is_newer_version("0.1.0", "0.1.0-beta.3"));
        assert!(!is_newer_version("0.1.0", "0.1.0"));
    }
}
