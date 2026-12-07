#![deny(unsafe_code)]

use thiserror::Error;

pub type Result<T> = std::result::Result<T, StorageError>;

#[derive(Debug, Error)]
pub enum StorageError {
    #[error("volume not found: {volume_id}")]
    VolumeNotFound { volume_id: String },

    #[error("volume already exists: {name} (tenant {tenant_id})")]
    VolumeAlreadyExists { tenant_id: String, name: String },

    #[error("invalid volume request: {0}")]
    InvalidVolumeRequest(String),

    #[error("volume {volume_id} is currently attached to {workload_id}")]
    VolumeInUse {
        volume_id: String,
        workload_id: String,
    },

    #[error("snapshot not found: {snapshot_id}")]
    SnapshotNotFound { snapshot_id: String },

    #[error("cryptsetup failed: {0}")]
    CryptsetupFailed(String),

    #[error("dm-snapshot failed: {0}")]
    DmSnapshotFailed(String),

    #[error("virtiofsd failed: {0}")]
    VirtiofsdFailed(String),

    #[error("TPM2 operation failed: {0}")]
    TpmFailed(String),

    #[error("key generation failed: {0}")]
    KeyGenFailed(String),

    #[error("store I/O: {0}")]
    StoreIo(String),

    #[error("serialization: {0}")]
    Serialization(String),

    #[error("invalid state transition: {volume_id} is {current_state}, cannot {action}")]
    InvalidState {
        volume_id: String,
        current_state: String,
        action: String,
    },

    #[error("NAS not found: {nas_id}")]
    NasNotFound { nas_id: String },

    #[error("NAS already exists: {name} (tenant {tenant_id})")]
    NasAlreadyExists { tenant_id: String, name: String },

    #[error("NFS mount failed: {0}")]
    NfsFailed(String),

    #[error("SMB mount failed: {0}")]
    SmbFailed(String),

    #[error("iSCSI operation failed: {0}")]
    IscsiFailed(String),

    #[error("secret not found: {secret_id}")]
    SecretNotFound { secret_id: String },

    #[error("NAS mount failed: {0}")]
    NasMountFailed(String),

    #[error("NAS unmount failed: {0}")]
    NasUnmountFailed(String),

    #[error("STATE partition UUID unavailable — cannot derive state-locked key")]
    StateLockUnavailable,
}

impl From<std::io::Error> for StorageError {
    fn from(e: std::io::Error) -> Self {
        StorageError::StoreIo(e.to_string())
    }
}

impl From<serde_json::Error> for StorageError {
    fn from(e: serde_json::Error) -> Self {
        StorageError::Serialization(e.to_string())
    }
}
