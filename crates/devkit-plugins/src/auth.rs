use anyhow::{anyhow, Result};
use reqwest::redirect::Policy;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use url::Url;

const DEFAULT_AUTH_USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36 Edg/131.0.0.0 DevKit/0.1.1";

/// 进程内存受控 Cookie 缓存：当独立分区登录窗关闭后仍可安全复用于同源代发，绝不落盘或暴露给插件
#[derive(Default)]
pub struct CachedCookieJar {
    partitions: Mutex<HashMap<String, Vec<(String, String)>>>,
}

impl CachedCookieJar {
    pub fn update(&self, partition_id: &str, cookies: Vec<(String, String)>) {
        if let Ok(mut g) = self.partitions.lock() {
            g.insert(partition_id.to_string(), cookies);
        }
    }

    pub fn get(&self, partition_id: &str) -> Option<Vec<(String, String)>> {
        self.partitions
            .lock()
            .ok()
            .and_then(|g| g.get(partition_id).cloned())
    }

    pub fn clear(&self, partition_id: &str) {
        if let Ok(mut g) = self.partitions.lock() {
            g.remove(partition_id);
        }
    }
}

pub const MAX_RESPONSE_BYTES: usize = 65_536;
const FORBIDDEN_HEADERS: &[&str] = &[
    "cookie",
    "host",
    "content-length",
    "connection",
    "transfer-encoding",
    "expect",
    "upgrade",
];

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuthScope {
    pub login_url: String,
    pub allowed_origins: Vec<String>,
}

impl AuthScope {
    pub fn validate(login_url: &str, auth_origins: &[String]) -> Result<Self, String> {
        let parsed = Url::parse(login_url).map_err(|_| "loginUrl 不是有效地址".to_string())?;
        if parsed.scheme() != "https"
            || !parsed.username().is_empty()
            || parsed.password().is_some()
            || parsed.fragment().is_some()
        {
            return Err("loginUrl 必须是干净的 HTTPS 地址".into());
        }
        if auth_origins.len() > 16 {
            return Err("authOrigins 最多允许 16 个来源".into());
        }
        let mut set = HashSet::new();
        set.insert(parsed.origin().ascii_serialization());
        for raw in auth_origins {
            let u = Url::parse(raw).map_err(|_| format!("authOrigins 包含无效地址: {raw}"))?;
            if (u.scheme() != "https" && u.scheme() != "http")
                || u.path() != "/"
                || u.query().is_some()
                || u.fragment().is_some()
            {
                return Err(format!("authOrigins 只能包含协议、主机和端口: {raw}"));
            }
            set.insert(u.origin().ascii_serialization());
        }
        Ok(Self {
            login_url: parsed.to_string(),
            allowed_origins: set.into_iter().collect(),
        })
    }

    /// 对齐原版 DevKit 的分区哈希键：按排序后的允许来源计算 SHA-256 前 24 位十六进制，
    /// 保证同源登录态跨实例/重启稳定复用，且始终为合法目录名与 Tauri 窗口标签。
    pub fn partition_key(&self) -> String {
        let mut sorted = self.allowed_origins.clone();
        sorted.sort();
        let joined = sorted.join("\n");
        let digest = Sha256::digest(joined.as_bytes());
        let mut hex = String::with_capacity(24);
        for b in &digest[..12] {
            use std::fmt::Write as _;
            let _ = write!(hex, "{b:02x}");
        }
        hex
    }

    pub fn validate_request_target(
        &self,
        target_url: &str,
        headers: &[(String, String)],
    ) -> Result<Url, String> {
        let u = Url::parse(target_url).map_err(|_| "请求地址无效".to_string())?;
        let origin = u.origin().ascii_serialization();
        if !self.allowed_origins.iter().any(|o| o == &origin) {
            return Err(format!("请求目标超出 auth.session 允许来源: {origin}"));
        }
        for (k, _) in headers {
            let lower = k.to_ascii_lowercase();
            if FORBIDDEN_HEADERS.contains(&lower.as_str()) {
                return Err(format!("禁止覆盖宿主受控请求头: {k}"));
            }
        }
        Ok(u)
    }
}

