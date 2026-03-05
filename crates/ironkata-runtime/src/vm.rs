use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use tokio::process::Child;
use tokio::sync::RwLock;
use tracing::{error, info, warn};

use crate::config::DragonballConfig;
use crate::error::{IronKataRuntimeError, Result};
use crate::{shim, virtiofsd};


// ── Types ────────────────────────────────────────────────────────────────────

/// Runtime state of a microVM.
#[derive(Debug, Clone)]
pub enum VmState {
    Creating,
    Starting,
    Running { pid: u32, started_at: Instant },
    Stopping,
    Stopped,
    Failed(String),
}

impl std::fmt::Display for VmState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Creating => write!(f, "Creating"),
            Self::Starting => write!(f, "Starting"),
            Self::Running { pid, .. } => write!(f, "Running(pid={pid})"),
            Self::Stopping => write!(f, "Stopping"),
            Self::Stopped => write!(f, "Stopped"),
            Self::Failed(r) => write!(f, "Failed({r})"),
        }
    }
}

// Re-export from ironkata-common for backwards compatibility.
pub use ironkata_common::WorkloadTier;

/// Extension trait for WorkloadTier providing cgroup cpu.weight values.
pub trait WorkloadTierExt {
    fn cpu_weight(self) -> u32;
}

impl WorkloadTierExt for WorkloadTier {
    /// CPU shares for cgroup cpu.weight (1–10000, default 100).
    fn cpu_weight(self) -> u32 {
        match self {
            WorkloadTier::Guaranteed => 10000,
            WorkloadTier::Burstable => 5000,
            WorkloadTier::BestEffort => 100,
        }
    }
}

/// A block device to attach to the microVM.
#[derive(Debug, Clone)]
pub struct BlockDevice {
    pub path: PathBuf,
    pub read_only: bool,
    pub serial: String,
}

// ── CgroupGuard ──────────────────────────────────────────────────────────────

/// RAII guard that cleans up the cgroup directory on drop.
pub struct CgroupGuard {
    path: PathBuf,
    disarmed: bool,
}

impl CgroupGuard {
    fn new(path: PathBuf) -> Self {
        Self {
            path,
            disarmed: false,
        }
    }

    /// Disarm the guard — cgroup will NOT be cleaned up on drop.
    pub fn disarm(&mut self) {
        self.disarmed = true;
    }
}

impl Drop for CgroupGuard {
    fn drop(&mut self) {
        if !self.disarmed && self.path.exists() {
            if let Err(e) = std::fs::remove_dir_all(&self.path) {
                tracing::warn!(path = ?self.path, error = %e, "cgroup cleanup failed on drop");
            }
        }
    }
}

// ── MicroVm ─────────────────────────────────────────────────────────────────

/// Represents a single Dragonball microVM backing one workload.
pub struct MicroVm {
    pub id: String,
    pub tenant: String,
    pub workload_name: String,
    pub state: Arc<RwLock<VmState>>,
    pub vcpus: u32,
    pub memory_mb_min: u32,
    pub memory_mb_max: u32,
    pub hugepages: bool,
    pub balloon: bool,
    pub tier: WorkloadTier,
    pub vsock_cid: u32,
    pub image: String,
    pub command: Vec<String>,
    pub env: Vec<(String, String)>,
    pub virtiofsd_handle: Option<Child>,
    pub shim_handle: Option<Child>,
    pub rootfs_path: PathBuf,
    pub block_devices: Vec<BlockDevice>,
    pub netns_path: PathBuf,
    pub cgroup_path: PathBuf,
    pub(crate) cgroup_guard: Option<CgroupGuard>,
}

impl MicroVm {
    pub fn vm_id(&self) -> &str {
        &self.id
    }

    pub async fn state(&self) -> VmState {
        self.state.read().await.clone()
    }

    pub fn vsock_cid(&self) -> u32 {
        self.vsock_cid
    }

