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

const MIN_TASK_LAUNCH_TIMEOUT_MS: u64 = 600_000;
const KVM_API_VERSION: i32 = 12;
#[cfg(target_env = "musl")]
type IoctlRequest = libc::c_int;
#[cfg(not(target_env = "musl"))]
type IoctlRequest = libc::c_ulong;
const KVM_GET_API_VERSION: IoctlRequest = 0xAE00 as IoctlRequest;
const KVM_CREATE_VM: IoctlRequest = 0xAE01 as IoctlRequest;
const KVM_RECOVERY_WINDOW: Duration = Duration::from_secs(10);
const KVM_RECOVERY_INTERVAL: Duration = Duration::from_millis(500);

/// Virtualization mode detected at runtime startup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VirtMode {
    /// Direct hardware KVM — bare-metal or full KVM passthrough.
    HardwareAccelerated,
    /// KVM device present but an ioctl preflight indicates strict
    /// nested-virtualization constraints from a parent hypervisor. Kata config
    /// is patched to `disable_nested_virtualization = true` at startup.
    NestedCompatibility,
    /// `/dev/kvm` not accessible.  Workloads fall back to `io.containerd.runc.v2`.
    RuncFallback,
}

impl VirtMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::HardwareAccelerated => "hardware-accelerated",
            Self::NestedCompatibility => "nested-compatibility",
            Self::RuncFallback => "runc-fallback",
        }
    }

    pub fn display_label(self) -> &'static str {
        match self {
            Self::HardwareAccelerated => "Active (Hardware Accelerated)",
            Self::NestedCompatibility => "Active (Nested Compatibility Mode)",
            Self::RuncFallback => "Unavailable (Fallback: Native runc)",
        }
    }
}

/// Overwrite a TOML key in `content` with `value`, or append it if not found.
fn set_toml_key(content: &str, key: &str, value: &str) -> String {
    let mut found = false;
    let lines: Vec<String> = content
        .lines()
        .map(|line| {
            let trimmed = line.trim_start();
            let is_key = trimmed.starts_with(&format!("{key} "))
                || trimmed.starts_with(&format!("{key}="))
                || trimmed == key;
            if is_key && !trimmed.starts_with('#') {
                found = true;
                format!("{key} = {value}")
            } else {
                line.to_string()
            }
        })
        .collect();

    if found {
        lines.join("\n")
    } else {
        format!("{}\n{key} = {value}", lines.join("\n"))
    }
}

fn patch_kata_config_for_nested() -> bool {
    const CONFIG_PATH: &str = "/etc/kata-containers/configuration.toml";
    let content = match std::fs::read_to_string(CONFIG_PATH) {
        Ok(c) => c,
        Err(e) => {
            warn!(error = %e, path = CONFIG_PATH, "nested KVM: cannot read Kata config for patching");
            return false;
        }
    };
    let patched = set_toml_key(
        &set_toml_key(
            &set_toml_key(&content, "disable_nested_virtualization", "true"),
            "enable_virtio_fs",
            "true",
        ),
        "enable_iommu",
        "false",
    );
    match std::fs::write(CONFIG_PATH, &patched) {
        Ok(()) => {
            info!(
                path = CONFIG_PATH,
                "Kata config patched for nested KVM compatibility \
                 (disable_nested_virtualization=true, enable_virtio_fs=true, enable_iommu=false)"
            );
            true
        }
        Err(e) => {
            warn!(error = %e, path = CONFIG_PATH, "failed to patch Kata config for nested KVM");
            false
        }
    }
}

fn write_virt_state(mode: VirtMode) {
    let _ = std::fs::create_dir_all("/run/katana");
    if let Err(e) = std::fs::write("/run/katana/virt-state", mode.as_str()) {
        warn!(error = %e, "failed to write /run/katana/virt-state");
    }
}

/// Probe KVM availability and determine the appropriate virtualization mode.
///
/// Side effects:
/// - If `NestedCompatibility`: patches `/etc/kata-containers/configuration.toml`.
/// - Always writes `/run/katana/virt-state` with the mode string.
pub fn probe_kvm_mode() -> VirtMode {
    probe_kvm_mode_with_logging(true)
}

