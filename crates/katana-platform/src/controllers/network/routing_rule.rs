//! RoutingRuleController — manages policy routing rules from MachineConfig.
//!
//! Applies `ip rule` entries for source-based or mark-based routing.

use async_trait::async_trait;
use std::sync::Arc;
use tracing::{debug, warn};

use katana_common::machine_config::MachineSpec;
use katana_controller::{
    Controller, ControllerError, ReconcileResult, ReconcileTrigger, ResourceKey, ResourceStore,
};

use super::{RoutingRuleStatusSpec, RES_ROUTING_RULE_STATUS};

pub struct RoutingRuleController {
    store: Arc<ResourceStore>,
}

impl RoutingRuleController {
    pub fn new(store: Arc<ResourceStore>) -> Self {
        Self { store }
    }
}

fn apply_rule(from: &str, table: u32, priority: u32) -> bool {
    let table_str = table.to_string();
    let prio_str = priority.to_string();
    std::process::Command::new("ip")
        .args([
            "rule", "add", "from", from, "lookup", &table_str, "priority", &prio_str,
        ])
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

fn rule_exists(from: &str, table: u32) -> bool {
    let table_str = table.to_string();
    std::process::Command::new("ip")
        .args(["rule", "show", "from", from, "lookup", &table_str])
        .output()
        .ok()
        .map(|o| !o.stdout.is_empty())
        .unwrap_or(false)
}

#[async_trait]
impl Controller for RoutingRuleController {
    fn name(&self) -> &'static str {
        "network.routing_rule"
    }

    fn inputs(&self) -> &'static [&'static str] {
        &["MachineConfig"]
    }

    fn outputs(&self) -> &'static [&'static str] {
        &[RES_ROUTING_RULE_STATUS]
    }

    async fn reconcile(
        &self,
        _trigger: ReconcileTrigger,
    ) -> Result<ReconcileResult, ControllerError> {
        let key = ResourceKey::global("MachineConfig", "current");
        let Some(spec) = self.store.get_typed::<MachineSpec>(&key).await else {
            return Ok(ReconcileResult::Requeue(std::time::Duration::from_secs(60)));
        };

        for rule in &spec.network.routing_rules {
            let already = rule_exists(&rule.from, rule.table);

            if !already {
                let ok = apply_rule(&rule.from, rule.table, rule.priority.unwrap_or(100));
                if ok {
                    debug!(
                        controller = "network.routing_rule",
                        from = %rule.from,
                        table = rule.table,
                        "routing rule applied"
                    );
                } else {
                    warn!(
                        controller = "network.routing_rule",
                        from = %rule.from,
                        table = rule.table,
                        "failed to apply rule"
                    );
                }
            }

            let applied = rule_exists(&rule.from, rule.table);
            let status = RoutingRuleStatusSpec {
                from: rule.from.clone(),
                table: rule.table,
                priority: rule.priority.unwrap_or(100),
                applied,
            };

            let id = format!("{}-{}", rule.from, rule.table);
            let _ = self
                .store
                .put_typed(
                    ResourceKey::global(RES_ROUTING_RULE_STATUS, &id),
                    if applied { "applied" } else { "pending" },
                    &status,
                )
                .await;
        }

        Ok(ReconcileResult::Requeue(std::time::Duration::from_secs(60)))
    }
}
