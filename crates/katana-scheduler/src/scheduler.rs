use std::sync::Arc;
use std::time::Instant;

use tokio::sync::{broadcast, Mutex};
use tracing::{error, info, warn};

use katana_common::WorkloadTier;

use crate::admission::{
    AdmissionController, AdmissionRequest, NodeState, PressureReport, TenantQuota,
};
use crate::cgroup::{self, CgroupPath};
use crate::config::SchedulerConfig;
use crate::cpuset::{self, CpuTopology, CpusetAllocator};
use crate::error::{Result, SchedulerError};
use crate::state::{ResourceStateStore, WorkloadResourceState, WorkloadUsage};

/// Resource lifecycle events emitted by the scheduler.
#[derive(Debug, Clone)]
pub enum ResourceEvent {
    WorkloadAdmitted {
        workload_id: String,
        tenant: String,
        tier: WorkloadTier,
    },
    WorkloadReleased {
        workload_id: String,
        tenant: String,
    },
    QuotaExceeded {
        tenant: String,
        resource: String,
    },
    NodePressure {
        resource: String,
        used_pct: f64,
    },
}

/// Main orchestrator for resource scheduling: admission, cgroups, CPU pinning.
pub struct ResourceScheduler {
    config: SchedulerConfig,
    admission: AdmissionController,
    cpuset: Arc<Mutex<CpusetAllocator>>,
    state: ResourceStateStore,
    event_tx: broadcast::Sender<ResourceEvent>,
}

impl ResourceScheduler {
    /// Initialize the resource scheduler.
    pub async fn new(cfg: SchedulerConfig) -> Result<Self> {
        // Ensure cgroup root exists.
        let root = CgroupPath::root(&cfg);
        if let Err(e) = root.create() {
            warn!(error = %e, path = ?root.path(), "cgroup root unavailable — resource isolation disabled");
        }

        // Detect CPU topology.
        let topology = CpuTopology::detect()?;
        let reserved_cpus = cfg.system_reserved_cpu.ceil() as usize;
        let cpuset_alloc = CpusetAllocator::new(topology, reserved_cpus);

        // Initialize admission controller from real system resources.
        let admission = AdmissionController::new(&cfg)?;

        let (event_tx, _) = broadcast::channel(256);

        info!(
            cgroup_root = ?cfg.cgroup_root,
            overcommit = cfg.overcommit_ratio,
            "resource scheduler initialized"
        );

        Ok(Self {
            config: cfg,
            admission,
            cpuset: Arc::new(Mutex::new(cpuset_alloc)),
            state: ResourceStateStore::new(),
            event_tx,
        })
    }

    /// Admit a workload: run admission checks, create cgroup hierarchy, apply settings.
    pub async fn admit_workload(
        &self,
        req: AdmissionRequest,
        vm_pid: Option<u32>,
    ) -> Result<WorkloadResourceState> {
        // 1. Admission check.
        self.admission.admit(&req).await?;

        // 2. Create cgroup hierarchy.
        let tenant_cg = CgroupPath::tenant(&self.config, &req.tenant);
        tenant_cg.create()?;

        let workload_cg = CgroupPath::workload(&self.config, &req.tenant, &req.workload);
        workload_cg.create()?;

        // 3. Apply cgroup settings based on tier.
        let assigned_cpus = match req.tier {
            WorkloadTier::Guaranteed => self.apply_guaranteed(&workload_cg, &req).await?,
            WorkloadTier::Burstable => {
                self.apply_burstable(&workload_cg, &req).await?;
                None
            }
            WorkloadTier::BestEffort => {
                self.apply_besteffort(&workload_cg, &req).await?;
                None
            }
        };

        // 4. Add VM pid to cgroup if provided.
        if let Some(pid) = vm_pid {
            workload_cg.add_pid(pid)?;
        }

        // 5. Build state.
        let wrs = WorkloadResourceState {
            workload_id: req.workload.clone(),
            tenant: req.tenant.clone(),
            tier: req.tier,
            vcpus: req.vcpus,
            memory_mb_min: req.memory_mb_min,
            memory_mb_max: req.memory_mb_max,
            assigned_cpus,
            cgroup_path: workload_cg,
            started_at: Instant::now(),
        };

        self.state.insert(wrs.clone()).await;

        // 6. Emit event.
        let _ = self.event_tx.send(ResourceEvent::WorkloadAdmitted {
            workload_id: req.workload,
            tenant: req.tenant,
            tier: req.tier,
        });

        Ok(wrs)
    }