    /// Bundle directory for this VM's OCI spec.
    fn bundle_dir(&self) -> PathBuf {
        PathBuf::from(format!("/run/ironkata/bundles/{}", self.id))
    }

    /// Start the microVM through the full Kata lifecycle.
    pub async fn start(&mut self, cfg: &DragonballConfig) -> Result<()> {
        {
            let mut s = self.state.write().await;
            *s = VmState::Starting;
        }

        // 1. Setup cgroup hierarchy.
        let cgroup_guard = self.setup_cgroup()?;
        self.cgroup_guard = Some(cgroup_guard);

        // 2. Create bundle directory.
        let bundle = self.bundle_dir();
        ensure_dir(&bundle)?;

        // 3. Spawn virtiofsd for rootfs sharing.
        let vfs_sock = virtiofsd::socket_path(&self.id);
        match virtiofsd::spawn(&vfs_sock, &self.rootfs_path, cfg).await {
            Ok(child) => {
                self.virtiofsd_handle = Some(child);
            }
            Err(e) => {
                let reason = format!("virtiofsd: {e}");
                self.transition_failed(&reason).await;
                return Err(e);
            }
        }

        // 4. Write OCI spec for kata.
        if let Err(e) = shim::write_oci_spec(self, &bundle, cfg) {
            let reason = format!("oci spec: {e}");
            self.cleanup_virtiofsd().await;
            self.transition_failed(&reason).await;
            return Err(e);
        }

        // 5. Invoke containerd-shim-kata-v2.
        match shim::invoke_shim(self, &bundle, cfg).await {
            Ok(child) => {
                let pid = child.id().unwrap_or(0);
                self.shim_handle = Some(child);

                info!(
                    vm_id = %self.id,
                    pid,
                    vsock_cid = self.vsock_cid,
                    "shim started"
                );

                // 6. Wait for kata-agent to become responsive.
                if let Err(e) = self.wait_for_agent(cfg.agent_sock_timeout_ms).await {
                    warn!(vm_id = %self.id, error = %e, "agent not responsive, continuing");
                    // Not fatal — agent may start after kernel boot completes.
                }

                // 7. Transition to Running.
                {
                    let mut s = self.state.write().await;
                    *s = VmState::Running {
                        pid,
                        started_at: Instant::now(),
                    };
                }

                // Disarm cgroup guard — cgroup is now owned by the running VM.
                if let Some(ref mut guard) = self.cgroup_guard {
                    guard.disarm();
                }

                info!(vm_id = %self.id, pid, "microVM running");
                Ok(())
            }
            Err(e) => {
                let reason = format!("shim: {e}");
                self.cleanup_virtiofsd().await;
                self.transition_failed(&reason).await;
                Err(e)
            }
        }
    }

    /// Stop the microVM gracefully, then force-kill if necessary.
    pub async fn stop(&mut self) -> Result<()> {
        {
            let mut s = self.state.write().await;
            *s = VmState::Stopping;
        }

        info!(vm_id = %self.id, "stopping microVM");

        // 1. Try graceful shutdown via kata-agent.
        let agent_result = crate::agent::AgentClient::connect(self.vsock_cid).await;
        if let Ok(client) = agent_result {
            let _ = client.shutdown().await;
        }

        // 2. Wait up to 5s for shim to exit.
        if let Some(ref mut child) = self.shim_handle {
            let wait_result = tokio::time::timeout(
                std::time::Duration::from_secs(5),
                child.wait(),
            )
            .await;

            match wait_result {
                Ok(Ok(status)) => {
                    info!(vm_id = %self.id, ?status, "shim exited cleanly");
                }
                _ => {
                    // 3. SIGKILL if still running.
                    warn!(vm_id = %self.id, "shim did not exit, sending SIGKILL");
                    let _ = child.kill().await;
                }
            }
        }
        self.shim_handle = None;

        // 4. Cleanup virtiofsd.
        self.cleanup_virtiofsd().await;

        // 5. Cleanup cgroup.
        self.cleanup_cgroup();

        // 6. Cleanup bundle directory.
        let bundle = self.bundle_dir();
        if bundle.exists() {
            let _ = tokio::fs::remove_dir_all(&bundle).await;
        }

        // 7. Cleanup virtiofsd socket.
        let sock = virtiofsd::socket_path(&self.id);
        let _ = tokio::fs::remove_file(&sock).await;

        {
            let mut s = self.state.write().await;
            *s = VmState::Stopped;
        }

        info!(vm_id = %self.id, "microVM stopped");
        Ok(())
    }

