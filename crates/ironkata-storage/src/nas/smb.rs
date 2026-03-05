#![deny(unsafe_code)]

use std::path::{Path, PathBuf};

use nix::mount::{mount, umount2, MntFlags, MsFlags};
use tracing::info;
use uuid::Uuid;

use crate::config::StorageConfig;
use crate::error::{Result, StorageError};
use crate::virtiofsd::VirtiofsdHandle;

use super::record::SmbConfig;
use super::secret::NasCredentials;

/// RAII guard that shreds the temporary credentials directory on drop.
struct CredFileGuard {
    dir: PathBuf,
}

impl Drop for CredFileGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Validate an SMB share name (reject path traversal and empty names).
pub fn validate_smb_share_name(share: &str) -> Result<()> {
    if share.is_empty() {
        return Err(StorageError::SmbFailed(
            "SMB share name is empty".to_string(),
        ));
    }

    if share.contains("..") || share.contains('/') || share.contains('\\') {
        return Err(StorageError::SmbFailed(format!(
            "SMB share name contains illegal characters: {share}"
        )));
    }

    Ok(())
}

/// Mount an SMB/CIFS share on the host.
///
/// Credentials are written to a temporary file that is deleted immediately
/// after the mount call via `CredFileGuard` RAII.
pub async fn mount_smb(
    cfg: &SmbConfig,
    creds: &NasCredentials,
    tenant: &str,
    mount_point: &Path,
) -> Result<()> {
    validate_smb_share_name(&cfg.share)?;

    // Ensure mount point exists.
    std::fs::create_dir_all(mount_point)?;

    // Write credentials to a temp file with mode 0o400.
    let tmp_dir = PathBuf::from(format!("/tmp/{}", Uuid::new_v4()));
    std::fs::create_dir_all(&tmp_dir).map_err(|e| {
        StorageError::SmbFailed(format!("create temp dir: {e}"))
    })?;

    let cred_file = tmp_dir.join("smb_creds");
    let domain_str = cfg.domain.as_deref().unwrap_or("");
    let cred_content = format!(
        "username={}\npassword={}\ndomain={}\n",
        creds.username, creds.password, domain_str
    );

    std::fs::write(&cred_file, cred_content.as_bytes()).map_err(|e| {
        StorageError::SmbFailed(format!("write credentials file: {e}"))
    })?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&cred_file, std::fs::Permissions::from_mode(0o400));
    }

    // CredFileGuard ensures cleanup even on error.
    let _guard = CredFileGuard { dir: tmp_dir };

    // Build SMB source: "//server/share"
    let source = format!("//{}/{}", cfg.server, cfg.share);

    // Mount options.
    let options = format!(
        "credentials={},vers=3.0,uid=0,gid=0",
        cred_file.display()
    );

    mount(
        Some(source.as_str()),
        mount_point,
        Some("cifs"),
        MsFlags::empty(),
        Some(options.as_str()),
    )
    .map_err(|e| {
        StorageError::SmbFailed(format!(
            "mount {source} -> {}: {e}",
            mount_point.display()
        ))
    })?;

    // Credential file is shredded when _guard drops here.

    info!(
        server = %cfg.server,
        share = %cfg.share,
        mount = %mount_point.display(),
        tenant,
        "SMB share mounted"
    );

    Ok(())
}

/// Unmount an SMB/CIFS share from the host.
pub async fn unmount_smb(mount_point: &Path) -> Result<()> {
    umount2(mount_point, MntFlags::MNT_DETACH).map_err(|e| {
        StorageError::NasUnmountFailed(format!("unmount {}: {e}", mount_point.display()))
    })?;

    let _ = std::fs::remove_dir(mount_point);

    info!(mount = %mount_point.display(), "SMB share unmounted");
    Ok(())
}

/// Share an SMB host mount into a microVM via virtiofsd.
pub async fn share_smb_into_vm(
    mount_point: &Path,
    workload_id: &str,
    storage_cfg: &StorageConfig,
) -> Result<VirtiofsdHandle> {
    let handle = VirtiofsdHandle::spawn(
        mount_point,
        &format!("nas-smb-{workload_id}"),
        storage_cfg,
    )
    .await?;

    info!(
        socket = %handle.socket_path.display(),
        workload_id,
        "SMB share exposed via virtiofsd"
    );

    Ok(handle)
}

/// Build the host-side mount point for an SMB share.
pub fn smb_host_mount_point(tenant: &str, name: &str) -> PathBuf {
    PathBuf::from(format!("/run/ironkata/nas/{tenant}/{name}"))
}
