//! KmsgLogController — reads kernel ring buffer and publishes recent messages.
//!
//! Monitors /dev/kmsg for new kernel messages and stores the last N lines
//! as a resource for diagnostic queries.

use async_trait::async_trait;
use std::sync::Arc;
use tracing::debug;

use katana_controller::{
    Controller, ControllerError, ReconcileResult, ReconcileTrigger, ResourceKey, ResourceStore,
};

use super::{KmsgLogSpec, RES_KMSG_LOG};

const MAX_LINES: usize = 200;

pub struct KmsgLogController {
    store: Arc<ResourceStore>,
}

impl KmsgLogController {
    pub fn new(store: Arc<ResourceStore>) -> Self {
        Self { store }
    }
}

fn read_dmesg() -> Vec<String> {
    std::process::Command::new("dmesg")
        .args(["--time-format", "iso"])
        .output()
        .or_else(|_| {
            std::process::Command::new("/bin/busybox")
                .args(["dmesg"])
                .output()
        })
        .ok()
        .map(|o| {
            String::from_utf8_lossy(&o.stdout)
                .lines()
                .rev()
                .take(MAX_LINES)
                .map(String::from)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect()
        })
        .unwrap_or_default()
}

#[async_trait]
impl Controller for KmsgLogController {
    fn name(&self) -> &'static str {
        "runtime.kmsg_log"
    }

    fn outputs(&self) -> &'static [&'static str] {
        &[RES_KMSG_LOG]
    }

    async fn reconcile(
        &self,
        _trigger: ReconcileTrigger,
    ) -> Result<ReconcileResult, ControllerError> {
        let lines = read_dmesg();
        let error_count = lines
            .iter()
            .filter(|l| l.contains("error") || l.contains("ERROR") || l.contains("panic"))
            .count() as u32;
        let warning_count = lines
            .iter()
            .filter(|l| l.contains("warn") || l.contains("WARN"))
            .count() as u32;

        let spec = KmsgLogSpec {
            lines,
            error_count,
            warning_count,
        };

        debug!(
            controller = "runtime.kmsg_log",
            errors = error_count,
            warnings = warning_count,
            "kmsg log scanned"
        );

        let _ = self
            .store
            .put_typed(ResourceKey::global(RES_KMSG_LOG, "current"), "ready", &spec)
            .await;

        Ok(ReconcileResult::Requeue(std::time::Duration::from_secs(30)))
    }
}
