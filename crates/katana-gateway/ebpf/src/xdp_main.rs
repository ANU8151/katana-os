#![no_std]
#![no_main]

mod common;
mod policy;
mod tenant_policy;
mod tc_egress;

use aya_ebpf::{
    bindings::xdp_action,
    macros::{map, xdp},
    maps::{HashMap, PerCpuArray},
    programs::XdpContext,
};

use common::*;

// ── BPF maps ─────────────────────────────────────────────────────────

#[map(name = "tenant_vni_map")]
static TENANT_VNI_MAP: HashMap<u32, TenantVniEntry> =
    HashMap::pinned(1024, 0);

#[map(name = "tenant_ifindex_map")]
static TENANT_IFINDEX_MAP: HashMap<u32, u32> = HashMap::pinned(4096, 0);

#[map(name = "tenant_vni_ifindex_map")]
static TENANT_VNI_IFINDEX_MAP: HashMap<u32, u32> = HashMap::pinned(4096, 0);

#[map(name = "rate_limit_map")]
static RATE_LIMIT_MAP: HashMap<u32, RateLimitEntry> =
    HashMap::pinned(65536, 0);

#[map(name = "conn_track_map")]
static CONN_TRACK_MAP: HashMap<ConnTrackKey, ConnTrackEntry> =
    HashMap::pinned(65536, 0);

#[map(name = "dnat_map")]
static DNAT_MAP: HashMap<u32, DnatEntry> = HashMap::pinned(1024, 0);

#[map(name = "stats_map")]
static STATS_MAP: PerCpuArray<u64> = PerCpuArray::pinned(3, 0);

#[map(name = "blocklist_map")]
static BLOCKLIST_MAP: HashMap<u32, u8> = HashMap::pinned(4096, 0);

#[map(name = "rules_map")]
static RULES_MAP: HashMap<[u32; 2], policy::TenantRules> = HashMap::pinned(2048, 0);

// ── XDP ingress program ─────────────────────────────────────────────

#[xdp]
pub fn xdp_ingress(ctx: XdpContext) -> u32 {
    match try_xdp_ingress(&ctx) {
        Ok(action) => action,
        Err(_) => xdp_action::XDP_PASS,
    }
}

