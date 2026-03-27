//! MachineStatusController — aggregates overall machine status.

use async_trait::async_trait;
use std::sync::Arc;
use tracing::debug;

use katana_controller::{
    Controller, ControllerError, ReconcileResult, ReconcileTrigger, ResourceKey, ResourceStore,
};

use super::{MachineStatusSpec, RES_MACHINE_STATUS};
use crate::controllers::hardware::RES_CPU_INFO;
use crate::controllers::network::{NodeAddressSpec, RES_NODE_ADDRESS};

pub struct MachineStatusController {
    store: Arc<ResourceStore>,
}

impl MachineStatusController {
    pub fn new(store: Arc<ResourceStore>) -> Self {
        Self { store }
    }
}

fn read_uptime() -> u64 {
    std::fs::read_to_string("/proc/uptime")
        .unwrap_or_default()
        .split_whitespace()
        .next()
        .and_then(|s| s.parse::<f64>().ok())
        .map(|f| f as u64)
        .unwrap_or(0)
}

fn read_boot_phase() -> String {
    std::fs::read_to_string("/run/katana/boot-phase")
        .unwrap_or_else(|_| "unknown".into())
        .trim()
        .to_string()
}

fn read_version() -> String {
    // Try build-info.json first.
    if let Ok(content) = std::fs::read_to_string("/etc/katana/build-info.json") {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&content) {
            if let Some(ver) = v.get("version").and_then(|v| v.as_str()) {
                return ver.to_string();
            }
        }
    }
    env!("CARGO_PKG_VERSION").to_string()
}

fn is_kvm_available() -> bool {
    std::path::Path::new("/dev/kvm").exists()
}

#[async_trait]
impl Controller for MachineStatusController {
    fn name(&self) -> &'static str {
        "runtime.machine_status"
    }

    fn inputs(&self) -> &'static [&'static str] {
        &[RES_CPU_INFO, RES_NODE_ADDRESS]
    }

    fn outputs(&self) -> &'static [&'static str] {
        &[RES_MACHINE_STATUS]
    }

    async fn reconcile(
        &self,
        _trigger: ReconcileTrigger,
    ) -> Result<ReconcileResult, ControllerError> {
        let hostname = self
            .store
            .get_typed::<NodeAddressSpec>(&ResourceKey::global(RES_NODE_ADDRESS, "current"))
            .await
            .map(|n| n.hostname)
            .unwrap_or_default();

        let platform = std::fs::read_to_string("/run/katana/platform-info.json")
            .ok()
            .and_then(|c| serde_json::from_str::<serde_json::Value>(&c).ok())
            .and_then(|v| v.get("platform").and_then(|p| p.as_str()).map(String::from))
            .unwrap_or_else(|| "unknown".into());

        let spec = MachineStatusSpec {
            boot_phase: read_boot_phase(),
            uptime_secs: read_uptime(),
            version: read_version(),
            hostname,
            platform,
            kvm_available: is_kvm_available(),
            controllers_running: 0, // Filled by runtime when available.
            services_healthy: 0,
            services_total: 0,
        };

        debug!(
            controller = "runtime.machine_status",
            phase = %spec.boot_phase,
            uptime = spec.uptime_secs,
            kvm = spec.kvm_available,
            "machine status"
        );

        let _ = self
            .store
            .put_typed(
                ResourceKey::global(RES_MACHINE_STATUS, "current"),
                &spec.boot_phase,
                &spec,
            )
            .await;

        Ok(ReconcileResult::Requeue(std::time::Duration::from_secs(15)))
    }
}
