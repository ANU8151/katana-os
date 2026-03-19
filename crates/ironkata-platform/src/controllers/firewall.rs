use async_trait::async_trait;
use tracing::{info, warn};

use ironkata_controller::{Controller, ControllerError, ReconcileResult, ReconcileTrigger};
use crate::firewall::{self, FirewallSpec};

/// Controller that manages the host nftables firewall.
///
/// Reads `HostFirewallSpec` from MachineConfig and applies nftables rules.
/// Only activates when `firewall.enabled = true`.
pub struct FirewallController {
    pub enabled: bool,
    pub allowed_management_cidrs: Vec<String>,
}

impl FirewallController {
    pub fn new(enabled: bool, allowed_management_cidrs: Vec<String>) -> Self {
        Self {
            enabled,
            allowed_management_cidrs,
        }
    }
}

#[async_trait]
impl Controller for FirewallController {
    fn name(&self) -> &'static str {
        "platform-firewall"
    }

    fn inputs(&self) -> &'static [&'static str] {
        &["MachineConfig", "Tenant"]
    }

    fn outputs(&self) -> &'static [&'static str] {
        &["HostFirewall"]
    }

    async fn reconcile(
        &self,
        trigger: ReconcileTrigger,
    ) -> Result<ReconcileResult, ControllerError> {
        match trigger {
            ReconcileTrigger::Periodic
            | ReconcileTrigger::ResourceCreated(_)
            | ReconcileTrigger::ResourceUpdated(_) => {
                if !self.enabled {
                    // Flush any stale rules if firewall was disabled.
                    let _ = firewall::flush();
                    return Ok(ReconcileResult::Requeue(
                        std::time::Duration::from_secs(300),
                    ));
                }

                let spec = FirewallSpec {
                    allowed_management_cidrs: &self.allowed_management_cidrs,
                };

                match firewall::apply_rules(&spec) {
                    Ok(()) => info!(
                        allowed_cidrs = ?self.allowed_management_cidrs,
                        "host firewall rules applied"
                    ),
                    Err(e) => warn!(error = %e, "failed to apply host firewall rules"),
                }

                Ok(ReconcileResult::Requeue(std::time::Duration::from_secs(300)))
            }
            _ => Ok(ReconcileResult::Ok),
        }
    }
}
