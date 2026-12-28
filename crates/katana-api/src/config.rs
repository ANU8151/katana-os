use std::net::{Ipv6Addr, SocketAddr};
use std::path::{Path, PathBuf};

use serde::Deserialize;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("failed to read config file {path}: {source}")]
    ReadFile {
        path: String,
        source: std::io::Error,
    },
    #[error("failed to parse config: {0}")]
    Parse(#[from] serde_yaml::Error),
}

pub(crate) fn write_private_config(path: &Path, data: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let parent = path.parent().ok_or(std::io::ErrorKind::InvalidInput)?;
    std::fs::create_dir_all(parent)?;
    // NamedTempFile creates the replacement with mode 0600 from the start.
    let mut file = tempfile::NamedTempFile::new_in(parent)?;
    file.write_all(data)?;
    file.as_file().sync_all()?;
    file.persist(path)?;
    Ok(())
}

/// API server configuration, loaded from /etc/katana/api.yaml.
#[derive(Debug, Clone, Deserialize)]
pub struct ApiConfig {
    #[serde(default = "default_bind_addr")]
    pub bind_addr: SocketAddr,
    #[serde(default = "default_tls_cert_path")]
    pub tls_cert_path: PathBuf,
    #[serde(default = "default_tls_key_path")]
    pub tls_key_path: PathBuf,
    #[serde(default = "default_ca_cert_path")]
    pub ca_cert_path: PathBuf,
    #[serde(default)]
    pub allowed_client_sans: Vec<String>,
    #[serde(default = "default_max_concurrent_streams")]
    pub max_concurrent_streams: u32,
}

fn default_bind_addr() -> SocketAddr {
    SocketAddr::from((Ipv6Addr::UNSPECIFIED, 50051))
}

fn default_tls_cert_path() -> PathBuf {
    PathBuf::from("/var/lib/katana/pki/server.crt")
}

fn default_tls_key_path() -> PathBuf {
    PathBuf::from("/var/lib/katana/pki/server.key")
}

fn default_ca_cert_path() -> PathBuf {
    PathBuf::from("/var/lib/katana/pki/ca.crt")
}

fn default_max_concurrent_streams() -> u32 {
    256
}

impl Default for ApiConfig {
    fn default() -> Self {
        Self {
            bind_addr: default_bind_addr(),
            tls_cert_path: default_tls_cert_path(),
            tls_key_path: default_tls_key_path(),
            ca_cert_path: default_ca_cert_path(),
            allowed_client_sans: Vec::new(),
            max_concurrent_streams: default_max_concurrent_streams(),
        }
    }
}

impl ApiConfig {
    /// Load configuration from a YAML file. Falls back to defaults if file doesn't exist.
    pub fn load<P: AsRef<Path>>(path: P) -> Result<Self, ConfigError> {
        let path = path.as_ref();
        if !path.exists() {
            tracing::warn!(?path, "config file not found, using defaults");
            let mut cfg = Self::default();
            cfg.apply_env_overrides();
            return Ok(cfg);
        }

        let content = std::fs::read_to_string(path).map_err(|e| ConfigError::ReadFile {
            path: path.display().to_string(),
            source: e,
        })?;

        let mut config: Self = serde_yaml::from_str(&content)?;
        config.apply_env_overrides();
        Ok(config)
    }
}

impl ApiConfig {
    /// Apply environment variable overrides after loading from file.
    ///
    /// | Env var          | Field       | Example value       |
    /// |------------------|-------------|---------------------|
    /// | `KATANA_BIND`  | bind_addr   | `[::]:50052`        |
    pub fn apply_env_overrides(&mut self) {
        if let Ok(v) = std::env::var("KATANA_BIND") {
            if let Ok(addr) = v.parse() {
                self.bind_addr = addr;
            }
        }
        if let Ok(dir) = std::env::var("KATANA_PKI_DIR") {
            let dir = PathBuf::from(dir);
            self.tls_cert_path = dir.join("server.crt");
            self.tls_key_path = dir.join("server.key");
            self.ca_cert_path = dir.join("ca.crt");
        }
    }
}