fn probe_kvm_mode_with_logging(log_unavailable: bool) -> VirtMode {
    let kvm = match OpenOptions::new().read(true).write(true).open("/dev/kvm") {
        Ok(f) => f,
        Err(e) => {
            if log_unavailable {
                warn!(
                    reason = %format!("cannot open /dev/kvm: {e}"),
                    "KVM unavailable — workloads will use native runc isolation (io.containerd.runc.v2)"
                );
            }
            write_virt_state(VirtMode::RuncFallback);
            return VirtMode::RuncFallback;
        }
    };

    // SAFETY: KVM_GET_API_VERSION is a read-only ioctl on a valid /dev/kvm fd.
    let api_version = unsafe { libc::ioctl(kvm.as_raw_fd(), KVM_GET_API_VERSION) };
    if api_version < 0 {
        let err = std::io::Error::last_os_error();
        let errno = err.raw_os_error().unwrap_or(0);
        if errno == libc::EINVAL {
            warn!(
                "KVM_GET_API_VERSION returned EINVAL (errno 22) — parent hypervisor enforces \
                 strict nested virt constraints; patching Kata config for NestedCompatibility mode"
            );
            if patch_kata_config_for_nested() {
                write_virt_state(VirtMode::NestedCompatibility);
                return VirtMode::NestedCompatibility;
            }
            warn!("Kata config patch failed — falling back to native runc isolation");
            write_virt_state(VirtMode::RuncFallback);
            return VirtMode::RuncFallback;
        }
        if log_unavailable {
            warn!(
                reason = %format!("KVM_GET_API_VERSION failed: {err}"),
                errno,
                "KVM unavailable — falling back to native runc isolation"
            );
        }
        write_virt_state(VirtMode::RuncFallback);
        return VirtMode::RuncFallback;
    }

    if api_version != KVM_API_VERSION {
        if log_unavailable {
            warn!(
                api_version,
                expected = KVM_API_VERSION,
                "unexpected KVM API version — falling back to native runc isolation"
            );
        }
        write_virt_state(VirtMode::RuncFallback);
        return VirtMode::RuncFallback;
    }

    // SAFETY: KVM_CREATE_VM probes whether the kernel will allow VM creation.
    let vm_fd = unsafe { libc::ioctl(kvm.as_raw_fd(), KVM_CREATE_VM, 0) };
    if vm_fd < 0 {
        let err = std::io::Error::last_os_error();
        let errno = err.raw_os_error().unwrap_or(0);
        warn!(
            reason = %format!("KVM_CREATE_VM preflight failed: {err}"),
            errno,
            "KVM API v12 is available but VM creation is constrained; patching Kata config for NestedCompatibility mode"
        );
        if patch_kata_config_for_nested() {
            write_virt_state(VirtMode::NestedCompatibility);
            info!(
                previous = "runc-fallback",
                mode = "nested-compatibility",
                runtime = "Dragonball",
                "Dynamically promoted runtime capability from runc-fallback to Dragonball (Nested Compat) via virt-state rewrite."
            );
            return VirtMode::NestedCompatibility;
        }
        warn!("Kata config patch failed — falling back to native runc isolation");
        write_virt_state(VirtMode::RuncFallback);
        return VirtMode::RuncFallback;
    }

    // SAFETY: vm_fd was returned by KVM_CREATE_VM and is owned by this scope.
    unsafe { libc::close(vm_fd) };

    info!("KVM hardware acceleration available (HardwareAccelerated mode)");
    write_virt_state(VirtMode::HardwareAccelerated);
    VirtMode::HardwareAccelerated
}

async fn refresh_virt_mode_if_fallback(
    virt_mode: &RwLock<VirtMode>,
    log_unavailable: bool,
) -> VirtMode {
    let mut current = virt_mode.write().await;
    if *current != VirtMode::RuncFallback {
        return *current;
    }

    let observed = probe_kvm_mode_with_logging(log_unavailable);
    if observed != VirtMode::RuncFallback {
        info!(
            previous = current.as_str(),
            mode = observed.as_str(),
            label = observed.display_label(),
            "VIRTUALIZATION: KVM became available after startup; promoting runtime capability"
        );
        *current = observed;
    }
    observed
}

