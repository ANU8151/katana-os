use std::sync::Arc;

use async_trait::async_trait;
use tracing::{info, warn};

use ironkata_common::machine_config::MachineSpec;
use ironkata_controller::{
    Controller, ControllerError, ReconcileResult, ReconcileTrigger, ResourceKey, ResourceStore,
};

use crate::firewall::{self, FirewallSpec};

/// Controller that manages the host nftables firewall from the live `MachineConfig` store.
pub struct FirewallController {
    store: Arc<ResourceStore>,
}

impl FirewallController {
    pub fn new(store: Arc<ResourceStore>) -> Self {
        Self { store }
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
        _trigger: ReconcileTrigger,
    ) -> Result<ReconcileResult, ControllerError> {
        let key = ResourceKey::global("MachineConfig", "current");
        let spec: Option<MachineSpec> = self.store.get_typed(&key).await;

        let (enabled, allowed_cidrs) = spec
            .map(|s| (s.firewall.enabled, s.firewall.allowed_management_cidrs))
            .unwrap_or((false, vec![]));

        if !enabled {
            let _ = firewall::flush();
            return Ok(ReconcileResult::Requeue(std::time::Duration::from_secs(
                300,
            )));
        }

        let spec = FirewallSpec {
            allowed_management_cidrs: &allowed_cidrs,
        };
        match firewall::apply_rules(&spec) {
            Ok(()) => info!(allowed_cidrs = ?allowed_cidrs, "host firewall rules applied"),
            Err(e) => warn!(error = %e, "failed to apply host firewall rules"),
        }

        Ok(ReconcileResult::Requeue(std::time::Duration::from_secs(
            300,
        )))
    }
}
