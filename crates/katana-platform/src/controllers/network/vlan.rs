//! VlanController — manages VLAN sub-interfaces from MachineConfig.

use async_trait::async_trait;
use std::sync::Arc;
use tracing::{debug, warn};

use katana_common::machine_config::MachineSpec;
use katana_controller::{
    Controller, ControllerError, ReconcileResult, ReconcileTrigger, ResourceKey, ResourceStore,
};

use super::{VlanStatusSpec, RES_VLAN_STATUS};

pub struct VlanController {
    store: Arc<ResourceStore>,
}

impl VlanController {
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

fn vlan_iface_exists(name: &str) -> bool {
    std::path::Path::new(&format!("/sys/class/net/{name}")).exists()
}

#[async_trait]
impl Controller for VlanController {
    fn name(&self) -> &'static str {
        "network.vlan"
    }

    fn inputs(&self) -> &'static [&'static str] {
        &["MachineConfig"]
    }

    fn outputs(&self) -> &'static [&'static str] {
        &[RES_VLAN_STATUS]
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
            for vlan in &iface.vlans {
                let parent = &iface.name;
                let vlan_name = format!("{parent}.{}", vlan.id);

                if !vlan_iface_exists(&vlan_name) {
                    let id_str = vlan.id.to_string();
                    if !run_ip(&[
                        "link", "add", "link", parent, "name", &vlan_name, "type", "vlan", "id",
                        &id_str,
                    ]) {
                        warn!(
                            controller = "network.vlan",
                            parent,
                            vlan_id = vlan.id,
                            "failed to create VLAN"
                        );
                        continue;
                    }
                }

                run_ip(&["link", "set", &vlan_name, "up"]);

                let status = VlanStatusSpec {
                    name: vlan_name.clone(),
                    parent: parent.clone(),
                    vlan_id: vlan.id,
                    active: vlan_iface_exists(&vlan_name),
                };

                debug!(
                    controller = "network.vlan",
                    name = %vlan_name,
                    vlan_id = vlan.id,
                    "VLAN configured"
                );

                let _ = self
                    .store
                    .put_typed(
                        ResourceKey::global(RES_VLAN_STATUS, &vlan_name),
                        if status.active { "active" } else { "inactive" },
                        &status,
                    )
                    .await;
            }
        }

        Ok(ReconcileResult::Requeue(std::time::Duration::from_secs(60)))
    }
}
