#![deny(unsafe_code)]

pub mod boot_meta;
pub mod cgroup;
pub mod config;
pub mod disk_layout;
pub mod error;
pub mod installer_artifact;
pub mod machine_config;
pub mod network_control;
pub mod service_logs;
pub mod types;
pub mod workload_ports;
pub mod workload_resources;

pub use error::{KatanaError, Result};
pub use types::WorkloadTier;

/// Stable DNS identity used only with a pinned maintenance CA. The TCP
/// connection still targets the node IP; this name avoids a DHCP-before-PKI
/// ordering dependency during first-boot trust establishment.
pub const MAINTENANCE_TLS_SERVER_NAME: &str = "localhost";

/// Private host-shutdown request endpoint owned by katana-api.
pub const WORKLOAD_DRAIN_SOCKET: &str = "/run/katana/workload-drain.sock";
