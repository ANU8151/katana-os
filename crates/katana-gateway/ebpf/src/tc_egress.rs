use aya_ebpf::{macros::classifier, programs::TcContext};

use crate::common::*;

const TC_ACT_OK: i32 = 0;
const TC_ACT_SHOT: i32 = 2;

const VXLAN_ENCAP_LEN: usize = IPV4_HDR_LEN + UDP_HDR_LEN + VXLAN_HDR_LEN;
const VXLAN_TUNNEL_LEN: usize = ETH_HDR_LEN + VXLAN_ENCAP_LEN;
const BPF_ADJ_ROOM_MAC: u32 = 1;
const BPF_F_ADJ_ROOM_FIXED_GSO: u64 = 1;
const BPF_F_ADJ_ROOM_ENCAP_L3_IPV4: u64 = 2;
const BPF_F_ADJ_ROOM_ENCAP_L4_UDP: u64 = 16;
const BPF_F_ADJ_ROOM_ENCAP_L2_ETH: u64 = 64;
const BPF_F_ADJ_ROOM_DECAP_L3_IPV4: u64 = 128;
const BPF_F_INVALIDATE_HASH: u64 = 2;

/// TC egress classifier — anti-spoofing and connection tracking.
#[classifier]
pub fn tc_egress(mut ctx: TcContext) -> i32 {
    match try_tc_egress(&mut ctx) {
        Ok(action) => action,
        Err(_) => TC_ACT_OK,
    }
}

#[inline(always)]
fn try_tc_egress(ctx: &mut TcContext) -> Result<i32, ()> {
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
            let vni =
                (vni_bytes[0] as u32) << 16 | (vni_bytes[1] as u32) << 8 | (vni_bytes[2] as u32);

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

    // 4. Encapsulate tenant traffic directly in TC egress. The ifindex map
    // converts the source tenant veth ifindex into a VNI, while tenant_vni_map
    // remains the authoritative tenant metadata and policy source.
    if protocol != IPPROTO_UDP || !is_vxlan_packet(ctx)? {
        let ifindex = unsafe { (*ctx.skb.skb).ifindex };
        if let Some(vni) = unsafe { crate::TENANT_IFINDEX_MAP.get(&ifindex) } {
            if let Some(tenant) = unsafe { crate::TENANT_VNI_MAP.get(vni) } {
                if tenant.is_active()
                    && (!tenant.is_isolation_enforced() || tenant.ip_in_subnet(src_ip))
                {
                    encapsulate_vxlan(ctx, *vni)?;
                    conn_track_update(ctx, src_ip, u32::from_be_bytes(dst_addr), protocol, *vni)?;
                    return Ok(TC_ACT_OK);
                }
                return Ok(TC_ACT_SHOT);
            }
        }
    }

    // 5. Update connection tracking for egress direction.
    conn_track_update(ctx, src_ip, u32::from_be_bytes(dst_addr), protocol, 0)?;

    Ok(TC_ACT_OK)
}

/// TC ingress classifier — decapsulate validated VXLAN tenant traffic.
#[classifier]
pub fn tc_ingress(ctx: TcContext) -> i32 {
    match try_tc_ingress(&ctx) {
        Ok(action) => action,
        Err(_) => TC_ACT_OK,
    }
}

#[inline(always)]
fn try_tc_ingress(ctx: &TcContext) -> Result<i32, ()> {
    let eth_proto = {
        let proto_bytes: [u8; 2] = ctx.load(12).map_err(|_| ())?;
        u16::from_be_bytes(proto_bytes)
    };

    if eth_proto != ETH_P_IP || !is_vxlan_packet(ctx)? {
        return Ok(TC_ACT_OK);
    }

    let ihl_byte: u8 = ctx.load(ETH_HDR_LEN).map_err(|_| ())?;
    let ihl = (ihl_byte & 0x0F) as usize * 4;
    if ihl != IPV4_HDR_LEN {
        return Ok(TC_ACT_OK);
    }

    let udp_offset = ETH_HDR_LEN + ihl;
    let vxlan_offset = udp_offset + UDP_HDR_LEN;
    let vni_bytes: [u8; 3] = ctx.load(vxlan_offset + 4).map_err(|_| ())?;
    let vni = (vni_bytes[0] as u32) << 16 | (vni_bytes[1] as u32) << 8 | (vni_bytes[2] as u32);

    let tenant = match unsafe { crate::TENANT_VNI_MAP.get(&vni) } {
        Some(tenant) if tenant.is_active() => tenant,
        _ => return Ok(TC_ACT_SHOT),
    };

    if tenant.is_isolation_enforced() {
        let inner_ip_offset = VXLAN_TUNNEL_LEN + ETH_HDR_LEN + 12;
        let inner_src: [u8; 4] = ctx.load(inner_ip_offset).map_err(|_| ())?;
        let inner_src_ip = u32::from_be_bytes(inner_src);
        if !tenant.ip_in_subnet(inner_src_ip) {
            return Ok(TC_ACT_SHOT);
        }
    }

    let flags = BPF_F_ADJ_ROOM_FIXED_GSO | BPF_F_ADJ_ROOM_DECAP_L3_IPV4 | BPF_F_INVALIDATE_HASH;
    ctx.adjust_room(-(VXLAN_TUNNEL_LEN as i32), BPF_ADJ_ROOM_MAC, flags)
        .map_err(|_| ())?;

    if let Some(ifindex) = unsafe { crate::TENANT_VNI_IFINDEX_MAP.get(&vni) } {
        ctx.clone_redirect(*ifindex, 0).map_err(|_| ())?;
        return Ok(TC_ACT_SHOT);
    }

    Ok(TC_ACT_OK)
}

