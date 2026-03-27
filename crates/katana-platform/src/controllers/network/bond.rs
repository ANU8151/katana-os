//! BondController — manages Linux bonding interfaces from MachineConfig.
//!
//! Creates/updates bond master interfaces and enslaves member ports.

use async_trait::async_trait;
use std::sync::Arc;
use tracing::{debug, warn};

use katana_common::machine_config::MachineSpec;
use katana_controller::{
    Controller, ControllerError, ReconcileResult, ReconcileTrigger, ResourceKey, ResourceStore,
};

use super::{BondStatusSpec, RES_BOND_STATUS};

pub struct BondController {
    store: Arc<ResourceStore>,
}

impl BondController {
    pub fn new(store: Arc<ResourceStore>) -> Self {
        Self { store }
    }
}

fn run_ip(args: &[&str]) -> bool {
    std::process::Command::new("ip")
        .args(args)
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

fn bond_exists(name: &str) -> bool {
    std::path::Path::new(&format!("/sys/class/net/{name}/bonding")).exists()
}

fn create_bond(name: &str, mode: &str) -> bool {
    if bond_exists(name) {
        return true;
    }
    // ip link add <name> type bond mode <mode>
    run_ip(&["link", "add", name, "type", "bond", "mode", mode])
}

fn enslave(bond: &str, port: &str) -> bool {
    // Bring port down, then enslave.
    run_ip(&["link", "set", port, "down"]);
    run_ip(&["link", "set", port, "master", bond])
}

#[async_trait]
impl Controller for BondController {
    fn name(&self) -> &'static str {
        "network.bond"
    }

    fn inputs(&self) -> &'static [&'static str] {
        &["MachineConfig"]
    }

    fn outputs(&self) -> &'static [&'static str] {
        &[RES_BOND_STATUS]
    }

    async fn reconcile(
        &self,
        _trigger: ReconcileTrigger,
    ) -> Result<ReconcileResult, ControllerError> {
        let key = ResourceKey::global("MachineConfig", "current");
        let Some(spec) = self.store.get_typed::<MachineSpec>(&key).await else {
            return Ok(ReconcileResult::Requeue(std::time::Duration::from_secs(60)));
        };

        for iface in &spec.network.interfaces {
            let Some(ref bond_cfg) = iface.bond else {
                continue;
            };

            let name = &iface.name;
            let mode = bond_cfg.mode.as_deref().unwrap_or("802.3ad");

            if !create_bond(name, mode) {
                warn!(controller = "network.bond", name, "failed to create bond");
                continue;
            }

            for port in &bond_cfg.interfaces {
                if !enslave(name, port) {
                    warn!(controller = "network.bond", name, port, "failed to enslave");
                }
            }

            // Bring bond up.
            run_ip(&["link", "set", name, "up"]);

            let status = BondStatusSpec {
                name: name.clone(),
                mode: mode.to_string(),
                interfaces: bond_cfg.interfaces.clone(),
                active: bond_exists(name),
            };

            debug!(controller = "network.bond", name, mode, "bond configured");

            let _ = self
                .store
                .put_typed(
                    ResourceKey::global(RES_BOND_STATUS, name),
                    if status.active { "active" } else { "inactive" },
                    &status,
                )
                .await;
        }

        Ok(ReconcileResult::Requeue(std::time::Duration::from_secs(60)))
    }
}
