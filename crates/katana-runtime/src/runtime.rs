use std::collections::HashMap;
use std::fs::OpenOptions;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use nix::libc;
use tokio::sync::{broadcast, Mutex, RwLock};
use tracing::{error, info, warn};
use uuid::Uuid;

use crate::config::DragonballConfig;
use crate::error::{KatanaRuntimeError, Result};
use crate::vm::{BlockDevice, MicroVm, VmState, WorkloadTier};
use katana_proto::workload::CreateWorkloadRequest;

const MIN_TASK_LAUNCH_TIMEOUT_MS: u64 = 30_000;
const KVM_API_VERSION: i32 = 12;
#[cfg(target_env = "musl")]
type IoctlRequest = libc::c_int;
#[cfg(not(target_env = "musl"))]
type IoctlRequest = libc::c_ulong;
const KVM_GET_API_VERSION: IoctlRequest = 0xAE00 as IoctlRequest;
const KVM_CREATE_VM: IoctlRequest = 0xAE01 as IoctlRequest;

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
    pub volume_ids: Vec<String>,
}

fn verify_kvm_usable(vm_id: &str) -> Result<()> {
    let kvm = OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/kvm")
        .map_err(|e| KatanaRuntimeError::VmStart {
            vm_id: vm_id.to_string(),
            reason: format!("cannot open /dev/kvm: {e}; nested KVM is not available"),
        })?;

    // SAFETY: KVM_GET_API_VERSION is a read-only ioctl on a valid /dev/kvm fd.
    let api_version = unsafe { libc::ioctl(kvm.as_raw_fd(), KVM_GET_API_VERSION) };
    if api_version < 0 {
        let err = std::io::Error::last_os_error();
        return Err(KatanaRuntimeError::VmStart {
            vm_id: vm_id.to_string(),
            reason: format!(
                "KVM_GET_API_VERSION failed: {err}; nested KVM is not available to Katana workloads"
            ),
        });
    }

    if api_version != KVM_API_VERSION {
        return Err(KatanaRuntimeError::VmStart {
            vm_id: vm_id.to_string(),
            reason: format!("unexpected KVM API version {api_version}, expected {KVM_API_VERSION}"),
        });
    }

    // SAFETY: KVM_CREATE_VM is the kernel-supported capability probe used by
    // KVM userspace. A successful returned fd is closed immediately below.
    let vm_fd = unsafe { libc::ioctl(kvm.as_raw_fd(), KVM_CREATE_VM, 0) };
    if vm_fd < 0 {
        let err = std::io::Error::last_os_error();
        return Err(KatanaRuntimeError::VmStart {
            vm_id: vm_id.to_string(),
            reason: format!(
                "KVM_CREATE_VM failed: {err}; enable nested virtualization on the host and pass VMX/SVM through QEMU"
            ),
        });
    }

    // SAFETY: vm_fd was returned by KVM_CREATE_VM and is owned by this function.
    unsafe {
        libc::close(vm_fd);
    }

    Ok(())
}

async fn cleanup_failed_containerd_launch(ctd: &crate::containerd::ContainerdClient, vm_id: &str) {
    let cleanup_timeout = Duration::from_secs(5);
    let _ = tokio::time::timeout(cleanup_timeout, ctd.delete_task(vm_id)).await;
    let _ = tokio::time::timeout(cleanup_timeout, ctd.delete_container(vm_id)).await;
    let _ = tokio::time::timeout(cleanup_timeout, ctd.remove_snapshot(vm_id)).await;
}

// ── RuntimeManager ─────────────────────────────────────────────────────────

/// Manages the lifecycle of all Dragonball microVMs.
pub struct RuntimeManager {
    vms: Arc<RwLock<HashMap<String, Arc<Mutex<MicroVm>>>>>,
    config: DragonballConfig,
    event_tx: broadcast::Sender<VmEvent>,
    cid_counter: AtomicU32,
    containerd: RwLock<Option<Arc<crate::containerd::ContainerdClient>>>,
    self_weak: std::sync::RwLock<Option<Weak<RuntimeManager>>>,
}

