use thiserror::Error;

/// Tenant engine error type.
#[derive(Debug, Error)]
pub enum TenantError {
    #[error("tenant not found: {id}")]
    NotFound { id: String },

    #[error("tenant already exists: {name}")]
    AlreadyExists { name: String },

    #[error("namespace error: {message}")]
    Namespace { message: String },

    #[error("network error: {message}")]
    Network { message: String },

    #[error("PKI error: {message}")]
    Pki { message: String },

    #[error("isolation error: {message}")]
    Isolation { message: String },

    #[error("store error: {message}")]
    Store { message: String },

    #[error("resource limit exceeded: {message}")]
    ResourceLimit { message: String },

    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
}

pub type TenantResult<T> = std::result::Result<T, TenantError>;
