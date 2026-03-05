use std::path::{Path, PathBuf};

use serde::Deserialize;

/// Configuration for the attestation and secret management subsystem.
#[derive(Debug, Clone, Deserialize)]
pub struct SecretsConfig {
    /// Path to TPM2 device.
    #[serde(default = "default_tpm_device")]
    pub tpm_device: PathBuf,

    /// PCR indices required for attestation policy.
    #[serde(default = "default_pcr_policy")]
    pub pcr_policy: Vec<u32>,

    /// Token lifetime in seconds (default: 900 = 15 minutes).
    #[serde(default = "default_token_lifetime_secs")]
    pub token_lifetime_secs: u64,

    /// Path to Ed25519 token signing key (TPM2-sealed).
    #[serde(default = "default_token_signing_key_path")]
    pub token_signing_key_path: PathBuf,

    /// Base directory for tenant secret storage.
    #[serde(default = "default_secret_store_dir")]
    pub secret_store_dir: PathBuf,

    /// Directory for known-good PCR values and policies.
    #[serde(default = "default_known_good_pcrs_dir")]
    pub known_good_pcrs_dir: PathBuf,

    /// Max attestation attempts per workload per 60 seconds.
    #[serde(default = "default_max_attestation_attempts")]
    pub max_attestation_attempts: u32,

    /// Whether TPM2 is available (false = file-based fallback).
    #[serde(default)]
    pub tpm_enabled: bool,
}

fn default_tpm_device() -> PathBuf {
    PathBuf::from("/dev/tpm0")
}

fn default_pcr_policy() -> Vec<u32> {
    vec![0, 1, 7, 11, 14]
}

fn default_token_lifetime_secs() -> u64 {
    900
}

fn default_token_signing_key_path() -> PathBuf {
    PathBuf::from("/var/lib/ironkata/secrets/token.key")
}

fn default_secret_store_dir() -> PathBuf {
    PathBuf::from("/var/lib/ironkata/secrets")
}

fn default_known_good_pcrs_dir() -> PathBuf {
    PathBuf::from("/var/lib/ironkata/attestation")
}

fn default_max_attestation_attempts() -> u32 {
    5
}

impl Default for SecretsConfig {
    fn default() -> Self {
        Self {
            tpm_device: default_tpm_device(),
            pcr_policy: default_pcr_policy(),
            token_lifetime_secs: default_token_lifetime_secs(),
            token_signing_key_path: default_token_signing_key_path(),
            secret_store_dir: default_secret_store_dir(),
            known_good_pcrs_dir: default_known_good_pcrs_dir(),
            max_attestation_attempts: default_max_attestation_attempts(),
            tpm_enabled: false,
        }
    }
}

impl SecretsConfig {
    /// Load configuration from a YAML file. Falls back to defaults if not found.
    pub fn load<P: AsRef<Path>>(path: P) -> std::result::Result<Self, Box<dyn std::error::Error>> {
        let path = path.as_ref();
        if !path.exists() {
            tracing::warn!(?path, "secrets config not found, using defaults");
            return Ok(Self::default());
        }
        let content = std::fs::read_to_string(path)?;
        let config: Self = serde_yaml::from_str(&content)?;
        Ok(config)
    }
}
