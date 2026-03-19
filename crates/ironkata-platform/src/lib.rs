mod detect;
mod metal;
mod qemu;
mod aws;
mod azure;
mod gcp;

pub mod controllers;
pub mod firewall;

pub use detect::detect;
pub use controllers::{AddressController, DnsController, FirewallController, HostnameController};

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
    /// These run as long-lived reconcilers alongside the existing workload, tenant,
    /// and volume controllers. They continuously reconcile node networking state
    /// (DHCP leases, DNS, hostname, firewall) rather than performing a one-shot apply.
    fn network_controllers(
        &self,
        spec: &ironkata_common::machine_config::MachineSpec,
    ) -> Vec<Box<dyn ironkata_controller::Controller>> {
        let dhcp_ifaces: Vec<String> = spec
            .network
            .interfaces
            .iter()
            .filter(|i| i.dhcp)
            .map(|i| i.name.clone())
            .collect();

        let mut ctrls: Vec<Box<dyn ironkata_controller::Controller>> = Vec::new();

        if !dhcp_ifaces.is_empty() {
            ctrls.push(Box::new(controllers::AddressController::new(dhcp_ifaces)));
        }
        if !spec.network.nameservers.is_empty() {
            ctrls.push(Box::new(controllers::DnsController::new(
                spec.network.nameservers.clone(),
                spec.network.search_domains.clone(),
            )));
        }
        if let Some(ref h) = spec.hostname {
            ctrls.push(Box::new(controllers::HostnameController::new(h.clone())));
        }
        if spec.firewall.enabled {
            ctrls.push(Box::new(controllers::FirewallController::new(
                true,
                spec.firewall.allowed_management_cidrs.clone(),
            )));
        }

        ctrls
    }
}
