pub mod auth;
pub mod bridge;
pub mod runtime;
pub mod sources;

use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PluginSnapshot {
    pub ok: bool,
    pub host_version: String,
    pub plugins: Vec<Value>,
    pub instances: Vec<Value>,
    pub statuses: Vec<Value>,
    pub logs: Vec<Value>,
    pub sources: Vec<Value>,
}

impl PluginSnapshot {
    pub fn empty(host_version: &str) -> Self {
        Self {
            ok: true,
            host_version: host_version.to_string(),
            plugins: Vec::new(),
            instances: Vec::new(),
            statuses: Vec::new(),
            logs: Vec::new(),
            sources: Vec::new(),
        }
    }
}
