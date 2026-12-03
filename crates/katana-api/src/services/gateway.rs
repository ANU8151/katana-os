use std::sync::Arc;
use std::time::Instant;

use tonic::{Request, Response, Status};

use katana_proto::gateway::gateway_service_server::GatewayService;
use katana_proto::gateway::*;

use katana_gateway::control;
use katana_gateway::pinned::{MapSnapshot, PinnedMaps};
use katana_gateway::GatewayError;
use katana_tenant::TenantManager;

use katana_gateway::rules::{Action, Direction, GatewayRule as InternalRule, RuleEngine};

pub struct GatewayServiceImpl {
    rule_engine: Arc<RuleEngine>,
    started_at: Instant,
    tenants: Arc<TenantManager>,
    maps: PinnedMaps,
}

impl GatewayServiceImpl {
    pub fn new(
        rule_engine: Arc<RuleEngine>,
        tenants: Arc<TenantManager>,
        maps: PinnedMaps,
    ) -> Self {
        Self {
            rule_engine,
            started_at: Instant::now(),
            tenants,
            maps,
        }
    }
}

#[tonic::async_trait]
impl GatewayService for GatewayServiceImpl {
    async fn list_rules(
        &self,
        req: Request<ListRulesRequest>,
    ) -> Result<Response<ListRulesResponse>, Status> {
        let r = req.into_inner();

        let tenant = if r.tenant.is_empty() {
            None
        } else {
            Some(r.tenant.as_str())
        };

        let rules = self.rule_engine.list_rules(tenant).await;

        let proto_rules: Vec<GatewayRule> = rules.into_iter().map(to_proto_rule).collect();

        Ok(Response::new(ListRulesResponse { rules: proto_rules }))
    }

    async fn add_rule(
        &self,
        req: Request<AddRuleRequest>,
    ) -> Result<Response<AddRuleResponse>, Status> {
        let r = req.into_inner();
        let proto_rule = r
            .rule
            .ok_or_else(|| Status::invalid_argument("rule required"))?;

        let _lifecycle = self.tenants.lock_workload_lifecycle().await;
        let tenant = self
            .tenants
            .get_status(&proto_rule.tenant)
            .await
            .map_err(|error| Status::not_found(error.to_string()))?;
        let mut internal_rule = from_proto_rule(proto_rule)?;
        internal_rule.tenant = tenant.name;
        if !control::ebpf_loaded() {
            return Err(Status::unavailable("gateway eBPF programs are unavailable"));
        }

        let rule_id = self
            .rule_engine
            .add_rule(tenant.vni, internal_rule)
            .await
            .map_err(gateway_error)?;

        Ok(Response::new(AddRuleResponse { rule_id }))
    }

    async fn remove_rule(
        &self,
        req: Request<RemoveRuleRequest>,
    ) -> Result<Response<RemoveRuleResponse>, Status> {
        let r = req.into_inner();

        self.rule_engine
            .remove_rule(&r.rule_id)
            .await
            .map_err(gateway_error)?;

        Ok(Response::new(RemoveRuleResponse {}))
    }

    async fn inspect_bpf_map(
        &self,
        req: Request<InspectBpfMapRequest>,
    ) -> Result<Response<InspectBpfMapResponse>, Status> {
        let request = req.into_inner();
        let snapshot = self
            .maps
            .inspect(&request.map_name, request.max_entries)
            .map_err(gateway_error)?;
        Ok(Response::new(map_response(snapshot)))
    }

    async fn get_gateway_status(
        &self,
        _req: Request<GatewayStatusRequest>,
    ) -> Result<Response<GatewayStatusResponse>, Status> {
        let ebpf_loaded = control::ebpf_loaded();
        let uptime_secs = self.started_at.elapsed().as_secs();
        if !ebpf_loaded {
            return Ok(Response::new(GatewayStatusResponse {
                uptime_secs,
                ..Default::default()
            }));
        }
        let stats = self.maps.stats().map_err(gateway_error)?;
        Ok(Response::new(GatewayStatusResponse {
            ebpf_loaded,
            active_rules: self.maps.active_rules().map_err(gateway_error)?,
            packets_processed: stats.packets_passed.saturating_add(stats.packets_dropped),
            bytes_processed: stats.bytes_passed,
            drops: stats.packets_dropped,
            uptime_secs,
        }))
    }
}