impl RuntimeManager {
    /// Create a new RuntimeManager with the given configuration.
    pub async fn new(cfg: DragonballConfig) -> Result<Self> {
        let (event_tx, _) = broadcast::channel(256);
        let cid_base = cfg.vsock_cid_base;

        let containerd = match crate::containerd::ContainerdClient::connect_with_retry(
            crate::containerd::CONTAINERD_ADDR,
            crate::containerd::NAMESPACE,
            Duration::from_secs(30),
            Duration::from_millis(500),
        )
        .await
        {
            Ok(c) => {
                info!("connected to containerd");
                Some(Arc::new(c))
            }
            Err(e) => {
                warn!(error = %e, "containerd unavailable — workload operations will fail until containerd is reachable");
                None
            }
        };

        Ok(Self {
            vms: Arc::new(RwLock::new(HashMap::new())),
            config: cfg,
            event_tx,
            cid_counter: AtomicU32::new(cid_base),
            containerd: RwLock::new(containerd),
            self_weak: std::sync::RwLock::new(None),
        })
    }

    /// Return the containerd client, or an error if containerd is unavailable.
    async fn containerd_client(&self) -> Result<Arc<crate::containerd::ContainerdClient>> {
        if let Some(client) = self.containerd.read().await.clone() {
            return Ok(client);
        }

        let client = Arc::new(
            crate::containerd::ContainerdClient::connect_with_retry(
                crate::containerd::CONTAINERD_ADDR,
                crate::containerd::NAMESPACE,
                Duration::from_secs(10),
                Duration::from_millis(500),
            )
            .await?,
        );
        *self.containerd.write().await = Some(Arc::clone(&client));
        info!("connected to containerd");
        Ok(client)
    }

    /// Register the Arc<Self> so supervise tasks can upgrade back.
    pub fn register_arc(self: &Arc<Self>) {
        *self.self_weak.write().unwrap() = Some(Arc::downgrade(self));
    }

    /// Create and start a new workload backed by a Dragonball microVM.
    ///
    /// Returns the vm_id (UUID) on success.
    pub async fn create_workload(
        &self,
        req: CreateWorkloadRequest,
        tenant_netns: &Path,
        _rootfs_path: &Path,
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
                if res.vcpus > 0 {
                    res.vcpus
                } else {
                    self.config.default_vcpus
                },
                if res.memory_mb_min > 0 {
                    res.memory_mb_min as u32
                } else {
                    self.config.default_memory_mb
                },
                if res.memory_mb_max > 0 {
                    res.memory_mb_max as u32
                } else {
                    self.config.default_memory_mb
                },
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

        let cgroup_path =
            PathBuf::from(format!("/sys/fs/cgroup/katana/{}/{}", req.tenant, req.name));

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
            containerd_task_id: None,
            netns_path: tenant_netns.to_path_buf(),
            cgroup_path,
            block_devices,
            cgroup_guard: None,
        };

        let vm = Arc::new(Mutex::new(vm));

        // Insert into the map before starting (so list_workloads sees it).
        {
            let mut vms = self.vms.write().await;
            vms.insert(vm_id.clone(), Arc::clone(&vm));
        }

        // Build OCI spec.
        let oci_spec = {
            let locked = vm.lock().await;
            crate::containerd::build_oci_spec(&locked, &self.config)?
        };
        let oci_bytes = serde_json::to_vec(&oci_spec)
            .map_err(|e| KatanaRuntimeError::Serialization(e.to_string()))?;

