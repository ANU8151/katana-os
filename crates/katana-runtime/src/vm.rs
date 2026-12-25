use std::path::PathBuf;
use std::time::Instant;

use oci_spec::runtime::User;
use serde::{Deserialize, Serialize};
use tracing::info;

use crate::error::{KatanaRuntimeError, Result};
use crate::identity::CapabilityChanges;
use crate::network::WorkloadNetwork;
use katana_common::workload_ports::PublishedPort;

// ── Types ────────────────────────────────────────────────────────────────────

/// Runtime state of a microVM.
#[derive(Debug, Clone, Default)]
pub enum VmState {
    #[default]
    Pending,
    Pulling,
    Starting,
    Running {
        pid: u32,
        started_at: Instant,
    },
    Stopping,
    Stopped,
    Failed(String),
}

impl std::fmt::Display for VmState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Pending => write!(f, "Pending"),
            Self::Pulling => write!(f, "Pulling"),
            Self::Starting => write!(f, "Starting"),
            Self::Running { .. } => write!(f, "Running"),
            Self::Stopping => write!(f, "Stopping"),
            Self::Stopped => write!(f, "Stopped"),
            Self::Failed(_) => write!(f, "Failed"),
        }
    }
}

// Re-export from katana-common for backwards compatibility.
pub use katana_common::WorkloadTier;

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
    pub guest_path: PathBuf,
    pub read_only: bool,
    pub serial: String,
}

impl BlockDevice {
    pub(crate) fn needs_filesystem_owner(&self, user: &User) -> bool {
        (user.uid() != 0 || user.gid() != 0)
            && !self.read_only
            && is_filesystem_mount(&self.guest_path)
    }
}

pub(crate) fn is_filesystem_mount(path: &std::path::Path) -> bool {
    !path.as_os_str().is_empty() && !path.starts_with("/dev")
}

/// A requested mount persisted with the workload before the device is opened.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VolumeMount {
    pub volume_id: String,
    pub guest_path: PathBuf,
    pub read_only: bool,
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
        if !self.disarmed {
            if let Err(e) = katana_common::cgroup::remove_workload(&self.path) {
                tracing::warn!(path = ?self.path, error = %e, "cgroup cleanup failed on drop");
            }
        }
    }
}

// ── MicroVm ─────────────────────────────────────────────────────────────────

/// Represents a single Dragonball microVM backing one workload.
#[derive(Serialize, Deserialize)]
pub struct MicroVm {
    pub id: String,
    pub tenant: String,
    pub workload_name: String,
    #[serde(skip)]
    pub state: VmState,
    pub vcpus: u32,
    pub memory_mb_min: u32,
    pub memory_mb_max: u32,
    pub hugepages: bool,
    pub balloon: bool,
    pub tier: WorkloadTier,
    // Older workload records used vsock_cid for a locally allocated number
    // that was never configured in Kata. Keep it distinct from the guest CID.
    #[serde(default, rename = "kata_vsock_cid")]
    pub vsock_cid: Option<u32>,
    #[serde(default)]
    pub started_at_unix: Option<i64>,
    #[serde(default)]
    pub(crate) uses_kata: Option<bool>,
    pub image: String,
    pub command: Vec<String>,
    #[serde(default)]
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    #[serde(default)]
    pub(crate) user: String,
    #[serde(default)]
    pub(crate) capabilities: CapabilityChanges,
    pub(crate) launch_attempted: bool,
    pub(crate) deleting: bool,
    pub netns_path: PathBuf,
    #[serde(default)]
    pub(crate) network: Option<WorkloadNetwork>,
    #[serde(default)]
    pub(crate) ports: Vec<PublishedPort>,
    // Separates ownership of the workload namespace from legacy launch state.
    #[serde(default)]
    pub(crate) network_attempted: bool,
    pub cgroup_path: PathBuf,
    pub(crate) volume_mounts: Vec<VolumeMount>,
    #[serde(default)]
    pub(crate) secrets: Vec<katana_proto::workload::SecretMount>,
    #[serde(default)]
    pub(crate) secret_versions: Vec<String>,
    #[serde(skip)]
    pub block_devices: Vec<BlockDevice>,
    #[serde(skip)]
    pub(crate) cgroup_guard: Option<CgroupGuard>,
}

