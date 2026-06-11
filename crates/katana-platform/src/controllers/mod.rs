//! Platform-specific controllers for block devices, hardware, runtime status,
//! and platform metadata.
//!
//! Each controller is a long-running reconciler that watches for config changes
//! and continuously reconciles the corresponding kernel/system state.
//!
//! Networking is intentionally split: `katana-network` is the only mutating
//! owner for addresses, routes, VLANs, bonds, DNS leases, VIPs, and policy
//! routing.  The network controllers exported here are status/probe helpers
//! used by higher-level resources; do not add new network mutation here.

mod address;
pub mod block;
pub mod cluster;
mod dns;
pub mod files;
mod firewall;
pub mod hardware;
mod hostname;
pub mod network;
pub mod perf;
pub mod runtime;
pub mod security;
pub mod sysctl;
pub mod time;

pub use address::AddressController;
pub use block::{
    DeviceController, DiscoveryController, MountController, SystemDiskController,
    VolumeConfigController,
};
pub use cluster::{
    ConfigController as ClusterConfigController, EndpointController as ClusterEndpointController,
    LocalAffiliateController, MemberController, NodeIdentityController,
};
pub use dns::DnsController;
pub use files::EtcFileController;
pub use firewall::FirewallController;
pub use hardware::{CpuController, MemoryController, PciController, SmbiosController};
pub use hostname::HostnameController;
pub use network::{NodeAddressController, ProbeController};
pub use perf::{CpuPerfController, MemoryPerfController};
pub use runtime::{
    DiagnosticsController, EventsSinkController, ExtensionStatusController, KernelModuleController,
    KernelParamController, KmsgLogController, MachineStatusController, UniqueTokenController,
    WatchdogController,
};
pub use security::{SecureBootController, SecurityStateController};
pub use time::TimeSyncController;
