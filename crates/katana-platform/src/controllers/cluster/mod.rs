//! Cluster controllers (Talos-style).
//!
//! - [`NodeIdentityController`] — generates and persists a unique node identity.
//! - [`ConfigController`] — reads cluster configuration from MachineConfig.
//! - [`LocalAffiliateController`] — publishes this node as a cluster affiliate.
//! - [`MemberController`] — tracks known cluster members.
//! - [`EndpointController`] — manages API endpoints for peer communication.

mod config;
mod endpoint;
mod local_affiliate;
mod member;
mod node_identity;

pub use config::ConfigController;
pub use endpoint::EndpointController;
pub use local_affiliate::LocalAffiliateController;
pub use member::MemberController;
pub use node_identity::NodeIdentityController;

use serde::{Deserialize, Serialize};

pub const RES_NODE_IDENTITY: &str = "NodeIdentity";
pub const RES_CLUSTER_CONFIG: &str = "ClusterConfig";
pub const RES_AFFILIATE: &str = "Affiliate";
pub const RES_MEMBER: &str = "Member";
pub const RES_ENDPOINT: &str = "Endpoint";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NodeIdentitySpec {
    /// Persistent node ID (UUID v4, generated once, stored on STATE).
    pub node_id: String,
    /// Machine ID from /etc/machine-id or generated.
    pub machine_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClusterConfigSpec {
    pub cluster_name: String,
    pub cluster_id: String,
    pub endpoint: String,
    pub discovery_enabled: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AffiliateSpec {
    pub node_id: String,
    pub hostname: String,
    pub addresses: Vec<String>,
    pub os_version: String,
    pub machine_type: String,
    pub kvm_available: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MemberSpec {
    pub node_id: String,
    pub hostname: String,
    pub addresses: Vec<String>,
    pub os_version: String,
    pub machine_type: String,
    pub last_seen: String,
    pub online: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EndpointSpec {
    pub node_id: String,
    pub grpc_endpoint: String,
    pub healthy: bool,
}
