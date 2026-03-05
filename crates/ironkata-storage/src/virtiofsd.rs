#![deny(unsafe_code)]

use std::path::{Path, PathBuf};

use tokio::process::Child;
use tracing::info;

use crate::config::StorageConfig;
use crate::error::{Result, StorageError};

/// A running virtiofsd process serving a shared directory.
pub struct VirtiofsdHandle {
    pub socket_path: PathBuf,
    pub shared_dir: PathBuf,
    child: Child,
}

impl VirtiofsdHandle {
    /// Spawn virtiofsd to serve `shared_dir` over a vhost-user socket.
    pub async fn spawn(
        shared_dir: &Path,
        volume_id: &str,
        cfg: &StorageConfig,
    ) -> Result<Self> {
        std::fs::create_dir_all(&cfg.virtiofsd_socket_dir)?;

        let socket_path = cfg.virtiofsd_socket_dir.join(format!("{volume_id}.sock"));

        let child = tokio::process::Command::new(&cfg.virtiofsd_path)
            .arg(format!("--socket-path={}", socket_path.display()))
            .arg(format!("--shared-dir={}", shared_dir.display()))
            .arg("--cache=auto")
            .arg("--sandbox=chroot")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .map_err(|e| {
                StorageError::VirtiofsdFailed(format!(
                    "spawn virtiofsd for {volume_id}: {e}"
                ))
            })?;

        info!(
            volume_id,
            socket = ?socket_path,
            shared_dir = ?shared_dir,
            pid = child.id().unwrap_or(0),
            "virtiofsd started"
        );

        Ok(Self {
            socket_path,
            shared_dir: shared_dir.to_path_buf(),
            child,
        })
    }

    /// Stop the virtiofsd process.
    pub async fn stop(&mut self) -> Result<()> {
        let _ = self.child.kill().await;
        let _ = self.child.wait().await;

        // Cleanup socket file.
        let _ = tokio::fs::remove_file(&self.socket_path).await;

        info!(socket = ?self.socket_path, "virtiofsd stopped");
        Ok(())
    }

    /// Get the PID of the virtiofsd process.
    pub fn pid(&self) -> Option<u32> {
        self.child.id()
    }
}
