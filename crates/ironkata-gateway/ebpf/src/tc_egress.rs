use aya_ebpf::{
    macros::classifier,
    programs::TcContext,
};

use crate::common::*;

const TC_ACT_OK: i32 = 0;
const TC_ACT_SHOT: i32 = 2;

/// TC egress classifier — anti-spoofing and connection tracking.
#[classifier]
pub fn tc_egress(ctx: TcContext) -> i32 {
    match try_tc_egress(&ctx) {
        Ok(action) => action,
        Err(_) => TC_ACT_OK,
    }
}

#[inline(always)]
fn try_tc_egress(ctx: &TcContext) -> Result<i32, ()> {
    // 1. Parse Ethernet header.
    let eth_proto = {
        let proto_bytes: [u8; 2] = ctx.load(12).map_err(|_| ())?;
        u16::from_be_bytes(proto_bytes)
    };

    if eth_proto != ETH_P_IP {
        return Ok(TC_ACT_OK);
    }

    // 2. Parse IPv4 header.
    let protocol: u8 = ctx.load(ETH_HDR_LEN + 9).map_err(|_| ())?;
    let src_addr: [u8; 4] = ctx.load(ETH_HDR_LEN + 12).map_err(|_| ())?;
    let src_ip = u32::from_be_bytes(src_addr);
    let dst_addr: [u8; 4] = ctx.load(ETH_HDR_LEN + 16).map_err(|_| ())?;
    let _dst_ip = u32::from_be_bytes(dst_addr);

    // 3. Check VXLAN egress anti-spoofing.
    if protocol == IPPROTO_UDP {
        let ihl_byte: u8 = ctx.load(ETH_HDR_LEN).map_err(|_| ())?;
        let ihl = (ihl_byte & 0x0F) as usize * 4;
        let udp_offset = ETH_HDR_LEN + ihl;

        let dst_port_bytes: [u8; 2] = ctx.load(udp_offset + 2).map_err(|_| ())?;
        let dst_port = u16::from_be_bytes(dst_port_bytes);

        if dst_port == VXLAN_PORT {
            let vxlan_offset = udp_offset + UDP_HDR_LEN;

            // Read VNI from VXLAN header (bytes 4-6).
            let vni_bytes: [u8; 3] = ctx.load(vxlan_offset + 4).map_err(|_| ())?;
            let vni = (vni_bytes[0] as u32) << 16
                | (vni_bytes[1] as u32) << 8
                | (vni_bytes[2] as u32);

            // Lookup tenant for this VNI.
            match unsafe { crate::TENANT_VNI_MAP.get(&vni) } {
                None => return Ok(TC_ACT_OK), // Unknown VNI, let it pass.
                Some(tenant) => {
                    if !tenant.is_active() || !tenant.is_isolation_enforced() {
                        return Ok(TC_ACT_OK);
                    }

                    // Verify inner source IP is in tenant subnet (anti-spoofing).
                    let inner_eth_offset = vxlan_offset + VXLAN_HDR_LEN;
                    let inner_ip_offset = inner_eth_offset + ETH_HDR_LEN + 12;

                    let inner_src: [u8; 4] = ctx.load(inner_ip_offset).map_err(|_| ())?;
                    let inner_src_ip = u32::from_be_bytes(inner_src);

                    if !tenant.ip_in_subnet(inner_src_ip) {
                        return Ok(TC_ACT_SHOT);
                    }
                }
            }
        }
    }

    // 4. Update connection tracking for egress direction.
    if protocol == IPPROTO_TCP || protocol == IPPROTO_UDP {
        let ihl_byte: u8 = ctx.load(ETH_HDR_LEN).map_err(|_| ())?;
        let ihl = (ihl_byte & 0x0F) as usize * 4;
        let l4_offset = ETH_HDR_LEN + ihl;

        let sport_bytes: [u8; 2] = ctx.load(l4_offset).map_err(|_| ())?;
        let dport_bytes: [u8; 2] = ctx.load(l4_offset + 2).map_err(|_| ())?;
        let src_port = u16::from_be_bytes(sport_bytes);
        let dst_port = u16::from_be_bytes(dport_bytes);

        let key = ConnTrackKey {
            src_ip,
            dst_ip: u32::from_be_bytes(dst_addr),
            src_port,
            dst_port,
            proto: protocol,
            _pad: [0; 3],
        };

        let now = unsafe { aya_ebpf::helpers::bpf_ktime_get_ns() };

        match unsafe { crate::CONN_TRACK_MAP.get_ptr_mut(&key) } {
            Some(ptr) => {
                let entry = unsafe { &mut *ptr };
                entry.last_seen_ns = now;
            }
            None => {
                let entry = ConnTrackEntry {
                    state: 0,
                    _pad: [0; 3],
                    vni: 0,
                    created_ns: now,
                    last_seen_ns: now,
                };
                let _ = unsafe { crate::CONN_TRACK_MAP.insert(&key, &entry, 0) };
            }
        }
    }

    Ok(TC_ACT_OK)
}
