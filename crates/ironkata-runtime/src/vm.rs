use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use tokio::sync::RwLock;
use tracing::{error, info, warn};

use crate::error::{IronKataRuntimeError, Result};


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
            Self::Running { .. } => write!(f, "Running"),
            Self::Stopping => write!(f, "Stopping"),
            Self::Stopped => write!(f, "Stopped"),
            Self::Failed(_) => write!(f, "Failed"),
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
    pub containerd_task_id: Option<String>,
    pub netns_path: PathBuf,
    pub cgroup_path: PathBuf,
    pub block_devices: Vec<BlockDevice>,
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

    pub fn setup_cgroup(&self) -> Result<CgroupGuard> {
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

    pub fn cleanup_cgroup(&mut self) {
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

    pub async fn transition_failed(&self, reason: &str) {
        error!(vm_id = %self.id, reason, "microVM failed");
        let mut s = self.state.write().await;
        *s = VmState::Failed(reason.to_string());
    }
}
