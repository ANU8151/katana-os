use std::fs;
use std::path::Path;

use nix::mount::{mount, MsFlags};
use thiserror::Error;
use tracing::info;

#[derive(Debug, Error)]
pub enum MountError {
    #[error("failed to mount {fstype} on {target}: {source}")]
    MountFailed {
        target: String,
        fstype: String,
        source: nix::Error,
    },
    #[error("failed to create mount point {path}: {source}")]
    MkdirFailed {
        path: String,
        source: std::io::Error,
    },
    #[error("failed to read /proc/mounts: {0}")]
    #[allow(dead_code)]
    ProcMounts(std::io::Error),
}

/// Describes a single filesystem mount.
struct MountSpec {
    source: &'static str,
    target: &'static str,
    fstype: &'static str,
    flags: MsFlags,
    data: Option<&'static str>,
    optional: bool,
}

/// All mounts required for a minimal IronKata boot, in dependency order.
const MOUNTS: &[MountSpec] = &[
    MountSpec {
        source: "proc",
        target: "/proc",
        fstype: "proc",
        flags: MsFlags::MS_NOSUID,
        data: None,
        optional: false,
    },
    MountSpec {
        source: "sysfs",
        target: "/sys",
        fstype: "sysfs",
        flags: MsFlags::MS_NOSUID,
        data: None,
        optional: false,
    },
    MountSpec {
        source: "devtmpfs",
        target: "/dev",
        fstype: "devtmpfs",
        flags: MsFlags::MS_NOSUID,
        data: None,
        optional: false,
    },
    MountSpec {
        source: "devpts",
        target: "/dev/pts",
        fstype: "devpts",
        flags: MsFlags::empty(),
        data: None,
        optional: false,
    },
    MountSpec {
        source: "tmpfs",
        target: "/run",
        fstype: "tmpfs",
        flags: MsFlags::MS_NOSUID.union(MsFlags::MS_NODEV),
        data: Some("mode=0755"),
        optional: false,
    },
    MountSpec {
        source: "cgroup2",
        target: "/sys/fs/cgroup",
        fstype: "cgroup2",
        flags: MsFlags::empty(),
        data: None,
        optional: false,
    },
    MountSpec {
        source: "debugfs",
        target: "/sys/kernel/debug",
        fstype: "debugfs",
        flags: MsFlags::empty(),
        data: None,
        optional: true,
    },
];

/// Check whether `target` is already a mount point by reading /proc/mounts.
///
/// If /proc is not yet mounted we cannot check, so return `false` (will attempt mount).
fn is_mounted(target: &str) -> bool {
    let Ok(contents) = fs::read_to_string("/proc/mounts") else {
        return false;
    };
    contents.lines().any(|line| {
        line.split_whitespace()
            .nth(1)
            .is_some_and(|mp| mp == target)
    })
}

/// Ensure the mount-point directory exists.
fn ensure_dir(path: &str) -> Result<(), MountError> {
    if !Path::new(path).exists() {
        fs::create_dir_all(path).map_err(|e| MountError::MkdirFailed {
            path: path.into(),
            source: e,
        })?;
    }
    Ok(())
}

/// Mount all required filesystems for IronKata boot.
///
/// Each mount is idempotent — already-mounted targets are skipped.
/// Optional mounts (e.g. debugfs) log a warning on failure instead of returning an error.
pub fn setup() -> Result<(), MountError> {
    for spec in MOUNTS {
        if is_mounted(spec.target) {
            info!(target: "mounts", mount = spec.target, "already mounted, skipping");
            continue;
        }

        ensure_dir(spec.target)?;

        let result = mount(
            Some(spec.source),
            spec.target,
            Some(spec.fstype),
            spec.flags,
            spec.data,
        );

        match result {
            Ok(()) => {
                info!(
                    target: "mounts",
                    source = spec.source,
                    mount = spec.target,
                    fstype = spec.fstype,
                    "mounted"
                );
            }
            Err(e) if spec.optional => {
                tracing::warn!(
                    target: "mounts",
                    mount = spec.target,
                    error = %e,
                    "optional mount failed, continuing"
                );
            }
            Err(e) => {
                return Err(MountError::MountFailed {
                    target: spec.target.into(),
                    fstype: spec.fstype.into(),
                    source: e,
                });
            }
        }
    }

    info!(target: "mounts", "all filesystems mounted");
    Ok(())
}

/// Unmount all IronKata mounts in reverse order. Best-effort — errors are logged.
pub fn teardown() {
    for spec in MOUNTS.iter().rev() {
        if !is_mounted(spec.target) {
            continue;
        }
        match nix::mount::umount(spec.target) {
            Ok(()) => {
                info!(target: "mounts", mount = spec.target, "unmounted");
            }
            Err(e) => {
                tracing::warn!(
                    target: "mounts",
                    mount = spec.target,
                    error = %e,
                    "unmount failed"
                );
            }
        }
    }
}