        // Setup cgroup hierarchy.
        {
            let locked = vm.lock().await;
            match locked.setup_cgroup() {
                Ok(guard) => {
                    drop(locked);
                    let mut locked = vm.lock().await;
                    locked.cgroup_guard = Some(guard);
                }
                Err(e) => {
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
        }

        // Mark as Starting.
        {
            let locked = vm.lock().await;
            let mut s = locked.state.write().await;
            *s = VmState::Starting;
        }

        // 1. Ensure image is available in containerd.
        let ctd = self.containerd_client().await?;
        if let Err(e) = ctd.ensure_image(&req.image).await {
            let mut vms = self.vms.write().await;
            vms.remove(&vm_id);
            let _ = self.event_tx.send(VmEvent::Failed {
                vm_id: vm_id.clone(),
                tenant: req.tenant.clone(),
                reason: e.to_string(),
            });
            return Err(e);
        }

        // 2. Prepare snapshot.
        let mounts = match ctd.prepare_snapshot(&vm_id, &req.image).await {
            Ok(m) => m,
            Err(e) => {
                let mut vms = self.vms.write().await;
                vms.remove(&vm_id);
                let _ = self.event_tx.send(VmEvent::Failed {
                    vm_id: vm_id.clone(),
                    tenant: req.tenant.clone(),
                    reason: e.to_string(),
                });
                return Err(e);
            }
        };

        // 3. Create container record.
        if let Err(e) = ctd
            .create_container(&vm_id, &req.image, &vm_id, oci_bytes)
            .await
        {
            let _ = ctd.remove_snapshot(&vm_id).await;
            let mut vms = self.vms.write().await;
            vms.remove(&vm_id);
            let _ = self.event_tx.send(VmEvent::Failed {
                vm_id: vm_id.clone(),
                tenant: req.tenant.clone(),
                reason: e.to_string(),
            });
            return Err(e);
        }

        // 4. Create + start task.
        let task_launch_timeout =
            Duration::from_millis(self.config.boot_timeout_ms.max(MIN_TASK_LAUNCH_TIMEOUT_MS));
        let pid = match tokio::time::timeout(task_launch_timeout, async {
            verify_kvm_usable(&vm_id)?;
            let pid = ctd.create_task(&vm_id, mounts).await?;
            ctd.start_task(&vm_id).await?;
            Ok::<u32, KatanaRuntimeError>(pid)
        })
        .await
        {
            Ok(Ok(pid)) => pid,
            Ok(Err(e)) => {
                cleanup_failed_containerd_launch(&ctd, &vm_id).await;
                let reason = e.to_string();
                {
                    let locked = vm.lock().await;
                    let mut state = locked.state.write().await;
                    *state = VmState::Failed(reason.clone());
                }
                let _ = self.event_tx.send(VmEvent::Failed {
                    vm_id: vm_id.clone(),
                    tenant: req.tenant.clone(),
                    reason,
                });
                return Err(e);
            }
            Err(_) => {
                let e = KatanaRuntimeError::VmStart {
                    vm_id: vm_id.clone(),
                    reason: format!(
                        "containerd task launch timed out after {}ms; Kata shim likely blocked booting the nested microVM",
                        task_launch_timeout.as_millis()
                    ),
                };
                cleanup_failed_containerd_launch(&ctd, &vm_id).await;
                let reason = e.to_string();
                {
                    let locked = vm.lock().await;
                    let mut state = locked.state.write().await;
                    *state = VmState::Failed(reason.clone());
                }
                let _ = self.event_tx.send(VmEvent::Failed {
                    vm_id: vm_id.clone(),
                    tenant: req.tenant.clone(),
                    reason,
                });
                return Err(e);
            }
        };

        // 5. Mark Running, disarm cgroup guard.
        {
            let mut locked = vm.lock().await;
            locked.containerd_task_id = Some(vm_id.clone());
            if let Some(ref mut guard) = locked.cgroup_guard {
                guard.disarm();
            }
            let mut s = locked.state.write().await;
            *s = VmState::Running {
                pid,
                started_at: Instant::now(),
            };
        }

        // Emit Started event.
        let _ = self.event_tx.send(VmEvent::Started {
            vm_id: vm_id.clone(),
            tenant: req.tenant.clone(),
            workload: req.name.clone(),
            pid,
        });

        // Spawn supervision task.
        let vm_clone = Arc::clone(&vm);
        let tx_clone = self.event_tx.clone();
        let ctd_clone = Arc::clone(&ctd);
        let weak_self = self.self_weak.read().unwrap().clone().unwrap_or_default();
        tokio::spawn(Self::supervise(vm_clone, tx_clone, ctd_clone, weak_self));

        info!(vm_id = %vm_id, tenant = %req.tenant, workload = %req.name, "workload created");

        Ok(vm_id)
    }

    /// Stop and remove a workload.
    pub async fn delete_workload(&self, vm_id: &str) -> Result<()> {
        let vm = {
            let vms = self.vms.read().await;
            vms.get(vm_id)
                .cloned()
                .ok_or_else(|| KatanaRuntimeError::VmStop {
                    vm_id: vm_id.to_string(),
                    reason: "not found".to_string(),
                })?
        };

        let tenant = {
            let locked = vm.lock().await;
            locked.tenant.clone()
        };

        let vm_id_str = vm_id.to_string();

        // Stop via containerd API (best-effort — containerd may be unavailable).
        if let Some(ctd) = self.containerd.read().await.clone() {
            let _ = ctd.kill_task(&vm_id_str).await;
            tokio::time::sleep(Duration::from_secs(3)).await;
            let _ = ctd.delete_task(&vm_id_str).await;
            let _ = ctd.delete_container(&vm_id_str).await;
            let _ = ctd.remove_snapshot(&vm_id_str).await;
        }

        // Cleanup cgroup and transition to Stopped.
        {
            let mut locked = vm.lock().await;
            locked.cleanup_cgroup();
            let mut s = locked.state.write().await;
            *s = VmState::Stopped;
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

    /// Restart a crashed workload — re-creates the containerd task.
    pub async fn restart_workload(&self, vm_id: &str) -> Result<()> {
        let vm = {
            let vms = self.vms.read().await;
            vms.get(vm_id)
                .cloned()
                .ok_or_else(|| KatanaRuntimeError::VmStart {
                    vm_id: vm_id.to_string(),
                    reason: "not found for restart".to_string(),
                })?
        };

        // Snapshot the fields needed to recreate the VM.
        let (image, tenant, workload_name) = {
            let locked = vm.lock().await;
            (
                locked.image.clone(),
                locked.tenant.clone(),
                locked.workload_name.clone(),
            )
        };

        // Transition to Creating.
        {
            let locked = vm.lock().await;
            let mut s = locked.state.write().await;
            *s = VmState::Creating;
        }

        let ctd = self.containerd_client().await?;

        // Best-effort cleanup of stale containerd resources.
        let _ = ctd.kill_task(vm_id).await;
        let _ = ctd.delete_task(vm_id).await;
        let _ = ctd.delete_container(vm_id).await;
        let _ = ctd.remove_snapshot(vm_id).await;

        // Build OCI spec with current VM fields.
        let oci_spec = {
            let locked = vm.lock().await;
            crate::containerd::build_oci_spec(&locked, &self.config)?
        };
        let oci_bytes = serde_json::to_vec(&oci_spec)
            .map_err(|e| KatanaRuntimeError::Serialization(e.to_string()))?;

        // Ensure image.
        ctd.ensure_image(&image).await?;

        // Prepare snapshot.
        let mounts = ctd.prepare_snapshot(vm_id, &image).await?;

        // Create container.
        ctd.create_container(vm_id, &image, vm_id, oci_bytes)
            .await?;

        // Create + start task.
        let pid = {
            let pid = ctd.create_task(vm_id, mounts).await?;
            ctd.start_task(vm_id).await?;
            pid
        };

        // Mark Running.
        {
            let mut locked = vm.lock().await;
            locked.containerd_task_id = Some(vm_id.to_string());
            let mut s = locked.state.write().await;
            *s = VmState::Running {
                pid,
                started_at: Instant::now(),
            };
        }

        let _ = self.event_tx.send(VmEvent::Started {
            vm_id: vm_id.to_string(),
            tenant,
            workload: workload_name,
            pid,
        });

        info!(vm_id, "workload restarted");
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
                volume_ids: locked
                    .block_devices
                    .iter()
                    .map(|bd| bd.serial.clone())
                    .collect(),
            });
        }

        summaries
    }

