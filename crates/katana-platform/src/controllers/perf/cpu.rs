//! CpuPerfController — tracks CPU usage and load averages.

use async_trait::async_trait;
use std::sync::Arc;
use tracing::debug;

use katana_controller::{
    Controller, ControllerError, ReconcileResult, ReconcileTrigger, ResourceKey, ResourceStore,
};

use super::{CpuPerfSpec, RES_CPU_PERF};

pub struct CpuPerfController {
    store: Arc<ResourceStore>,
    /// Previous /proc/stat snapshot for delta computation.
    prev: tokio::sync::Mutex<Option<Vec<CpuTick>>>,
}

impl CpuPerfController {
    pub fn new(store: Arc<ResourceStore>) -> Self {
        Self {
            store,
            prev: tokio::sync::Mutex::new(None),
        }
    }
}

#[derive(Clone)]
struct CpuTick {
    user: u64,
    nice: u64,
    system: u64,
    idle: u64,
    iowait: u64,
    irq: u64,
    softirq: u64,
    steal: u64,
}

impl CpuTick {
    fn total(&self) -> u64 {
        self.user
            + self.nice
            + self.system
            + self.idle
            + self.iowait
            + self.irq
            + self.softirq
            + self.steal
    }

    fn busy(&self) -> u64 {
        self.total() - self.idle - self.iowait
    }
}

fn parse_cpu_line(line: &str) -> Option<CpuTick> {
    let mut parts = line.split_whitespace();
    let prefix = parts.next()?;
    if !prefix.starts_with("cpu") {
        return None;
    }
    let vals: Vec<u64> = parts.filter_map(|s| s.parse().ok()).collect();
    if vals.len() < 8 {
        return None;
    }
    Some(CpuTick {
        user: vals[0],
        nice: vals[1],
        system: vals[2],
        idle: vals[3],
        iowait: vals[4],
        irq: vals[5],
        softirq: vals[6],
        steal: vals[7],
    })
}

fn read_cpu_ticks() -> Vec<CpuTick> {
    let content = std::fs::read_to_string("/proc/stat").unwrap_or_default();
    content.lines().filter_map(parse_cpu_line).collect()
}

fn read_loadavg() -> (f64, f64, f64) {
    let content = std::fs::read_to_string("/proc/loadavg").unwrap_or_default();
    let parts: Vec<&str> = content.split_whitespace().collect();
    if parts.len() >= 3 {
        (
            parts[0].parse().unwrap_or(0.0),
            parts[1].parse().unwrap_or(0.0),
            parts[2].parse().unwrap_or(0.0),
        )
    } else {
        (0.0, 0.0, 0.0)
    }
}

fn compute_usage(prev: &CpuTick, cur: &CpuTick) -> f64 {
    let total_delta = cur.total().saturating_sub(prev.total());
    if total_delta == 0 {
        return 0.0;
    }
    let busy_delta = cur.busy().saturating_sub(prev.busy());
    (busy_delta as f64 / total_delta as f64) * 100.0
}

#[async_trait]
impl Controller for CpuPerfController {
    fn name(&self) -> &'static str {
        "perf.cpu"
    }

    fn outputs(&self) -> &'static [&'static str] {
        &[RES_CPU_PERF]
    }

    async fn reconcile(
        &self,
        _trigger: ReconcileTrigger,
    ) -> Result<ReconcileResult, ControllerError> {
        let current = read_cpu_ticks();
        let (load_1, load_5, load_15) = read_loadavg();

        let mut prev_guard = self.prev.lock().await;

        // Number of cores = total entries minus the aggregate "cpu" line.
        let num_cpus = if current.len() > 1 {
            (current.len() - 1) as u32
        } else {
            1
        };

        let (usage_percent, per_core_percent) = if let Some(prev) = prev_guard.as_ref() {
            let overall = if !current.is_empty() && !prev.is_empty() {
                compute_usage(&prev[0], &current[0])
            } else {
                0.0
            };

            let per_core: Vec<f64> = current
                .iter()
                .zip(prev.iter())
                .skip(1) // skip aggregate
                .map(|(c, p)| compute_usage(p, c))
                .collect();

            (overall, per_core)
        } else {
            (0.0, vec![])
        };

        *prev_guard = Some(current);
        drop(prev_guard);

        let spec = CpuPerfSpec {
            num_cpus,
            load_1,
            load_5,
            load_15,
            usage_percent,
            per_core_percent,
        };

        debug!(
            controller = "perf.cpu",
            load_1,
            usage = format!("{:.1}%", usage_percent),
            "cpu perf"
        );

        let _ = self
            .store
            .put_typed(ResourceKey::global(RES_CPU_PERF, "current"), "ready", &spec)
            .await;

        Ok(ReconcileResult::Requeue(std::time::Duration::from_secs(10)))
    }
}
