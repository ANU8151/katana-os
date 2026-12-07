//! MemoryPerfController — tracks memory usage and pressure stall info.

use async_trait::async_trait;
use std::sync::Arc;
use tracing::debug;

use katana_controller::{
    Controller, ControllerError, ReconcileResult, ReconcileTrigger, ResourceKey, ResourceStore,
};

use super::{MemoryPerfSpec, RES_MEMORY_PERF};

pub struct MemoryPerfController {
    store: Arc<ResourceStore>,
}

impl MemoryPerfController {
    pub fn new(store: Arc<ResourceStore>) -> Self {
        Self { store }
    }
}

fn read_meminfo_kb(key: &str) -> u64 {
    let content = std::fs::read_to_string("/proc/meminfo").unwrap_or_default();
    for line in content.lines() {
        if let Some(rest) = line.strip_prefix(key) {
            return rest
                .split_whitespace()
                .next()
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(0);
        }
    }
    0
}

fn read_psi_memory() -> (f64, f64) {
    let content = std::fs::read_to_string("/proc/pressure/memory").unwrap_or_default();
    let mut some_avg10 = 0.0;
    let mut full_avg10 = 0.0;

    for line in content.lines() {
        if let Some(rest) = line.strip_prefix("some ") {
            some_avg10 = extract_avg10(rest);
        } else if let Some(rest) = line.strip_prefix("full ") {
            full_avg10 = extract_avg10(rest);
        }
    }

    (some_avg10, full_avg10)
}

fn extract_avg10(s: &str) -> f64 {
    // Format: avg10=0.00 avg60=0.00 avg300=0.00 total=0
    for part in s.split_whitespace() {
        if let Some(val) = part.strip_prefix("avg10=") {
            return val.parse().unwrap_or(0.0);
        }
    }
    0.0
}

#[async_trait]
impl Controller for MemoryPerfController {
    fn name(&self) -> &'static str {
        "perf.memory"
    }

    fn outputs(&self) -> &'static [&'static str] {
        &[RES_MEMORY_PERF]
    }

    async fn reconcile(
        &self,
        _trigger: ReconcileTrigger,
    ) -> Result<ReconcileResult, ControllerError> {
        let total_kb = read_meminfo_kb("MemTotal:");
        let available_kb = read_meminfo_kb("MemAvailable:");
        let swap_total_kb = read_meminfo_kb("SwapTotal:");
        let swap_free_kb = read_meminfo_kb("SwapFree:");

        let total_bytes = total_kb * 1024;
        let available_bytes = available_kb * 1024;
        let used_bytes = total_bytes.saturating_sub(available_bytes);
        let usage_percent = if total_bytes > 0 {
            (used_bytes as f64 / total_bytes as f64) * 100.0
        } else {
            0.0
        };

        let swap_total_bytes = swap_total_kb * 1024;
        let swap_used_bytes = swap_total_bytes.saturating_sub(swap_free_kb * 1024);

        let (psi_some_avg10, psi_full_avg10) = read_psi_memory();

        let spec = MemoryPerfSpec {
            total_bytes,
            available_bytes,
            used_bytes,
            usage_percent,
            swap_total_bytes,
            swap_used_bytes,
            psi_some_avg10,
            psi_full_avg10,
        };

        debug!(
            controller = "perf.memory",
            usage = format!("{:.1}%", usage_percent),
            psi_some = psi_some_avg10,
            "memory perf"
        );

        let _ = self
            .store
            .put_typed(
                ResourceKey::global(RES_MEMORY_PERF, "current"),
                "ready",
                &spec,
            )
            .await;

        Ok(ReconcileResult::Requeue(std::time::Duration::from_secs(10)))
    }
}
