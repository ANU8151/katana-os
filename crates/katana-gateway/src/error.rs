#![allow(unsafe_code)]

use thiserror::Error;

pub type Result<T> = std::result::Result<T, GatewayError>;

#[derive(Debug, Error)]
pub enum GatewayError {
    #[error("eBPF load failed: {0}")]
    EbpfLoad(String),

    #[error("program attach failed: {0}")]
    ProgramAttach(String),

    #[error("BPF map operation failed: {0}")]
    MapError(String),

    #[error("BPF map not found: {0}")]
    MapNotFound(String),

    #[error("BPF map lock poisoned")]
    MapLock,

    #[error("TLS configuration error: {0}")]
    TlsConfig(String),

    #[error("proxy error: {0}")]
    Proxy(String),

    #[error("rule validation failed: {0}")]
    RuleValidation(String),

    #[error("route not found for host {host} tenant {tenant}")]
    RouteNotFound { host: String, tenant: String },

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("configuration error: {0}")]
    Config(String),
}
