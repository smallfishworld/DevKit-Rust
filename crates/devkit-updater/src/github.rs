use anyhow::{anyhow, Result};
use semver::Version;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::Path;
use tokio::io::{AsyncSeekExt, AsyncWriteExt};
use url::Url;

pub const DEFAULT_MIRRORS: &[&str] = &[
    "https://gh-proxy.com/",
    "https://mirror.ghproxy.com/",
];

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

/// 当 GitHub API 403/429 限流时，从 `/releases/latest` 重定向 URL 末尾提取 tag 并拼装直链与边车 URL
pub fn parse_fallback_redirect(
    redirected_url: &str,
    repo_base: &str,
    asset_name: &str,
) -> Result<(String, String, String)> {
    let u = Url::parse(redirected_url).map_err(|_| anyhow!("无效的发布页跳转地址"))?;
    let segs: Vec<&str> = u
        .path_segments()
        .ok_or_else(|| anyhow!("发布页路径为空"))?
        .collect();
    let tag_pos = segs
        .iter()
        .position(|s| *s == "tag")
        .ok_or_else(|| anyhow!("发布页地址不包含 /tag/"))?;
    let tag = segs
        .get(tag_pos + 1)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow!("发布页地址缺少版本 tag"))?;

    let base = repo_base.trim_end_matches('/');
    let asset_url = format!("{base}/releases/download/{tag}/{asset_name}");
    let sha_url = format!("{asset_url}.sha256");
    Ok(((*tag).to_string(), asset_url, sha_url))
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

/// 支持 HTTP Range 断点续传的流式下载与 SHA-256 校验（带进度回调）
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
    let existing = tokio::fs::metadata(dest_part)
        .await
        .map(|m| m.len())
        .unwrap_or(0);
    let mut start = if existing < expected_bytes { existing } else { 0 };

    let mut req = client.get(url);
    if start > 0 {
        req = req.header("Range", format!("bytes={start}-"));
    }
    let mut resp = req.send().await?;
    if !resp.status().is_success() {
        return Err(anyhow!("下载请求失败，状态码: {}", resp.status()));
    }
    if start > 0 && resp.status() != reqwest::StatusCode::PARTIAL_CONTENT {
        start = 0;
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
    while let Some(chunk) = resp.chunk().await? {
        file.write_all(&chunk).await?;
        received += chunk.len() as u64;
        on_progress(received, expected_bytes);
    }
    file.flush().await?;
    drop(file);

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
}
