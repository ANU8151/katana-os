use std::collections::HashMap;
use std::sync::Arc;

use tokio::sync::RwLock;
use tracing::info;

use crate::cgroup::CgroupPath;
use crate::error::{Result, SchedulerError};

/// CPU topology information detected from /sys.
#[derive(Debug, Clone)]
pub struct CpuTopology {
    pub physical_cores: usize,
    pub logical_cpus: usize,
    pub numa_nodes: usize,
    pub cpu_list: Vec<usize>,
}

impl CpuTopology {
    /// Detect CPU topology from sysfs.
    pub fn detect() -> Result<Self> {
        let present = read_cpu_present()?;
        let cpu_list = parse_cpu_list(&present);
        let logical_cpus = cpu_list.len();

        // Count physical cores by reading core_id for each CPU.
        let mut core_ids = std::collections::HashSet::new();
        for &cpu in &cpu_list {
            let core_path = format!("/sys/devices/system/cpu/cpu{cpu}/topology/core_id");
            if let Ok(id) = std::fs::read_to_string(&core_path) {
                if let Ok(core_id) = id.trim().parse::<usize>() {
                    core_ids.insert(core_id);
                }
            }
        }
        let physical_cores = if core_ids.is_empty() {
            logical_cpus
        } else {
            core_ids.len()
        };

        // Count NUMA nodes.
        let numa_nodes = count_numa_nodes();

        info!(
            logical_cpus,
            physical_cores,
            numa_nodes,
            "CPU topology detected"
        );

        Ok(Self {
            physical_cores,
            logical_cpus,
            numa_nodes,
            cpu_list,
        })
    }
}

/// Read /sys/devices/system/cpu/present (e.g. "0-7").
fn read_cpu_present() -> Result<String> {
    std::fs::read_to_string("/sys/devices/system/cpu/present").map_err(|e| {
        SchedulerError::CgroupWrite {
            path: "/sys/devices/system/cpu/present".into(),
            key: String::new(),
            reason: format!("read cpu present: {e}"),
        }
    })
}

/// Parse a CPU list string like "0-3,5,7-9" into a sorted Vec<usize>.
fn parse_cpu_list(s: &str) -> Vec<usize> {
    let mut cpus = Vec::new();
    for part in s.trim().split(',') {
        let part = part.trim();
        if let Some((a, b)) = part.split_once('-') {
            if let (Ok(start), Ok(end)) = (a.parse::<usize>(), b.parse::<usize>()) {
                cpus.extend(start..=end);
            }
        } else if let Ok(n) = part.parse::<usize>() {
            cpus.push(n);
        }
    }
    cpus.sort_unstable();
    cpus.dedup();
    cpus
}

/// Count NUMA nodes from /sys/devices/system/node/.
fn count_numa_nodes() -> usize {
    let node_dir = std::path::Path::new("/sys/devices/system/node");
    if !node_dir.exists() {
        return 1;
    }
    match std::fs::read_dir(node_dir) {
        Ok(entries) => entries
            .filter_map(|e| e.ok())
            .filter(|e| {
                e.file_name()
                    .to_str()
                    .is_some_and(|n| n.starts_with("node"))
            })
            .count()
            .max(1),
        Err(_) => 1,
    }
}

/// Manages CPU pinning for Guaranteed-tier workloads.
pub struct CpusetAllocator {
    #[allow(dead_code)]
    topology: CpuTopology,
    system_reserved: Vec<usize>,
    allocated: Arc<RwLock<HashMap<String, Vec<usize>>>>,
    all_cpus: Vec<usize>,
}

impl CpusetAllocator {
    /// Create a new allocator, reserving the first `reserved_count` CPUs for the system.
    pub fn new(topology: CpuTopology, reserved_count: usize) -> Self {
        let all_cpus = topology.cpu_list.clone();
        let reserved_count = reserved_count.min(all_cpus.len());
        let system_reserved: Vec<usize> = all_cpus[..reserved_count].to_vec();

        info!(
            reserved = ?system_reserved,
            total = all_cpus.len(),
            "cpuset allocator initialized"
        );

        Self {
            topology,
            system_reserved,
            allocated: Arc::new(RwLock::new(HashMap::new())),
            all_cpus,
        }
    }

    /// Allocate dedicated CPUs for a Guaranteed workload.
    pub async fn allocate_dedicated(
        &self,
        workload_id: &str,
        vcpu_count: usize,
    ) -> Result<Vec<usize>> {
        let mut map = self.allocated.write().await;

        // Collect all currently allocated CPUs.
        let used: std::collections::HashSet<usize> = self
            .system_reserved
            .iter()
            .chain(map.values().flatten())
            .copied()
            .collect();

        // Find vcpu_count free CPUs.
        let free: Vec<usize> = self
            .all_cpus
            .iter()
            .copied()
            .filter(|c| !used.contains(c))
            .collect();

        if free.len() < vcpu_count {
            return Err(SchedulerError::CpuPinFailed {
                workload: workload_id.to_string(),
                cores: vec![],
                reason: format!(
                    "need {vcpu_count} CPUs but only {} free",
                    free.len()
                ),
            });
        }

        let assigned: Vec<usize> = free[..vcpu_count].to_vec();
        map.insert(workload_id.to_string(), assigned.clone());

        info!(
            workload_id,
            cpus = ?assigned,
            "dedicated CPUs allocated"
        );

        Ok(assigned)
    }

    /// Release dedicated CPUs when a workload is deleted.
    pub async fn release(&self, workload_id: &str) {
        let mut map = self.allocated.write().await;
        if let Some(cpus) = map.remove(workload_id) {
            info!(workload_id, cpus = ?cpus, "dedicated CPUs released");
        }
    }

    /// Return CPUs available for shared (Burstable/BestEffort) workloads.
    pub async fn shared_pool(&self) -> Vec<usize> {
        let map = self.allocated.read().await;
        let dedicated: std::collections::HashSet<usize> =
            map.values().flatten().copied().collect();

        self.all_cpus
            .iter()
            .copied()
            .filter(|c| !self.system_reserved.contains(c) && !dedicated.contains(c))
            .collect()
    }

    /// Format a CPU list for cpuset.cpus (e.g. "0-3,5,7").
    pub fn format_cpuset(cpus: &[usize]) -> String {
        if cpus.is_empty() {
            return String::new();
        }

        let mut sorted = cpus.to_vec();
        sorted.sort_unstable();
        sorted.dedup();

        let mut parts = Vec::new();
        let mut start = sorted[0];
        let mut end = sorted[0];

        for &cpu in &sorted[1..] {
            if cpu == end + 1 {
                end = cpu;
            } else {
                if start == end {
                    parts.push(start.to_string());
                } else {
                    parts.push(format!("{start}-{end}"));
                }
                start = cpu;
                end = cpu;
            }
        }

        if start == end {
            parts.push(start.to_string());
        } else {
            parts.push(format!("{start}-{end}"));
        }

        parts.join(",")
    }
}

/// Write cpuset.cpus and cpuset.mems to a cgroup.
pub fn set_cgroup_cpuset(cg: &CgroupPath, cpus: &[usize]) -> Result<()> {
    let cpuset_str = CpusetAllocator::format_cpuset(cpus);
    cg.write("cpuset.cpus", &cpuset_str)?;
    cg.write("cpuset.mems", "0")?;
    Ok(())
}
