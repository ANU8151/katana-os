use std::collections::HashSet;
use std::net::Ipv4Addr;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use tokio::sync::RwLock;
use uuid::Uuid;

use crate::error::{GatewayError, Result};
use crate::pinned::{map_error, remove_key, PinnedMaps};
use crate::policy::{
    PacketRule, TenantRules, ALLOW, DNAT, DROP, EGRESS, INGRESS, MAX_RULES_PER_TENANT,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Direction {
    Ingress,
    Egress,
}

impl Direction {
    fn key(self, vni: u32) -> [u32; 2] {
        [
            vni,
            match self {
                Self::Ingress => INGRESS,
                Self::Egress => EGRESS,
            },
        ]
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Action {
    Allow,
    Drop,
    Dnat { new_ip: Ipv4Addr, new_port: u16 },
}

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

#[derive(Clone, Serialize, Deserialize)]
struct RuleRecord {
    vni: u32,
    rule: GatewayRule,
}

/// The API owns rule ordering and keeps the rule names and IDs across API
/// restarts. The pinned map is shared with the attached gateway programs.
pub struct RuleEngine {
    rules: RwLock<Vec<RuleRecord>>,
    path: PathBuf,
    maps: PinnedMaps,
}

impl RuleEngine {
    pub fn open(path: PathBuf, maps: PinnedMaps) -> Result<Self> {
        let rules = match std::fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(std::io::Error::from)?,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(err) => return Err(err.into()),
        };
        Ok(Self {
            rules: RwLock::new(rules),
            path,
            maps,
        })
    }

    pub async fn reconcile(&self) -> Result<()> {
        let rules = self.rules.read().await;
        let mut map = self.maps.rules()?;
        let mut keys: HashSet<_> = map
            .keys()
            .collect::<std::result::Result<_, _>>()
            .map_err(map_error)?;
        keys.extend(
            rules
                .iter()
                .map(|entry| entry.rule.direction.key(entry.vni)),
        );
        for key in keys {
            let desired = compile_rules(&rules, key)?;
            if desired.count == 0 {
                remove_key(&mut map, &key)?;
            } else if map.get(&key, 0).ok().as_ref() != Some(&desired) {
                map.insert(key, desired, 0).map_err(map_error)?;
            }
        }
        Ok(())
    }

    pub async fn add_rule(&self, vni: u32, mut rule: GatewayRule) -> Result<String> {
        PacketRule::try_from(&rule)?;
        if rule.id.is_empty() {
            rule.id = Uuid::new_v4().to_string();
        }

        let key = rule.direction.key(vni);
        let id = rule.id.clone();
        let mut rules = self.rules.write().await;
        let mut next = rules.clone();
        next.retain(|entry| entry.rule.id != id || entry.rule.direction.key(entry.vni) != key);
        if next.iter().any(|entry| entry.rule.id == id) {
            return Err(GatewayError::RuleValidation(format!(
                "rule ID {id} belongs to a different tenant or direction"
            )));
        }
        next.push(RuleRecord { vni, rule });
        next.sort_by_key(|entry| entry.rule.priority);
        self.commit(&mut rules, next, &[key])?;
        Ok(id)
    }

    pub async fn remove_rule(&self, id: &str) -> Result<()> {
        let mut rules = self.rules.write().await;
        let entry = rules
            .iter()
            .find(|entry| entry.rule.id == id)
            .ok_or_else(|| GatewayError::RuleValidation(format!("rule not found: {id}")))?;
        let key = entry.rule.direction.key(entry.vni);
        let next = rules
            .iter()
            .filter(|entry| entry.rule.id != id)
            .cloned()
            .collect();
        self.commit(&mut rules, next, &[key])
    }

    pub async fn remove_tenant(&self, vni: u32) -> Result<()> {
        let mut rules = self.rules.write().await;
        let next: Vec<_> = rules
            .iter()
            .filter(|entry| entry.vni != vni)
            .cloned()
            .collect();
        if next.len() < rules.len() {
            self.commit(&mut rules, next, &[[vni, INGRESS], [vni, EGRESS]])?;
        }
        Ok(())
    }

    pub async fn list_rules(&self, tenant: Option<&str>) -> Vec<GatewayRule> {
        self.rules
            .read()
            .await
            .iter()
            .filter(|entry| tenant.is_none_or(|name| entry.rule.tenant == name))
            .map(|entry| entry.rule.clone())
            .collect()
    }

    fn commit(
        &self,
        current: &mut Vec<RuleRecord>,
        next: Vec<RuleRecord>,
        keys: &[[u32; 2]],
    ) -> Result<()> {
        // Validate capacity before persisting the next revision.
        for &key in keys {
            compile_rules(&next, key)?;
        }
        self.save(&next)?;
        for &key in keys {
            if let Err(error) = self.publish(&next, key) {
                self.save(current)?;
                for &key in keys {
                    if let Err(rollback) = self.publish(current, key) {
                        tracing::warn!(?key, %rollback, "BPF rule rollback failed");
                    }
                }
                return Err(error);
            }
        }
        *current = next;
        Ok(())
    }

    fn publish(&self, rules: &[RuleRecord], key: [u32; 2]) -> Result<()> {
        let entries = compile_rules(rules, key)?;
        let mut map = self.maps.rules()?;
        if entries.count == 0 {
            remove_key(&mut map, &key)
        } else {
            map.insert(key, entries, 0).map_err(map_error)
        }
    }

    fn save(&self, rules: &[RuleRecord]) -> Result<()> {
        let temporary = self.path.with_extension("tmp");
        std::fs::write(
            &temporary,
            serde_json::to_vec(rules).map_err(std::io::Error::from)?,
        )?;
        std::fs::rename(temporary, &self.path)?;
        Ok(())
    }
}

fn compile_rules(rules: &[RuleRecord], key: [u32; 2]) -> Result<TenantRules> {
    let mut result = TenantRules::default();
    for entry in rules
        .iter()
        .filter(|entry| entry.rule.direction.key(entry.vni) == key)
    {
        let slot = result.rules.get_mut(result.count as usize).ok_or_else(|| {
            GatewayError::RuleValidation(format!(
                "at most {MAX_RULES_PER_TENANT} rules per tenant and direction"
            ))
        })?;
        *slot = PacketRule::try_from(&entry.rule)?;
        result.count += 1;
    }
    Ok(result)
}

impl TryFrom<&GatewayRule> for PacketRule {
    type Error = GatewayError;

    fn try_from(rule: &GatewayRule) -> Result<Self> {
        let (src_ip, src_mask) = cidr(rule.src_cidr.as_deref())?;
        let (dst_ip, dst_mask) = match rule.action {
            Action::Dnat { .. } => (0, 0), // The RPC stores the DNAT target in dst_cidr.
            _ => cidr(rule.dst_cidr.as_deref())?,
        };
        let (port_start, port_end) = rule.port_range.unwrap_or((0, 0));
        if rule.port_range.is_some() && (port_start == 0 || port_start > port_end) {
            return Err(GatewayError::RuleValidation("invalid port range".into()));
        }
        Ok(Self {
            src_ip,
            src_mask,
            dst_ip,
            dst_mask,
            port_start,
            port_end,
            protocol: rule.proto.unwrap_or(0),
            action: match rule.action {
                Action::Allow => ALLOW,
                Action::Drop => DROP,
                Action::Dnat { .. } => DNAT,
            },
            _pad: [0; 2],
        })
    }
}

fn cidr(value: Option<&str>) -> Result<(u32, u32)> {
    let Some(value) = value else {
        return Ok((0, 0));
    };
    if let Ok(ip) = value.parse::<Ipv4Addr>() {
        return Ok((u32::from(ip), u32::MAX));
    }
    let network = value
        .parse::<ipnet::Ipv4Net>()
        .map_err(|_| GatewayError::RuleValidation(format!("invalid IPv4 CIDR {value}")))?;
    Ok((u32::from(network.network()), u32::from(network.netmask())))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::policy::Packet;

    fn rule(action: Action, start: u16, end: u16, priority: u32) -> RuleRecord {
        RuleRecord {
            vni: 42,
            rule: GatewayRule {
                id: Uuid::new_v4().to_string(),
                tenant: "demo".into(),
                direction: Direction::Ingress,
                action,
                src_cidr: Some("192.0.2.0/24".into()),
                dst_cidr: Some("10.42.0.0/24".into()),
                proto: Some(6),
                port_range: Some((start, end)),
                priority,
            },
        }
    }

    #[test]
    fn policy_matches_both_port_forms_and_respects_priority_and_tenant() {
        let mut packet = Packet {
            src_ip: u32::from(Ipv4Addr::new(192, 0, 2, 80)),
            dst_ip: u32::from(Ipv4Addr::new(10, 42, 0, 2)),
            port: 80,
            published_port: 8080,
            protocol: 6,
        };
        let allow = rule(Action::Allow, 80, 80, 10);
        let drop_host = rule(Action::Drop, 8079, 8081, 50);
        let drop_guest = rule(Action::Drop, 80, 80, 50);
        assert!(
            compile_rules(std::slice::from_ref(&drop_host), [42, INGRESS])
                .unwrap()
                .drops(&packet)
        );
        assert!(compile_rules(&[drop_guest], [42, INGRESS])
            .unwrap()
            .drops(&packet));
        let rules = [allow, drop_host];
        assert!(!compile_rules(&rules, [42, INGRESS]).unwrap().drops(&packet));
        assert!(!compile_rules(&rules, [43, INGRESS]).unwrap().drops(&packet));
        assert!(!compile_rules(&rules, [42, EGRESS]).unwrap().drops(&packet));

        for (src, dst, proto, host_port) in [
            ([192, 0, 3, 1], [10, 42, 0, 2], 6, 8080),
            ([192, 0, 2, 1], [10, 43, 0, 2], 6, 8080),
            ([192, 0, 2, 1], [10, 42, 0, 2], 17, 8080),
            ([192, 0, 2, 1], [10, 42, 0, 2], 6, 8082),
        ] {
            packet.src_ip = u32::from(Ipv4Addr::from(src));
            packet.dst_ip = u32::from(Ipv4Addr::from(dst));
            packet.protocol = proto;
            packet.published_port = host_port;
            assert!(!compile_rules(&rules[1..], [42, INGRESS])
                .unwrap()
                .drops(&packet));
        }
    }
}
