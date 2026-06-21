use std::sync::Arc;
use std::time::Instant;

use tonic::{Request, Response, Status};

use katana_proto::gateway::gateway_service_server::GatewayService;
use katana_proto::gateway::*;

use katana_gateway::rules::{Action, Direction, GatewayRule as InternalRule, RuleEngine};

pub struct GatewayServiceImpl {
    rule_engine: Arc<RuleEngine>,
    started_at: Instant,
}

impl GatewayServiceImpl {
    pub fn new(rule_engine: Arc<RuleEngine>) -> Self {
        Self {
            rule_engine,
            started_at: Instant::now(),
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

        let internal_rule = from_proto_rule(proto_rule);

        let rule_id = self
            .rule_engine
            .add_rule(internal_rule)
            .await
            .map_err(|e| Status::internal(e.to_string()))?;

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
            .map_err(|e| Status::internal(e.to_string()))?;

        Ok(Response::new(RemoveRuleResponse {}))
    }

    async fn inspect_bpf_map(
        &self,
        _req: Request<InspectBpfMapRequest>,
    ) -> Result<Response<InspectBpfMapResponse>, Status> {
        // BPF map inspection requires direct map access.
        // Without eBPF loaded, return empty.
        if !self.rule_engine.has_maps() {
            return Ok(Response::new(InspectBpfMapResponse {
                map_name: String::new(),
                map_type: 0,
                max_entries: 0,
                entries: Vec::new(),
            }));
        }

        let r = _req.into_inner();

        Ok(Response::new(InspectBpfMapResponse {
            map_name: r.map_name,
            map_type: 1, // BPF_MAP_TYPE_HASH
            max_entries: r.max_entries,
            entries: Vec::new(), // Full inspection deferred to dedicated tooling.
        }))
    }

    async fn get_gateway_status(
        &self,
        _req: Request<GatewayStatusRequest>,
    ) -> Result<Response<GatewayStatusResponse>, Status> {
        let ebpf_loaded = self.rule_engine.has_maps() || gateway_daemon_has_ebpf();
        let active_rules = self.rule_engine.rule_count().await as u32;
        let uptime = self.started_at.elapsed().as_secs();

        let (packets, bytes, drops) = match self.rule_engine.get_stats().await {
            Some(stats) => (
                stats.packets_passed,
                stats.bytes_passed,
                stats.packets_dropped,
            ),
            None => (0, 0, 0),
        };

        Ok(Response::new(GatewayStatusResponse {
            ebpf_loaded,
            active_rules,
            packets_processed: packets,
            bytes_processed: bytes,
            drops,
            uptime_secs: uptime,
        }))
    }
}

fn gateway_daemon_has_ebpf() -> bool {
    if std::os::unix::net::UnixStream::connect("/run/katana/gateway.sock").is_err() {
        return false;
    }
    std::fs::read("/run/katana/gateway-status.json")
        .ok()
        .and_then(|raw| serde_json::from_slice::<serde_json::Value>(&raw).ok())
        .and_then(|status| status.get("ebpf_loaded").and_then(|value| value.as_bool()))
        .unwrap_or(false)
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

fn from_proto_rule(rule: GatewayRule) -> InternalRule {
    let direction = match rule.direction {
        1 => Direction::Egress,
        _ => Direction::Ingress,
    };

    let action = match rule.action {
        1 => Action::Drop,
        2 => {
            // DNAT: parse new_ip and new_port from dst_cidr field.
            // Format: "new_ip:new_port" in dst_cidr for DNAT rules.
            let parts: Vec<&str> = rule.dst_cidr.split(':').collect();
            if parts.len() == 2 {
                let ip = parts[0].parse().unwrap_or([0, 0, 0, 0].into());
                let port = parts[1].parse().unwrap_or(0);
                Action::Dnat {
                    new_ip: ip,
                    new_port: port,
                }
            } else {
                Action::Allow
            }
        }
        _ => Action::Allow,
    };

    let proto = rule.proto.parse::<u8>().ok();

    let port_range = {
        let parts: Vec<&str> = rule.port_range.split('-').collect();
        if parts.len() == 2 {
            match (parts[0].parse::<u16>(), parts[1].parse::<u16>()) {
                (Ok(start), Ok(end)) => Some((start, end)),
                _ => None,
            }
        } else {
            None
        }
    };

    InternalRule {
        id: rule.rule_id,
        tenant: rule.tenant,
        direction,
        action,
        src_cidr: if rule.src_cidr.is_empty() {
            None
        } else {
            Some(rule.src_cidr)
        },
        dst_cidr: if rule.dst_cidr.is_empty() {
            None
        } else {
            Some(rule.dst_cidr)
        },
        proto,
        port_range,
        priority: rule.priority,
    }
}
