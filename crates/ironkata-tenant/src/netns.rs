// Network namespace operations require unsafe syscalls.
#![allow(unsafe_code)]

use std::fs;
use std::os::fd::AsRawFd;
use std::path::Path;

use nix::libc;
use nix::sched::CloneFlags;
use tracing::{info, warn};

use crate::error::{TenantError, TenantResult};

// Use /run/netns directly — /var/run is a squashfs directory (read-only) that
// is NOT a symlink to /run in the IronKata rootfs. The tmpfs at /run is writable.
const NETNS_DIR: &str = "/run/netns";

/// Create a named network namespace for a tenant.
///
/// This creates a bind-mounted persistent namespace at /var/run/netns/<name>,
/// matching the convention used by `ip netns add`.
pub fn create_netns(name: &str) -> TenantResult<()> {
    let netns_path = Path::new(NETNS_DIR).join(name);

    if netns_path.exists() {
        info!(name, "network namespace already exists");
        return Ok(());
    }

    // Ensure /var/run/netns exists.
    fs::create_dir_all(NETNS_DIR).map_err(TenantError::Io)?;

    // Create the bind-mount target file.
    fs::File::create(&netns_path).map_err(TenantError::Io)?;

    // Create a new network namespace via unshare(2).
    // SAFETY: unshare(CLONE_NEWNET) is safe — it only affects the calling thread's
    // network namespace. We immediately bind-mount the new namespace so it persists,
    // then restore the original namespace.
    let original_ns = fs::File::open("/proc/self/ns/net").map_err(TenantError::Io)?;

    nix::sched::unshare(CloneFlags::CLONE_NEWNET).map_err(|e| TenantError::Namespace {
        message: format!("unshare(CLONE_NEWNET): {e}"),
    })?;

    // Bind-mount the new namespace to /var/run/netns/<name>.
    nix::mount::mount(
        Some("/proc/self/ns/net"),
        &netns_path,
        None::<&str>,
        nix::mount::MsFlags::MS_BIND,
        None::<&str>,
    )
    .map_err(|e| TenantError::Namespace {
        message: format!("bind mount netns: {e}"),
    })?;

    // Restore the original network namespace.
    // SAFETY: setns(fd, CLONE_NEWNET) restores the calling thread to its original
    // network namespace. The fd is a valid open file descriptor for a netns.
    unsafe {
        let ret = libc::setns(original_ns.as_raw_fd(), libc::CLONE_NEWNET);
        if ret != 0 {
            let err = std::io::Error::last_os_error();
            return Err(TenantError::Namespace {
                message: format!("setns restore: {err}"),
            });
        }
    }

    info!(name, "network namespace created");
    Ok(())
}

/// Delete a named network namespace.
pub fn delete_netns(name: &str) -> TenantResult<()> {
    let netns_path = Path::new(NETNS_DIR).join(name);

    if !netns_path.exists() {
        warn!(name, "network namespace does not exist, nothing to delete");
        return Ok(());
    }

    // Unmount the bind mount.
    nix::mount::umount2(&netns_path, nix::mount::MntFlags::MNT_DETACH).map_err(|e| {
        TenantError::Namespace {
            message: format!("umount netns {name}: {e}"),
        }
    })?;

    // Remove the mount target file.
    fs::remove_file(&netns_path).map_err(TenantError::Io)?;

    info!(name, "network namespace deleted");
    Ok(())
}

/// Run a closure inside a named network namespace, then restore the original.
pub fn run_in_netns<F, T>(name: &str, f: F) -> TenantResult<T>
where
    F: FnOnce() -> TenantResult<T>,
{
    let netns_path = Path::new(NETNS_DIR).join(name);
    let target_ns = fs::File::open(&netns_path).map_err(|e| TenantError::Namespace {
        message: format!("open netns {name}: {e}"),
    })?;
    let original_ns = fs::File::open("/proc/self/ns/net").map_err(TenantError::Io)?;

    // SAFETY: setns(fd, CLONE_NEWNET) switches the calling thread to the target
    // network namespace. Both fds are valid open file descriptors.
    unsafe {
        let ret = libc::setns(target_ns.as_raw_fd(), libc::CLONE_NEWNET);
        if ret != 0 {
            return Err(TenantError::Namespace {
                message: format!("setns enter {name}: {}", std::io::Error::last_os_error()),
            });
        }
    }

    let result = f();

    // SAFETY: Restore original namespace regardless of closure result.
    unsafe {
        let ret = libc::setns(original_ns.as_raw_fd(), libc::CLONE_NEWNET);
        if ret != 0 {
            warn!(name, "failed to restore original netns");
        }
    }

    result
}

/// Check whether a named network namespace exists.
pub fn netns_exists(name: &str) -> bool {
    Path::new(NETNS_DIR).join(name).exists()
}
