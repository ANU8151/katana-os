//! MemoryController — tracks system memory availability.

use async_trait::async_trait;
use std::sync::Arc;
use tracing::debug;

use katana_controller::{
    Controller, ControllerError, ReconcileResult, ReconcileTrigger, ResourceKey, ResourceStore,
};

use super::{MemoryInfoSpec, RES_MEMORY_INFO};

pub struct MemoryController {
    store: Arc<ResourceStore>,
}

impl MemoryController {
    pub fn new(store: Arc<ResourceStore>) -> Self {
        Self { store }
    }
}

fn parse_meminfo() -> MemoryInfoSpec {
    let content = std::fs::read_to_string("/proc/meminfo").unwrap_or_default();
    let mut total = 0u64;
    let mut available = 0u64;
    let mut swap_total = 0u64;
    let mut swap_free = 0u64;

    for line in content.lines() {
        if let Some((key, value)) = line.split_once(':') {
            let key = key.trim();
            // Value is like "8170484 kB"
            let kb: u64 = value
                .split_whitespace()
                .next()
                .and_then(|s| s.parse().ok())
                .unwrap_or(0);
            match key {
                "MemTotal" => total = kb * 1024,
                "MemAvailable" => available = kb * 1024,
                "SwapTotal" => swap_total = kb * 1024,
                "SwapFree" => swap_free = kb * 1024,
                _ => {}
            }
        }
    }

    MemoryInfoSpec {
        total_bytes: total,
        available_bytes: available,
        swap_total_bytes: swap_total,
        swap_free_bytes: swap_free,
    }
}

#[async_trait]
impl Controller for MemoryController {
    fn name(&self) -> &'static str {
        "hardware.memory"
    }

    fn outputs(&self) -> &'static [&'static str] {
        &[RES_MEMORY_INFO]
    }

    async fn reconcile(
        &self,
        _trigger: ReconcileTrigger,
    ) -> Result<ReconcileResult, ControllerError> {
        let spec = parse_meminfo();
        debug!(
            controller = "hardware.memory",
            total_gb = spec.total_bytes / (1024 * 1024 * 1024),
            available_gb = spec.available_bytes / (1024 * 1024 * 1024),
            "memory info"
        );

        let _ = self
            .store
            .put_typed(
                ResourceKey::global(RES_MEMORY_INFO, "system"),
                "ready",
                &spec,
            )
            .await;

        Ok(ReconcileResult::Requeue(std::time::Duration::from_secs(30)))
    }
}