    /// Wait for kata-agent inside the VM to respond to a ping.
    pub async fn wait_for_agent(&self, timeout_ms: u64) -> Result<()> {
        let deadline = Instant::now() + std::time::Duration::from_millis(timeout_ms);

        loop {
            if Instant::now() >= deadline {
                return Err(IronKataRuntimeError::AgentTimeout {
                    vm_id: self.id.clone(),
                    elapsed_ms: timeout_ms,
                });
            }

            match crate::agent::AgentClient::connect(self.vsock_cid).await {
                Ok(client) => {
                    if client.ping().await.is_ok() {
                        info!(vm_id = %self.id, "kata-agent responsive");
                        return Ok(());
                    }
                }
                Err(_) => {}
            }

            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
    }

    // ── Internal helpers ─────────────────────────────────────────────────

    fn setup_cgroup(&self) -> Result<CgroupGuard> {
        let path = &self.cgroup_path;

        std::fs::create_dir_all(path).map_err(|e| {
            IronKataRuntimeError::CgroupSetup(format!("mkdir {}: {e}", path.display()))
        })?;

        // Set CPU weight based on tier.
        let weight_path = path.join("cpu.weight");
        let _ = std::fs::write(&weight_path, self.tier.cpu_weight().to_string());

        // Set memory limit.
        let mem_max_path = path.join("memory.max");
        let mem_bytes = (self.memory_mb_max as u64) * 1024 * 1024;
        let _ = std::fs::write(&mem_max_path, mem_bytes.to_string());

        // Set memory.min for guaranteed tier.
        if self.tier == WorkloadTier::Guaranteed {
            let mem_min_path = path.join("memory.min");
            let min_bytes = (self.memory_mb_min as u64) * 1024 * 1024;
            let _ = std::fs::write(&mem_min_path, min_bytes.to_string());
        }

        info!(
            vm_id = %self.id,
            cgroup = ?path,
            tier = ?self.tier,
            "cgroup configured"
        );

        Ok(CgroupGuard::new(path.clone()))
    }

    async fn cleanup_virtiofsd(&mut self) {
        if let Some(ref mut child) = self.virtiofsd_handle {
            let _ = child.kill().await;
            let _ = child.wait().await;
        }
        self.virtiofsd_handle = None;
    }

    fn cleanup_cgroup(&mut self) {
        if self.cgroup_path.exists() {
            if let Err(e) = std::fs::remove_dir_all(&self.cgroup_path) {
                warn!(
                    vm_id = %self.id,
                    path = ?self.cgroup_path,
                    error = %e,
                    "cgroup cleanup failed"
                );
            }
        }
        // Drop the guard if it exists.
        self.cgroup_guard = None;
    }

    async fn transition_failed(&self, reason: &str) {
        error!(vm_id = %self.id, reason, "microVM failed");
        let mut s = self.state.write().await;
        *s = VmState::Failed(reason.to_string());
    }
}

/// Ensure a directory exists with 0o700 permissions.
fn ensure_dir(path: &std::path::Path) -> Result<()> {
    std::fs::create_dir_all(path)?;
    // Set permissions to 0o700.
    let perms = std::fs::Permissions::from(std::os::unix::fs::PermissionsExt::from_mode(0o700));
    std::fs::set_permissions(path, perms)?;
    Ok(())
}
