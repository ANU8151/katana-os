#![allow(unsafe_code)]

use aya::maps::{Array as AyaArray, HashMap as AyaHashMap, MapData};
use tokio::sync::Mutex;
use tracing::info;

use crate::error::{GatewayError, Result};

// ── Shared data structures (must match eBPF repr(C) structs) ────────

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct TenantVniEntry {
    pub tenant_id: [u8; 36],
    pub subnet_ip: u32,
    pub subnet_mask: u32,
    pub flags: u32,
}

// SAFETY: TenantVniEntry is #[repr(C)] containing only primitive types.
unsafe impl aya::Pod for TenantVniEntry {}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct RateLimitEntry {
    pub tokens: u64,
    pub last_refill_ns: u64,
    pub max_tokens: u64,
    pub refill_rate: u64,
}

unsafe impl aya::Pod for RateLimitEntry {}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct ConnTrackKey {
    pub src_ip: u32,
    pub dst_ip: u32,
    pub src_port: u16,
    pub dst_port: u16,
    pub proto: u8,
    pub _pad: [u8; 3],
}

unsafe impl aya::Pod for ConnTrackKey {}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct ConnTrackEntry {
    pub state: u8,
    pub _pad: [u8; 3],
    pub vni: u32,
    pub created_ns: u64,
    pub last_seen_ns: u64,
}

unsafe impl aya::Pod for ConnTrackEntry {}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct DnatEntry {
    pub orig_dst_ip: u32,
    pub orig_dst_port: u16,
    pub new_dst_ip: u32,
    pub new_dst_port: u16,
}

unsafe impl aya::Pod for DnatEntry {}

// ── Stats ────────────────────────────────────────────────────────────

pub const STAT_PACKETS_PASSED: u32 = 0;
pub const STAT_PACKETS_DROPPED: u32 = 1;
pub const STAT_BYTES_PASSED: u32 = 2;

#[derive(Debug, Clone, Default)]
pub struct GatewayStats {
    pub packets_passed: u64,
    pub packets_dropped: u64,
    pub bytes_passed: u64,
}

// ── GatewayMaps ──────────────────────────────────────────────────────

/// Userspace manager for all eBPF maps used by the gateway.
pub struct GatewayMaps {
    tenant_vni: Mutex<AyaHashMap<MapData, u32, TenantVniEntry>>,
    tenant_ifindex: Mutex<AyaHashMap<MapData, u32, u32>>,
    tenant_vni_ifindex: Mutex<AyaHashMap<MapData, u32, u32>>,
    rate_limit: Mutex<AyaHashMap<MapData, u32, RateLimitEntry>>,
    conn_track: Mutex<AyaHashMap<MapData, ConnTrackKey, ConnTrackEntry>>,
    dnat: Mutex<AyaHashMap<MapData, u32, DnatEntry>>,
    stats: Mutex<AyaArray<MapData, u64>>,
    blocklist: Mutex<AyaHashMap<MapData, u32, u8>>,
}

impl GatewayMaps {
    /// Extract all maps from a loaded eBPF object.
    pub fn from_bpf(bpf: &mut aya::Ebpf) -> Result<Self> {
        let tenant_vni = take_hash_map(bpf, "TENANT_VNI_MAP")?;
        let tenant_ifindex = take_hash_map(bpf, "TENANT_IFINDEX_MAP")?;
        let tenant_vni_ifindex = take_hash_map(bpf, "TENANT_VNI_IFINDEX_MAP")?;
        let rate_limit = take_hash_map(bpf, "RATE_LIMIT_MAP")?;
        let conn_track = take_hash_map(bpf, "CONN_TRACK_MAP")?;
        let dnat = take_hash_map(bpf, "DNAT_MAP")?;
        let blocklist = take_hash_map(bpf, "BLOCKLIST_MAP")?;

        let stats_map = bpf
            .take_map("STATS_MAP")
            .ok_or_else(|| GatewayError::MapNotFound("STATS_MAP".into()))?;
        let stats: AyaArray<MapData, u64> = stats_map
            .try_into()
            .map_err(|e| GatewayError::MapError(format!("{e}")))?;

        Ok(Self {
            tenant_vni: Mutex::new(tenant_vni),
            tenant_ifindex: Mutex::new(tenant_ifindex),
            tenant_vni_ifindex: Mutex::new(tenant_vni_ifindex),
            rate_limit: Mutex::new(rate_limit),
            conn_track: Mutex::new(conn_track),
            dnat: Mutex::new(dnat),
            stats: Mutex::new(stats),
            blocklist: Mutex::new(blocklist),
        })
    }

    // ── Tenant VNI management ────────────────────────────────────────

    pub async fn add_tenant(&self, vni: u32, entry: TenantVniEntry) -> Result<()> {
        let mut map = self.tenant_vni.lock().await;
        map.insert(vni, entry, 0)
            .map_err(|e| GatewayError::MapError(format!("insert tenant_vni: {e}")))?;
        info!(vni, "tenant added to BPF map");
        Ok(())
    }

    pub async fn remove_tenant(&self, vni: u32) -> Result<()> {
        let mut map = self.tenant_vni.lock().await;
        map.remove(&vni)
            .map_err(|e| GatewayError::MapError(format!("remove tenant_vni: {e}")))?;
        info!(vni, "tenant removed from BPF map");
        Ok(())
    }

    pub async fn bind_tenant_ifindex(&self, ifindex: u32, vni: u32) -> Result<()> {
        let mut by_ifindex = self.tenant_ifindex.lock().await;
        by_ifindex
            .insert(ifindex, vni, 0)
            .map_err(|e| GatewayError::MapError(format!("bind tenant ifindex: {e}")))?;
        let mut by_vni = self.tenant_vni_ifindex.lock().await;
        by_vni
            .insert(vni, ifindex, 0)
            .map_err(|e| GatewayError::MapError(format!("bind tenant redirect ifindex: {e}")))?;
        info!(ifindex, vni, "tenant interface bound to VNI");
        Ok(())
    }

