//! MountController — executes mount/unmount operations from MountRequest resources.
//!
//! Watches `MountRequest` resources and mounts the specified devices.
//! Publishes `MountStatus` resources reporting the current state.

use async_trait::async_trait;
use std::sync::Arc;
use tracing::{info, warn};

use katana_controller::{
    Controller, ControllerError, ReconcileResult, ReconcileTrigger, ResourceKey, ResourceStore,
};

use super::{MountRequestSpec, MountStatusSpec, RES_MOUNT_REQUEST, RES_MOUNT_STATUS};

pub struct MountController {
    store: Arc<ResourceStore>,
}

impl MountController {
    pub fn new(store: Arc<ResourceStore>) -> Self {
        Self { store }
    }
}

/// Check whether `target` is already a mount point.
fn is_mounted(target: &str) -> bool {
    let Ok(contents) = std::fs::read_to_string("/proc/mounts") else {
        return false;
    };
    contents.lines().any(|line| {
        line.split_whitespace()
            .nth(1)
            .is_some_and(|mp| mp == target)
    })
}

/// Ensure mount point directory exists.
fn ensure_dir(path: &str) -> Result<(), String> {
    if !std::path::Path::new(path).exists() {
        std::fs::create_dir_all(path).map_err(|e| format!("mkdir {path}: {e}"))?;
    }
    Ok(())
}

/// Format a device as ext4 if it has no filesystem.
fn format_if_needed(dev: &str, label: &str) -> Result<(), String> {
    // Check for ext4 magic at offset 1080.
    let has_fs = (|| {
        let mut f = std::fs::File::open(dev).ok()?;
        use std::io::{Read, Seek, SeekFrom};
        f.seek(SeekFrom::Start(1080)).ok()?;
        let mut magic = [0u8; 2];
        f.read_exact(&mut magic).ok()?;
        Some(magic == [0x53, 0xEF])
    })()
    .unwrap_or(false);

    if has_fs {
        return Ok(());
    }

    info!(dev, label, "formatting blank device as ext4");
    let output = std::process::Command::new("mkfs.ext4")
        .args(["-L", label, "-F", dev])
        .output()
        .map_err(|e| format!("mkfs.ext4: {e}"))?;

    if !output.status.success() {
        return Err(format!(
            "mkfs.ext4 failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(())
}

/// Execute a mount syscall.
fn do_mount(dev: &str, target: &str, fs_type: &str, options: &[String]) -> Result<(), String> {
    use nix::mount::{mount, MsFlags};

    let is_bind = options.iter().any(|o| o == "bind");
    let flags = if is_bind {
        MsFlags::MS_BIND
    } else {
        let mut f = MsFlags::empty();
        for opt in options {
            match opt.as_str() {
                "ro" => f |= MsFlags::MS_RDONLY,
                "relatime" => f |= MsFlags::MS_RELATIME,
                "nosuid" => f |= MsFlags::MS_NOSUID,
                "nodev" => f |= MsFlags::MS_NODEV,
                "noexec" => f |= MsFlags::MS_NOEXEC,
                _ => {}
            }
        }
        f
    };

    let fs = if is_bind { None } else { Some(fs_type) };

    mount(Some(dev), target, fs, flags, None::<&str>)
        .map_err(|e| format!("mount {dev} -> {target}: {e}"))
}

#[async_trait]
impl Controller for MountController {
    fn name(&self) -> &'static str {
        "block.mount"
    }

    fn inputs(&self) -> &'static [&'static str] {
        &[RES_MOUNT_REQUEST]
    }

    fn coalesce_store_events(&self) -> bool {
        true
    }

    fn outputs(&self) -> &'static [&'static str] {
        &[RES_MOUNT_STATUS]
    }

    async fn reconcile(
        &self,
        _trigger: ReconcileTrigger,
    ) -> Result<ReconcileResult, ControllerError> {
        let requests = self.store.list(RES_MOUNT_REQUEST).await;

        for entry in &requests {
            let Ok(req) = serde_json::from_value::<MountRequestSpec>(entry.spec_json.clone())
            else {
                continue;
            };

            let status_key = ResourceKey::global(RES_MOUNT_STATUS, &entry.key.name);

            // Already mounted?
            if is_mounted(&req.mount_point) {
                let status = MountStatusSpec {
                    dev_path: req.dev_path.clone(),
                    mount_point: req.mount_point.clone(),
                    fs_type: req.fs_type.clone(),
                    mounted: true,
                    error: None,
                };
                let _ = self.store.put_typed(status_key, "mounted", &status).await;
                continue;
            }

            // Ensure target directory exists.
            if let Err(e) = ensure_dir(&req.mount_point) {
                warn!(controller = "block.mount", target = %req.mount_point, error = %e, "mkdir failed");
                let status = MountStatusSpec {
                    dev_path: req.dev_path.clone(),
                    mount_point: req.mount_point.clone(),
                    fs_type: req.fs_type.clone(),
                    mounted: false,
                    error: Some(e),
                };
                let _ = self.store.put_typed(status_key, "error", &status).await;
                continue;
            }

            // Format well-known owned partitions when the controller receives a blank target.
            if entry.key.name == "STATE" || entry.key.name == "EPHEMERAL" {
                let label = if entry.key.name == "STATE" {
                    "KATANA_STATE"
                } else {
                    "KATANA_EPHEMERAL"
                };
                if let Err(e) = format_if_needed(&req.dev_path, label) {
                    warn!(controller = "block.mount", dev = %req.dev_path, error = %e, "format failed");
                    let status = MountStatusSpec {
                        dev_path: req.dev_path.clone(),
                        mount_point: req.mount_point.clone(),
                        fs_type: req.fs_type.clone(),
                        mounted: false,
                        error: Some(e),
                    };
                    let _ = self.store.put_typed(status_key, "error", &status).await;
                    continue;
                }
            }

            // Execute mount.
            match do_mount(&req.dev_path, &req.mount_point, &req.fs_type, &req.options) {
                Ok(()) => {
                    info!(
                        controller = "block.mount",
                        dev = %req.dev_path,
                        mount = %req.mount_point,
                        "mounted"
                    );
                    let status = MountStatusSpec {
                        dev_path: req.dev_path,
                        mount_point: req.mount_point,
                        fs_type: req.fs_type,
                        mounted: true,
                        error: None,
                    };
                    let _ = self.store.put_typed(status_key, "mounted", &status).await;
                }
                Err(e) => {
                    warn!(
                        controller = "block.mount",
                        dev = %req.dev_path,
                        mount = %req.mount_point,
                        error = %e,
                        "mount failed"
                    );
                    let status = MountStatusSpec {
                        dev_path: req.dev_path,
                        mount_point: req.mount_point,
                        fs_type: req.fs_type,
                        mounted: false,
                        error: Some(e),
                    };
                    let _ = self.store.put_typed(status_key, "error", &status).await;
                }
            }
        }

        Ok(ReconcileResult::Requeue(std::time::Duration::from_secs(30)))
    }
}