    pub async fn get_workload(&self, vm_id: &str) -> Result<WorkloadSummary> {
        let vm = {
            let vms = self.vms.read().await;
            vms.get(vm_id)
                .cloned()
                .ok_or_else(|| KatanaRuntimeError::VmStop {
                    vm_id: vm_id.to_string(),
                    reason: "not found".to_string(),
                })?
        };

        let locked = vm.lock().await;
        let state = locked.state.read().await;
        let started_at = match &*state {
            VmState::Running { started_at, .. } => Some(*started_at),
            _ => None,
        };

        Ok(WorkloadSummary {
            vm_id: locked.id.clone(),
            tenant: locked.tenant.clone(),
            workload_name: locked.workload_name.clone(),
            state: state.to_string(),
            vcpus: locked.vcpus,
            memory_mb: locked.memory_mb_max,
            vsock_cid: locked.vsock_cid,
            started_at,
            volume_ids: locked
                .block_devices
                .iter()
                .map(|bd| bd.serial.clone())
                .collect(),
        })
    }

    /// Subscribe to VM lifecycle events.
    pub fn subscribe(&self) -> broadcast::Receiver<VmEvent> {
        self.event_tx.subscribe()
    }

    /// Get the vsock CID for a running VM, if it exists.
    pub async fn get_vsock_cid(&self, vm_id: &str) -> Option<u32> {
        let vms = self.vms.read().await;
        let vm = vms.get(vm_id)?;
        let locked = vm.lock().await;
        Some(locked.vsock_cid)
    }

