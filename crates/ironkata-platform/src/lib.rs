mod detect;
mod metal;
mod qemu;
mod aws;
mod azure;

pub use detect::detect;

use serde::{Deserialize, Serialize};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum PlatformError {
    #[error("network configuration failed: {0}")]
    Network(String),
    #[error("metadata fetch failed: {0}")]
    Metadata(String),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}

/// Information about the environment IronKata is running on.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlatformInfo {
    pub platform: String,
    pub hostname: String,
    pub instance_id: Option<String>,
    pub region: Option<String>,
}

/// Trait implemented by each platform variant.
#[async_trait::async_trait]
pub trait Platform: Send + Sync {
    fn name(&self) -> &'static str;
    async fn configure_network(&self) -> Result<(), PlatformError>;
    async fn platform_info(&self) -> Result<PlatformInfo, PlatformError>;
}
