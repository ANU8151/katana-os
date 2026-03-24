use std::sync::Arc;

use async_trait::async_trait;
use tracing::{info, warn};

use ironkata_common::machine_config::MachineSpec;
use ironkata_controller::{
    Controller, ControllerError, ReconcileResult, ReconcileTrigger, ResourceKey, ResourceStore,
};

/// Controller that keeps the kernel hostname in sync with `MachineConfig.machine.hostname`.
pub struct HostnameController {
    store: Arc<ResourceStore>,
}

impl HostnameController {
    pub fn new(store: Arc<ResourceStore>) -> Self {
        Self { store }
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
        _trigger: ReconcileTrigger,
    ) -> Result<ReconcileResult, ControllerError> {
        let key = ResourceKey::global("MachineConfig", "current");
        let spec: Option<MachineSpec> = self.store.get_typed(&key).await;

        let hostname = match spec.and_then(|s| s.hostname) {
            Some(h) if !h.is_empty() => h,
            _ => {
                return Ok(ReconcileResult::Requeue(std::time::Duration::from_secs(
                    300,
                )))
            }
        };

        let current = std::fs::read_to_string("/proc/sys/kernel/hostname")
            .map(|s| s.trim().to_string())
            .unwrap_or_default();

        if current != hostname {
            match nix::unistd::sethostname(&hostname) {
                Ok(()) => info!(%hostname, "hostname updated"),
                Err(e) => warn!(error = %e, "failed to set hostname"),
            }
        }

        Ok(ReconcileResult::Requeue(std::time::Duration::from_secs(
            300,
        )))
    }
}