    /// Attach a PID to an already-admitted workload's cgroup.
    pub async fn attach_pid(&self, workload_id: &str, pid: u32) -> Result<()> {
        let state = self
            .state
            .get(workload_id)
            .await
            .ok_or_else(|| SchedulerError::WorkloadNotFound(workload_id.to_string()))?;

        state.cgroup_path.add_pid(pid)
    }

    /// Release a workload: delete cgroup, free CPUs, update quotas.
    pub async fn release_workload(&self, workload_id: &str) -> Result<()> {
        let state = self
            .state
            .remove(workload_id)
            .await
            .ok_or_else(|| SchedulerError::WorkloadNotFound(workload_id.to_string()))?;

        // 1. Delete workload cgroup.
        if let Err(e) = state.cgroup_path.delete() {
            warn!(workload_id, error = %e, "cgroup delete failed (best-effort)");
        }

        // 2. Release dedicated CPUs if Guaranteed.
        if state.tier == WorkloadTier::Guaranteed {
            let cpuset = self.cpuset.lock().await;
            cpuset.release(workload_id).await;
        }

        // 3. Release admission resources.
        self.admission
            .release(&state.tenant, state.vcpus, state.memory_mb_min)
            .await;

        // 4. Emit event.
        let _ = self.event_tx.send(ResourceEvent::WorkloadReleased {
            workload_id: workload_id.to_string(),
            tenant: state.tenant,
        });

        Ok(())
    }

    /// Get current node resource state.
    pub async fn get_node_resources(&self) -> NodeState {
        self.admission.get_node_state().await
    }

    /// Get a tenant's quota.
    pub async fn get_tenant_quota(&self, tenant: &str) -> Result<TenantQuota> {
        self.admission.get_tenant_quota(tenant).await
    }

    /// Set a tenant's resource quota.
    pub async fn set_tenant_quota(&self, tenant: &str, cpu: f64, ram_gib: f64) -> Result<()> {
        self.admission.set_tenant_quota(tenant, cpu, ram_gib).await
    }

    /// Get live usage for a single workload.
    pub async fn get_workload_usage(&self, workload_id: &str) -> Result<WorkloadUsage> {
        let state = self
            .state
            .get(workload_id)
            .await
            .ok_or_else(|| SchedulerError::WorkloadNotFound(workload_id.to_string()))?;

        let cpu_usage_usec = cgroup::get_cpu_usage_usec(&state.cgroup_path).unwrap_or(0);
        let memory_current_bytes = cgroup::get_memory_current(&state.cgroup_path).unwrap_or(0);
        let memory_peak_bytes = cgroup::get_memory_peak(&state.cgroup_path).unwrap_or(0);

        Ok(WorkloadUsage {
            workload_id: workload_id.to_string(),
            tenant: state.tenant,
            cpu_usage_usec,
            memory_current_bytes,
            memory_peak_bytes,
        })
    }

    /// Get cumulative IO bytes for a workload's cgroup.
    pub async fn get_workload_io(&self, workload_id: &str) -> Option<(u64, u64)> {
        let state = self.state.get(workload_id).await?;
        Some(cgroup::get_io_stat(&state.cgroup_path))
    }

    /// List resources under pressure.
    pub async fn list_pressure(&self) -> Vec<PressureReport> {
        self.admission.list_pressure().await
    }

    /// Subscribe to resource events.
    pub fn subscribe(&self) -> broadcast::Receiver<ResourceEvent> {
        self.event_tx.subscribe()
    }

    /// Background pressure monitor — runs every 30 seconds.
    pub async fn pressure_monitor(scheduler: Arc<ResourceScheduler>) {
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(30)).await;

