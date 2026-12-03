#![allow(unsafe_code)]

use std::net::{Ipv6Addr, SocketAddr};
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

/// XDP attach mode.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub enum XdpMode {
    /// Generic SKB mode (works everywhere).
    #[default]
    SkbMode,
    /// Native driver mode (requires driver support).
    DriverMode,
    /// Hardware offload mode (requires NIC support).
    HwMode,
}

/// Gateway configuration.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GatewayConfig {
    /// Network interface for eBPF programs.
    pub uplink_interface: String,

    /// Proxy listen address.
    pub proxy_listen_addr: SocketAddr,

    /// Path to TLS server certificate.
    pub tls_cert_path: PathBuf,

    /// Path to TLS server private key.
    pub tls_key_path: PathBuf,

    /// Path to CA certificate for client verification.
    pub ca_cert_path: PathBuf,

    /// BPF pin directory.
    pub bpf_map_dir: PathBuf,

    /// XDP attach mode.
    pub xdp_mode: XdpMode,

    /// Default rate limit in packets per second per source IP.
    pub default_rate_limit_pps: u64,

    /// Connection tracking entry timeout in seconds.
    pub conn_track_timeout_secs: u64,

    /// Maximum concurrent proxy connections.
    pub max_concurrent_connections: usize,

    /// Proxy connection timeout in seconds.
    pub proxy_timeout_secs: u64,
}

impl Default for GatewayConfig {
    fn default() -> Self {
        Self {
            uplink_interface: "eth0".to_string(),
            proxy_listen_addr: SocketAddr::from((Ipv6Addr::UNSPECIFIED, 443)),
            tls_cert_path: PathBuf::from("/var/lib/katana/pki/gateway.crt"),
            tls_key_path: PathBuf::from("/var/lib/katana/pki/gateway.key"),
            ca_cert_path: PathBuf::from("/var/lib/katana/pki/ca.crt"),
            bpf_map_dir: PathBuf::from(crate::pinned::MAP_DIR),
            xdp_mode: XdpMode::SkbMode,
            default_rate_limit_pps: 10_000,
            conn_track_timeout_secs: 300,
            max_concurrent_connections: 1000,
            proxy_timeout_secs: 30,
        }
    }
}

impl GatewayConfig {
    pub fn load_node() -> Self {
        Self::load("/etc/katana/gateway.yaml").unwrap_or_default()
    }

    /// Load config from a YAML file, falling back to defaults.
    pub fn load(path: &str) -> Result<Self, Box<dyn std::error::Error>> {
        let content = std::fs::read_to_string(path)?;
        let cfg: Self = serde_yaml::from_str(&content)?;
        Ok(cfg)
    }
}
