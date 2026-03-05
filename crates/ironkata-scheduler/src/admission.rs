use std::collections::HashMap;
use std::sync::Arc;

use tokio::sync::RwLock;
use tracing::info;

use ironkata_common::WorkloadTier;

use crate::config::SchedulerConfig;
use crate::error::{Result, SchedulerError};

/// Per-request admission check.
pub struct AdmissionRequest {
    pub tenant: String,
    pub workload: String,
    pub tier: WorkloadTier,
    pub vcpus: u32,
    pub memory_mb_min: u32,
    pub memory_mb_max: u32,
}

/// Node-level resource accounting.
#[derive(Debug, Clone)]
pub struct NodeState {
    pub total_cpu: f64,
    pub total_ram_gib: f64,
    pub system_reserved_cpu: f64,
    pub system_reserved_ram_gib: f64,
    pub allocated_cpu: f64,
    pub allocated_ram_gib: f64,
}

impl NodeState {
    fn available_cpu(&self) -> f64 {
        self.total_cpu - self.system_reserved_cpu - self.allocated_cpu
    }

    fn available_ram_gib(&self) -> f64 {
        self.total_ram_gib - self.system_reserved_ram_gib - self.allocated_ram_gib
    }
}

/// Per-tenant quota tracking.
#[derive(Debug, Clone)]
pub struct TenantQuota {
    pub max_cpu: f64,
    pub max_ram_gib: f64,
    pub used_cpu: f64,
    pub used_ram_gib: f64,
}

/// Resource pressure report for a single tenant/resource.
#[derive(Debug, Clone)]
pub struct PressureReport {
    pub tenant: String,
    pub resource: String,
    pub used_pct: f64,
    pub threshold_pct: f64,
}

/// Admission controller: checks node + tenant quotas before admitting workloads.
pub struct AdmissionController {
    node_state: Arc<RwLock<NodeState>>,
    tenant_quotas: Arc<RwLock<HashMap<String, TenantQuota>>>,
}

impl AdmissionController {
    /// Initialize from actual system resources.
    pub fn new(cfg: &SchedulerConfig) -> Result<Self> {
        let total_cpu = detect_total_cpu()?;
        let total_ram_gib = detect_total_ram_gib()?;

        let node_state = NodeState {
            total_cpu,
            total_ram_gib,
            system_reserved_cpu: cfg.system_reserved_cpu,
            system_reserved_ram_gib: cfg.system_reserved_ram_gib,
            allocated_cpu: 0.0,
            allocated_ram_gib: 0.0,
        };

        info!(
            total_cpu,
            total_ram_gib,
            reserved_cpu = cfg.system_reserved_cpu,
            reserved_ram_gib = cfg.system_reserved_ram_gib,
            "admission controller initialized"
        );

        Ok(Self {
            node_state: Arc::new(RwLock::new(node_state)),
            tenant_quotas: Arc::new(RwLock::new(HashMap::new())),
        })
    }

    /// Admit a workload: check node + tenant quotas, then reserve resources.
    pub async fn admit(&self, req: &AdmissionRequest) -> Result<()> {
        let mut node = self.node_state.write().await;

        let requested_cpu = req.vcpus as f64;
        let requested_ram_gib = req.memory_mb_min as f64 / 1024.0;

        // 1. Check node CPU.
        if node.available_cpu() < requested_cpu {
            return Err(SchedulerError::ResourceExhausted {
                resource: "cpu".into(),
                requested: format!("{requested_cpu} vCPUs"),
                available: format!("{:.1} vCPUs", node.available_cpu()),
            });
        }

        // 2. Check node RAM.
        if node.available_ram_gib() < requested_ram_gib {
            return Err(SchedulerError::ResourceExhausted {
                resource: "memory".into(),
                requested: format!("{requested_ram_gib:.2} GiB"),
                available: format!("{:.2} GiB", node.available_ram_gib()),
            });
        }

        // 3. Check tenant CPU quota.
        let mut quotas = self.tenant_quotas.write().await;
        if let Some(quota) = quotas.get(&req.tenant) {
            if quota.used_cpu + requested_cpu > quota.max_cpu {
                return Err(SchedulerError::ResourceExhausted {
                    resource: "tenant cpu".into(),
                    requested: format!("{requested_cpu} vCPUs"),
                    available: format!("{:.1} vCPUs", quota.max_cpu - quota.used_cpu),
                });
            }

            // 4. Check tenant RAM quota.
            if quota.used_ram_gib + requested_ram_gib > quota.max_ram_gib {
                return Err(SchedulerError::ResourceExhausted {
                    resource: "tenant memory".into(),
                    requested: format!("{requested_ram_gib:.2} GiB"),
                    available: format!("{:.2} GiB", quota.max_ram_gib - quota.used_ram_gib),
                });
            }
        }

        // 5. Reserve resources.
        node.allocated_cpu += requested_cpu;
        node.allocated_ram_gib += requested_ram_gib;

        if let Some(quota) = quotas.get_mut(&req.tenant) {
            quota.used_cpu += requested_cpu;
            quota.used_ram_gib += requested_ram_gib;
        }

        Ok(())
    }

