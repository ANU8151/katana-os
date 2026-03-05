use ipnet::Ipv4Net;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// Configuration for the tenant engine.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TenantEngineConfig {
    /// Subnet pool for tenant VXLAN overlay networks.
    pub subnet_pool: Ipv4Net,

    /// Prefix length for per-tenant subnets carved from the pool.
    pub tenant_prefix_len: u8,

    /// Base VNI (VXLAN Network Identifier) for tenant isolation.
    pub vni_base: u32,

    /// Directory for persisting tenant state.
    pub state_dir: PathBuf,

    /// Directory for tenant PKI material (CA certs, keys).
    pub pki_dir: PathBuf,

    /// Maximum tenants allowed on this node.
    pub max_tenants: usize,
}

impl Default for TenantEngineConfig {
    fn default() -> Self {
        Self {
            subnet_pool: "10.100.0.0/16".parse().expect("valid default subnet"),
            tenant_prefix_len: 24,
            vni_base: 1000,
            state_dir: PathBuf::from("/var/lib/ironkata/tenants"),
            pki_dir: PathBuf::from("/var/lib/ironkata/pki/tenants"),
            max_tenants: 64,
        }
    }
}
