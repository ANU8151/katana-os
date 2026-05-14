mod aws;
mod azure;
mod detect;
mod digitalocean;
mod gcp;
mod hetzner;
mod metal;
mod nocloud;
mod qemu;
mod vmware;

#[cfg(feature = "dhcp")]
pub mod dhcp;
pub mod firewall;

#[cfg(feature = "controllers")]
pub mod controllers;
#[cfg(feature = "controllers")]
pub use controllers::{
    AddressController, BondController, ClusterConfigController, ClusterEndpointController,
    CpuController, CpuPerfController, DeviceController, DiagnosticsController, DiscoveryController,
    DnsController, EtcFileController, EventsSinkController, ExtensionStatusController,
    FirewallController, HostnameController, KernelModuleController, KernelParamController,
    KmsgLogController, LinkController, LocalAffiliateController, MachineStatusController,
    MemberController, MemoryController, MemoryPerfController, MountController, NftablesController,
    NodeAddressController, NodeIdentityController, PciController, ProbeController, RouteController,
    RoutingRuleController, SecureBootController, SecurityStateController, SmbiosController,
    SystemDiskController, TimeServerController, TimeSyncController, UniqueTokenController,
    VipController, VlanController, VolumeConfigController, WatchdogController,
};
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

/// Information about the environment Katana is running on.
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
    /// resource key), so they react to `katanactl machine config --mode no-reboot`
    /// without requiring a reboot.
    #[cfg(feature = "controllers")]
    fn network_controllers(
        &self,
        store: std::sync::Arc<katana_controller::ResourceStore>,
    ) -> Vec<Box<dyn katana_controller::Controller>> {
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

    /// Return block device controllers for disk discovery and mount management.
    #[cfg(feature = "controllers")]
    fn block_controllers(
        &self,
        store: std::sync::Arc<katana_controller::ResourceStore>,
    ) -> Vec<Box<dyn katana_controller::Controller>> {
        vec![
            Box::new(controllers::DeviceController::new(std::sync::Arc::clone(
                &store,
            ))),
            Box::new(controllers::DiscoveryController::new(
                std::sync::Arc::clone(&store),
            )),
            Box::new(controllers::SystemDiskController::new(
                std::sync::Arc::clone(&store),
            )),
            Box::new(controllers::VolumeConfigController::new(
                std::sync::Arc::clone(&store),
            )),
            Box::new(controllers::MountController::new(store)),
        ]
    }

    /// Return hardware detection controllers.
    #[cfg(feature = "controllers")]
    fn hardware_controllers(
        &self,
        store: std::sync::Arc<katana_controller::ResourceStore>,
    ) -> Vec<Box<dyn katana_controller::Controller>> {
        vec![
            Box::new(controllers::SmbiosController::new(std::sync::Arc::clone(
                &store,
            ))),
            Box::new(controllers::PciController::new(std::sync::Arc::clone(
                &store,
            ))),
            Box::new(controllers::CpuController::new(std::sync::Arc::clone(
                &store,
            ))),
            Box::new(controllers::MemoryController::new(store)),
        ]
    }

    /// Return runtime controllers (kernel modules, sysctls, status, diagnostics, watchdog).
    #[cfg(feature = "controllers")]
    fn runtime_controllers(
        &self,
        store: std::sync::Arc<katana_controller::ResourceStore>,
    ) -> Vec<Box<dyn katana_controller::Controller>> {
        vec![
            Box::new(controllers::KernelModuleController::new(
                std::sync::Arc::clone(&store),
            )),
            Box::new(controllers::KernelParamController::new(
                std::sync::Arc::clone(&store),
            )),
            Box::new(controllers::MachineStatusController::new(
                std::sync::Arc::clone(&store),
            )),
            Box::new(controllers::DiagnosticsController::new(
                std::sync::Arc::clone(&store),
            )),
            Box::new(controllers::WatchdogController::new(std::sync::Arc::clone(
                &store,
            ))),
            Box::new(controllers::ExtensionStatusController::new(
                std::sync::Arc::clone(&store),
            )),
            Box::new(controllers::KmsgLogController::new(std::sync::Arc::clone(
                &store,
            ))),
            Box::new(controllers::EventsSinkController::new(
                std::sync::Arc::clone(&store),
            )),
            Box::new(controllers::UniqueTokenController::new(store)),
        ]
    }

    /// Return security controllers (Secure Boot detection, security posture).
    #[cfg(feature = "controllers")]
    fn security_controllers(
        &self,
        store: std::sync::Arc<katana_controller::ResourceStore>,
    ) -> Vec<Box<dyn katana_controller::Controller>> {
        vec![
            Box::new(controllers::SecureBootController::new(
                std::sync::Arc::clone(&store),
            )),
            Box::new(controllers::SecurityStateController::new(store)),
        ]
    }

    /// Return /etc file generation controllers.
    #[cfg(feature = "controllers")]
    fn files_controllers(
        &self,
        store: std::sync::Arc<katana_controller::ResourceStore>,
    ) -> Vec<Box<dyn katana_controller::Controller>> {
        vec![Box::new(controllers::EtcFileController::new(store))]
    }

    /// Return time sync controllers.
    #[cfg(feature = "controllers")]
    fn time_controllers(
        &self,
        store: std::sync::Arc<katana_controller::ResourceStore>,
    ) -> Vec<Box<dyn katana_controller::Controller>> {
        vec![Box::new(controllers::TimeSyncController::new(store))]
    }

    /// Return performance monitoring controllers.
    #[cfg(feature = "controllers")]
    fn perf_controllers(
        &self,
        store: std::sync::Arc<katana_controller::ResourceStore>,
    ) -> Vec<Box<dyn katana_controller::Controller>> {
        vec![
            Box::new(controllers::CpuPerfController::new(std::sync::Arc::clone(
                &store,
            ))),
            Box::new(controllers::MemoryPerfController::new(store)),
        ]
    }

    /// Return cluster controllers (node identity, discovery, membership).
    #[cfg(feature = "controllers")]
    fn cluster_controllers(
        &self,
        store: std::sync::Arc<katana_controller::ResourceStore>,
    ) -> Vec<Box<dyn katana_controller::Controller>> {
        vec![
            Box::new(controllers::NodeIdentityController::new(
                std::sync::Arc::clone(&store),
            )),
            Box::new(controllers::ClusterConfigController::new(
                std::sync::Arc::clone(&store),
            )),
            Box::new(controllers::LocalAffiliateController::new(
                std::sync::Arc::clone(&store),
            )),
            Box::new(controllers::MemberController::new(std::sync::Arc::clone(
                &store,
            ))),
            Box::new(controllers::ClusterEndpointController::new(store)),
        ]
    }
}
