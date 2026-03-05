#![allow(unsafe_code)]

use std::sync::Arc;

use crate::error::Result;
use crate::maps::GatewayMaps;

/// TC egress program userspace controller.
///
/// The TC egress program handles anti-spoofing and egress connection tracking.
/// This controller manages the tenant data that feeds the TC program.
pub struct TcController {
    maps: Arc<GatewayMaps>,
}

impl TcController {
    pub fn new(maps: Arc<GatewayMaps>) -> Self {
        Self { maps }
    }

    /// Ensure tenant VNI entry is present for egress anti-spoofing checks.
    pub async fn register_tenant(
        &self,
        vni: u32,
        entry: crate::maps::TenantVniEntry,
    ) -> Result<()> {
        self.maps.add_tenant(vni, entry).await
    }

    /// Remove tenant from egress anti-spoofing.
    pub async fn unregister_tenant(&self, vni: u32) -> Result<()> {
        self.maps.remove_tenant(vni).await
    }

    /// Get current connection tracking entries.
    pub async fn list_connections(
        &self,
    ) -> Result<Vec<(crate::maps::ConnTrackKey, crate::maps::ConnTrackEntry)>> {
        self.maps.list_conn_track().await
    }

    /// Clean up stale connection tracking entries.
    pub async fn cleanup_stale(&self, timeout_secs: u64) -> Result<usize> {
        let timeout_ns = timeout_secs * 1_000_000_000;
        self.maps.cleanup_stale_connections(timeout_ns).await
    }
}
