use serde::{Deserialize, Serialize};
use std::net::SocketAddr;
use std::path::PathBuf;

/// Top-level system configuration for an IronKata node.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NodeConfig {
    pub hostname: String,
    pub api_listen: SocketAddr,
    pub data_dir: PathBuf,
    pub log_level: String,
}

impl Default for NodeConfig {
    fn default() -> Self {
        Self {
            hostname: "ironkata-node".into(),
            api_listen: ([0, 0, 0, 0], 50100).into(),
            data_dir: PathBuf::from("/var/lib/ironkata"),
            log_level: "info".into(),
        }
    }
}
