//! VipController — manages Virtual IP addresses (Layer 2 VIP).
//!
//! Adds/removes a floating IP on a specified interface. Used for
//! control-plane HA: the VIP moves between nodes via ARP announcement.

use async_trait::async_trait;
use std::sync::Arc;
use tracing::{debug, warn};

use katana_common::machine_config::MachineSpec;
use katana_controller::{
    Controller, ControllerError, ReconcileResult, ReconcileTrigger, ResourceKey, ResourceStore,
};

use super::{VipStatusSpec, RES_VIP_STATUS};

pub struct VipController {
    store: Arc<ResourceStore>,
}

impl VipController {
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

fn has_address(iface: &str, addr: &str) -> bool {
    std::process::Command::new("ip")
        .args(["addr", "show", iface])
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).contains(addr))
        .unwrap_or(false)
}

/// Send gratuitous ARP to announce the VIP.
fn send_garp(iface: &str, ip: &str) {
    // arping -U -c 3 -I <iface> <ip>
    let _ = std::process::Command::new("arping")
        .args(["-U", "-c", "3", "-I", iface, ip])
        .status();
}

#[async_trait]
impl Controller for VipController {
    fn name(&self) -> &'static str {
        "network.vip"
    }

    fn inputs(&self) -> &'static [&'static str] {
        &["MachineConfig"]
    }

    fn outputs(&self) -> &'static [&'static str] {
        &[RES_VIP_STATUS]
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
            let Some(ref vip) = iface.vip else {
                continue;
            };

            let name = &iface.name;
            let cidr = format!("{}/32", vip.ip);

            if !has_address(name, &vip.ip) {
                if run_ip(&["addr", "add", &cidr, "dev", name]) {
                    debug!(controller = "network.vip", name, ip = %vip.ip, "VIP added");
                    send_garp(name, &vip.ip);
                } else {
                    warn!(controller = "network.vip", name, ip = %vip.ip, "failed to add VIP");
                }
            }

            let active = has_address(name, &vip.ip);
            let status = VipStatusSpec {
                interface: name.clone(),
                ip: vip.ip.clone(),
                active,
            };

            let _ = self
                .store
                .put_typed(
                    ResourceKey::global(RES_VIP_STATUS, &vip.ip),
                    if active { "active" } else { "inactive" },
                    &status,
                )
                .await;
        }

        Ok(ReconcileResult::Requeue(std::time::Duration::from_secs(15)))
    }
}
