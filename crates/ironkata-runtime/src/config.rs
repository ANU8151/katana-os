use std::path::{Path, PathBuf};

use serde::Deserialize;
use tracing::warn;

use crate::error::{IronKataRuntimeError, Result};

/// Dragonball microVM + Kata runtime configuration.
#[derive(Debug, Clone, Deserialize)]
pub struct DragonballConfig {
    #[serde(default = "default_kernel_path")]
    pub kernel_path: PathBuf,

    #[serde(default = "default_initrd_path")]
    pub initrd_path: PathBuf,

    #[serde(default = "default_kernel_params")]
    pub kernel_params: String,

    #[serde(default = "default_virtiofsd_path")]
    pub virtiofsd_path: PathBuf,

    #[serde(default = "default_shim_path")]
    pub shim_path: PathBuf,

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
    PathBuf::from("/var/lib/ironkata/kernel/vmlinux.bin")
}
fn default_initrd_path() -> PathBuf {
    PathBuf::from("/var/lib/ironkata/kernel/initrd.img")
}
fn default_kernel_params() -> String {
    "console=hvc0 quiet rootfstype=virtiofs".into()
}
fn default_virtiofsd_path() -> PathBuf {
    PathBuf::from("/usr/local/bin/virtiofsd")
}
fn default_shim_path() -> PathBuf {
    PathBuf::from("/usr/local/bin/containerd-shim-kata-v2")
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
    2000
}
fn default_agent_sock_timeout_ms() -> u64 {
    5000
}

impl Default for DragonballConfig {
    fn default() -> Self {
        Self {
            kernel_path: default_kernel_path(),
            initrd_path: default_initrd_path(),
            kernel_params: default_kernel_params(),
            virtiofsd_path: default_virtiofsd_path(),
            shim_path: default_shim_path(),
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

        let content =
            std::fs::read_to_string(path).map_err(|e| IronKataRuntimeError::Config(format!(
                "read {}: {e}",
                path.display()
            )))?;

        serde_yaml::from_str(&content)
            .map_err(|e| IronKataRuntimeError::Config(format!("parse: {e}")))
    }
}
