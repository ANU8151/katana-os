use async_trait::async_trait;
use tracing::{info, warn};

use ironkata_controller::{Controller, ControllerError, ReconcileResult, ReconcileTrigger};

/// Controller that manages IP address assignment for network interfaces.
///
/// On each reconcile it:
/// 1. Reads the list of interfaces from /sys/class/net
/// 2. For DHCP interfaces: ensures udhcpc is running (or restarts it if dead)
/// 3. For static interfaces: calls `ip addr` to set/verify addresses
pub struct AddressController {
    /// Interface names configured for DHCP (from platform detection).
    pub dhcp_interfaces: Vec<String>,
}

impl AddressController {
    pub fn new(dhcp_interfaces: Vec<String>) -> Self {
        Self { dhcp_interfaces }
    }

    fn is_interface_up(name: &str) -> bool {
        // Check /sys/class/net/<name>/operstate
        std::fs::read_to_string(format!("/sys/class/net/{name}/operstate"))
            .map(|s| {
                let s = s.trim();
                s == "up" || s == "unknown"
            })
            .unwrap_or(false)
    }

    fn run_dhcp(iface: &str) {
        // Check if udhcpc is already running for this interface
        let pidfile = format!("/run/udhcpc.{iface}.pid");
        if let Ok(pid_str) = std::fs::read_to_string(&pidfile) {
            let pid = pid_str.trim().to_string();
            let proc_path = format!("/proc/{pid}/cmdline");
            if std::path::Path::new(&proc_path).exists() {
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
                "-q", // quit after obtaining lease (one-shot renew handled by script)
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
        trigger: ReconcileTrigger,
    ) -> Result<ReconcileResult, ControllerError> {
        match trigger {
            ReconcileTrigger::Periodic
            | ReconcileTrigger::ResourceCreated(_)
            | ReconcileTrigger::ResourceUpdated(_) => {
                for iface in &self.dhcp_interfaces {
                    if Self::is_interface_up(iface) {
                        Self::run_dhcp(iface);
                    } else {
                        warn!(iface, "interface not up — skipping DHCP");
                    }
                }
                Ok(ReconcileResult::Requeue(std::time::Duration::from_secs(60)))
            }
            _ => Ok(ReconcileResult::Ok),
        }
    }
}
