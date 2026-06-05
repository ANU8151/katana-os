//! Network status helpers (Talos-style).
//!
//! `katana-network` is the only authoritative mutating network owner. This
//! module remains for status/resource types and non-mutating observation
//! controllers only. Legacy mutating controller implementations stay private
//! while their logic is migrated into `katana-network`.

#[allow(dead_code)]
mod bond;
#[allow(dead_code)]
mod link;
#[allow(dead_code)]
mod nftables;
mod node_address;
mod probe;
#[allow(dead_code)]
mod route;
#[allow(dead_code)]
mod routing_rule;
#[allow(dead_code)]
mod time_server;
#[allow(dead_code)]
mod vip;
#[allow(dead_code)]
mod vlan;

pub use node_address::NodeAddressController;
pub use probe::ProbeController;

use serde::{Deserialize, Serialize};

// ── Resource types ───────────────────────────────────────────────────────────

pub const RES_LINK_STATUS: &str = "LinkStatus";
pub const RES_ROUTE_STATUS: &str = "RouteStatus";
pub const RES_NFTABLES_CHAIN: &str = "NftablesChain";
pub const RES_TIME_SERVER: &str = "TimeServer";
pub const RES_PROBE_STATUS: &str = "ProbeStatus";
pub const RES_NODE_ADDRESS: &str = "NodeAddress";
pub const RES_BOND_STATUS: &str = "BondStatus";
pub const RES_VLAN_STATUS: &str = "VlanStatus";
pub const RES_VIP_STATUS: &str = "VipStatus";
pub const RES_ROUTING_RULE_STATUS: &str = "RoutingRuleStatus";

/// Status of a network link (interface).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LinkStatusSpec {
    pub name: String,
    pub index: u32,
    pub mac_address: String,
    pub mtu: u32,
    pub state: String, // up, down, unknown
    pub driver: String,
    pub addresses: Vec<String>, // CIDR notation
}

/// A static route entry.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RouteStatusSpec {
    pub destination: String, // CIDR, e.g. "10.0.0.0/8"
    pub gateway: String,
    pub interface: String,
    pub metric: u32,
    pub applied: bool,
}

/// Node's primary address.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NodeAddressSpec {
    pub addresses: Vec<String>,
    pub hostname: String,
}

/// Network probe result.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProbeStatusSpec {
    pub target: String,
    pub probe_type: String, // tcp, icmp
    pub success: bool,
    pub latency_ms: Option<u64>,
    pub error: Option<String>,
}

/// Bond interface status.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BondStatusSpec {
    pub name: String,
    pub mode: String,
    pub interfaces: Vec<String>,
    pub active: bool,
}

/// VLAN sub-interface status.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VlanStatusSpec {
    pub name: String,
    pub parent: String,
    pub vlan_id: u16,
    pub active: bool,
}

/// Virtual IP status.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VipStatusSpec {
    pub interface: String,
    pub ip: String,
    pub active: bool,
}

/// Policy routing rule status.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RoutingRuleStatusSpec {
    pub from: String,
    pub table: u32,
    pub priority: u32,
    pub applied: bool,
}
