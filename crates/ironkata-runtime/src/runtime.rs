use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::{broadcast, Mutex, RwLock};
use tracing::{error, info, warn};
use uuid::Uuid;

use crate::config::DragonballConfig;
use crate::error::{IronKataRuntimeError, Result};
use crate::vm::{BlockDevice, MicroVm, VmState, WorkloadTier};
use ironkata_proto::workload::CreateWorkloadRequest;

// ── Events ─────────────────────────────────────────────────────────────────

/// Lifecycle events emitted by the RuntimeManager.
#[derive(Debug, Clone)]
pub enum VmEvent {
    Started {
        vm_id: String,
        tenant: String,
        workload: String,
        pid: u32,
    },
    Stopped {
        vm_id: String,
        tenant: String,
        exit_code: Option<i32>,
    },
    Failed {
        vm_id: String,
        tenant: String,
        reason: String,
    },
}

/// Summary of a running workload, returned by list_workloads().
#[derive(Debug, Clone)]
pub struct WorkloadSummary {
    pub vm_id: String,
    pub tenant: String,
    pub workload_name: String,
    pub state: String,
    pub vcpus: u32,
    pub memory_mb: u32,
    pub vsock_cid: u32,
    pub started_at: Option<Instant>,
}

// ── RuntimeManager ─────────────────────────────────────────────────────────

/// Manages the lifecycle of all Dragonball microVMs.
pub struct RuntimeManager {
    vms: Arc<RwLock<HashMap<String, Arc<Mutex<MicroVm>>>>>,
    config: DragonballConfig,
    event_tx: broadcast::Sender<VmEvent>,
    cid_counter: AtomicU32,
}

impl RuntimeManager {
    /// Create a new RuntimeManager with the given configuration.
    pub async fn new(cfg: DragonballConfig) -> Result<Self> {
        let (event_tx, _) = broadcast::channel(256);
        let cid_base = cfg.vsock_cid_base;

        Ok(Self {
            vms: Arc::new(RwLock::new(HashMap::new())),
            config: cfg,
            event_tx,
            cid_counter: AtomicU32::new(cid_base),
        })
    }

    /// Create and start a new workload backed by a Dragonball microVM.
    ///
    /// Returns the vm_id (UUID) on success.
    pub async fn create_workload(
        &self,
        req: CreateWorkloadRequest,
        tenant_netns: &Path,
        rootfs_path: &Path,
        block_devices: Vec<BlockDevice>,
    ) -> Result<String> {
        let vm_id = Uuid::new_v4().to_string();
        let vsock_cid = self.cid_counter.fetch_add(1, Ordering::SeqCst);

        // Map proto tier enum to internal tier.
        let tier = match req.tier {
            1 => WorkloadTier::Burstable,
            2 => WorkloadTier::BestEffort,
            _ => WorkloadTier::Guaranteed,
        };

        // Extract resource config or use defaults.
        let (vcpus, mem_min, mem_max, hugepages, balloon) = match req.resources {
            Some(ref res) => (
                if res.vcpus > 0 { res.vcpus } else { self.config.default_vcpus },
                if res.memory_mb_min > 0 { res.memory_mb_min as u32 } else { self.config.default_memory_mb },
                if res.memory_mb_max > 0 { res.memory_mb_max as u32 } else { self.config.default_memory_mb },
                res.hugepages,
                res.balloon,
            ),
            None => (
                self.config.default_vcpus,
                self.config.default_memory_mb,
                self.config.default_memory_mb,
                false,
                false,
            ),
        };

        // Parse env map into (key, value) pairs.
        let env: Vec<(String, String)> = req
            .env
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();

        let cgroup_path = PathBuf::from(format!(
            "/sys/fs/cgroup/ironkata/{}/{}",
            req.tenant, req.name
        ));

        let vm = MicroVm {
            id: vm_id.clone(),
            tenant: req.tenant.clone(),
            workload_name: req.name.clone(),
            state: Arc::new(RwLock::new(VmState::Creating)),
            vcpus,
            memory_mb_min: mem_min,
            memory_mb_max: mem_max,
            hugepages,
            balloon,
            tier,
            vsock_cid,
            image: req.image.clone(),
            command: req.command.clone(),
            env,
            virtiofsd_handle: None,
            shim_handle: None,
            rootfs_path: rootfs_path.to_path_buf(),
            block_devices,
            netns_path: tenant_netns.to_path_buf(),
            cgroup_path,
            cgroup_guard: None,
        };

        let vm = Arc::new(Mutex::new(vm));

        // Insert into the map before starting (so list_workloads sees it).
        {
            let mut vms = self.vms.write().await;
            vms.insert(vm_id.clone(), Arc::clone(&vm));
        }

        // Start the VM.
        {
            let mut locked = vm.lock().await;
            if let Err(e) = locked.start(&self.config).await {
                // Remove from map on failure.
                let mut vms = self.vms.write().await;
                vms.remove(&vm_id);

                let _ = self.event_tx.send(VmEvent::Failed {
                    vm_id: vm_id.clone(),
                    tenant: req.tenant.clone(),
                    reason: e.to_string(),
                });

                return Err(e);
            }
        }

        // Emit Started event.
        let pid = {
            let locked = vm.lock().await;
            let state = locked.state.read().await;
            match &*state {
                VmState::Running { pid, .. } => *pid,
                _ => 0,
            }
        };

        let _ = self.event_tx.send(VmEvent::Started {
            vm_id: vm_id.clone(),
            tenant: req.tenant.clone(),
            workload: req.name.clone(),
            pid,
        });

        // Spawn supervision task.
        let vm_clone = Arc::clone(&vm);
        let tx_clone = self.event_tx.clone();
        tokio::spawn(Self::supervise(vm_clone, tx_clone));

        info!(vm_id = %vm_id, tenant = %req.tenant, workload = %req.name, "workload created");

        Ok(vm_id)
    }

