use async_trait::async_trait;
use tracing::{info, warn};

use ironkata_controller::{Controller, ControllerError, ReconcileResult, ReconcileTrigger};

/// Controller that keeps the kernel hostname in sync with MachineConfig.machine.hostname.
pub struct HostnameController {
    pub hostname: String,
}

impl HostnameController {
    pub fn new(hostname: String) -> Self {
        Self { hostname }
    }
}

#[async_trait]
impl Controller for HostnameController {
    fn name(&self) -> &'static str {
        "platform-hostname"
    }

    fn inputs(&self) -> &'static [&'static str] {
        &["MachineConfig"]
    }

    fn outputs(&self) -> &'static [&'static str] {
        &["Hostname"]
    }

    async fn reconcile(
        &self,
        trigger: ReconcileTrigger,
    ) -> Result<ReconcileResult, ControllerError> {
        match trigger {
            ReconcileTrigger::Periodic
            | ReconcileTrigger::ResourceCreated(_)
            | ReconcileTrigger::ResourceUpdated(_) => {
                if self.hostname.is_empty() {
                    return Ok(ReconcileResult::Ok);
                }
                // Read current hostname
                let current = std::fs::read_to_string("/proc/sys/kernel/hostname")
                    .map(|s| s.trim().to_string())
                    .unwrap_or_default();

                if current != self.hostname {
                    match nix::unistd::sethostname(&self.hostname) {
                        Ok(()) => info!(hostname = %self.hostname, "hostname updated"),
                        Err(e) => warn!(error = %e, "failed to set hostname"),
                    }
                }
                Ok(ReconcileResult::Requeue(std::time::Duration::from_secs(300)))
            }
            _ => Ok(ReconcileResult::Ok),
        }
    }
}
