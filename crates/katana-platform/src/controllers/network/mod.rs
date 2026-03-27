//! Network controllers (Talos-style).
//!
//! Manages all aspects of node networking:
//! - [`LinkController`] — interface up/down, MTU configuration.
//! - [`RouteController`] — static routing table entries from MachineConfig.
//! - [`NftablesController`] — nftables-based firewall rules.
//! - [`TimeServerController`] — NTP server configuration.
//! - [`ProbeController`] — TCP/ICMP connectivity health checks.
//! - [`NodeAddressController`] — publishes the node's primary IP as a resource.
//! - [`BondController`] — Linux bonding interfaces.
//! - [`VlanController`] — VLAN sub-interfaces.
//! - [`VipController`] — Virtual IP (Layer 2 floating IP) for HA.
//! - [`RoutingRuleController`] — policy routing rules (ip rule).

mod bond;
mod link;
mod nftables;
mod node_address;
mod probe;
mod route;
mod routing_rule;
mod time_server;
mod vip;
mod vlan;

pub use bond::BondController;
pub use link::LinkController;
pub use nftables::NftablesController;
pub use node_address::NodeAddressController;
pub use probe::ProbeController;
pub use route::RouteController;
pub use routing_rule::RoutingRuleController;
pub use time_server::TimeServerController;
pub use vip::VipController;
pub use vlan::VlanController;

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
