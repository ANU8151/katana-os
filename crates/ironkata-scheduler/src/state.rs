use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;

use tokio::sync::RwLock;
use tracing::warn;

use ironkata_common::WorkloadTier;

use crate::cgroup::{self, CgroupPath};

/// Resource state for a single running workload.
#[derive(Debug, Clone)]
pub struct WorkloadResourceState {
    pub workload_id: String,
    pub tenant: String,
    pub tier: WorkloadTier,
    pub vcpus: u32,
    pub memory_mb_min: u32,
    pub memory_mb_max: u32,
    pub assigned_cpus: Option<Vec<usize>>,
    pub cgroup_path: CgroupPath,
    pub started_at: Instant,
}

/// Live usage metrics for a workload.
#[derive(Debug, Clone)]
pub struct WorkloadUsage {
    pub workload_id: String,
    pub tenant: String,
    pub cpu_usage_usec: u64,
    pub memory_current_bytes: u64,
    pub memory_peak_bytes: u64,
}

/// In-memory store of all active workload resource states.
pub struct ResourceStateStore {
    workloads: Arc<RwLock<HashMap<String, WorkloadResourceState>>>,
}

impl ResourceStateStore {
    pub fn new() -> Self {
        Self {
            workloads: Arc::new(RwLock::new(HashMap::new())),
        }
    }

    pub async fn insert(&self, state: WorkloadResourceState) {
        let mut map = self.workloads.write().await;
        map.insert(state.workload_id.clone(), state);
    }

    pub async fn remove(&self, workload_id: &str) -> Option<WorkloadResourceState> {
        let mut map = self.workloads.write().await;
        map.remove(workload_id)
    }

    pub async fn get(&self, workload_id: &str) -> Option<WorkloadResourceState> {
        let map = self.workloads.read().await;
        map.get(workload_id).cloned()
    }

    pub async fn list_by_tenant(&self, tenant: &str) -> Vec<WorkloadResourceState> {
        let map = self.workloads.read().await;
        map.values()
            .filter(|w| w.tenant == tenant)
            .cloned()
            .collect()
    }

    /// Collect live usage metrics for all workloads from cgroup knobs.
    pub async fn collect_usage(&self) -> Vec<WorkloadUsage> {
        let map = self.workloads.read().await;
        let mut usages = Vec::with_capacity(map.len());

        for (id, state) in map.iter() {
            let cpu_usage_usec =
                cgroup::get_cpu_usage_usec(&state.cgroup_path).unwrap_or_else(|e| {
                    warn!(workload_id = %id, error = %e, "failed to read cpu usage");
                    0
                });

            let memory_current_bytes = cgroup::get_memory_current(&state.cgroup_path)
                .unwrap_or_else(|e| {
                    warn!(workload_id = %id, error = %e, "failed to read memory.current");
                    0
                });

            let memory_peak_bytes =
                cgroup::get_memory_peak(&state.cgroup_path).unwrap_or_else(|e| {
                    warn!(workload_id = %id, error = %e, "failed to read memory.peak");
                    0
                });

            usages.push(WorkloadUsage {
                workload_id: id.clone(),
                tenant: state.tenant.clone(),
                cpu_usage_usec,
                memory_current_bytes,
                memory_peak_bytes,
            });
        }

        usages
    }
}

impl Default for ResourceStateStore {
    fn default() -> Self {
        Self::new()
    }
}
