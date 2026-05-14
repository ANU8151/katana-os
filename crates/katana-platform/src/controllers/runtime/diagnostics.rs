//! DiagnosticsController — collects system diagnostics on demand.
//!
//! Publishes dmesg, mounts, and df output as a `Diagnostics` resource.
//! Useful for remote debugging via `katanactl machine dmesg/mounts/df`.

use async_trait::async_trait;
use std::sync::Arc;

use katana_controller::{
    Controller, ControllerError, ReconcileResult, ReconcileTrigger, ResourceKey, ResourceStore,
};

use super::{DiagnosticsSpec, RES_DIAGNOSTICS};

pub struct DiagnosticsController {
    store: Arc<ResourceStore>,
}

impl DiagnosticsController {
    pub fn new(store: Arc<ResourceStore>) -> Self {
        Self { store }
    }
}

fn run_cmd(cmd: &str, args: &[&str]) -> String {
    std::process::Command::new(cmd)
        .args(args)
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).to_string())
        .unwrap_or_default()
}

#[async_trait]
impl Controller for DiagnosticsController {
    fn name(&self) -> &'static str {
        "runtime.diagnostics"
    }

    fn outputs(&self) -> &'static [&'static str] {
        &[RES_DIAGNOSTICS]
    }

    async fn reconcile(
        &self,
        _trigger: ReconcileTrigger,
    ) -> Result<ReconcileResult, ControllerError> {
        // Read kernel ring buffer (last 200 lines).
        let dmesg = std::fs::read_to_string("/dev/kmsg")
            .unwrap_or_else(|_| run_cmd("dmesg", &["-T", "--nopager"]));
        let dmesg = dmesg
            .lines()
            .rev()
            .take(200)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect::<Vec<_>>()
            .join("\n");

        let mounts = std::fs::read_to_string("/proc/mounts").unwrap_or_default();
        let df = run_cmd("df", &["-h"]);

        let spec = DiagnosticsSpec { dmesg, mounts, df };

        let _ = self
            .store
            .put_typed(
                ResourceKey::global(RES_DIAGNOSTICS, "current"),
                "ready",
                &spec,
            )
            .await;

        Ok(ReconcileResult::Requeue(std::time::Duration::from_secs(60)))
    }
}
