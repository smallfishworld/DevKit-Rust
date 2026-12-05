use anyhow::Result;
use serde_json::{Map, Value};
use std::path::PathBuf;
use tokio::sync::Mutex;

pub struct ConfigStore {
    path: PathBuf,
    lock: Mutex<()>,
}

impl ConfigStore {
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            lock: Mutex::new(()),
        }
    }

    pub fn default_location() -> Self {
        let base = dirs::config_dir()
            .unwrap_or_else(std::env::temp_dir)
            .join("DevKit-Rust");
        Self::new(base.join("config.json"))
    }

    pub fn data_dir(&self) -> PathBuf {
        self.path
            .parent()
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir)
    }

    pub async fn get_section(&self, section: &str, default: Value) -> Value {
        let _guard = self.lock.lock().await;
        let Ok(raw) = tokio::fs::read_to_string(&self.path).await else {
            return default;
        };
        let Ok(Value::Object(map)) = serde_json::from_str::<Value>(&raw) else {
            return default;
        };
        map.get(section).cloned().unwrap_or(default)
    }

    pub async fn set_section(&self, section: &str, value: Value) -> Result<()> {
        let _guard = self.lock.lock().await;
        if let Some(parent) = self.path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        let mut map = match tokio::fs::read_to_string(&self.path).await {
            Ok(raw) => match serde_json::from_str::<Value>(&raw) {
                Ok(Value::Object(m)) => m,
                _ => Map::new(),
            },
            Err(_) => Map::new(),
        };
        map.insert(section.to_string(), value);
        let serialized = serde_json::to_string_pretty(&Value::Object(map))?;
        tokio::fs::write(&self.path, serialized).await?;
        Ok(())
    }
}
