use std::path::PathBuf;
use thiserror::Error;

/// Scheduler error type.
#[derive(Debug, Error)]
pub enum SchedulerError {
    #[error("cgroup create failed at {path}: {reason}")]
    CgroupCreate { path: PathBuf, reason: String },

    #[error("cgroup write failed at {path}/{key}: {reason}")]
    CgroupWrite {
        path: PathBuf,
        key: String,
        reason: String,
    },

    #[error("cgroup delete failed at {path}: {reason}")]
    CgroupDelete { path: PathBuf, reason: String },

    #[error("resource exhausted: {resource} — requested {requested}, available {available}")]
    ResourceExhausted {
        resource: String,
        requested: String,
        available: String,
    },

    #[error("tenant not found: {0}")]
    TenantNotFound(String),

    #[error("workload not found: {0}")]
    WorkloadNotFound(String),

    #[error("CPU pin failed for workload {workload}, cores {cores:?}: {reason}")]
    CpuPinFailed {
        workload: String,
        cores: Vec<usize>,
        reason: String,
    },

    #[error("admission denied: {reason}")]
    AdmissionDenied { reason: String },
}

pub type Result<T> = std::result::Result<T, SchedulerError>;