    pub async fn unbind_tenant_ifindex(&self, ifindex: u32, vni: u32) -> Result<()> {
        let mut by_ifindex = self.tenant_ifindex.lock().await;
        let _ = by_ifindex.remove(&ifindex);
        let mut by_vni = self.tenant_vni_ifindex.lock().await;
        let _ = by_vni.remove(&vni);
        info!(ifindex, vni, "tenant interface unbound from VNI");
        Ok(())
    }

    // ── Blocklist ────────────────────────────────────────────────────

    pub async fn block_ip(&self, ip: u32) -> Result<()> {
        let mut map = self.blocklist.lock().await;
        map.insert(ip, 1u8, 0)
            .map_err(|e| GatewayError::MapError(format!("block ip: {e}")))?;
        info!(ip = format_ip(ip), "IP blocked");
        Ok(())
    }

    pub async fn unblock_ip(&self, ip: u32) -> Result<()> {
        let mut map = self.blocklist.lock().await;
        map.remove(&ip)
            .map_err(|e| GatewayError::MapError(format!("unblock ip: {e}")))?;
        info!(ip = format_ip(ip), "IP unblocked");
        Ok(())
    }

    // ── Rate limiting ────────────────────────────────────────────────

    pub async fn set_rate_limit(&self, ip: u32, pps: u64) -> Result<()> {
        let mut map = self.rate_limit.lock().await;
        let entry = RateLimitEntry {
            tokens: pps,
            last_refill_ns: 0,
            max_tokens: pps,
            // pps tokens per second = pps / 1_000_000_000 tokens per nanosecond.
            refill_rate: pps.checked_div(1_000_000_000).unwrap_or(1),
        };
        map.insert(ip, entry, 0)
            .map_err(|e| GatewayError::MapError(format!("set rate limit: {e}")))?;
        info!(ip = format_ip(ip), pps, "rate limit set");
        Ok(())
    }

    // ── DNAT ─────────────────────────────────────────────────────────

    pub async fn add_dnat_rule(&self, dst_ip: u32, entry: DnatEntry) -> Result<()> {
        let mut map = self.dnat.lock().await;
        map.insert(dst_ip, entry, 0)
            .map_err(|e| GatewayError::MapError(format!("add dnat: {e}")))?;
        info!(dst_ip = format_ip(dst_ip), "DNAT rule added");
        Ok(())
    }

    pub async fn remove_dnat_rule(&self, dst_ip: u32) -> Result<()> {
        let mut map = self.dnat.lock().await;
        map.remove(&dst_ip)
            .map_err(|e| GatewayError::MapError(format!("remove dnat: {e}")))?;
        info!(dst_ip = format_ip(dst_ip), "DNAT rule removed");
        Ok(())
    }

    // ── Stats ────────────────────────────────────────────────────────

    pub async fn get_stats(&self) -> Result<GatewayStats> {
        let map = self.stats.lock().await;
        let packets_passed = map.get(&STAT_PACKETS_PASSED, 0).unwrap_or(0);
        let packets_dropped = map.get(&STAT_PACKETS_DROPPED, 0).unwrap_or(0);
        let bytes_passed = map.get(&STAT_BYTES_PASSED, 0).unwrap_or(0);

        Ok(GatewayStats {
            packets_passed,
            packets_dropped,
            bytes_passed,
        })
    }

    // ── Connection tracking ──────────────────────────────────────────

    pub async fn list_conn_track(&self) -> Result<Vec<(ConnTrackKey, ConnTrackEntry)>> {
        let map = self.conn_track.lock().await;
        let mut entries = Vec::new();

        // Iterate over all entries in the conn_track map.
        for result in map.iter() {
            match result {
                Ok((key, value)) => entries.push((key, value)),
                Err(_) => break,
            }
        }

        Ok(entries)
    }

    /// Remove stale connection tracking entries older than `timeout_ns`.
    pub async fn cleanup_stale_connections(&self, timeout_ns: u64) -> Result<usize> {
        let mut map = self.conn_track.lock().await;

        // Collect keys to remove (can't modify map while iterating).
        let mut stale_keys = Vec::new();
        let now_ns = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0);

        for result in map.iter() {
            match result {
                Ok((key, entry)) => {
                    if now_ns.saturating_sub(entry.last_seen_ns) > timeout_ns {
                        stale_keys.push(key);
                    }
                }
                Err(_) => break,
            }
        }

        let count = stale_keys.len();
        for key in &stale_keys {
            let _ = map.remove(key);
        }

        Ok(count)
    }

    /// Pin the tenant VNI map to the BPF filesystem for sharing.
    pub fn pin_tenant_map(&self, path: &std::path::Path) -> Result<()> {
        // Map pinning is done at load time in the loader.
        // This is a placeholder for explicit pin operations.
        let _ = path;
        Ok(())
    }
}

// ── Helpers ──────────────────────────────────────────────────────────

fn take_hash_map<K: aya::Pod, V: aya::Pod>(
    bpf: &mut aya::Ebpf,
    name: &str,
) -> Result<AyaHashMap<MapData, K, V>> {
    let map = bpf
        .take_map(name)
        .ok_or_else(|| GatewayError::MapNotFound(name.into()))?;
    AyaHashMap::try_from(map).map_err(|e| GatewayError::MapError(format!("{name}: {e}")))
}

fn format_ip(ip: u32) -> String {
    let bytes = ip.to_be_bytes();
    format!("{}.{}.{}.{}", bytes[0], bytes[1], bytes[2], bytes[3])
}
