#![allow(unsafe_code)] // eBPF map access via aya requires unsafe

pub mod config;
pub mod control;
pub mod error;
pub mod loader;
pub mod maps;
pub mod proxy;
pub mod published_ports;
pub mod router;
pub mod rules;
pub mod tc;
pub mod tls;
pub mod xdp;

pub use config::GatewayConfig;
pub use error::GatewayError;
pub use loader::EbpfLoader;
pub use maps::GatewayMaps;
pub use router::TenantRouter;
pub use rules::RuleEngine;

pub mod pinned;
#[path = "../ebpf/src/policy.rs"]
mod policy;