async fn watch_kvm_recovery(virt_mode: Arc<RwLock<VirtMode>>) {
    let deadline = Instant::now() + KVM_RECOVERY_WINDOW;
    let mut interval = tokio::time::interval(KVM_RECOVERY_INTERVAL);

    loop {
        interval.tick().await;
        if refresh_virt_mode_if_fallback(&virt_mode, false).await != VirtMode::RuncFallback {
            return;
        }
        if Instant::now() >= deadline {
            warn!(
                seconds = KVM_RECOVERY_WINDOW.as_secs(),
                "KVM remained unavailable during startup recovery window; future workload launches will still re-probe lazily"
            );
            return;
        }
    }
}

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

fn log_virt_mode_for_workload(vm_id: &str, mode: VirtMode) {
    match mode {
        VirtMode::HardwareAccelerated => info!(vm_id, "workload: KVM hardware acceleration active"),
        VirtMode::NestedCompatibility => warn!(
            vm_id,
            "workload: nested KVM compatibility mode — Kata config patched, using vCPU blocks"
        ),
        VirtMode::RuncFallback => warn!(
            vm_id,
            "workload: KVM unavailable — using native runc isolation (io.containerd.runc.v2)"
        ),
    }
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
    /// Virtualization mode promoted dynamically when KVM appears after startup.
    pub virt_mode: Arc<RwLock<VirtMode>>,
}

impl RuntimeManager {
    /// Create a new RuntimeManager with the given configuration.
    ///
    /// Probes KVM availability at startup and keeps a bounded recovery watcher
    /// alive for late misc-device registration. Workload launches also re-probe
    /// lazily while the runtime remains in fallback mode.
    pub async fn new(cfg: DragonballConfig) -> Result<Self> {
        let (event_tx, _) = broadcast::channel(256);
        let cid_base = cfg.vsock_cid_base;

        let initial_virt_mode = probe_kvm_mode();
        info!(
            mode = initial_virt_mode.as_str(),
            label = initial_virt_mode.display_label(),
            "VIRTUALIZATION: {}",
            initial_virt_mode.display_label()
        );
        let virt_mode = Arc::new(RwLock::new(initial_virt_mode));
        if initial_virt_mode == VirtMode::RuncFallback {
            tokio::spawn(watch_kvm_recovery(Arc::clone(&virt_mode)));
        }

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
            virt_mode,
        })
    }

    async fn current_virt_mode(&self) -> VirtMode {
        refresh_virt_mode_if_fallback(&self.virt_mode, true).await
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
        match self.self_weak.write() {
            Ok(mut guard) => *guard = Some(Arc::downgrade(self)),
            Err(error) => {
                error!(error = %error, "runtime self weak lock poisoned; supervise restart callbacks disabled");
            }
        }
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

        // 3. Create container record — use runc when KVM is unavailable.
        let virt_mode = self.current_virt_mode().await;
        let runtime_name = if virt_mode == VirtMode::RuncFallback {
            crate::containerd::RUNC_RUNTIME
        } else {
            crate::containerd::KATA_RUNTIME
        };
        if let Err(e) = ctd
            .create_container(&vm_id, &req.image, &vm_id, oci_bytes, runtime_name)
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
            log_virt_mode_for_workload(&vm_id, virt_mode);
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
        let weak_self = self
            .self_weak
            .read()
            .map(|guard| guard.clone().unwrap_or_default())
            .unwrap_or_else(|error| {
                warn!(error = %error, "runtime self weak lock poisoned; spawning workload without restart callback");
                Weak::new()
            });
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

        // Create container using the latest capability state so a supervised
        // restart can promote a workload from runc fallback to Kata.
        let virt_mode = self.current_virt_mode().await;
        let runtime_name = if virt_mode == VirtMode::RuncFallback {
            crate::containerd::RUNC_RUNTIME
        } else {
            crate::containerd::KATA_RUNTIME
        };
        ctd.create_container(vm_id, &image, vm_id, oci_bytes, runtime_name)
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