impl MicroVm {
    pub(crate) fn require_running_for_exec(&self) -> Result<()> {
        let state = match self.state {
            VmState::Running { .. } if !self.deleting => return Ok(()),
            VmState::Running { .. } => "Stopping".to_owned(),
            VmState::Starting => "Creating".to_owned(),
            ref state => state.to_string(),
        };
        Err(KatanaRuntimeError::ExecNotRunning {
            name: self.workload_name.clone(),
            state,
        })
    }

    pub fn vm_id(&self) -> &str {
        &self.id
    }

    pub fn vsock_cid(&self) -> Option<u32> {
        self.vsock_cid
    }

    pub(crate) fn clear_runtime_metadata(&mut self) {
        self.vsock_cid = None;
        self.started_at_unix = None;
        self.uses_kata = None;
    }

    /// Wait for kata-agent inside the VM to respond to a ping.
    pub async fn wait_for_agent(&self, timeout_ms: u64) -> Result<()> {
        let cid = self.vsock_cid.ok_or_else(|| {
            KatanaRuntimeError::ContainerdApi(format!(
                "guest VSOCK CID unavailable for {}",
                self.id
            ))
        })?;
        let deadline = Instant::now() + std::time::Duration::from_millis(timeout_ms);

        loop {
            if Instant::now() >= deadline {
                return Err(KatanaRuntimeError::AgentTimeout {
                    vm_id: self.id.clone(),
                    elapsed_ms: timeout_ms,
                });
            }

            if let Ok(client) = crate::agent::AgentClient::connect(cid).await {
                if client.ping().await.is_ok() {
                    info!(vm_id = %self.id, "kata-agent responsive");
                    return Ok(());
                }
            }

            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
    }

    // ── Internal helpers ─────────────────────────────────────────────────

    pub fn setup_cgroup(&self) -> Result<CgroupGuard> {
        let path = &self.cgroup_path;

        let configure = || -> std::io::Result<CgroupGuard> {
            let root = std::path::Path::new("/sys/fs/cgroup");
            let parents: Vec<_> = path
                .ancestors()
                .skip(1)
                .take_while(|parent| parent.starts_with(root))
                .collect();
            for parent in parents.into_iter().rev() {
                std::fs::create_dir_all(parent)?;
                std::fs::write(parent.join("cgroup.subtree_control"), "+cpu +memory +io")?;
            }
            std::fs::create_dir_all(path)?;
            let guard = CgroupGuard::new(path.clone());
            std::fs::write(path.join("cpu.weight"), self.tier.cpu_weight().to_string())?;
            let mem_bytes = u64::from(self.memory_mb_max) * 1024 * 1024;
            std::fs::write(path.join("memory.max"), mem_bytes.to_string())?;
            if self.tier == WorkloadTier::Guaranteed {
                let min_bytes = u64::from(self.memory_mb_min) * 1024 * 1024;
                std::fs::write(path.join("memory.min"), min_bytes.to_string())?;
            }
            Ok(guard)
        };
        let guard = configure().map_err(|error| {
            KatanaRuntimeError::CgroupSetup(format!("{}: {error}", path.display()))
        })?;

        info!(
            vm_id = %self.id,
            cgroup = ?path,
            tier = ?self.tier,
            "cgroup configured"
        );

        Ok(guard)
    }

    pub fn cleanup_cgroup(&mut self) -> Result<()> {
        katana_common::cgroup::remove_workload(&self.cgroup_path).map_err(|error| {
            KatanaRuntimeError::VmStop {
                vm_id: self.id.clone(),
                reason: format!("remove cgroup {}: {error}", self.cgroup_path.display()),
            }
        })?;
        if let Some(guard) = self.cgroup_guard.as_mut() {
            guard.disarm();
        }
        self.cgroup_guard = None;
        Ok(())
    }
}