#[inline(always)]
fn conn_track_update(
    ctx: &TcContext,
    src_ip: u32,
    dst_ip: u32,
    protocol: u8,
    vni: u32,
) -> Result<(), ()> {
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
            dst_ip,
            src_port,
            dst_port,
            proto: protocol,
            _pad: [0; 3],
        };

        let now = unsafe { aya_ebpf::helpers::bpf_ktime_get_ns() };

        match crate::CONN_TRACK_MAP.get_ptr_mut(&key) {
            Some(ptr) => {
                let entry = unsafe { &mut *ptr };
                entry.last_seen_ns = now;
            }
            None => {
                let entry = ConnTrackEntry {
                    state: 0,
                    _pad: [0; 3],
                    vni,
                    created_ns: now,
                    last_seen_ns: now,
                };
                let _ = crate::CONN_TRACK_MAP.insert(&key, &entry, 0);
            }
        }
    }

    Ok(())
}

#[inline(always)]
fn is_vxlan_packet(ctx: &TcContext) -> Result<bool, ()> {
    let protocol: u8 = ctx.load(ETH_HDR_LEN + 9).map_err(|_| ())?;
    if protocol != IPPROTO_UDP {
        return Ok(false);
    }

    let ihl_byte: u8 = ctx.load(ETH_HDR_LEN).map_err(|_| ())?;
    let ihl = (ihl_byte & 0x0F) as usize * 4;
    let udp_offset = ETH_HDR_LEN + ihl;
    let dst_port_bytes: [u8; 2] = ctx.load(udp_offset + 2).map_err(|_| ())?;
    Ok(u16::from_be_bytes(dst_port_bytes) == VXLAN_PORT)
}

#[inline(always)]
fn encapsulate_vxlan(ctx: &mut TcContext, vni: u32) -> Result<(), ()> {
    let old_len = ctx.len();
    let inner_eth: [u8; ETH_HDR_LEN] = ctx.load(0).map_err(|_| ())?;
    let inner_src_ip: [u8; 4] = ctx.load(ETH_HDR_LEN + 12).map_err(|_| ())?;
    let inner_dst_ip: [u8; 4] = ctx.load(ETH_HDR_LEN + 16).map_err(|_| ())?;
    let inner_src = u32::from_be_bytes(inner_src_ip);
    let inner_dst = u32::from_be_bytes(inner_dst_ip);

    let flags = BPF_F_ADJ_ROOM_FIXED_GSO
        | BPF_F_ADJ_ROOM_ENCAP_L3_IPV4
        | BPF_F_ADJ_ROOM_ENCAP_L4_UDP
        | BPF_F_ADJ_ROOM_ENCAP_L2_ETH
        | ((ETH_HDR_LEN as u64) << 56)
        | BPF_F_INVALIDATE_HASH;
    ctx.adjust_room(VXLAN_TUNNEL_LEN as i32, BPF_ADJ_ROOM_MAC, flags)
        .map_err(|_| ())?;

    // Keep the packet's original L2 path as the outer Ethernet path. The full
    // original Ethernet frame starts at VXLAN_TUNNEL_LEN after adjust_room.
    ctx.store(0, &inner_eth, 0).map_err(|_| ())?;

    let outer_total_len = ((old_len as usize + VXLAN_ENCAP_LEN) as u16).to_be();
    let ip_check = ipv4_checksum(outer_total_len, inner_src, inner_dst);
    let outer_ip = Ipv4Hdr {
        version_ihl: 0x45,
        tos: 0,
        tot_len: outer_total_len,
        id: 0,
        frag_off: 0,
        ttl: 64,
        protocol: IPPROTO_UDP,
        check: ip_check,
        src_addr: inner_src.to_be(),
        dst_addr: inner_dst.to_be(),
    };
    ctx.store(ETH_HDR_LEN, &outer_ip, 0).map_err(|_| ())?;

    let udp_len = ((old_len as usize + UDP_HDR_LEN + VXLAN_HDR_LEN) as u16).to_be();
    let udp = UdpHdr {
        src_port: ((32768u16 + ((vni as u16) & 0x7fff)).to_be()),
        dst_port: VXLAN_PORT.to_be(),
        len: udp_len,
        check: 0,
    };
    ctx.store(ETH_HDR_LEN + IPV4_HDR_LEN, &udp, 0)
        .map_err(|_| ())?;

    let vxlan = VxlanHdr {
        flags: 0x08,
        reserved1: [0; 3],
        vni: [
            ((vni >> 16) & 0xff) as u8,
            ((vni >> 8) & 0xff) as u8,
            (vni & 0xff) as u8,
        ],
        reserved2: 0,
    };
    ctx.store(ETH_HDR_LEN + IPV4_HDR_LEN + UDP_HDR_LEN, &vxlan, 0)
        .map_err(|_| ())?;

    Ok(())
}

#[inline(always)]
fn ipv4_checksum(total_len_be: u16, src: u32, dst: u32) -> u16 {
    let mut sum = 0u32;
    sum += 0x4500;
    sum += u16::from_be(total_len_be) as u32;
    sum += 0;
    sum += 0;
    sum += 0x4011;
    sum += ((src >> 16) & 0xffff) + (src & 0xffff);
    sum += ((dst >> 16) & 0xffff) + (dst & 0xffff);

    // The verifier is strict about data-dependent loops in TC programs. This
    // checksum covers a fixed-size IPv4 header, so two folds are sufficient
    // for the maximum possible sum and compile without a loop back edge.
    sum = (sum & 0xffff) + (sum >> 16);
    sum = (sum & 0xffff) + (sum >> 16);

    (!(sum as u16)).to_be()
}
