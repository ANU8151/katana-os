#![allow(unsafe_code)]

use std::sync::Arc;

use crate::config::GatewayConfig;
use crate::error::Result;
use crate::maps::GatewayMaps;

/// XDP program userspace controller.
///
/// Manages the XDP data-plane configuration: rate limits, blocklist,
/// and tenant VNI entries that feed the kernel-side XDP program.
pub struct XdpController {
    maps: Arc<GatewayMaps>,
    default_rate_limit_pps: u64,
}

impl XdpController {
    pub fn new(maps: Arc<GatewayMaps>, cfg: &GatewayConfig) -> Self {
        Self {
            maps,
            default_rate_limit_pps: cfg.default_rate_limit_pps,
        }
    }

    /// Apply the default rate limit to a source IP.
    pub async fn apply_default_rate_limit(&self, src_ip: u32) -> Result<()> {
        self.maps
            .set_rate_limit(src_ip, self.default_rate_limit_pps)
            .await
    }

    /// Block a source IP in the XDP blocklist (immediate kernel-level drop).
    pub async fn block_source(&self, src_ip: u32) -> Result<()> {
        self.maps.block_ip(src_ip).await
    }

    /// Unblock a source IP.
    pub async fn unblock_source(&self, src_ip: u32) -> Result<()> {
        self.maps.unblock_ip(src_ip).await
    }

    /// Get current gateway statistics from the XDP stats map.
    pub async fn stats(&self) -> Result<crate::maps::GatewayStats> {
        self.maps.get_stats().await
    }
}
