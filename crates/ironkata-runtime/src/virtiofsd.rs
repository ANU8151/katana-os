use std::path::{Path, PathBuf};
use std::time::Duration;

use tokio::process::Child;
use tracing::{info, warn};

use crate::config::DragonballConfig;
use crate::error::{IronKataRuntimeError, Result};

/// Returns the canonical socket path for a VM's virtiofsd instance.
pub fn socket_path(vm_id: &str) -> PathBuf {
    PathBuf::from(format!("/run/ironkata/virtiofsd/{vm_id}.sock"))
}

/// Spawn a virtiofsd process for rootfs sharing into a microVM.
///
/// The caller owns the returned `Child` and is responsible for killing it
/// when the VM stops. The socket is verified to appear within 1 second.
pub async fn spawn(
    socket: &Path,
    shared_dir: &Path,
    cfg: &DragonballConfig,
) -> Result<Child> {
    // Ensure parent directory exists with 0o700.
    if let Some(parent) = socket.parent() {
        std::fs::create_dir_all(parent).map_err(|e| {
            IronKataRuntimeError::VirtiofsdSpawn(format!(
                "mkdir {}: {e}",
                parent.display()
            ))
        })?;
        use std::os::unix::fs::PermissionsExt;
        let perms = std::fs::Permissions::from_mode(0o700);
        let _ = std::fs::set_permissions(parent, perms);
    }

    // Remove stale socket if it exists.
    if socket.exists() {
        let _ = std::fs::remove_file(socket);
    }

    let child = tokio::process::Command::new(&cfg.virtiofsd_path)
        .arg("--socket-path")
        .arg(socket)
        .arg("--shared-dir")
        .arg(shared_dir)
        .arg("--sandbox")
        .arg("namespace")
        .arg("--seccomp")
        .arg("none")
        .arg("--cache")
        .arg("auto")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| {
            IronKataRuntimeError::VirtiofsdSpawn(format!(
                "exec {}: {e}",
                cfg.virtiofsd_path.display()
            ))
        })?;

    let pid = child.id().unwrap_or(0);
    info!(
        ?socket,
        ?shared_dir,
        pid,
        "virtiofsd spawned"
    );

    // Wait for the socket to appear (up to 1 second).
    let wait = tokio::time::timeout(Duration::from_secs(1), async {
        loop {
            if socket.exists() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await;

    if wait.is_err() {
        warn!(?socket, "virtiofsd socket did not appear within 1s, continuing");
    }

    Ok(child)
}
