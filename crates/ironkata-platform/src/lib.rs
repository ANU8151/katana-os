mod aws;
mod azure;
mod detect;
mod gcp;
mod metal;
mod qemu;

pub mod controllers;
pub mod firewall;

pub use controllers::{AddressController, DnsController, FirewallController, HostnameController};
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
    pub zone: Option<String>,
    pub instance_type: Option<String>,
    /// Cloud-init / userdata fetched from the platform IMDS.
    pub userdata: Option<String>,
    /// Node labels derived from IMDS metadata (e.g. instance-type, region).
    #[serde(default)]
    pub labels: std::collections::HashMap<String, String>,
}

/// Trait implemented by each platform variant.
#[async_trait::async_trait]
pub trait Platform: Send + Sync {
    fn name(&self) -> &'static str;
    async fn configure_network(&self) -> Result<(), PlatformError>;
    async fn platform_info(&self) -> Result<PlatformInfo, PlatformError>;

    /// Return platform-appropriate network controllers for the controller runtime.
    ///
    /// Controllers read configuration live from `store` (watching the `MachineConfig`
    /// resource key), so they react to `katactl machine config --mode no-reboot`
    /// without requiring a reboot.
    fn network_controllers(
        &self,
        store: std::sync::Arc<ironkata_controller::ResourceStore>,
    ) -> Vec<Box<dyn ironkata_controller::Controller>> {
        vec![
            Box::new(controllers::AddressController::new(std::sync::Arc::clone(
                &store,
            ))),
            Box::new(controllers::DnsController::new(std::sync::Arc::clone(
                &store,
            ))),
            Box::new(controllers::HostnameController::new(std::sync::Arc::clone(
                &store,
            ))),
            Box::new(controllers::FirewallController::new(store)),
        ]
    }
}
