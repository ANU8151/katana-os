#![deny(unsafe_code)]

use std::path::{Path, PathBuf};

use nix::mount::{mount, umount2, MntFlags, MsFlags};
use tracing::info;

use crate::config::StorageConfig;
use crate::error::{Result, StorageError};
use crate::virtiofsd::VirtiofsdHandle;

use super::record::NfsConfig;

/// Mount an NFS v4.1 share on the host.
///
/// Uses `nix::mount::mount()` directly — no `Command::new("mount")`.
pub async fn mount_nfs(
    cfg: &NfsConfig,
    tenant: &str,
    mount_point: &Path,
) -> Result<()> {
    // Ensure mount point directory exists.
    std::fs::create_dir_all(mount_point)?;

    // If Kerberos is required, verify keytab exists.
    if cfg.use_krb5 {
        let keytab = Path::new("/etc/krb5.keytab");
        if !keytab.exists() {
            return Err(StorageError::NfsFailed(
                "Kerberos keytab /etc/krb5.keytab not found (use_krb5=true)".to_string(),
            ));
        }
    }

    // Build NFS source: "server:/export"
    let source = format!("{}:{}", cfg.server, cfg.export);

    // Build mount options (default: vers=4.1,proto=tcp,noatime).
    let options = if cfg.options.is_empty() {
        "vers=4.1,proto=tcp,noatime".to_string()
    } else {
        cfg.options.clone()
    };

    mount(
        Some(source.as_str()),
        mount_point,
        Some("nfs4"),
        MsFlags::empty(),
        Some(options.as_str()),
    )
    .map_err(|e| {
        StorageError::NfsFailed(format!(
            "mount {source} -> {}: {e}",
            mount_point.display()
        ))
    })?;

    // Verify mount succeeded via statfs.
    nix::sys::statfs::statfs(mount_point).map_err(|e| {
        StorageError::NfsFailed(format!(
            "statfs verification {} failed: {e}",
            mount_point.display()
        ))
    })?;

    info!(
        server = %cfg.server,
        export = %cfg.export,
        mount = %mount_point.display(),
        tenant,
        "NFS v4.1 share mounted"
    );

    Ok(())
}

/// Unmount an NFS share from the host.
pub async fn unmount_nfs(mount_point: &Path) -> Result<()> {
    umount2(mount_point, MntFlags::MNT_DETACH).map_err(|e| {
        StorageError::NasUnmountFailed(format!("unmount {}: {e}", mount_point.display()))
    })?;

    // Remove mount point directory.
    let _ = std::fs::remove_dir(mount_point);

    info!(mount = %mount_point.display(), "NFS share unmounted");
    Ok(())
}

/// Share an NFS host mount into a microVM via virtiofsd.
///
/// Returns the vhost-user socket path for passing to Dragonball as a
/// virtio-fs device.
pub async fn share_nfs_into_vm(
    mount_point: &Path,
    workload_id: &str,
    storage_cfg: &StorageConfig,
) -> Result<VirtiofsdHandle> {
    let handle = VirtiofsdHandle::spawn(
        mount_point,
        &format!("nas-nfs-{workload_id}"),
        storage_cfg,
    )
    .await?;

    info!(
        socket = %handle.socket_path.display(),
        workload_id,
        "NFS share exposed via virtiofsd"
    );

    Ok(handle)
}

/// Build the host-side mount point for an NFS share.
pub fn nfs_host_mount_point(tenant: &str, name: &str) -> PathBuf {
    PathBuf::from(format!("/run/ironkata/nas/{tenant}/{name}"))
}
