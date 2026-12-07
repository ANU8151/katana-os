use std::time::Duration;

use thiserror::Error;
use tokio::net::UnixStream;

/// Describes how to health-check a single service.
#[derive(Debug, Clone, Copy)]
pub enum HealthCheckKind {
    /// Connect to a Unix-domain socket (e.g. /run/containerd/containerd.sock).
    UnixSocket { path: &'static str },
    /// Verify that all required filesystem paths exist.
    Paths { paths: &'static [&'static str] },
}

#[derive(Debug, Error)]
pub enum HealthError {
    #[error("health check timed out after {0:?}")]
    Timeout(Duration),
    #[error("connection failed: {0}")]
    Io(#[from] std::io::Error),
}

impl HealthCheckKind {
    /// Attempt the health check, returning `Ok(())` if successful within `timeout`.
    pub async fn check(&self, timeout: Duration) -> Result<(), HealthError> {
        tokio::time::timeout(timeout, self.check_inner())
            .await
            .map_err(|_| HealthError::Timeout(timeout))?
    }

    async fn check_inner(&self) -> Result<(), HealthError> {
        match *self {
            HealthCheckKind::UnixSocket { path } => {
                UnixStream::connect(path).await?;
                Ok(())
            }
            HealthCheckKind::Paths { paths } => {
                for path in paths {
                    tokio::fs::metadata(path).await?;
                }
                Ok(())
            }
        }
    }
}
