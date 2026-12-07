/// Shared data structures between eBPF programs and userspace.
/// All structs are #[repr(C)] for BPF map compatibility.

/// Tenant VXLAN Network Identifier entry.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct TenantVniEntry {
    /// UUID as bytes (36 chars).
    pub tenant_id: [u8; 36],
    /// Tenant subnet IP (big-endian).
    pub subnet_ip: u32,
    /// Tenant subnet mask (big-endian).
    pub subnet_mask: u32,
    /// Flags: bit0 = active, bit1 = isolation_enforced.
    pub flags: u32,
}

impl TenantVniEntry {
    #[inline(always)]
    pub fn is_active(&self) -> bool {
        self.flags & 1 != 0
    }

    #[inline(always)]
    pub fn is_isolation_enforced(&self) -> bool {
        self.flags & 2 != 0
    }

    #[inline(always)]
    pub fn ip_in_subnet(&self, ip: u32) -> bool {
        (ip & self.subnet_mask) == (self.subnet_ip & self.subnet_mask)
    }
}

/// Per-source-IP token bucket rate limiter.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct RateLimitEntry {
    /// Current token count.
    pub tokens: u64,
    /// Timestamp of last refill (nanoseconds).
    pub last_refill_ns: u64,
    /// Maximum token bucket capacity (packets per second).
    pub max_tokens: u64,
    /// Tokens added per nanosecond.
    pub refill_rate: u64,
}

/// Connection tracking key (5-tuple).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct ConnTrackKey {
    pub src_ip: u32,
    pub dst_ip: u32,
    pub src_port: u16,
    pub dst_port: u16,
    pub proto: u8,
    pub _pad: [u8; 3],
}

/// Connection tracking entry.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct ConnTrackEntry {
    /// State: 0=NEW, 1=ESTABLISHED, 2=CLOSE_WAIT, 3=CLOSED.
    pub state: u8,
    pub _pad: [u8; 3],
    /// Tenant VXLAN VNI.
    pub vni: u32,
    /// Creation timestamp (nanoseconds).
    pub created_ns: u64,
    /// Last seen timestamp (nanoseconds).
    pub last_seen_ns: u64,
}

/// DNAT rewrite rule.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct DnatEntry {
    pub orig_dst_ip: u32,
    pub orig_dst_port: u16,
    pub new_dst_ip: u32,
    pub new_dst_port: u16,
}

// ── Network protocol headers ─────────────────────────────────────────

#[repr(C)]
#[derive(Clone, Copy)]
pub struct EthHdr {
    pub h_dest: [u8; 6],
    pub h_source: [u8; 6],
    pub h_proto: u16,
}

pub const ETH_HDR_LEN: usize = 14;
pub const ETH_P_IP: u16 = 0x0800;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Ipv4Hdr {
    pub version_ihl: u8,
    pub tos: u8,
    pub tot_len: u16,
    pub id: u16,
    pub frag_off: u16,
    pub ttl: u8,
    pub protocol: u8,
    pub check: u16,
    pub src_addr: u32,
    pub dst_addr: u32,
}

pub const IPV4_HDR_LEN: usize = 20;
pub const IPPROTO_TCP: u8 = 6;
pub const IPPROTO_UDP: u8 = 17;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct UdpHdr {
    pub src_port: u16,
    pub dst_port: u16,
    pub len: u16,
    pub check: u16,
}

pub const UDP_HDR_LEN: usize = 8;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct TcpHdr {
    pub src_port: u16,
    pub dst_port: u16,
    pub seq: u32,
    pub ack_seq: u32,
    pub doff_flags: u16,
    pub window: u16,
    pub check: u16,
    pub urg_ptr: u16,
}

pub const TCP_HDR_LEN: usize = 20;

/// VXLAN header (8 bytes).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct VxlanHdr {
    pub flags: u8,
    pub reserved1: [u8; 3],
    pub vni: [u8; 3],
    pub reserved2: u8,
}

pub const VXLAN_HDR_LEN: usize = 8;
pub const VXLAN_PORT: u16 = 4789;

impl VxlanHdr {
    #[inline(always)]
    pub fn get_vni(&self) -> u32 {
        (self.vni[0] as u32) << 16 | (self.vni[1] as u32) << 8 | (self.vni[2] as u32)
    }
}

// ── Stats array indices ──────────────────────────────────────────────

pub const STAT_PACKETS_PASSED: u32 = 0;
pub const STAT_PACKETS_DROPPED: u32 = 1;
pub const STAT_BYTES_PASSED: u32 = 2;
