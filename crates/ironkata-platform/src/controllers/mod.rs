//! Platform-specific controllers that manage node networking.
//!
//! Each controller is a long-running reconciler that watches for config changes
//! and continuously reconciles the corresponding kernel/system state.

mod address;
mod dns;
mod firewall;
mod hostname;
pub mod sysctl;

pub use address::AddressController;
pub use dns::DnsController;
pub use firewall::FirewallController;
pub use hostname::HostnameController;
