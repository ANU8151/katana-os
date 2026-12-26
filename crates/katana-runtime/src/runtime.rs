use std::collections::{HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use nix::libc;
use tokio::sync::{broadcast, Mutex, Notify, RwLock};
use tracing::{info, warn};
use uuid::Uuid;

use crate::config::DragonballConfig;
use crate::containerd::output::{OutputDrains, TaskOutput};
use crate::containerd::{ContainerdClient, TaskStatus};
use crate::error::{KatanaRuntimeError, Result};
use crate::kata_sandbox::{read_kata_sandbox_meta, unix_seconds};
use crate::network::{self, WorkloadNetwork};
use crate::stats::WorkloadStats;
use crate::vm::{BlockDevice, MicroVm, VmState, VolumeMount, WorkloadTier};
use katana_common::workload_ports::parse_published_ports;
use katana_common::workload_resources::{validate_kata_memory_min, MIN_KATA_MEMORY_MIB};
use katana_proto::workload::CreateWorkloadRequest;
use katana_storage::{StorageError, StorageManager};
use katana_tenant::{store::TenantRecord, TenantManager};

const MIN_TASK_LAUNCH_TIMEOUT_MS: u64 = 600_000;
const GRACEFUL_STOP_TIMEOUT: Duration = Duration::from_secs(12);
const CONTAINERD_CLEANUP_TIMEOUT: Duration = Duration::from_secs(15);
const KVM_API_VERSION: i32 = 12;
#[cfg(target_env = "musl")]
type IoctlRequest = libc::c_int;
#[cfg(not(target_env = "musl"))]
type IoctlRequest = libc::c_ulong;
const KVM_GET_API_VERSION: IoctlRequest = 0xAE00 as IoctlRequest;
const KVM_CREATE_VM: IoctlRequest = 0xAE01 as IoctlRequest;
const KVM_RECOVERY_WINDOW: Duration = Duration::from_secs(10);
const KVM_RECOVERY_INTERVAL: Duration = Duration::from_millis(500);
const SANDBOX_METADATA_RETRY: Duration = Duration::from_secs(2);

/// Virtualization mode detected at runtime startup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VirtMode {
    /// Direct hardware KVM — bare-metal or full KVM passthrough.
    HardwareAccelerated,
    /// KVM device present but an ioctl preflight indicates strict
    /// nested-virtualization constraints from a parent hypervisor. Kata config
    /// is patched to skip the nested-environment guard at startup.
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

fn nested_kata_config(content: &str) -> Option<String> {
    const DRAGONBALL_SECTION: &str = "[hypervisor.dragonball]";
    let mut found = false;
    let mut dragonball = false;
    let mut patched = String::with_capacity(content.len());
    for line in content.lines() {
        let trimmed = line.trim_start();
        let key = trimmed
            .trim_start_matches('#')
            .split_once('=')
            .map(|(key, _)| key.trim());
        if key == Some("disable_block_device_use") {
            continue;
        }
        if trimmed.starts_with('[') {
            dragonball = trimmed == DRAGONBALL_SECTION;
        }
        if dragonball
            && !trimmed.starts_with('#')
            && matches!(key, Some("disable_nesting_checks" | "enable_iommu"))
        {
            continue;
        }
        patched.push_str(line);
        patched.push('\n');
        if trimmed == DRAGONBALL_SECTION {
            found = true;
            patched.push_str("disable_nesting_checks = true\n");
        }
    }
    found.then_some(patched)
}

fn patch_kata_config_for_nested() -> bool {
    const CONFIG_PATH: &str = "/etc/kata-containers/runtime-rs/configuration.toml";
    let content = match std::fs::read_to_string(CONFIG_PATH) {
        Ok(c) => c,
        Err(e) => {
            warn!(error = %e, path = CONFIG_PATH, "nested KVM: cannot read Kata config for patching");
            return false;
        }
    };
    let Some(patched) = nested_kata_config(&content) else {
        warn!(path = CONFIG_PATH, "missing Dragonball hypervisor section");
        return false;
    };
    match std::fs::write(CONFIG_PATH, &patched) {
        Ok(()) => {
            info!(
                path = CONFIG_PATH,
                "Kata config patched for nested KVM compatibility (disable_nesting_checks=true)"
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
/// - If `NestedCompatibility`: patches the Dragonball runtime configuration.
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
    let api_version = unsafe { libc::ioctl(kvm.as_raw_fd(), KVM_GET_API_VERSION, 0) };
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
    pub image: String,
    pub state: String,
    pub vcpus: u32,
    pub memory_mb: u32,
    pub vsock_cid: Option<u32>,
    pub started_at_unix: Option<i64>,
    pub volume_ids: Vec<String>,
    pub ip: String,
    pub ports: Vec<String>,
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

async fn remove_containerd_resources(
    ctd: &ContainerdClient,
    workload: &Workload,
    vm_id: &str,
    host_grace: Option<Duration>,
) -> Result<()> {
    let started = Instant::now();
    let timeout = host_grace.map_or(GRACEFUL_STOP_TIMEOUT, |grace| {
        grace + Duration::from_secs(25)
    });
    let stopped = tokio::time::timeout(timeout, ctd.stop_task(vm_id, host_grace)).await;
    if !matches!(stopped, Ok(Ok(true))) {
        let reason = match stopped {
            Ok(Ok(_)) => "task not found".to_owned(),
            Ok(Err(error)) => error.to_string(),
            Err(_) => "graceful task stop timed out".to_owned(),
        };
        if let Some(grace) = host_grace {
            // A failed or vanished task RPC does not prove that its shim has
            // exited. Respect the host grace period before forced teardown.
            tokio::time::sleep(grace.saturating_sub(started.elapsed())).await;
        }
        warn!(vm_id, %reason, "forcing workload teardown");
        ctd.kill_kata_shim(workload_uuid(vm_id)?)?;
        // Dragonball is in-process, and any remaining children are scoped to the workload.
        workload.vm.lock().await.cleanup_cgroup()?;
        tokio::time::timeout(
            CONTAINERD_CLEANUP_TIMEOUT,
            ctd.delete_disconnected_task(vm_id),
        )
        .await
        .map_err(|_| KatanaRuntimeError::VmStop {
            vm_id: vm_id.to_string(),
            reason: "timed out deleting task after forced shutdown".into(),
        })??;
    }

    if let Some(drains) = workload.output.lock().await.take() {
        drains.finish().await;
    }
    if let Err(error) = workload.task_output.remove_fifos().await {
        warn!(vm_id, %error, "could not remove workload FIFOs");
    }

    tokio::time::timeout(CONTAINERD_CLEANUP_TIMEOUT, async {
        ctd.delete_container(vm_id).await?;
        ctd.remove_snapshot(vm_id).await
    })
    .await
    .map_err(|_| KatanaRuntimeError::VmStop {
        vm_id: vm_id.to_string(),
        reason: "timed out deleting container metadata and snapshot".into(),
    })?
}

struct Workload {
    vm: Mutex<MicroVm>,
    operation: Mutex<()>,
    task_output: TaskOutput,
    output: Mutex<Option<OutputDrains>>,
    cancel_pull: Notify,
    deleted: tokio::sync::watch::Sender<bool>,
    sandbox_probe: Mutex<Option<(Instant, Instant)>>,
}

impl Workload {
    fn new(vm: MicroVm, log_dir: &Path) -> Result<Self> {
        let task_output = TaskOutput::for_workload(workload_uuid(&vm.id)?, log_dir);
        Ok(Self {
            vm: Mutex::new(vm),
            operation: Mutex::new(()),
            task_output,
            output: Mutex::new(None),
            cancel_pull: Notify::new(),
            deleted: tokio::sync::watch::Sender::new(false),
            sandbox_probe: Mutex::new(None),
        })
    }
}

struct StartedTask {
    pid: u32,
    uses_kata: bool,
    started_at_unix: Option<i64>,
}

/// Manages the lifecycle of all Dragonball microVMs.
pub struct RuntimeManager {
    vms: RwLock<HashMap<String, Arc<Workload>>>,
    state_dir: PathBuf,
    log_dir: PathBuf,
    storage: Arc<StorageManager>,
    secrets: Option<katana_secrets::secret::WorkloadSecrets>,
    config: DragonballConfig,
    event_tx: broadcast::Sender<VmEvent>,
    containerd: RwLock<Option<Arc<crate::containerd::ContainerdClient>>>,
    draining: AtomicBool,
    drain_lock: Mutex<()>,
    storage_mutations: RwLock<()>,
    /// Virtualization mode promoted dynamically when KVM appears after startup.
    pub virt_mode: Arc<RwLock<VirtMode>>,
}

impl RuntimeManager {
    pub fn with_workload_secrets(
        mut self,
        secrets: katana_secrets::secret::WorkloadSecrets,
    ) -> Self {
        self.secrets = Some(secrets);
        self
    }

    fn secret_store(&self) -> Result<&katana_secrets::secret::WorkloadSecrets> {
        self.secrets
            .as_ref()
            .ok_or_else(|| KatanaRuntimeError::Config("workload secret store unavailable".into()))
    }

    async fn validate_secret_access(&self, request: &CreateWorkloadRequest) -> Result<()> {
        for binding in &request.secrets {
            self.secret_store()?
                .version(&request.tenant, &request.name, &binding.name)
                .await?;
        }
        Ok(())
    }

    /// Return desired bindings even when a workload is queued or waiting to retry.
    pub async fn secret_bindings(&self, tenant: &str) -> HashMap<String, Vec<String>> {
        let workloads: Vec<_> = self.vms.read().await.values().cloned().collect();
        let mut bindings: HashMap<String, Vec<String>> = HashMap::new();
        for workload in workloads {
            let vm = workload.vm.lock().await;
            if vm.tenant == tenant && !vm.deleting {
                for secret in &vm.secrets {
                    bindings
                        .entry(secret.name.clone())
                        .or_default()
                        .push(vm.workload_name.clone());
                }
            }
        }
        for names in bindings.values_mut() {
            names.sort();
            names.dedup();
        }
        bindings
    }

    async fn secrets_current(&self, vm: &MicroVm) -> bool {
        vm.secrets.is_empty()
            || match &self.secrets {
                Some(store) => crate::secrets::current(vm, store).await,
                None => false,
            }
    }

    /// A file bind pins an inode. Relaunch stale tasks to replace their mounts,
    /// including after a rotation during API downtime.
    pub async fn reconcile_secrets(&self) -> Result<Vec<String>> {
        let workloads = self.vms.read().await;
        crate::secrets::reconcile(
            Path::new(crate::secrets::ROOT),
            &workloads.keys().cloned().collect(),
        )?;
        let snapshot: Vec<_> = workloads.values().cloned().collect();
        drop(workloads);
        let mut stale = Vec::new();
        for workload in snapshot {
            let vm = workload.vm.lock().await;
            if matches!(vm.state, VmState::Running { .. }) && !self.secrets_current(&vm).await {
                stale.push(vm.id.clone());
            }
        }
        Ok(stale)
    }

    pub fn is_draining(&self) -> bool {
        self.draining.load(Ordering::Acquire)
    }

    fn require_accepting_workloads(&self) -> Result<()> {
        if self.is_draining() {
            return Err(KatanaRuntimeError::ShuttingDown);
        }
        Ok(())
    }

    /// Serialize externally requested storage changes against the host drain.
    pub async fn lock_storage_mutation(&self) -> Result<tokio::sync::RwLockReadGuard<'_, ()>> {
        self.require_accepting_workloads()?;
        let guard = self.storage_mutations.read().await;
        self.require_accepting_workloads()?;
        Ok(guard)
    }

    /// Create a new RuntimeManager with the given configuration.
    ///
    /// Probes KVM availability at startup and keeps a bounded recovery watcher
    /// alive for late misc-device registration. Workload launches also re-probe
    /// lazily while the runtime remains in fallback mode.
    pub async fn new(
        cfg: DragonballConfig,
        state_dir: PathBuf,
        log_dir: PathBuf,
        storage: Arc<StorageManager>,
    ) -> Result<Self> {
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

        Self::load(cfg, state_dir, log_dir, storage, virt_mode, containerd)
    }

    fn load(
        cfg: DragonballConfig,
        state_dir: PathBuf,
        log_dir: PathBuf,
        storage: Arc<StorageManager>,
        virt_mode: Arc<RwLock<VirtMode>>,
        containerd: Option<Arc<ContainerdClient>>,
    ) -> Result<Self> {
        // Desired workload records survive host and API restarts. Their runtime
        // handles (network namespaces, block devices and tasks) are boot-local.
        fs::create_dir_all(&state_dir)?;
        let mut vms = HashMap::new();
        for entry in fs::read_dir(&state_dir)? {
            let path = entry?.path();
            if path.extension().and_then(|value| value.to_str()) != Some("json") {
                continue;
            }
            let mut vm: MicroVm = serde_json::from_slice(&fs::read(&path)?).map_err(|error| {
                KatanaRuntimeError::Serialization(format!("{}: {error}", path.display()))
            })?;
            if vm.deleting {
                vm.state = VmState::Stopping;
                vm.clear_runtime_metadata();
            }
            vms.insert(vm.id.clone(), Arc::new(Workload::new(vm, &log_dir)?));
        }

        let (event_tx, _) = broadcast::channel(256);
        Ok(Self {
            vms: RwLock::new(vms),
            state_dir,
            log_dir,
            storage,
            secrets: None,
            config: cfg,
            event_tx,
            containerd: RwLock::new(containerd),
            draining: AtomicBool::new(false),
            drain_lock: Mutex::new(()),
            storage_mutations: RwLock::new(()),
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

    fn persist(state_dir: &Path, vm: &MicroVm) -> Result<()> {
        let path = state_dir.join(format!("{}.json", vm.id));
        let temp = state_dir.join(format!(".{}.tmp", Uuid::new_v4()));
        let result = (|| -> Result<()> {
            let file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&temp)?;
            serde_json::to_writer(&file, vm)
                .map_err(|error| KatanaRuntimeError::Serialization(error.to_string()))?;
            file.sync_all()?;
            fs::rename(&temp, path)?;
            fs::File::open(state_dir)?.sync_all()?;
            Ok(())
        })();
        if result.is_err() {
            let _ = fs::remove_file(temp);
        }
        result
    }

    pub fn validate_workload(&self, req: &CreateWorkloadRequest) -> Result<()> {
        self.validate_workload_and_resolve_memory(req).map(|_| ())
    }

    fn validate_workload_and_resolve_memory(
        &self,
        req: &CreateWorkloadRequest,
    ) -> Result<(u32, u32)> {
        parse_published_ports(&req.ports).map_err(KatanaRuntimeError::InvalidWorkload)?;
        crate::identity::validate_user(&req.user)?;
        katana_proto::workload::validate_secret_mounts(&req.secrets)
            .map_err(KatanaRuntimeError::InvalidWorkload)?;
        for secret in &req.secrets {
            let dest = secret.destination();
            if req.storage_mounts.iter().any(|volume| {
                !volume.mount_path.is_empty() && Path::new(&dest).starts_with(&volume.mount_path)
            }) {
                return Err(KatanaRuntimeError::InvalidWorkload(format!(
                    "secret destination overlaps storage: {dest}"
                )));
            }
        }
        if let Some(capabilities) = &req.capabilities {
            for value in capabilities.add.iter().chain(&capabilities.drop) {
                crate::identity::normalize_capability(value)?;
            }
        }
        for (field, value) in [("tenant", req.tenant.as_str()), ("name", req.name.as_str())] {
            if value.trim().is_empty()
                || matches!(value, "." | "..")
                || value.contains(['/', '\\', '\0'])
                || value.len() > 255
            {
                return Err(KatanaRuntimeError::InvalidWorkload(format!(
                    "{field} must be a single path component"
                )));
            }
        }
        if req.image.is_empty()
            || req.image.starts_with('-')
            || req
                .image
                .chars()
                .any(|ch| ch.is_whitespace() || ch.is_control())
        {
            return Err(KatanaRuntimeError::InvalidWorkload(
                "image must be a container image reference".into(),
            ));
        }
        if !(0..=2).contains(&req.tier) {
            return Err(KatanaRuntimeError::InvalidWorkload(
                "unknown workload tier".into(),
            ));
        }
        let (min, max) = req
            .resources
            .as_ref()
            .map(|resources| (resources.memory_mb_min, resources.memory_mb_max))
            .unwrap_or_default();
        validate_kata_memory_min(min).map_err(KatanaRuntimeError::InvalidWorkload)?;

        let default = u64::from(self.config.default_memory_mb.max(MIN_KATA_MEMORY_MIB));
        let min = if min == 0 { default } else { min };
        let max = if max == 0 { default } else { max };
        if min > max || max > u64::from(u32::MAX) {
            return Err(KatanaRuntimeError::InvalidWorkload(
                "memory limits must fit in 32 bits and minimum must not exceed maximum".into(),
            ));
        }
        Ok((min as u32, max as u32))
    }

    /// Upgrade records written before workloads had their own namespaces.
    pub async fn restore_networks(&self, tenants: &TenantManager) {
        let workloads = self.vms.write().await;
        let mut used = HashSet::new();
        let mut legacy = Vec::new();
        for workload in workloads.values() {
            let vm = workload.vm.lock().await;
            if let Some(network) = vm.network {
                used.insert(network.ip);
            } else if !vm.deleting {
                legacy.push(Arc::clone(workload));
            }
        }
        for workload in legacy {
            let mut vm = workload.vm.lock().await;
            let result = async {
                let id = workload_uuid(&vm.id)?;
                let tenant = tenants.get_status(&vm.tenant).await?;
                let network = WorkloadNetwork::allocate(tenant.vni, tenant.subnet, &used)?;
                vm.network = Some(network);
                vm.netns_path = network::netns_path(id);
                Self::persist(&self.state_dir, &vm)?;
                used.insert(network.ip);
                Result::Ok(())
            }
            .await;
            if let Err(error) = result {
                vm.network = None;
                warn!(vm_id = %vm.id, %error, "could not restore workload network allocation");
            }
        }
    }

    /// Validate and record a workload for the controller to launch.
    pub async fn create_workload(
        &self,
        req: CreateWorkloadRequest,
        tenant: &TenantRecord,
        volume_mounts: Vec<VolumeMount>,
    ) -> Result<String> {
        let (memory_mb_min, memory_mb_max) = self.validate_workload_and_resolve_memory(&req)?;
        self.validate_secret_access(&req).await?;
        let uuid = Uuid::new_v4();
        let id = uuid.to_string();
        let ports =
            parse_published_ports(&req.ports).map_err(KatanaRuntimeError::InvalidWorkload)?;
        let tier = match req.tier {
            1 => WorkloadTier::Burstable,
            2 => WorkloadTier::BestEffort,
            _ => WorkloadTier::Guaranteed,
        };
        let resources = req.resources.unwrap_or_default();
        let cgroup_path = PathBuf::from("/sys/fs/cgroup/katana")
            .join(&req.tenant)
            .join(&req.name);
        let mut vms = self.vms.write().await;
        self.require_accepting_workloads()?;
        let mut used = HashSet::new();
        for existing in vms.values() {
            let existing = existing.vm.lock().await;
            if existing.cgroup_path == cgroup_path {
                return Err(KatanaRuntimeError::WorkloadExists {
                    tenant: req.tenant,
                    name: req.name,
                });
            }
            if let Some(port) = ports.iter().find(|port| {
                existing
                    .ports
                    .iter()
                    .any(|bound| bound.binding() == port.binding())
            }) {
                return Err(KatanaRuntimeError::PortInUse(format!(
                    "{}/{}",
                    port.host, port.protocol
                )));
            }
            if let Some(network) = existing.network {
                used.insert(network.ip);
            }
        }
        let network = WorkloadNetwork::allocate(tenant.vni, tenant.subnet, &used)?;
        let vm = MicroVm {
            id: id.clone(),
            tenant: req.tenant,
            workload_name: req.name,
            state: VmState::Pending,
            vcpus: if resources.vcpus == 0 {
                self.config.default_vcpus
            } else {
                resources.vcpus
            },
            memory_mb_min,
            memory_mb_max,
            hugepages: resources.hugepages,
            balloon: resources.balloon,
            tier,
            vsock_cid: None,
            started_at_unix: None,
            uses_kata: None,
            image: req.image,
            command: req.command,
            args: req.args,
            env: req.env.into_iter().collect(),
            user: req.user,
            capabilities: req
                .capabilities
                .map(|capabilities| crate::identity::CapabilityChanges {
                    add: capabilities.add,
                    drop: capabilities.drop,
                })
                .unwrap_or_default(),
            launch_attempted: false,
            deleting: false,
            netns_path: network::netns_path(uuid),
            network: Some(network),
            ports,
            network_attempted: false,
            cgroup_path,
            volume_mounts,
            secrets: req.secrets,
            secret_versions: Vec::new(),
            block_devices: Vec::new(),
            cgroup_guard: None,
        };

        Self::persist(&self.state_dir, &vm)?;
        vms.insert(id.clone(), Arc::new(Workload::new(vm, &self.log_dir)?));
        Ok(id)
    }

    /// Compare desired input with the persisted workload, including records
    /// created before spec reconciliation was added.
    pub async fn compare_workload(
        &self,
        id: &str,
        desired: &CreateWorkloadRequest,
        mounts: &[VolumeMount],
    ) -> Result<bool> {
        let memory = self.validate_workload_and_resolve_memory(desired)?;
        self.validate_secret_access(desired).await?;
        let network_ports =
            parse_published_ports(&desired.ports).map_err(KatanaRuntimeError::InvalidWorkload)?;
        let workload = self.workload(id).await?;
        let vm = workload.vm.lock().await;
        if vm.tenant != desired.tenant || vm.workload_name != desired.name {
            return Err(KatanaRuntimeError::InvalidWorkload(
                "desired tenant and name must match the workload being compared".into(),
            ));
        }
        Ok(workload_spec_matches(
            &vm,
            desired,
            mounts,
            &network_ports,
            memory,
            self.config.default_vcpus,
        ))
    }

    async fn workload(&self, id: &str) -> Result<Arc<Workload>> {
        self.vms
            .read()
            .await
            .get(id)
            .cloned()
            .ok_or_else(|| KatanaRuntimeError::WorkloadNotFound(id.to_string()))
    }

    /// Reconcile a queued or failed workload. An independent operation lock
    /// keeps concurrent reconcile events from creating duplicate tasks.
    pub async fn reconcile_workload(&self, id: &str) -> Result<()> {
        if self.is_draining() {
            return Ok(());
        }
        let workload = match self.workload(id).await {
            Ok(workload) => workload,
            Err(KatanaRuntimeError::WorkloadNotFound(_)) => return Ok(()),
            Err(error) => return Err(error),
        };
        let Ok(_operation) = workload.operation.try_lock() else {
            return Ok(());
        };
        if self.is_draining() {
            return Ok(());
        }
        let deleting = workload.vm.lock().await.deleting;
        if deleting {
            return self.finish_delete(&workload, id, None).await;
        }
        let (image, attempted) = {
            let mut vm = workload.vm.lock().await;
            if matches!(vm.state, VmState::Running { .. }) {
                if self.secrets_current(&vm).await {
                    return Ok(());
                }
                vm.state = VmState::Pending;
            }
            if vm.deleting || !matches!(vm.state, VmState::Pending | VmState::Failed(_)) {
                return Ok(());
            }
            vm.state = VmState::Pulling;
            (vm.image.clone(), vm.launch_attempted)
        };

        let result = self.launch_workload(&workload, id, &image, attempted).await;
        if let Err(error) = &result {
            let mut vm = workload.vm.lock().await;
            if !vm.deleting && !self.is_draining() {
                vm.state = VmState::Failed(error.to_string());
                let _ = self.event_tx.send(VmEvent::Failed {
                    vm_id: id.to_string(),
                    tenant: vm.tenant.clone(),
                    reason: error.to_string(),
                });
            }
        }
        result
    }

    async fn launch_workload(
        &self,
        workload: &Arc<Workload>,
        id: &str,
        image: &str,
        attempted: bool,
    ) -> Result<()> {
        let uuid = workload_uuid(id)?;
        let (network, ports, network_attempted) = {
            let vm = workload.vm.lock().await;
            (
                vm.network.ok_or_else(|| {
                    KatanaRuntimeError::Network("tenant network allocation unavailable".into())
                })?,
                vm.ports.clone(),
                vm.network_attempted,
            )
        };
        let ctd = tokio::select! {
            biased;
            _ = workload.cancel_pull.notified() => return Ok(()),
            result = self.containerd_client() => result?,
        };

        if attempted {
            // The previous launch may have completed in containerd even if
            // the API process never observed its result.
            let status = tokio::select! {
                biased;
                _ = workload.cancel_pull.notified() => return Ok(()),
                result = ctd.task_status(id) => result,
            };
            let current = self.secrets_current(&*workload.vm.lock().await).await;
            match status {
                Ok(TaskStatus::Running { pid })
                    if current && network_attempted && network::exists(uuid) =>
                {
                    let mut output = workload.output.lock().await;
                    if output.is_none() {
                        match workload.task_output.attach().await {
                            Ok(drains) => *output = Some(drains),
                            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                            Err(error) => {
                                warn!(vm_id = id, %error, "could not resume workload output")
                            }
                        }
                    }
                    drop(output);
                    if let Err(error) = ctd.close_stdin(id, "").await {
                        warn!(vm_id = id, %error, "could not close recovered workload stdin");
                    }
                    network.restore_rules(uuid, &ports)?;
                    let mounts = workload.vm.lock().await.volume_mounts.clone();
                    for mount in mounts {
                        self.storage
                            .restore_volume_attachment(
                                &mount.volume_id,
                                id,
                                &mount.guest_path.to_string_lossy(),
                            )
                            .await?;
                    }
                    self.record_running(workload, &ctd, pid, None).await;
                    return Ok(());
                }
                Ok(TaskStatus::Unknown) => {
                    return Err(KatanaRuntimeError::ContainerdApi(format!(
                        "task state temporarily unavailable for {id}; retrying recovery"
                    )));
                }
                Err(error) => return Err(error),
                _ => {}
            }
        }

        // Release stale task binds before pulling a replacement image. The
        // registry may be offline when a secret is revoked or rotated.
        if attempted {
            remove_containerd_resources(&ctd, workload, id, None).await?;
            if !workload.vm.lock().await.secrets.is_empty() {
                crate::secrets::cleanup(uuid)?;
            }
            workload.vm.lock().await.cleanup_cgroup()?;
        }

        tokio::select! {
            biased;
            _ = workload.cancel_pull.notified() => return Ok(()),
            result = ctd.ensure_image(image) => result?,
        }

        if self.is_draining() {
            return Ok(());
        }

        if network_attempted {
            network::clean_up(uuid)?;
        }

        let image_config = tokio::select! {
            biased;
            _ = workload.cancel_pull.notified() => return Ok(()),
            result = tokio::time::timeout(Duration::from_secs(30), ctd.image_config(image)) => {
                result.map_err(|_| KatanaRuntimeError::VmStart {
                    vm_id: id.to_string(),
                    reason: "timed out reading OCI image config".into(),
                })??
            }
        };
        let snapshot_parent = image_config.snapshot_parent()?;
        let mounts = {
            let vm = workload.vm.lock().await;
            if vm.deleting || self.is_draining() {
                return Ok(());
            }
            vm.volume_mounts.clone()
        };
        let devices = self.prepare_volume_mounts(id, &mounts).await?;
        {
            let mut vm = workload.vm.lock().await;
            if vm.deleting || self.is_draining() {
                return Ok(());
            }
            vm.state = VmState::Starting;
            vm.block_devices = devices;
            if !vm.launch_attempted
                || !vm.network_attempted
                || vm.started_at_unix.is_some()
                || vm.vsock_cid.is_some()
                || vm.uses_kata.is_some()
            {
                let before = (vm.launch_attempted, vm.network_attempted);
                vm.launch_attempted = true;
                vm.network_attempted = true;
                vm.clear_runtime_metadata();
                if let Err(error) = Self::persist(&self.state_dir, &vm) {
                    (vm.launch_attempted, vm.network_attempted) = before;
                    return Err(error);
                }
            }
            vm.cgroup_guard = Some(vm.setup_cgroup()?);
        }

        let result = async {
            tokio::task::spawn_blocking(move || network.prepare(uuid, &ports))
                .await
                .map_err(io::Error::other)??;
            self.start_containerd_task(workload, &ctd, id, image, snapshot_parent, &image_config)
                .await
        }
        .await;
        match result {
            Ok(Some(task)) => {
                self.record_running(workload, &ctd, task.pid, Some(task))
                    .await
            }
            Ok(None) => {}
            Err(error) => {
                if self.is_draining() {
                    return Err(error);
                }
                if let Err(cleanup) = remove_containerd_resources(&ctd, workload, id, None).await {
                    warn!(vm_id = id, error = %cleanup, "failed to clean up containerd after launch");
                } else {
                    if let Err(cleanup) = workload.vm.lock().await.cleanup_cgroup() {
                        warn!(vm_id = id, error = %cleanup, "failed to clean up cgroup after launch");
                    }
                    if let Err(cleanup) = network::clean_up(uuid) {
                        warn!(vm_id = id, error = %cleanup, "failed to clean up network after launch");
                    }
                }
                return Err(error);
            }
        }
        Ok(())
    }

    async fn prepare_volume_mounts(
        &self,
        id: &str,
        mounts: &[VolumeMount],
    ) -> Result<Vec<BlockDevice>> {
        let mut devices = Vec::with_capacity(mounts.len());
        for mount in mounts {
            let device = self.storage.prepare_block_device(&mount.volume_id).await?;
            self.storage
                .attach_volume(
                    &mount.volume_id,
                    id,
                    &mount.guest_path.to_string_lossy(),
                    mount.read_only,
                )
                .await?;
            if crate::vm::is_filesystem_mount(&mount.guest_path) {
                self.storage
                    .prepare_block_filesystem(&mount.volume_id, id, device.device_path.clone())
                    .await?;
            }
            devices.push(BlockDevice {
                path: device.device_path,
                guest_path: mount.guest_path.clone(),
                read_only: mount.read_only,
                serial: mount.volume_id.clone(),
            });
        }
        Ok(devices)
    }

    // Include allocated peers even while they are booting so startup order within
    // a tenant does not depend on which image finishes pulling first.
    async fn tenant_hosts(&self, tenant: &str) -> String {
        let workloads: Vec<_> = self.vms.read().await.values().cloned().collect();
        let mut hosts =
            String::from("127.0.0.1 localhost\n::1 localhost ip6-localhost ip6-loopback\n");
        for workload in workloads {
            let vm = workload.vm.lock().await;
            if vm.tenant != tenant || vm.deleting {
                continue;
            }
            let Some(network) = vm.network else { continue };
            let name = &vm.workload_name;
            // Workload names are path components and may contain hosts-file syntax.
            if !name.eq_ignore_ascii_case("localhost")
                && name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
            {
                hosts.push_str(&format!("{} {name}\n", network.ip));
            }
        }
        hosts
    }

    async fn start_containerd_task(
        &self,
        workload: &Workload,
        ctd: &ContainerdClient,
        id: &str,
        image: &str,
        snapshot_parent: String,
        image_config: &crate::containerd::ImageConfig,
    ) -> Result<Option<StartedTask>> {
        let virt_mode = self.current_virt_mode().await;
        let runtime = if virt_mode == VirtMode::RuncFallback {
            crate::containerd::RUNC_RUNTIME
        } else {
            crate::containerd::KATA_RUNTIME
        };
        let launch_timeout =
            Duration::from_millis(self.config.boot_timeout_ms.max(MIN_TASK_LAUNCH_TIMEOUT_MS));
        tokio::time::timeout(launch_timeout, async {
            let mounts = ctd.prepare_snapshot(id, snapshot_parent).await?;
            let (user, tenant) = {
                let vm = workload.vm.lock().await;
                (image_config.user(&vm.user).to_owned(), vm.tenant.clone())
            };
            let hosts = self.tenant_hosts(&tenant).await;
            let cwd = PathBuf::from(image_config.working_dir()?);
            let snapshot = mounts.clone();
            let (user, hosts_dir) = tokio::task::spawn_blocking(move || {
                let user = crate::identity::prepare_process_rootfs(&user, &cwd, &snapshot)?;
                let dir = tempfile::Builder::new()
                    .prefix("katana-hosts-")
                    .permissions(fs::Permissions::from_mode(0o700))
                    .tempdir()?;
                let path = dir.path().join("hosts");
                fs::write(&path, hosts)?;
                fs::set_permissions(&path, fs::Permissions::from_mode(0o644))?;
                Result::Ok((user, dir))
            })
            .await
            .map_err(io::Error::other)??;
            let (oci_bytes, owned_volumes, staging) = {
                let mut vm = workload.vm.lock().await;
                if vm.deleting || self.is_draining() {
                    return Ok(None);
                }
                let staging = if vm.secrets.is_empty() {
                    None
                } else {
                    Some(crate::secrets::stage(&mut vm, self.secret_store()?).await?)
                };
                let oci = crate::containerd::build_oci_spec(
                    &vm,
                    image_config,
                    &user,
                    &hosts_dir.path().join("hosts"),
                )?;
                let bytes = serde_json::to_vec(&oci)
                    .map_err(|error| KatanaRuntimeError::Serialization(error.to_string()))?;
                let volumes = vm
                    .block_devices
                    .iter()
                    .filter(|device| device.needs_filesystem_owner(&user))
                    .cloned()
                    .collect::<Vec<_>>();
                (bytes, volumes, staging)
            };
            for volume in owned_volumes {
                self.storage
                    .set_block_volume_owner(&volume.serial, id, volume.path, user.uid(), user.gid())
                    .await?;
            }
            ctd.create_container(id, image, id, oci_bytes, runtime)
                .await?;
            if workload.vm.lock().await.deleting || self.is_draining() {
                return Ok(None);
            }
            log_virt_mode_for_workload(id, virt_mode);
            let stdin = crate::containerd::StdinFifo::for_runtime(runtime)?;
            let output = &workload.task_output;
            let (keepers, drains) = output.prepare().await?;
            *workload.output.lock().await = Some(drains);
            let pid = ctd.create_task(id, mounts, stdin.as_ref(), output).await?;
            if workload.vm.lock().await.deleting || self.is_draining() {
                return Ok(None);
            }
            ctd.start_process(id, "", stdin).await.map_err(|status| {
                KatanaRuntimeError::ContainerdApi(format!("start task {id}: {status}"))
            })?;
            let started_at_unix = unix_seconds(SystemTime::now());
            if let Some(staging) = staging {
                staging.commit();
            }
            // Both runtimes have established the bind or copied the file into the guest.
            drop(hosts_dir);
            drop(keepers);
            info!(container_id = id, "containerd task started");
            Ok(Some(StartedTask {
                pid,
                uses_kata: runtime == crate::containerd::KATA_RUNTIME,
                started_at_unix,
            }))
        })
        .await
        .map_err(|_| KatanaRuntimeError::VmStart {
            vm_id: id.to_string(),
            reason: format!(
                "containerd task launch timed out after {}ms",
                launch_timeout.as_millis()
            ),
        })?
    }

    async fn record_running(
        &self,
        workload: &Arc<Workload>,
        ctd: &Arc<ContainerdClient>,
        pid: u32,
        fresh_start: Option<StartedTask>,
    ) {
        let mut vm = workload.vm.lock().await;
        if vm.deleting || self.is_draining() {
            return;
        }
        if let Some(guard) = vm.cgroup_guard.as_mut() {
            guard.disarm();
        }
        if let Some(task) = fresh_start {
            vm.vsock_cid = None;
            vm.started_at_unix = task.started_at_unix;
            vm.uses_kata = Some(task.uses_kata);
            if let Err(error) = Self::persist(&self.state_dir, &vm) {
                warn!(vm_id = %vm.id, %error, "could not persist workload start metadata");
            }
        }
        let started_at = Instant::now();
        vm.state = VmState::Running { pid, started_at };
        let _ = self.event_tx.send(VmEvent::Started {
            vm_id: vm.id.clone(),
            tenant: vm.tenant.clone(),
            workload: vm.workload_name.clone(),
            pid,
        });

        tokio::spawn(Self::supervise(
            Arc::clone(workload),
            Arc::clone(ctd),
            self.event_tx.clone(),
            vm.id.clone(),
            started_at,
            self.state_dir.clone(),
        ));
        info!(vm_id = %vm.id, tenant = %vm.tenant, workload = %vm.workload_name, "workload running");
        drop(vm);
        self.refresh_sandbox_meta(workload).await;
    }

    /// Stop and remove a workload. Mark deletion before waiting on a launch,
    /// so an in-flight pull can be canceled and reconcilers leave it alone.
    pub async fn delete_workload(&self, id: &str) -> Result<()> {
        let workload = self.workload(id).await?;
        {
            let mut vm = workload.vm.lock().await;
            self.require_accepting_workloads()?;
            if !vm.deleting {
                vm.deleting = true;
                if let Err(error) = Self::persist(&self.state_dir, &vm) {
                    vm.deleting = false;
                    return Err(error);
                }
                vm.state = VmState::Stopping;
                vm.clear_runtime_metadata();
            }
        }
        workload.cancel_pull.notify_one();

        let _operation = workload.operation.lock().await;
        self.finish_delete(&workload, id, None).await
    }

    async fn finish_delete(
        &self,
        workload: &Workload,
        id: &str,
        host_grace: Option<Duration>,
    ) -> Result<()> {
        if matches!(workload.vm.lock().await.state, VmState::Stopped) {
            return Ok(());
        }
        self.stop_workload_resources(workload, id, host_grace)
            .await?;

        workload.task_output.remove_log().await?;
        let tenant = {
            let mut vm = workload.vm.lock().await;
            match fs::remove_file(self.state_dir.join(format!("{id}.json"))) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
            fs::File::open(&self.state_dir)?.sync_all()?;
            vm.state = VmState::Stopped;
            vm.tenant.clone()
        };
        self.vms.write().await.remove(id);
        workload.deleted.send_replace(true);

        let _ = self.event_tx.send(VmEvent::Stopped {
            vm_id: id.to_string(),
            tenant,
            exit_code: Some(0),
        });
        info!(vm_id = id, "workload deleted");
        Ok(())
    }

    async fn stop_workload_resources(
        &self,
        workload: &Workload,
        id: &str,
        host_grace: Option<Duration>,
    ) -> Result<()> {
        let (attempted, network_attempted, mounts, has_secrets) = {
            let vm = workload.vm.lock().await;
            (
                vm.launch_attempted,
                vm.network_attempted,
                vm.volume_mounts.clone(),
                !vm.secrets.is_empty(),
            )
        };
        if attempted {
            let ctd = self.containerd_client().await?;
            remove_containerd_resources(&ctd, workload, id, host_grace).await?;
        }
        if has_secrets {
            crate::secrets::cleanup(workload_uuid(id)?)?;
        }

        if attempted {
            workload.vm.lock().await.cleanup_cgroup()?;
        }
        if network_attempted {
            network::clean_up(workload_uuid(id)?)?;
        }
        for mount in mounts {
            match self.storage.detach_volume(&mount.volume_id, id).await {
                Ok(()) | Err(StorageError::VolumeNotFound { .. }) => {}
                Err(error) => return Err(error.into()),
            }
        }

        Ok(())
    }

    /// Drain all tasks before PID 1 stops containerd. Workload definitions and
    /// logs are retained, so the next boot reconciles the same IDs and mounts.
    pub async fn drain(self: &Arc<Self>, grace: Duration) -> Result<()> {
        let _drain = self.drain_lock.lock().await;
        self.draining.store(true, Ordering::Release);
        let _storage = self.storage_mutations.write().await;
        let workloads: Vec<_> = self
            .vms
            .read()
            .await
            .iter()
            .map(|(id, workload)| (id.clone(), Arc::clone(workload)))
            .collect();
        let mut tasks = tokio::task::JoinSet::new();
        for (id, workload) in workloads {
            workload.cancel_pull.notify_one();
            let runtime = Arc::clone(self);
            tasks.spawn(async move {
                let _operation = workload.operation.lock().await;
                let deleting = {
                    let mut vm = workload.vm.lock().await;
                    if matches!(vm.state, VmState::Stopped) {
                        return Ok(());
                    }
                    vm.state = VmState::Stopping;
                    vm.deleting
                };
                if deleting {
                    return runtime.finish_delete(&workload, &id, Some(grace)).await;
                }
                runtime
                    .stop_workload_resources(&workload, &id, Some(grace))
                    .await?;
                let mut vm = workload.vm.lock().await;
                vm.clear_runtime_metadata();
                vm.block_devices.clear();
                vm.launch_attempted = false;
                vm.network_attempted = false;
                Self::persist(&runtime.state_dir, &vm)?;
                vm.state = VmState::Stopped;
                info!(vm_id = id, "workload stopped for host shutdown");
                Result::Ok(())
            });
        }
        let mut failure = None;
        while let Some(result) = tasks.join_next().await {
            let result = result
                .map_err(io::Error::other)
                .and_then(|result| result.map_err(io::Error::other));
            if let Err(error) = result {
                warn!(%error, "workload drain failed");
                failure.get_or_insert(error);
            }
        }
        if let Some(error) = failure {
            return Err(error.into());
        }
        self.storage.close_unattached_volumes().await?;
        info!("all workloads drained and volumes closed");
        Ok(())
    }

    /// List all workloads, optionally filtered by tenant.
    pub async fn list_workloads(&self, tenant: Option<&str>) -> Vec<WorkloadSummary> {
        let workloads: Vec<_> = self.vms.read().await.values().cloned().collect();
        let mut summaries = Vec::with_capacity(workloads.len());
        for workload in workloads {
            if let Some(tenant) = tenant {
                if workload.vm.lock().await.tenant != tenant {
                    continue;
                }
            }
            self.refresh_sandbox_meta(&workload).await;
            let vm = workload.vm.lock().await;
            summaries.push(Self::summary(&vm));
        }
        summaries
    }

    pub async fn get_workload(&self, id: &str) -> Result<WorkloadSummary> {
        let workload = self.workload(id).await?;
        self.refresh_sandbox_meta(&workload).await;
        let vm = workload.vm.lock().await;
        Ok(Self::summary(&vm))
    }

    pub async fn workload_log(
        &self,
        id: &str,
    ) -> Result<(PathBuf, tokio::sync::watch::Receiver<bool>)> {
        let workload = self.workload(id).await?;
        Ok((
            workload.task_output.log_path().to_owned(),
            workload.deleted.subscribe(),
        ))
    }

    async fn refresh_sandbox_meta(&self, workload: &Workload) {
        let (id, pid, generation) = {
            let vm = workload.vm.lock().await;
            let VmState::Running { pid, started_at } = vm.state else {
                return;
            };
            if vm.uses_kata == Some(false)
                || (vm.vsock_cid.is_some() && vm.started_at_unix.is_some())
            {
                return;
            }
            (vm.id.clone(), pid, started_at)
        };

        let mut last_probe = workload.sandbox_probe.lock().await;
        if last_probe.is_some_and(|(sampled_generation, sampled_at)| {
            sampled_generation == generation && sampled_at.elapsed() < SANDBOX_METADATA_RETRY
        }) {
            return;
        }
        *last_probe = Some((generation, Instant::now()));

        let meta =
            tokio::task::spawn_blocking(move || read_kata_sandbox_meta(&id, Some(pid))).await;
        let Ok(meta) = meta else {
            return;
        };

        let mut vm = workload.vm.lock().await;
        if !matches!(vm.state, VmState::Running { started_at, .. } if started_at == generation) {
            return;
        }
        let cid = vm.vsock_cid.or(meta.vsock_cid);
        let started_at_unix = vm.started_at_unix.or(meta.started_at_unix);
        if (cid, started_at_unix) != (vm.vsock_cid, vm.started_at_unix) {
            vm.vsock_cid = cid;
            vm.started_at_unix = started_at_unix;
            if let Err(error) = Self::persist(&self.state_dir, &vm) {
                warn!(vm_id = %vm.id, %error, "could not persist Kata sandbox metadata");
            }
        }
    }

    fn summary(vm: &MicroVm) -> WorkloadSummary {
        let running = matches!(vm.state, VmState::Running { .. });
        WorkloadSummary {
            vm_id: vm.id.clone(),
            tenant: vm.tenant.clone(),
            workload_name: vm.workload_name.clone(),
            image: vm.image.clone(),
            state: vm.state.to_string(),
            vcpus: vm.vcpus,
            memory_mb: vm.memory_mb_max,
            ip: vm
                .network
                .filter(|_| running)
                .map(|network| network.ip.to_string())
                .unwrap_or_default(),
            ports: vm.ports.iter().map(ToString::to_string).collect(),
            vsock_cid: vm.vsock_cid.filter(|_| running),
            started_at_unix: vm.started_at_unix.filter(|_| running),
            volume_ids: vm
                .volume_mounts
                .iter()
                .map(|mount| mount.volume_id.clone())
                .collect(),
        }
    }

    pub async fn workload_stats(&self, id: &str) -> Result<WorkloadStats> {
        let workload = self.workload(id).await?;
        let (pid, cgroup_path, memory_mb) = {
            let vm = workload.vm.lock().await;
            let VmState::Running { pid, .. } = vm.state else {
                return Err(KatanaRuntimeError::WorkloadNotRunning(id.to_owned()));
            };
            (pid, vm.cgroup_path.clone(), vm.memory_mb_max)
        };
        let uuid = workload_uuid(id)?;
        Ok(tokio::task::spawn_blocking(move || {
            crate::stats::read(
                pid,
                &cgroup_path,
                &uuid.to_string(),
                memory_mb,
                &network::interface_path(uuid),
            )
        })
        .await
        .map_err(io::Error::other)??)
    }

    pub fn subscribe(&self) -> broadcast::Receiver<VmEvent> {
        self.event_tx.subscribe()
    }

    pub async fn exec_workload(
        &self,
        id: &str,
        command: &[String],
    ) -> Result<crate::containerd::TaskExec> {
        if command.first().is_none_or(String::is_empty) {
            return Err(KatanaRuntimeError::InvalidWorkload(
                "exec requires a command".into(),
            ));
        }
        self.require_accepting_workloads()?;
        let workload = self.workload(id).await?;
        workload.vm.lock().await.require_running_for_exec()?;
        self.containerd_client().await?.exec_task(id, command).await
    }

    async fn supervise(
        workload: Arc<Workload>,
        ctd: Arc<ContainerdClient>,
        events: broadcast::Sender<VmEvent>,
        id: String,
        generation: Instant,
        state_dir: PathBuf,
    ) {
        loop {
            tokio::time::sleep(Duration::from_secs(5)).await;
            let status = ctd.task_status(&id).await;
            let mut vm = workload.vm.lock().await;
            if !matches!(vm.state, VmState::Running { started_at, .. } if started_at == generation)
            {
                return;
            }
            match status {
                Ok(TaskStatus::Stopped) => {
                    if !vm.secrets.is_empty() {
                        if let Err(error) =
                            workload_uuid(&id).and_then(|uuid| Ok(crate::secrets::cleanup(uuid)?))
                        {
                            warn!(vm_id = id, %error, "could not clear stopped workload secrets");
                        }
                    }
                    let reason = "containerd task stopped unexpectedly".to_string();
                    vm.state = VmState::Failed(reason.clone());
                    vm.clear_runtime_metadata();
                    if let Err(error) = Self::persist(&state_dir, &vm) {
                        warn!(vm_id = id, %error, "could not clear stopped workload metadata on disk");
                    }
                    let _ = events.send(VmEvent::Failed {
                        vm_id: id,
                        tenant: vm.tenant.clone(),
                        reason,
                    });
                    return;
                }
                Err(error) => warn!(vm_id = %id, %error, "containerd task status check failed"),
                _ => {}
            }
        }
    }
}

fn workload_spec_matches(
    vm: &MicroVm,
    desired: &CreateWorkloadRequest,
    mounts: &[VolumeMount],
    ports: &[katana_common::workload_ports::PublishedPort],
    (min_memory, max_memory): (u32, u32),
    default_vcpus: u32,
) -> bool {
    let resources = desired.resources.as_ref();
    let vcpus = resources.map_or(0, |r| r.vcpus);
    let vcpus = if vcpus == 0 { default_vcpus } else { vcpus };
    let tier = match desired.tier {
        1 => WorkloadTier::Burstable,
        2 => WorkloadTier::BestEffort,
        _ => WorkloadTier::Guaranteed,
    };
    let capabilities_match = desired.capabilities.as_ref().map_or_else(
        || vm.capabilities.add.is_empty() && vm.capabilities.drop.is_empty(),
        |caps| vm.capabilities.add == caps.add && vm.capabilities.drop == caps.drop,
    );

    vm.image == desired.image
        && vm.command == desired.command
        && vm.args == desired.args
        && vm.env.len() == desired.env.len()
        && vm
            .env
            .iter()
            .all(|(key, value)| desired.env.get(key) == Some(value))
        && vm.user == desired.user
        && capabilities_match
        && vm.tier == tier
        && vm.vcpus == vcpus
        && vm.memory_mb_min == min_memory
        && vm.memory_mb_max == max_memory
        && vm.hugepages == resources.is_some_and(|r| r.hugepages)
        && vm.balloon == resources.is_some_and(|r| r.balloon)
        && vm.secrets == desired.secrets
        && vm.volume_mounts == mounts
        && vm.ports.len() == ports.len()
        && ports.iter().all(|port| vm.ports.contains(port))
}

pub(crate) fn workload_uuid(id: &str) -> Result<Uuid> {
    Uuid::parse_str(id).map_err(|error| KatanaRuntimeError::Serialization(error.to_string()))
}

#[cfg(test)]
mod tests;
