#![allow(dead_code)]

use std::path::PathBuf;

use thiserror::Error;

#[derive(Debug, Error)]
pub enum KatanaError {
    #[error("no config file found: {0}")]
    NoConfig(String),

    #[error("connection to {endpoint} failed: {reason}")]
    ConnectionFailed { endpoint: String, reason: String },

    #[error("gRPC error [{code}]: {message}")]
    RpcError { code: String, message: String },

    #[error("invalid file {}: {reason}", path.display())]
    InvalidFile { path: PathBuf, reason: String },

    #[error("context not found: {0}")]
    ContextNotFound(String),

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("{0}")]
    Other(String),
}

impl From<tonic::Status> for KatanaError {
    fn from(status: tonic::Status) -> Self {
        Self::RpcError {
            code: format!("{:?}", status.code()),
            message: status.message().to_string(),
        }
    }
}

pub type Result<T> = std::result::Result<T, KatanaError>;
