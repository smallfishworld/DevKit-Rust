pub mod github;
pub mod swapper;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DistributionKind {
    Installer,
    Portable,
    Unsupported,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateState {
    pub phase: String,
    pub current_version: String,
    pub supported: bool,
    pub format: DistributionKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub release: Option<github::ReleaseCandidate>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mirror: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub received: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub speed: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub installable: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message_code: Option<String>,
}

impl UpdateState {
    pub fn idle(current_version: &str, format: DistributionKind) -> Self {
        Self {
            phase: "idle".into(),
            current_version: current_version.into(),
            supported: format != DistributionKind::Unsupported,
            format,
            release: None,
            mirror: None,
            source: None,
            received: None,
            speed: None,
            installable: None,
            message: None,
            message_code: None,
        }
    }
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hasher
        .finalize()
        .iter()
        .map(|b| format!("{:02x}", b))
        .collect()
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