    /// Background supervision task for a single VM.
    ///
    /// Checks VM health every 5 seconds using containerd task status API.
    /// If the task stops unexpectedly, transitions state to Failed and
    /// emits up to MAX_RESTARTS Failed events before giving up.
    async fn supervise(
        vm: Arc<Mutex<MicroVm>>,
        tx: broadcast::Sender<VmEvent>,
        containerd: Arc<crate::containerd::ContainerdClient>,
        runtime: Weak<RuntimeManager>,
    ) {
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

                    if let Some(rt) = runtime.upgrade() {
                        let id = vm_id.clone();
                        tokio::spawn(async move {
                            if let Err(e) = rt.restart_workload(&id).await {
                                tracing::error!(vm_id = %id, error = %e, "VM restart failed");
                            }
                        });
                    }
                }
                VmState::Running { .. } => {
                    // Check containerd task status.
                    let task_id = {
                        let locked = vm.lock().await;
                        locked.containerd_task_id.clone()
                    };

                    if let Some(ref cid) = task_id {
                        match containerd.task_status(cid).await {
                            Ok(crate::containerd::TaskStatus::Stopped) => {
                                warn!(vm_id = %vm_id, "containerd task stopped unexpectedly");
                                let locked = vm.lock().await;
                                let mut s = locked.state.write().await;
                                *s = VmState::Failed("task stopped unexpectedly".to_string());
                                // Loop will pick up Failed state on next iteration.
                            }
                            Err(e) => {
                                warn!(vm_id = %vm_id, error = %e, "task status check failed");
                            }
                            _ => {} // Running/Created/Unknown — ok
                        }
                    } else {
                        // No task ID — shouldn't happen in Running state.
                        warn!(vm_id = %vm_id, "no containerd_task_id in Running state");
                    }
                }
                _ => {
                    // Creating, Starting, Stopping — transient states, just wait.
                }
            }
        }
    }
}
