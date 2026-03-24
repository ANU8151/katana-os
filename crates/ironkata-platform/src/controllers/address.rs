use std::sync::Arc;

use async_trait::async_trait;
use tracing::{info, warn};

use ironkata_common::machine_config::MachineSpec;
use ironkata_controller::{
    Controller, ControllerError, ReconcileResult, ReconcileTrigger, ResourceKey, ResourceStore,
};

/// Controller that manages IP address assignment for network interfaces.
///
/// Reads DHCP interface list from the live `MachineConfig` resource in the
/// `ResourceStore`, so it reacts to `apply_config` without a reboot.
pub struct AddressController {
    store: Arc<ResourceStore>,
}

impl AddressController {
    pub fn new(store: Arc<ResourceStore>) -> Self {
        Self { store }
    }

    fn is_interface_up(name: &str) -> bool {
        std::fs::read_to_string(format!("/sys/class/net/{name}/operstate"))
            .map(|s| {
                let s = s.trim();
                s == "up" || s == "unknown"
            })
            .unwrap_or(false)
    }

    fn run_dhcp(iface: &str) {
        let pidfile = format!("/run/udhcpc.{iface}.pid");
        if let Ok(pid_str) = std::fs::read_to_string(&pidfile) {
            let pid = pid_str.trim().to_string();
            if std::path::Path::new(&format!("/proc/{pid}/cmdline")).exists() {
                return; // already running
            }
        }
        info!(iface, "starting udhcpc for DHCP");
        let _ = std::process::Command::new("udhcpc")
            .args([
                "-i",
                iface,
                "-s",
                "/etc/udhcpc/default.script",
                "-p",
                &pidfile,
                "-b", // background after obtaining lease
                "-q", // quit after lease obtained (one-shot; script handles renew)
            ])
            .spawn();
    }
}

#[async_trait]
impl Controller for AddressController {
    fn name(&self) -> &'static str {
        "platform-address"
    }

    fn inputs(&self) -> &'static [&'static str] {
        &["MachineConfig"]
    }

    fn outputs(&self) -> &'static [&'static str] {
        &["NetworkAddress"]
    }

    async fn reconcile(
        &self,
        _trigger: ReconcileTrigger,
    ) -> Result<ReconcileResult, ControllerError> {
        let key = ResourceKey::global("MachineConfig", "current");
        let spec: Option<MachineSpec> = self.store.get_typed(&key).await;

        let dhcp_ifaces: Vec<String> = spec
            .map(|s| {
                s.network
                    .interfaces
                    .into_iter()
                    .filter(|i| i.dhcp)
                    .map(|i| i.name)
                    .collect()
            })
            .unwrap_or_default();

        for iface in &dhcp_ifaces {
            if Self::is_interface_up(iface) {
                Self::run_dhcp(iface);
            } else {
                warn!(iface, "interface not up — skipping DHCP");
            }
        }

        Ok(ReconcileResult::Requeue(std::time::Duration::from_secs(60)))
    }
}
