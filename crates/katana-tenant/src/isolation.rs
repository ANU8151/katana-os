use ipnet::Ipv4Net;
use katana_gateway::{maps::TenantVniEntry, pinned::PinnedMaps, GatewayConfig, GatewayError};

use crate::error::{TenantError, TenantResult};

#[derive(Debug, Clone)]
pub struct BpfTenantEntry {
    pub vni: u32,
    pub tenant_id: String,
    pub subnet: Ipv4Net,
    pub flags: u32,
}

pub fn insert_bpf_entry(entry: &BpfTenantEntry) -> TenantResult<()> {
    let mut tenant_id = [0; 36];
    let bytes = entry.tenant_id.as_bytes();
    let len = bytes.len().min(tenant_id.len());
    tenant_id[..len].copy_from_slice(&bytes[..len]);

    let maps = PinnedMaps::new(GatewayConfig::load_node().bpf_map_dir);
    maps.put_tenant(
        entry.vni,
        TenantVniEntry {
            tenant_id,
            subnet_ip: u32::from(entry.subnet.network()),
            subnet_mask: u32::from(entry.subnet.netmask()),
            flags: entry.flags,
        },
    )
    .map_err(map_error)
}

pub fn remove_bpf_entry(vni: u32) -> TenantResult<()> {
    PinnedMaps::new(GatewayConfig::load_node().bpf_map_dir)
        .remove_tenant(vni)
        .map_err(map_error)
}

fn map_error(error: GatewayError) -> TenantError {
    TenantError::Isolation {
        message: error.to_string(),
    }
}
