//! WatchdogController — manages hardware watchdog from MachineConfig.

use async_trait::async_trait;
use std::sync::Arc;
use tracing::{info, warn};

use katana_common::machine_config::MachineSpec;
use katana_controller::{
    Controller, ControllerError, ReconcileResult, ReconcileTrigger, ResourceKey, ResourceStore,
};

use super::{WatchdogSpec, RES_WATCHDOG};

pub struct WatchdogController {
    store: Arc<ResourceStore>,
}

impl WatchdogController {
    pub fn new(store: Arc<ResourceStore>) -> Self {
        Self { store }
    }
}

fn watchdog_exists() -> bool {
    std::path::Path::new("/dev/watchdog").exists()
}

#[async_trait]
impl Controller for WatchdogController {
    fn name(&self) -> &'static str {
        "runtime.watchdog"
    }

    fn inputs(&self) -> &'static [&'static str] {
        &["MachineConfig"]
    }

    fn outputs(&self) -> &'static [&'static str] {
        &[RES_WATCHDOG]
    }

    async fn reconcile(
        &self,
        _trigger: ReconcileTrigger,
    ) -> Result<ReconcileResult, ControllerError> {
        let key = ResourceKey::global("MachineConfig", "current");
        let timeout = self
            .store
            .get_typed::<MachineSpec>(&key)
            .await
            .and_then(|s| s.watchdog_timeout_secs.map(|v| v as u64))
            .unwrap_or(0);

        let enabled = timeout > 0 && watchdog_exists();

        if timeout > 0 && !watchdog_exists() {
            warn!(
                controller = "runtime.watchdog",
                "watchdog requested but /dev/watchdog not found"
            );
        }

        if enabled {
            info!(controller = "runtime.watchdog", timeout, "watchdog active");
        }

        let now = chrono::Utc::now().to_rfc3339();
        let spec = WatchdogSpec {
            enabled,
            timeout_secs: timeout,
            last_feed: now,
        };

        let _ = self
            .store
            .put_typed(
                ResourceKey::global(RES_WATCHDOG, "system"),
                if enabled { "active" } else { "inactive" },
                &spec,
            )
            .await;

        Ok(ReconcileResult::Requeue(std::time::Duration::from_secs(30)))
    }
}