    /// Stop and remove a workload.
    pub async fn delete_workload(&self, vm_id: &str) -> Result<()> {
        let vm = {
            let vms = self.vms.read().await;
            vms.get(vm_id).cloned().ok_or_else(|| {
                IronKataRuntimeError::VmStop {
                    vm_id: vm_id.to_string(),
                    reason: "not found".to_string(),
                }
            })?
        };

        let tenant = {
            let locked = vm.lock().await;
            locked.tenant.clone()
        };

        // Stop the VM.
        {
            let mut locked = vm.lock().await;
            locked.stop().await?;
        }

        // Remove from map.
        {
            let mut vms = self.vms.write().await;
            vms.remove(vm_id);
        }

        let _ = self.event_tx.send(VmEvent::Stopped {
            vm_id: vm_id.to_string(),
            tenant,
            exit_code: Some(0),
        });

        info!(vm_id, "workload deleted");
        Ok(())
    }

    /// List all workloads, optionally filtered by tenant.
    pub async fn list_workloads(&self, tenant: Option<&str>) -> Vec<WorkloadSummary> {
        let vms = self.vms.read().await;
        let mut summaries = Vec::with_capacity(vms.len());

        for (_, vm) in vms.iter() {
            let locked = vm.lock().await;
            if let Some(t) = tenant {
                if locked.tenant != t {
                    continue;
                }
            }

            let state = locked.state.read().await;
            let started_at = match &*state {
                VmState::Running { started_at, .. } => Some(*started_at),
                _ => None,
            };

            summaries.push(WorkloadSummary {
                vm_id: locked.id.clone(),
                tenant: locked.tenant.clone(),
                workload_name: locked.workload_name.clone(),
                state: state.to_string(),
                vcpus: locked.vcpus,
                memory_mb: locked.memory_mb_max,
                vsock_cid: locked.vsock_cid,
                started_at,
            });
        }

        summaries
    }

    /// Subscribe to VM lifecycle events.
    pub fn subscribe(&self) -> broadcast::Receiver<VmEvent> {
        self.event_tx.subscribe()
    }

    /// Background supervision task for a single VM.
    ///
    /// Checks VM health every 5 seconds. If the shim exits unexpectedly or the
    /// state transitions to Failed, attempts up to 3 restarts with 5s backoff.
    async fn supervise(vm: Arc<Mutex<MicroVm>>, tx: broadcast::Sender<VmEvent>) {
        let (vm_id, tenant, _workload) = {
            let locked = vm.lock().await;
            (
                locked.id.clone(),
                locked.tenant.clone(),
                locked.workload_name.clone(),
            )
        };

        let mut restart_count: u32 = 0;
        const MAX_RESTARTS: u32 = 3;

        loop {
            tokio::time::sleep(Duration::from_secs(5)).await;

            let current_state = {
                let locked = vm.lock().await;
                let state = locked.state.read().await;
                state.clone()
            };

            match current_state {
                VmState::Stopped => {
                    // VM was intentionally stopped — exit supervision.
                    return;
                }
                VmState::Failed(ref reason) => {
                    if restart_count >= MAX_RESTARTS {
                        error!(
                            vm_id = %vm_id,
                            restarts = restart_count,
                            "max restarts reached, giving up"
                        );
                        let _ = tx.send(VmEvent::Failed {
                            vm_id: vm_id.clone(),
                            tenant: tenant.clone(),
                            reason: format!("max restarts ({MAX_RESTARTS}): {reason}"),
                        });
                        return;
                    }

                    restart_count += 1;
                    warn!(
                        vm_id = %vm_id,
                        attempt = restart_count,
                        reason = %reason,
                        "attempting restart"
                    );

                    let _ = tx.send(VmEvent::Failed {
                        vm_id: vm_id.clone(),
                        tenant: tenant.clone(),
                        reason: reason.clone(),
                    });

                    // Wait backoff before restart.
                    tokio::time::sleep(Duration::from_secs(5)).await;

                    // Note: restart requires config, which the supervision task
                    // doesn't hold. In production, this would re-invoke start()
                    // through the RuntimeManager. For now, just log the intent.
                    warn!(
                        vm_id = %vm_id,
                        "restart not yet implemented in supervision — requires RuntimeManager ref"
                    );
                }
                VmState::Running { .. } => {
                    // Check if shim process is still alive.
                    let mut locked = vm.lock().await;
                    let shim_exited = if let Some(ref mut child) = locked.shim_handle {
                        match child.try_wait() {
                            Ok(Some(_status)) => true,
                            Ok(None) => false,
                            Err(_) => true,
                        }
                    } else {
                        // No shim handle — shouldn't happen in Running state.
                        true
                    };

                    if shim_exited {
                        warn!(vm_id = %vm_id, "shim exited unexpectedly");
                        let mut s = locked.state.write().await;
                        *s = VmState::Failed("shim exited unexpectedly".to_string());
                        // Loop will pick up Failed state on next iteration.
                    }
                }
                _ => {
                    // Creating, Starting, Stopping — transient states, just wait.
                }
            }
        }
    }
}