#[inline(always)]
fn try_xdp_ingress(ctx: &XdpContext) -> Result<u32, ()> {
    // 1. Parse Ethernet header.
    let eth = unsafe { ptr_at::<EthHdr>(ctx, 0)? };
    let eth_proto = unsafe { u16::from_be((*eth).h_proto) };

    // Only process IPv4 packets.
    if eth_proto != ETH_P_IP {
        return Ok(xdp_action::XDP_PASS);
    }

    // 2. Parse IPv4 header.
    let ip = unsafe { ptr_at::<Ipv4Hdr>(ctx, ETH_HDR_LEN)? };
    let src_ip = unsafe { u32::from_be((*ip).src_addr) };
    let dst_ip = unsafe { u32::from_be((*ip).dst_addr) };
    let protocol = unsafe { (*ip).protocol };
    let pkt_len = ctx.data_end() - ctx.data();

    // 3. Blocklist check.
    if unsafe { BLOCKLIST_MAP.get(&src_ip) }.is_some() {
        increment_stat(STAT_PACKETS_DROPPED);
        return Ok(xdp_action::XDP_DROP);
    }

    // 4. Rate limit check.
    if !rate_limit_check(src_ip) {
        increment_stat(STAT_PACKETS_DROPPED);
        return Ok(xdp_action::XDP_DROP);
    }

    // 5. VXLAN tenant isolation enforcement.
    if protocol == IPPROTO_UDP {
        let ip_hdr_len = (unsafe { (*ip).version_ihl } & 0x0F) as usize * 4;
        let udp_offset = ETH_HDR_LEN + ip_hdr_len;

        if let Ok(udp) = unsafe { ptr_at::<UdpHdr>(ctx, udp_offset) } {
            let dst_port = unsafe { u16::from_be((*udp).dst_port) };

            if dst_port == VXLAN_PORT {
                let vxlan_offset = udp_offset + UDP_HDR_LEN;
                if let Ok(vxlan) = unsafe { ptr_at::<VxlanHdr>(ctx, vxlan_offset) } {
                    let vni = unsafe { (*vxlan).get_vni() };

                    // Lookup tenant entry.
                    match unsafe { TENANT_VNI_MAP.get(&vni) } {
                        None => {
                            // Unknown tenant VNI — drop.
                            increment_stat(STAT_PACKETS_DROPPED);
                            return Ok(xdp_action::XDP_DROP);
                        }
                        Some(tenant) => {
                            if !tenant.is_active() {
                                increment_stat(STAT_PACKETS_DROPPED);
                                return Ok(xdp_action::XDP_DROP);
                            }

                            // Verify inner source IP is within tenant subnet.
                            if tenant.is_isolation_enforced() {
                                let inner_eth_offset = vxlan_offset + VXLAN_HDR_LEN;
                                if let Ok(inner_ip) = unsafe {
                                    ptr_at::<Ipv4Hdr>(ctx, inner_eth_offset + ETH_HDR_LEN)
                                } {
                                    let inner_src = unsafe { u32::from_be((*inner_ip).src_addr) };
                                    if !tenant.ip_in_subnet(inner_src) {
                                        increment_stat(STAT_PACKETS_DROPPED);
                                        return Ok(xdp_action::XDP_DROP);
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    // 6. DNAT check.
    if let Some(dnat) = unsafe { DNAT_MAP.get(&dst_ip) } {
        // Rewrite destination IP and port.
        // NOTE: In production, we'd modify the packet headers in-place
        // and recalculate checksums. For now we record the DNAT intent
        // in the connection tracking table and let the L7 proxy handle
        // the actual rewrite.
        let (src_port, dst_port) = extract_ports(ctx, protocol)?;

        let ct_key = ConnTrackKey {
            src_ip,
            dst_ip: dnat.new_dst_ip,
            src_port,
            dst_port: dnat.new_dst_port,
            proto: protocol,
            _pad: [0; 3],
        };

        let now = unsafe { aya_ebpf::helpers::bpf_ktime_get_ns() };
        let ct_entry = ConnTrackEntry {
            state: 0, // NEW
            _pad: [0; 3],
            vni: 0,
            created_ns: now,
            last_seen_ns: now,
        };

        let _ = unsafe { CONN_TRACK_MAP.insert(&ct_key, &ct_entry, 0) };
    } else {
        // 7. Regular connection tracking update.
        let (src_port, dst_port) = extract_ports(ctx, protocol)?;
        conn_track_update(src_ip, dst_ip, src_port, dst_port, protocol, 0);
    }

    // 8. Update pass stats.
    increment_stat(STAT_PACKETS_PASSED);
    increment_bytes(pkt_len as u64);

    Ok(xdp_action::XDP_PASS)
}

// ── Helper functions ────────────────────────────────────────────────

/// Bounds-checked pointer access into the XDP packet buffer.
#[inline(always)]
unsafe fn ptr_at<T>(ctx: &XdpContext, offset: usize) -> Result<*const T, ()> {
    let start = ctx.data();
    let end = ctx.data_end();
    let len = core::mem::size_of::<T>();

    if start + offset + len > end {
        return Err(());
    }

    Ok((start + offset) as *const T)
}

/// Token bucket rate limiting (all state in BPF map).
#[inline(always)]
fn rate_limit_check(src_ip: u32) -> bool {
    let entry_ptr = unsafe { RATE_LIMIT_MAP.get_ptr_mut(&src_ip) };
    let entry = match entry_ptr {
        Some(ptr) => unsafe { &mut *ptr },
        None => return true, // No rate limit configured for this IP.
    };

    let now = unsafe { aya_ebpf::helpers::bpf_ktime_get_ns() };
    let elapsed = now.saturating_sub(entry.last_refill_ns);

    // Refill tokens.
    // Cap elapsed to 1 second to avoid 128-bit multiplication (unsupported in BPF).
    let elapsed_capped = elapsed.min(1_000_000_000);
    let new_tokens = elapsed_capped.wrapping_mul(entry.refill_rate);
    entry.tokens = core::cmp::min(
        entry.tokens.saturating_add(new_tokens),
        entry.max_tokens,
    );
    entry.last_refill_ns = now;

    if entry.tokens == 0 {
        return false;
    }

    entry.tokens -= 1;
    true
}

/// Update connection tracking table.
#[inline(always)]
fn conn_track_update(
    src_ip: u32,
    dst_ip: u32,
    src_port: u16,
    dst_port: u16,
    proto: u8,
    vni: u32,
) {
    let key = ConnTrackKey {
        src_ip,
        dst_ip,
        src_port,
        dst_port,
        proto,
        _pad: [0; 3],
    };

    let now = unsafe { aya_ebpf::helpers::bpf_ktime_get_ns() };

    match unsafe { CONN_TRACK_MAP.get_ptr_mut(&key) } {
        Some(ptr) => {
            let entry = unsafe { &mut *ptr };
            entry.last_seen_ns = now;
            if entry.state == 0 {
                entry.state = 1; // NEW → ESTABLISHED
            }
        }
        None => {
            let entry = ConnTrackEntry {
                state: 0, // NEW
                _pad: [0; 3],
                vni,
                created_ns: now,
                last_seen_ns: now,
            };
            let _ = unsafe { CONN_TRACK_MAP.insert(&key, &entry, 0) };
        }
    }
}

/// Extract L4 ports from TCP or UDP headers.
#[inline(always)]
fn extract_ports(ctx: &XdpContext, protocol: u8) -> Result<(u16, u16), ()> {
    let ip_offset = ETH_HDR_LEN;
    let ip_hdr = unsafe { ptr_at::<Ipv4Hdr>(ctx, ip_offset)? };
    let ihl = (unsafe { (*ip_hdr).version_ihl } & 0x0F) as usize * 4;
    let l4_offset = ip_offset + ihl;

    match protocol {
        IPPROTO_TCP => {
            let tcp = unsafe { ptr_at::<TcpHdr>(ctx, l4_offset)? };
            let src = unsafe { u16::from_be((*tcp).src_port) };
            let dst = unsafe { u16::from_be((*tcp).dst_port) };
            Ok((src, dst))
        }
        IPPROTO_UDP => {
            let udp = unsafe { ptr_at::<UdpHdr>(ctx, l4_offset)? };
            let src = unsafe { u16::from_be((*udp).src_port) };
            let dst = unsafe { u16::from_be((*udp).dst_port) };
            Ok((src, dst))
        }
        _ => Ok((0, 0)),
    }
}

/// Increment a stats counter.
#[inline(always)]
fn increment_stat(index: u32) {
    if let Some(ptr) = unsafe { STATS_MAP.get_ptr_mut(index) } {
        unsafe { *ptr += 1 };
    }
}

/// Increment the bytes counter.
#[inline(always)]
fn increment_bytes(bytes: u64) {
    if let Some(ptr) = unsafe { STATS_MAP.get_ptr_mut(STAT_BYTES_PASSED) } {
        unsafe { *ptr += bytes };
    }
}

#[panic_handler]
fn panic(_info: &core::panic::PanicInfo) -> ! {
    unsafe { core::hint::unreachable_unchecked() }
}