            let reports = scheduler.list_pressure().await;
            for report in &reports {
                let _ = scheduler.event_tx.send(ResourceEvent::NodePressure {
                    resource: report.resource.clone(),
                    used_pct: report.used_pct,
                });

                if report.used_pct > 90.0 {
                    let _ = scheduler.event_tx.send(ResourceEvent::QuotaExceeded {
                        tenant: report.tenant.clone(),
                        resource: report.resource.clone(),
                    });
                    error!(
                        tenant = %report.tenant,
                        resource = %report.resource,
                        used_pct = report.used_pct,
                        "quota critically exceeded"
                    );
                }
            }
        }
    }

    // ── Private tier-specific cgroup setup ────────────────────────────────

    async fn apply_guaranteed(
        &self,
        cg: &CgroupPath,
        req: &AdmissionRequest,
    ) -> Result<Option<Vec<usize>>> {
        // cpu.weight = 1000
        cgroup::set_cpu_weight(cg, 1000)?;

        // cpu.max = "vcpus*100000 100000" (100% per vCPU)
        let quota_us = req.vcpus as i64 * 100_000;
        cgroup::set_cpu_max(cg, quota_us, 100_000)?;

        // memory.max = memory_mb_min * 1024 * 1024
        let mem_max = req.memory_mb_min as i64 * 1024 * 1024;
        cgroup::set_memory_max(cg, mem_max)?;

        // memory.high = 90% of memory.max
        let mem_high = (mem_max as f64 * 0.9) as i64;
        cgroup::set_memory_high(cg, mem_high)?;

        // Allocate dedicated CPUs.
        if self.config.cpuset_exclusive {
            let cpuset = self.cpuset.lock().await;
            let cpus = cpuset
                .allocate_dedicated(&req.workload, req.vcpus as usize)
                .await?;
            cpuset::set_cgroup_cpuset(cg, &cpus)?;
            return Ok(Some(cpus));
        }

        Ok(None)
    }

    async fn apply_burstable(&self, cg: &CgroupPath, req: &AdmissionRequest) -> Result<()> {
        // cpu.weight = 100
        cgroup::set_cpu_weight(cg, 100)?;

        // cpu.max = "vcpus*100000 100000"
        let quota_us = req.vcpus as i64 * 100_000;
        cgroup::set_cpu_max(cg, quota_us, 100_000)?;

        // memory.max = memory_mb_max
        let mem_max = req.memory_mb_max as i64 * 1024 * 1024;
        cgroup::set_memory_max(cg, mem_max)?;

        // memory.high = memory_mb_min (soft limit)
        let mem_high = req.memory_mb_min as i64 * 1024 * 1024;
        cgroup::set_memory_high(cg, mem_high)?;

        // cpuset.cpus = shared pool
        let cpuset = self.cpuset.lock().await;
        let shared = cpuset.shared_pool().await;
        if !shared.is_empty() {
            cpuset::set_cgroup_cpuset(cg, &shared)?;
        }

        Ok(())
    }

    async fn apply_besteffort(&self, cg: &CgroupPath, req: &AdmissionRequest) -> Result<()> {
        // cpu.weight = 10
        cgroup::set_cpu_weight(cg, 10)?;

        // cpu.max = "max 100000" (unlimited)
        cgroup::set_cpu_max(cg, -1, 100_000)?;

        // memory.max = memory_mb_max
        let mem_max = req.memory_mb_max as i64 * 1024 * 1024;
        cgroup::set_memory_max(cg, mem_max)?;

        // memory.high = memory_mb_min (soft limit)
        let mem_high = req.memory_mb_min as i64 * 1024 * 1024;
        cgroup::set_memory_high(cg, mem_high)?;

        // cpuset.cpus = shared pool
        let cpuset = self.cpuset.lock().await;
        let shared = cpuset.shared_pool().await;
        if !shared.is_empty() {
            cpuset::set_cgroup_cpuset(cg, &shared)?;
        }

        Ok(())
    }
}
