#![allow(unsafe_code)]

use std::net::Ipv4Addr;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use tokio::sync::RwLock;
use tracing::info;
use uuid::Uuid;

use crate::error::{GatewayError, Result};
use crate::maps::{DnatEntry, GatewayMaps, GatewayStats};

// ── Types ────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Direction {
    Ingress,
    Egress,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Action {
    Allow,
    Drop,
    Dnat { new_ip: Ipv4Addr, new_port: u16 },
}

/// A gateway firewall / routing rule.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GatewayRule {
    pub id: String,
    pub tenant: String,
    pub direction: Direction,
    pub action: Action,
    pub src_cidr: Option<String>,
    pub dst_cidr: Option<String>,
    pub proto: Option<u8>,
    pub port_range: Option<(u16, u16)>,
    pub priority: u32,
}

// ── RuleEngine ───────────────────────────────────────────────────────

/// Manages gateway rules and synchronizes them with eBPF maps.
pub struct RuleEngine {
    rules: Arc<RwLock<Vec<GatewayRule>>>,
    maps: Option<Arc<GatewayMaps>>,
}

impl RuleEngine {
    /// Create a rule engine connected to eBPF maps.
    pub fn with_maps(maps: Arc<GatewayMaps>) -> Self {
        Self {
            rules: Arc::new(RwLock::new(Vec::new())),
            maps: Some(maps),
        }
    }

    /// Create a standalone rule engine without eBPF maps.
    pub fn standalone() -> Self {
        Self {
            rules: Arc::new(RwLock::new(Vec::new())),
            maps: None,
        }
    }

    /// Add a new gateway rule.
    pub async fn add_rule(&self, mut rule: GatewayRule) -> Result<String> {
        // Assign ID if empty.
        if rule.id.is_empty() {
            rule.id = Uuid::new_v4().to_string();
        }

        // Validate: no cross-tenant rules.
        if rule.tenant.is_empty() {
            return Err(GatewayError::RuleValidation(
                "rule must specify a tenant".into(),
            ));
        }

        // Apply rule to eBPF maps if available.
        if let Some(ref maps) = self.maps {
            match &rule.action {
                Action::Drop => {
                    // Parse source CIDR and block the network address.
                    if let Some(ref cidr) = rule.src_cidr {
                        if let Ok(ip) = cidr.parse::<Ipv4Addr>() {
                            maps.block_ip(u32::from(ip)).await?;
                        } else if let Ok(net) = cidr.parse::<ipnet::Ipv4Net>() {
                            maps.block_ip(u32::from(net.network())).await?;
                        }
                    }
                }
                Action::Dnat { new_ip, new_port } => {
                    if let Some(ref dst_cidr) = rule.dst_cidr {
                        if let Ok(dst_ip) = dst_cidr.parse::<Ipv4Addr>() {
                            let entry = DnatEntry {
                                orig_dst_ip: u32::from(dst_ip),
                                orig_dst_port: rule
                                    .port_range
                                    .map(|(start, _)| start)
                                    .unwrap_or(0),
                                new_dst_ip: u32::from(*new_ip),
                                new_dst_port: *new_port,
                            };
                            maps.add_dnat_rule(u32::from(dst_ip), entry).await?;
                        }
                    }
                }
                Action::Allow => {
                    // Allow rules don't modify BPF maps — the default is to pass.
                }
            }
        }

        let rule_id = rule.id.clone();

        let mut rules = self.rules.write().await;
        rules.push(rule);

        // Sort by priority (lower = higher priority).
        rules.sort_by_key(|r| r.priority);

        info!(rule_id = %rule_id, "rule added");
        Ok(rule_id)
    }

    /// Remove a rule by ID.
    pub async fn remove_rule(&self, rule_id: &str) -> Result<()> {
        let mut rules = self.rules.write().await;

        let pos = rules
            .iter()
            .position(|r| r.id == rule_id)
            .ok_or_else(|| {
                GatewayError::RuleValidation(format!("rule not found: {rule_id}"))
            })?;

        let rule = rules.remove(pos);

        // Remove from eBPF maps.
        if let Some(ref maps) = self.maps {
            match &rule.action {
                Action::Drop => {
                    if let Some(ref cidr) = rule.src_cidr {
                        if let Ok(ip) = cidr.parse::<Ipv4Addr>() {
                            let _ = maps.unblock_ip(u32::from(ip)).await;
                        } else if let Ok(net) = cidr.parse::<ipnet::Ipv4Net>() {
                            let _ = maps.unblock_ip(u32::from(net.network())).await;
                        }
                    }
                }
                Action::Dnat { .. } => {
                    if let Some(ref dst_cidr) = rule.dst_cidr {
                        if let Ok(dst_ip) = dst_cidr.parse::<Ipv4Addr>() {
                            let _ = maps.remove_dnat_rule(u32::from(dst_ip)).await;
                        }
                    }
                }
                Action::Allow => {}
            }
        }

        info!(rule_id, "rule removed");
        Ok(())
    }

    /// List all rules, optionally filtered by tenant.
    pub async fn list_rules(&self, tenant: Option<&str>) -> Vec<GatewayRule> {
        let rules = self.rules.read().await;
        match tenant {
            Some(t) => rules.iter().filter(|r| r.tenant == t).cloned().collect(),
            None => rules.clone(),
        }
    }

    /// List rules for a specific tenant.
    pub async fn list_tenant_rules(&self, tenant: &str) -> Vec<GatewayRule> {
        self.list_rules(Some(tenant)).await
    }

    /// Get the total number of active rules.
    pub async fn rule_count(&self) -> usize {
        self.rules.read().await.len()
    }

    /// Get gateway stats (if eBPF maps are available).
    pub async fn get_stats(&self) -> Option<GatewayStats> {
        if let Some(ref maps) = self.maps {
            maps.get_stats().await.ok()
        } else {
            None
        }
    }

    /// Check if eBPF maps are connected.
    pub fn has_maps(&self) -> bool {
        self.maps.is_some()
    }
}
