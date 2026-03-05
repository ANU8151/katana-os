use thiserror::Error;

/// Unified error type for the IronKata system.
#[derive(Debug, Error)]
pub enum IronKataError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),

    #[error("configuration error: {message}")]
    Config { message: String },

    #[error("tenant error: {message}")]
    Tenant { message: String },

    #[error("runtime error: {message}")]
    Runtime { message: String },

    #[error("storage error: {message}")]
    Storage { message: String },

    #[error("network error: {message}")]
    Network { message: String },

    #[error("scheduler error: {message}")]
    Scheduler { message: String },

    #[error("crypto error: {message}")]
    Crypto { message: String },

    #[error("gateway error: {message}")]
    Gateway { message: String },

    #[error("api error: {message}")]
    Api { message: String },

    #[error("not found: {resource} with id {id}")]
    NotFound { resource: String, id: String },

    #[error("permission denied: {reason}")]
    PermissionDenied { reason: String },

    #[error("serialization error: {0}")]
    Serialization(#[from] serde_yaml::Error),
}

pub type Result<T> = std::result::Result<T, IronKataError>;
