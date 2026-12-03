use aya_ebpf::{macros::classifier, programs::TcContext};

use crate::common::*;
use crate::policy::{Packet, EGRESS, INGRESS, PUBLISHED_PORT_MARK};

const TC_ACT_OK: i32 = 0;
const TC_ACT_SHOT: i32 = 2;

// The host veth receives frames exiting the tenant and transmits frames
// entering the tenant. Check the packet after DNAT on the latter path.
#[classifier]
pub fn tenant_egress(ctx: TcContext) -> i32 {
    filter(&ctx, EGRESS)
}

#[classifier]
pub fn tenant_ingress(ctx: TcContext) -> i32 {
    filter(&ctx, INGRESS)
}

#[inline(always)]
fn filter(ctx: &TcContext, direction: u32) -> i32 {
    if matches!(should_drop(ctx, direction), Ok(true)) {
        crate::increment_stat(STAT_PACKETS_DROPPED);
        TC_ACT_SHOT
    } else {
        TC_ACT_OK
    }
}

#[inline(always)]
fn should_drop(ctx: &TcContext, direction: u32) -> Result<bool, ()> {
    let ifindex = unsafe { (*ctx.skb.skb).ifindex };
    let Some(vni) = (unsafe { crate::TENANT_IFINDEX_MAP.get(&ifindex) }) else {
        return Ok(false);
    };
    let Some(rules) = (unsafe { crate::RULES_MAP.get(&[*vni, direction]) }) else {
        return Ok(false);
    };

    let eth_proto: [u8; 2] = ctx.load(12).map_err(|_| ())?;
    if u16::from_be_bytes(eth_proto) != ETH_P_IP {
        return Ok(false);
    }

    let ip: Ipv4Hdr = ctx.load(ETH_HDR_LEN).map_err(|_| ())?;
    let ihl = (ip.version_ihl & 0x0f) as usize * 4;
    if ihl < IPV4_HDR_LEN {
        return Ok(false);
    }
    let mark = unsafe { (*ctx.skb.skb).mark };
    let published_port = if direction == INGRESS && mark & PUBLISHED_PORT_MARK != 0 {
        mark as u16
    } else {
        0
    };
    let port = if matches!(ip.protocol, IPPROTO_TCP | IPPROTO_UDP)
        && u16::from_be(ip.frag_off) & 0x1fff == 0
    {
        u16::from_be_bytes(ctx.load(ETH_HDR_LEN + ihl + 2).map_err(|_| ())?)
    } else {
        0
    };

    Ok(rules.drops(&Packet {
        src_ip: u32::from_be(ip.src_addr),
        dst_ip: u32::from_be(ip.dst_addr),
        port,
        published_port,
        protocol: ip.protocol,
    }))
}
