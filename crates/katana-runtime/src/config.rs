use std::path::{Path, PathBuf};

use serde::Deserialize;
use tracing::warn;

use crate::error::{KatanaRuntimeError, Result};

/// Dragonball microVM + Kata runtime configuration.
#[derive(Debug, Clone, Deserialize)]
pub struct DragonballConfig {
    #[serde(default = "default_kernel_path")]
    pub kernel_path: PathBuf,

    #[serde(default = "default_image_path")]
    pub image_path: PathBuf,

    #[serde(default = "default_kernel_verity_params")]
    pub kernel_verity_params: String,

    #[serde(default = "default_kernel_params")]
    pub kernel_params: String,

    #[serde(default = "default_vcpus")]
    pub default_vcpus: u32,

    #[serde(default = "default_memory_mb")]
    pub default_memory_mb: u32,

    #[serde(default = "default_vsock_cid_base")]
    pub vsock_cid_base: u32,

    #[serde(default = "default_boot_timeout_ms")]
    pub boot_timeout_ms: u64,

    #[serde(default = "default_agent_sock_timeout_ms")]
    pub agent_sock_timeout_ms: u64,
}

fn default_kernel_path() -> PathBuf {
    PathBuf::from("/usr/share/kata-containers/vmlinux-dragonball-experimental.container")
}
fn default_image_path() -> PathBuf {
    PathBuf::from("/usr/share/kata-containers/kata-containers.img")
}
fn default_kernel_verity_params() -> String {
    "root_hash=97d6c1e0520ccd3850418f6dbbc2999d178075241e98ebbae620435e5cdab0a5,salt=a1d6dea79893ded76910f9aba6f94b73bf1b643529ad76ff34109765108647ec,data_blocks=64000,data_block_size=4096,hash_block_size=4096".into()
}
fn default_kernel_params() -> String {
    "console=ttyS1 agent.log_vport=1025".into()
}
fn default_vcpus() -> u32 {
    1
}
fn default_memory_mb() -> u32 {
    256
}
fn default_vsock_cid_base() -> u32 {
    100
}
fn default_boot_timeout_ms() -> u64 {
    600_000
}
fn default_agent_sock_timeout_ms() -> u64 {
    5000
}

impl Default for DragonballConfig {
    fn default() -> Self {
        Self {
            kernel_path: default_kernel_path(),
            image_path: default_image_path(),
            kernel_verity_params: default_kernel_verity_params(),
            kernel_params: default_kernel_params(),
            default_vcpus: default_vcpus(),
            default_memory_mb: default_memory_mb(),
            vsock_cid_base: default_vsock_cid_base(),
            boot_timeout_ms: default_boot_timeout_ms(),
            agent_sock_timeout_ms: default_agent_sock_timeout_ms(),
        }
    }
}

impl DragonballConfig {
    /// Load configuration from YAML file. Falls back to defaults if file doesn't exist.
    pub fn load<P: AsRef<Path>>(path: P) -> Result<Self> {
        let path = path.as_ref();
        if !path.exists() {
            warn!(?path, "runtime config not found, using defaults");
            return Ok(Self::default());
        }

        let content = std::fs::read_to_string(path)
            .map_err(|e| KatanaRuntimeError::Config(format!("read {}: {e}", path.display())))?;

        serde_yaml::from_str(&content)
            .map_err(|e| KatanaRuntimeError::Config(format!("parse: {e}")))
    }
}
