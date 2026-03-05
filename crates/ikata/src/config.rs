#![allow(dead_code)]

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::{IkataError, Result};

/// ikata CLI configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IkataConfig {
    pub active_context: String,
    pub contexts: HashMap<String, NodeContext>,
}

/// A single node context.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NodeContext {
    pub endpoint: String,
    pub client_cert: PathBuf,
    pub client_key: PathBuf,
    pub ca_cert: PathBuf,
}

impl IkataConfig {
    /// Default config file path: ~/.ikata/config.yaml or IKATA_CONFIG env var.
    pub fn config_path() -> PathBuf {
        if let Ok(p) = std::env::var("IKATA_CONFIG") {
            return PathBuf::from(p);
        }
        let home = std::env::var("HOME").unwrap_or_else(|_| "/root".to_string());
        PathBuf::from(home).join(".ikata").join("config.yaml")
    }

    /// Load configuration from disk.
    pub fn load() -> Result<Self> {
        let path = Self::config_path();
        Self::load_from(&path)
    }

    /// Load from a specific path.
    pub fn load_from(path: &Path) -> Result<Self> {
        if !path.exists() {
            return Err(IkataError::NoConfig(format!(
                "Config file not found at {}. Run 'ikata ctx add' to create one.",
                path.display()
            )));
        }

        let content = std::fs::read_to_string(path)?;
        serde_yaml::from_str(&content).map_err(|e| IkataError::InvalidFile {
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
        let content = serde_yaml::to_string(self).map_err(|e| IkataError::InvalidFile {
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
            .ok_or_else(|| IkataError::ContextNotFound(self.active_context.clone()))
    }

    /// Get a named context.
    pub fn get_context(&self, name: &str) -> Result<&NodeContext> {
        self.contexts
            .get(name)
            .ok_or_else(|| IkataError::ContextNotFound(name.to_string()))
    }
}

impl Default for IkataConfig {
    fn default() -> Self {
        Self {
            active_context: String::new(),
            contexts: HashMap::new(),
        }
    }
}
