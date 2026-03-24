#![allow(dead_code)]

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::{KatanaError, Result};

/// katana CLI configuration.
///
/// Supports two formats:
/// - `~/.katana/config.yaml` — file-path based (ctx add)
/// - `kataconfig` — inline PEM (gen-config)
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct KatanaConfig {
    /// Active context name. Accepts both `active_context` and `context` keys.
    #[serde(alias = "context", default)]
    pub active_context: String,
    pub contexts: HashMap<String, NodeContext>,
}

/// A single node context.
///
/// Cert fields accept either a file path or inline PEM.
/// If the value starts with `-----BEGIN` it is treated as inline PEM;
/// otherwise it is a file path.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NodeContext {
    pub endpoint: String,

    /// Client cert: file path or inline PEM.
    #[serde(alias = "cert")]
    pub client_cert: String,

    /// Client key: file path or inline PEM.
    #[serde(alias = "key")]
    pub client_key: String,

    /// CA cert: file path or inline PEM.
    #[serde(alias = "ca")]
    pub ca_cert: String,
}

impl NodeContext {
    /// Read the client cert PEM — from file if it's a path, or inline.
    pub fn read_client_cert(&self) -> Result<String> {
        read_pem_or_file(&self.client_cert, "client cert")
    }

    /// Read the client key PEM — from file if it's a path, or inline.
    pub fn read_client_key(&self) -> Result<String> {
        read_pem_or_file(&self.client_key, "client key")
    }

    /// Read the CA cert PEM — from file if it's a path, or inline.
    pub fn read_ca_cert(&self) -> Result<String> {
        read_pem_or_file(&self.ca_cert, "CA cert")
    }
}

/// If the value starts with `-----BEGIN`, return it as-is (inline PEM).
/// Otherwise treat it as a file path and read from disk.
fn read_pem_or_file(value: &str, label: &str) -> Result<String> {
    let trimmed = value.trim();
    if trimmed.starts_with("-----BEGIN") {
        Ok(trimmed.to_string())
    } else {
        std::fs::read_to_string(trimmed).map_err(|e| KatanaError::ConnectionFailed {
            endpoint: String::new(),
            reason: format!("read {label} from {trimmed}: {e}"),
        })
    }
}

impl KatanaConfig {
    /// Default config file path: ~/.katana/config.yaml or IKATA_CONFIG env var.
    pub fn config_path() -> PathBuf {
        if let Ok(p) = std::env::var("IKATA_CONFIG") {
            return PathBuf::from(p);
        }
        let home = std::env::var("HOME").unwrap_or_else(|_| "/root".to_string());
        PathBuf::from(home).join(".katana").join("config.yaml")
    }

    /// Load configuration from disk.
    pub fn load() -> Result<Self> {
        let path = Self::config_path();
        Self::load_from(&path)
    }

    /// Load from a specific path.
    pub fn load_from(path: &Path) -> Result<Self> {
        if !path.exists() {
            return Err(KatanaError::NoConfig(format!(
                "Config file not found at {}. Run 'katactl ctx add' or 'katactl machine gen-config' to create one.",
                path.display()
            )));
        }

        let content = std::fs::read_to_string(path)?;
        serde_yaml::from_str(&content).map_err(|e| KatanaError::InvalidFile {
            path: path.to_path_buf(),
            reason: format!("YAML parse error: {e}"),
        })
    }

    /// Save configuration to disk.
    pub fn save(&self) -> Result<()> {
        let path = Self::config_path();
        self.save_to(&path)
    }

    /// Save to a specific path.
    pub fn save_to(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let content = serde_yaml::to_string(self).map_err(|e| KatanaError::InvalidFile {
            path: path.to_path_buf(),
            reason: format!("YAML serialize error: {e}"),
        })?;
        std::fs::write(path, content)?;
        Ok(())
    }

    /// Get the currently active context.
    pub fn active_context(&self) -> Result<&NodeContext> {
        self.contexts
            .get(&self.active_context)
            .ok_or_else(|| KatanaError::ContextNotFound(self.active_context.clone()))
    }

    /// Get a named context.
    pub fn get_context(&self, name: &str) -> Result<&NodeContext> {
        self.contexts
            .get(name)
            .ok_or_else(|| KatanaError::ContextNotFound(name.to_string()))
    }
}
