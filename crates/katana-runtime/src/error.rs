use thiserror::Error;

#[derive(Debug, Error)]
pub enum KatanaRuntimeError {
    #[error(transparent)]
    Secret(#[from] katana_secrets::error::SecretsError),

    #[error("containerd connection failed: {0}")]
    ContainerdConnect(String),

    #[error("containerd API error: {0}")]
    ContainerdApi(String),

    #[error("VM {vm_id} failed to start: {reason}")]
    VmStart { vm_id: String, reason: String },

    #[error("VM {vm_id} failed to stop: {reason}")]
    VmStop { vm_id: String, reason: String },

    #[error("workload {0} not found")]
    WorkloadNotFound(String),

    #[error("workload {0} is not running")]
    WorkloadNotRunning(String),

    #[error("host shutdown is in progress")]
    ShuttingDown,

    #[error(
        "workload '{name}' is in '{state}' state; wait until 'Running' before executing commands"
    )]
    ExecNotRunning { name: String, state: String },

    #[error("workload {tenant}/{name} already exists")]
    WorkloadExists { tenant: String, name: String },

    #[error("invalid workload spec: {0}")]
    InvalidWorkload(String),

    #[error("workload networking: {0}")]
    Network(String),

    #[error(transparent)]
    Tenant(#[from] katana_tenant::TenantError),

    #[error("host port {0} is already published")]
    PortInUse(String),

    #[error("kata-agent timeout for VM {vm_id} after {elapsed_ms}ms")]
    AgentTimeout { vm_id: String, elapsed_ms: u64 },

    #[error("virtiofsd spawn failed: {0}")]
    VirtiofsdSpawn(String),

    #[error("cgroup setup failed: {0}")]
    CgroupSetup(String),

    #[error("vsock connect to VM {vm_id} cid={cid} failed")]
    VsockConnect { vm_id: String, cid: u32 },

    #[error("shim not found: {0}")]
    ShimNotFound(String),

    #[error("resource exhausted: requested {requested}, available {available}")]
    ResourceExhausted {
        requested: String,
        available: String,
    },

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("serialization error: {0}")]
    Serialization(String),

    #[error("config error: {0}")]
    Config(String),

    #[error("block device setup failed: {0}")]
    BlockDeviceSetup(String),

    #[error(transparent)]
    Storage(#[from] katana_storage::StorageError),

    #[error("containerd unavailable — is containerd running?")]
    ContainerdUnavailable,
}

pub type Result<T> = std::result::Result<T, KatanaRuntimeError>;