    /// Release resources when a workload is deleted.
    pub async fn release(&self, tenant: &str, vcpus: u32, memory_mb_min: u32) {
        let released_cpu = vcpus as f64;
        let released_ram_gib = memory_mb_min as f64 / 1024.0;

        let mut node = self.node_state.write().await;
        node.allocated_cpu = (node.allocated_cpu - released_cpu).max(0.0);
        node.allocated_ram_gib = (node.allocated_ram_gib - released_ram_gib).max(0.0);

        let mut quotas = self.tenant_quotas.write().await;
        if let Some(quota) = quotas.get_mut(tenant) {
            quota.used_cpu = (quota.used_cpu - released_cpu).max(0.0);
            quota.used_ram_gib = (quota.used_ram_gib - released_ram_gib).max(0.0);
        }
    }

    /// Set or update a tenant's resource quota.
    pub async fn set_tenant_quota(
        &self,
        tenant: &str,
        max_cpu: f64,
        max_ram_gib: f64,
    ) -> Result<()> {
        let node = self.node_state.read().await;

        // Verify quota doesn't exceed node available resources.
        if max_cpu > node.total_cpu - node.system_reserved_cpu {
            return Err(SchedulerError::ResourceExhausted {
                resource: "cpu".into(),
                requested: format!("{max_cpu} vCPUs"),
                available: format!(
                    "{:.1} vCPUs",
                    node.total_cpu - node.system_reserved_cpu
                ),
            });
        }

        if max_ram_gib > node.total_ram_gib - node.system_reserved_ram_gib {
            return Err(SchedulerError::ResourceExhausted {
                resource: "memory".into(),
                requested: format!("{max_ram_gib:.2} GiB"),
                available: format!(
                    "{:.2} GiB",
                    node.total_ram_gib - node.system_reserved_ram_gib
                ),
            });
        }

        drop(node);

        let mut quotas = self.tenant_quotas.write().await;
        let entry = quotas.entry(tenant.to_string()).or_insert(TenantQuota {
            max_cpu: 0.0,
            max_ram_gib: 0.0,
            used_cpu: 0.0,
            used_ram_gib: 0.0,
        });
        entry.max_cpu = max_cpu;
        entry.max_ram_gib = max_ram_gib;

        info!(tenant, max_cpu, max_ram_gib, "tenant quota set");
        Ok(())
    }

    /// Get current node resource state.
    pub async fn get_node_state(&self) -> NodeState {
        self.node_state.read().await.clone()
    }

    /// Get a tenant's quota.
    pub async fn get_tenant_quota(&self, tenant: &str) -> Result<TenantQuota> {
        let quotas = self.tenant_quotas.read().await;
        quotas
            .get(tenant)
            .cloned()
            .ok_or_else(|| SchedulerError::TenantNotFound(tenant.to_string()))
    }

    /// List resources under pressure (>80% utilization).
    pub async fn list_pressure(&self) -> Vec<PressureReport> {
        let mut reports = Vec::new();
        let threshold = 80.0;

        let quotas = self.tenant_quotas.read().await;
        for (tenant, quota) in quotas.iter() {
            if quota.max_cpu > 0.0 {
                let cpu_pct = (quota.used_cpu / quota.max_cpu) * 100.0;
                if cpu_pct > threshold {
                    reports.push(PressureReport {
                        tenant: tenant.clone(),
                        resource: "cpu".into(),
                        used_pct: cpu_pct,
                        threshold_pct: threshold,
                    });
                }
            }

            if quota.max_ram_gib > 0.0 {
                let ram_pct = (quota.used_ram_gib / quota.max_ram_gib) * 100.0;
                if ram_pct > threshold {
                    reports.push(PressureReport {
                        tenant: tenant.clone(),
                        resource: "memory".into(),
                        used_pct: ram_pct,
                        threshold_pct: threshold,
                    });
                }
            }
        }

        reports
    }
}

/// Detect total logical CPUs from /sys/devices/system/cpu/present.
fn detect_total_cpu() -> Result<f64> {
    let present =
        std::fs::read_to_string("/sys/devices/system/cpu/present").map_err(|e| {
            SchedulerError::CgroupWrite {
                path: "/sys/devices/system/cpu/present".into(),
                key: String::new(),
                reason: format!("read: {e}"),
            }
        })?;

    let count = crate::cpuset::CpuTopology::detect()
        .map(|t| t.logical_cpus)
        .unwrap_or_else(|_| {
            // Fallback: parse the present string manually.
            present
                .trim()
                .split(',')
                .filter_map(|part| {
                    if let Some((a, b)) = part.split_once('-') {
                        Some(b.parse::<usize>().ok()? - a.parse::<usize>().ok()? + 1)
                    } else {
                        Some(1)
                    }
                })
                .sum()
        });

    Ok(count as f64)
}

/// Detect total RAM in GiB from /proc/meminfo.
fn detect_total_ram_gib() -> Result<f64> {
    let meminfo = std::fs::read_to_string("/proc/meminfo").map_err(|e| {
        SchedulerError::CgroupWrite {
            path: "/proc/meminfo".into(),
            key: String::new(),
            reason: format!("read: {e}"),
        }
    })?;

    for line in meminfo.lines() {
        if let Some(rest) = line.strip_prefix("MemTotal:") {
            let rest = rest.trim();
            // Format: "16384000 kB"
            if let Some(kb_str) = rest.strip_suffix("kB").or_else(|| rest.strip_suffix("KB")) {
                if let Ok(kb) = kb_str.trim().parse::<u64>() {
                    return Ok(kb as f64 / (1024.0 * 1024.0));
                }
            }
        }
    }

    Err(SchedulerError::CgroupWrite {
        path: "/proc/meminfo".into(),
        key: "MemTotal".into(),
        reason: "MemTotal not found".into(),
    })
}
