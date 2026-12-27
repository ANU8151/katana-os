#![deny(unsafe_code)]

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

/// Configuration for the storage engine.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StorageConfig {
    /// Base directory for tenant volume data.
    pub tenant_data_dir: PathBuf,

    /// Prefix for device-mapper device names.
    pub dm_device_prefix: String,

    /// LUKS2 cipher (e.g. "aes-xts-plain64").
    pub luks_cipher: String,

    /// LUKS2 key size in bits.
    pub luks_key_bits: u32,

    /// LUKS2 hash algorithm.
    pub luks_hash: String,

    /// Path to virtiofsd binary.
    pub virtiofsd_path: PathBuf,

    /// Directory for virtiofsd sockets.
    pub virtiofsd_socket_dir: PathBuf,

    /// NAS credentials require a working TPM. Disabling this disables credential access.
    pub tpm_enabled: bool,

    /// TPM2 persistent handle base (e.g. 0x81010000).
    pub tpm_handle_base: u32,

    /// Volume metadata state file.
    pub state_file: PathBuf,
}

impl Default for StorageConfig {
    fn default() -> Self {
        Self {
            tenant_data_dir: PathBuf::from("/var/lib/katana/volumes"),
            dm_device_prefix: "ik-vol-".to_string(),
            luks_cipher: "aes-xts-plain64".to_string(),
            luks_key_bits: 512,
            luks_hash: "sha256".to_string(),
            virtiofsd_path: PathBuf::from("/usr/libexec/virtiofsd"),
            virtiofsd_socket_dir: PathBuf::from("/run/katana/virtiofsd"),
            tpm_enabled: true,
            tpm_handle_base: 0x81010000,
            state_file: PathBuf::from("/var/lib/katana/storage-state.json"),
        }
    }
}

impl StorageConfig {
    /// Load config from a YAML file, falling back to defaults.
    pub fn load(path: &str) -> Result<Self, Box<dyn std::error::Error>> {
        let content = std::fs::read_to_string(path)?;
        let cfg: Self = serde_yaml::from_str(&content)?;
        Ok(cfg)
    }
}