/// 由 Tauri 宿主通过 `WebviewWindow::cookies_for_url` 实现的底层安全 Cookie 提供器
pub trait CookieProvider: Send + Sync {
    fn cookies_for_url(&self, partition_id: &str, target_url: &Url) -> Result<Vec<(String, String)>>;
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuthProxyRequest {
    pub method: String,
    pub url: String,
    #[serde(default)]
    pub headers: Vec<(String, String)>,
    pub body: Option<String>,
    pub timeout_ms: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuthProxyResponse {
    pub status: u16,
    pub body: String,
    pub truncated: bool,
}

/// 托管认证宿主：提取隔离分区 Cookie 并由 Rust 后端代发同源请求，Cookie 永不返回插件
pub struct AuthSessionHost {
    client: reqwest::Client,
    cookies: Arc<dyn CookieProvider>,
}

impl AuthSessionHost {
    pub fn new(cookies: Arc<dyn CookieProvider>) -> Result<Self> {
        let client = reqwest::Client::builder()
            .redirect(Policy::none())
            .build()?;
        Ok(Self { client, cookies })
    }

    pub async fn proxy_request(
        &self,
        capabilities: &HashSet<String>,
        scope: &AuthScope,
        partition_id: &str,
        req: AuthProxyRequest,
    ) -> Result<AuthProxyResponse> {
        if !capabilities.contains("auth.session") {
            return Err(anyhow!("插件未声明 auth.session 能力，拒绝调用"));
        }
        let target = scope
            .validate_request_target(&req.url, &req.headers)
            .map_err(|e| anyhow!(e))?;

        let cookie_pairs = self.cookies.cookies_for_url(partition_id, &target)?;
        let method = reqwest::Method::from_bytes(req.method.as_bytes())
            .map_err(|_| anyhow!("不支持的 HTTP 方法: {}", req.method))?;

        let has_header = |name: &str| -> bool {
            req.headers
                .iter()
                .any(|(k, _)| k.eq_ignore_ascii_case(name))
        };
        let target_origin = target.origin().ascii_serialization();

        let timeout = Duration::from_millis(req.timeout_ms.unwrap_or(15_000).clamp(1_000, 300_000));
        let mut builder = self.client.request(method, target).timeout(timeout);
        for (k, v) in &req.headers {
            builder = builder.header(k.as_str(), v.as_str());
        }
        // 对齐原版 DevKit auth.ts 默认请求头（Origin / Referer / User-Agent / POST JSON Content-Type）
        if !has_header("origin") {
            builder = builder.header("Origin", target_origin);
        }
        if !has_header("referer") {
            builder = builder.header("Referer", &scope.login_url);
        }
        if !has_header("user-agent") {
            builder = builder.header("User-Agent", DEFAULT_AUTH_USER_AGENT);
        }
        if req.body.is_some() && !has_header("content-type") {
            builder = builder.header("Content-Type", "application/json");
        }
        if !cookie_pairs.is_empty() {
            let cookie_header = cookie_pairs
                .iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect::<Vec<_>>()
                .join("; ");
            builder = builder.header("Cookie", cookie_header);
        }
        if let Some(body) = req.body {
            if body.len() > MAX_RESPONSE_BYTES {
                return Err(anyhow!("请求体超过 64 KiB 限制"));
            }
            builder = builder.body(body);
        }

        let resp = builder.send().await?;
        let status = resp.status().as_u16();
        let bytes = resp.bytes().await?;
        let truncated = bytes.len() > MAX_RESPONSE_BYTES;
        let slice = &bytes[..bytes.len().min(MAX_RESPONSE_BYTES)];
        let body = String::from_utf8_lossy(slice).into_owned();

        Ok(AuthProxyResponse {
            status,
            body,
            truncated,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct MockCookies;
    impl CookieProvider for MockCookies {
        fn cookies_for_url(&self, _p: &str, _u: &Url) -> Result<Vec<(String, String)>> {
            Ok(vec![("SESSIONID".into(), "secret-http-only".into())])
        }
    }

    #[test]
    fn enforces_auth_scope_origin_and_forbidden_headers() {
        let scope = AuthScope::validate("https://auth.example.com/login", &[]).unwrap();
        assert!(scope
            .validate_request_target("https://auth.example.com/api/me", &[])
            .is_ok());
        assert!(scope
            .validate_request_target("https://evil.example.org/steal", &[])
            .is_err());
        assert!(scope
            .validate_request_target(
                "https://auth.example.com/api/me",
                &[("Cookie".into(), "a=b".into())]
            )
            .is_err());
    }

    #[tokio::test]
    async fn rejects_proxy_without_capability() {
        let host = AuthSessionHost::new(Arc::new(MockCookies)).unwrap();
        let scope = AuthScope::validate("https://auth.example.com/login", &[]).unwrap();
        let res = host
            .proxy_request(
                &HashSet::new(),
                &scope,
                "part-1",
                AuthProxyRequest {
                    method: "GET".into(),
                    url: "https://auth.example.com/api".into(),
                    headers: vec![],
                    body: None,
                    timeout_ms: None,
                },
            )
            .await;
        assert!(res.is_err());
    }
}
