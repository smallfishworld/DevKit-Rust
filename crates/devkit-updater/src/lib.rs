use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateState {
    pub phase: String,
    pub current_version: String,
    pub supported: bool,
    pub format: String,
    pub latest: Option<serde_json::Value>,
    pub progress: Option<serde_json::Value>,
    pub error: Option<String>,
}

impl UpdateState {
    pub fn idle(current_version: &str) -> Self {
        Self {
            phase: "idle".into(),
            current_version: current_version.into(),
            supported: cfg!(target_os = "windows"),
            format: if cfg!(target_os = "windows") {
                "portable".into()
            } else {
                "unsupported".into()
            },
            latest: None,
            progress: None,
            error: None,
        }
    }
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let digest = hasher.finalize();
    digest.iter().map(|b| format!("{:02x}", b)).collect()
}

pub fn verify_sha256(bytes: &[u8], expected_hex: &str) -> bool {
    sha256_hex(bytes).eq_ignore_ascii_case(expected_hex.trim())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verifies_sha256_checksum() {
        let hex = sha256_hex(b"devkit-rust");
        assert!(verify_sha256(b"devkit-rust", &hex));
        assert!(!verify_sha256(b"devkit-rust!", &hex));
    }
}
