use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashSet;
use url::Url;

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
        if parsed.scheme() != "https" || !parsed.username().is_empty() || parsed.password().is_some() || parsed.fragment().is_some() {
            return Err("loginUrl 必须是干净的 HTTPS 地址".into());
        }
        if auth_origins.len() > 16 {
            return Err("authOrigins 最多允许 16 个来源".into());
        }
        let mut set = HashSet::new();
        set.insert(parsed.origin().ascii_serialization());
        for raw in auth_origins {
            let u = Url::parse(raw).map_err(|_| format!("authOrigins 包含无效地址: {raw}"))?;
            if (u.scheme() != "https" && u.scheme() != "http") || u.path() != "/" || u.query().is_some() || u.fragment().is_some() {
                return Err(format!("authOrigins 只能包含协议、主机和端口: {raw}"));
            }
            set.insert(u.origin().ascii_serialization());
        }
        Ok(Self {
            login_url: parsed.to_string(),
            allowed_origins: set.into_iter().collect(),
        })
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

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginSnapshot {
    pub plugins: Vec<Value>,
    pub instances: Vec<Value>,
    pub statuses: Value,
    pub logs: Vec<Value>,
    pub sources: Vec<Value>,
}

impl Default for PluginSnapshot {
    fn default() -> Self {
        Self {
            plugins: Vec::new(),
            instances: Vec::new(),
            statuses: Value::Object(Default::default()),
            logs: Vec::new(),
            sources: Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