fn map_response(snapshot: MapSnapshot) -> InspectBpfMapResponse {
    InspectBpfMapResponse {
        map_name: snapshot.name,
        map_type: snapshot.map_type,
        max_entries: snapshot.capacity,
        entries: snapshot
            .entries
            .into_iter()
            .map(|(key, value)| BpfMapEntry { key, value })
            .collect(),
    }
}

fn gateway_error(error: GatewayError) -> Status {
    let message = error.to_string();
    match error {
        GatewayError::RuleValidation(_) => Status::invalid_argument(message),
        GatewayError::MapNotFound(_) => Status::not_found(message),
        _ => Status::internal(message),
    }
}

// ── Proto conversion helpers ─────────────────────────────────────────

fn to_proto_rule(rule: InternalRule) -> GatewayRule {
    let (direction, action) = match (&rule.direction, &rule.action) {
        (Direction::Ingress, Action::Allow) => (0, 0),
        (Direction::Ingress, Action::Drop) => (0, 1),
        (Direction::Ingress, Action::Dnat { .. }) => (0, 2),
        (Direction::Egress, Action::Allow) => (1, 0),
        (Direction::Egress, Action::Drop) => (1, 1),
        (Direction::Egress, Action::Dnat { .. }) => (1, 2),
    };

    let port_range = rule
        .port_range
        .map(|(start, end)| format!("{start}-{end}"))
        .unwrap_or_default();

    GatewayRule {
        rule_id: rule.id,
        tenant: rule.tenant,
        direction,
        action,
        src_cidr: rule.src_cidr.unwrap_or_default(),
        dst_cidr: rule.dst_cidr.unwrap_or_default(),
        proto: rule.proto.map(|p| p.to_string()).unwrap_or_default(),
        port_range,
        priority: rule.priority,
    }
}

fn from_proto_rule(rule: GatewayRule) -> Result<InternalRule, Status> {
    let direction = match rule.direction {
        0 => Direction::Ingress,
        1 => Direction::Egress,
        _ => return Err(Status::invalid_argument("unsupported gateway direction")),
    };
    let action = match rule.action {
        0 => Action::Allow,
        1 => Action::Drop,
        2 => {
            let (ip, port) = rule
                .dst_cidr
                .split_once(':')
                .ok_or_else(|| Status::invalid_argument("DNAT target must be IPv4:port"))?;
            Action::Dnat {
                new_ip: ip
                    .parse()
                    .map_err(|_| Status::invalid_argument("invalid DNAT IP"))?,
                new_port: port
                    .parse()
                    .map_err(|_| Status::invalid_argument("invalid DNAT port"))?,
            }
        }
        _ => return Err(Status::invalid_argument("unsupported gateway action")),
    };
    let proto = match rule.proto.to_ascii_lowercase().as_str() {
        "" | "any" => None,
        "tcp" => Some(6),
        "udp" => Some(17),
        "icmp" => Some(1),
        value => Some(
            value
                .parse::<u8>()
                .map_err(|_| Status::invalid_argument("invalid IP protocol"))?,
        ),
    };
    let port_range = if rule.port_range.is_empty() {
        None
    } else {
        let parse = |value: &str| {
            value
                .parse::<u16>()
                .map_err(|_| Status::invalid_argument("invalid port range"))
        };
        let (start, end) = rule
            .port_range
            .split_once('-')
            .unwrap_or((&rule.port_range, &rule.port_range));
        Some((parse(start)?, parse(end)?))
    };

    Ok(InternalRule {
        id: rule.rule_id,
        tenant: rule.tenant,
        direction,
        action,
        src_cidr: (!rule.src_cidr.is_empty()).then_some(rule.src_cidr),
        dst_cidr: (!rule.dst_cidr.is_empty()).then_some(rule.dst_cidr),
        proto,
        port_range,
        priority: rule.priority,
    })
}

#[cfg(test)]
mod tests;
