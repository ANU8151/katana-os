pub const MAX_RULES_PER_TENANT: usize = 64;
pub const INGRESS: u32 = 0;
pub const EGRESS: u32 = 1;
pub const ALLOW: u8 = 0;
pub const DROP: u8 = 1;
pub const DNAT: u8 = 2;

// The workload NAT chain sets this bit and puts the original destination port
// in the low 16 bits. At TC egress on the workload veth, the packet already
// carries its translated destination.
pub const PUBLISHED_PORT_MARK: u32 = 0x80000000;

#[repr(C)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct TenantRules {
    pub count: u32,
    pub rules: [PacketRule; MAX_RULES_PER_TENANT],
}

impl Default for TenantRules {
    fn default() -> Self {
        Self {
            count: 0,
            rules: [PacketRule::default(); MAX_RULES_PER_TENANT],
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub struct PacketRule {
    pub src_ip: u32,
    pub src_mask: u32,
    pub dst_ip: u32,
    pub dst_mask: u32,
    pub port_start: u16,
    pub port_end: u16,
    pub protocol: u8,
    pub action: u8,
    pub _pad: [u8; 2],
}

// Packet matching runs in the eBPF classifiers and is exercised by userspace tests.
#[cfg(any(target_arch = "bpf", test))]
pub struct Packet {
    pub src_ip: u32,
    pub dst_ip: u32,
    pub port: u16,
    pub published_port: u16,
    pub protocol: u8,
}

#[cfg(any(target_arch = "bpf", test))]
impl TenantRules {
    #[inline(always)]
    pub fn drops(&self, packet: &Packet) -> bool {
        let mut index = 0;
        while index < MAX_RULES_PER_TENANT && index < self.count as usize {
            let rule = &self.rules[index];
            if rule.action != DNAT && rule.matches(packet) {
                return rule.action == DROP;
            }
            index += 1;
        }
        false
    }
}

#[cfg(any(target_arch = "bpf", test))]
impl PacketRule {
    #[inline(always)]
    fn matches(&self, packet: &Packet) -> bool {
        (packet.src_ip & self.src_mask) == self.src_ip
            && (packet.dst_ip & self.dst_mask) == self.dst_ip
            && (self.protocol == 0 || self.protocol == packet.protocol)
            && (self.port_start == 0
                || (packet.port >= self.port_start && packet.port <= self.port_end)
                || (packet.published_port >= self.port_start
                    && packet.published_port <= self.port_end))
    }
}
