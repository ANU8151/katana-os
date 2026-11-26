use std::fs;
use std::path::{Path, PathBuf};

use nix::sched::{setns, unshare, CloneFlags};
use tracing::info;

use crate::error::{TenantError, TenantResult};

const NETNS_DIR: &str = "/run/netns";

pub fn path(name: &str) -> PathBuf {
    Path::new(NETNS_DIR).join(name)
}

/// Create a named, bind-mounted network namespace on a disposable thread.
pub fn create_netns(name: &str) -> TenantResult<()> {
    let target = path(name);
    fs::create_dir_all(NETNS_DIR)?;
    match fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&target)
    {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => return Ok(()),
        Err(error) => return Err(error.into()),
    }

    let result = on_thread(|| {
        unshare(CloneFlags::CLONE_NEWNET).map_err(|error| namespace_error("unshare", error))?;
        nix::mount::mount(
            Some("/proc/thread-self/ns/net"),
            &target,
            None::<&str>,
            nix::mount::MsFlags::MS_BIND,
            None::<&str>,
        )
        .map_err(|error| namespace_error("bind mount", error))
    });
    if result.is_err() {
        let _ = fs::remove_file(&target);
    } else {
        info!(name, "network namespace created");
    }
    result
}

pub fn delete_netns(name: &str) -> TenantResult<()> {
    let target = path(name);
    match nix::mount::umount2(&target, nix::mount::MntFlags::MNT_DETACH) {
        Ok(()) | Err(nix::errno::Errno::EINVAL | nix::errno::Errno::ENOENT) => {}
        Err(error) => return Err(namespace_error("unmount", error)),
    }
    match fs::remove_file(target) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

/// Leave the caller's namespace untouched, including on error.
pub fn run_in_netns<T: Send>(
    name: &str,
    f: impl FnOnce() -> TenantResult<T> + Send,
) -> TenantResult<T> {
    let target = fs::File::open(path(name))?;
    on_thread(move || {
        setns(target, CloneFlags::CLONE_NEWNET).map_err(|error| namespace_error("setns", error))?;
        f()
    })
}

fn on_thread<T: Send>(f: impl FnOnce() -> TenantResult<T> + Send) -> TenantResult<T> {
    std::thread::scope(|scope| {
        std::thread::Builder::new()
            .spawn_scoped(scope, f)?
            .join()
            .map_err(|_| TenantError::Namespace {
                message: "network namespace thread failed".into(),
            })?
    })
}

fn namespace_error(operation: &str, error: nix::Error) -> TenantError {
    TenantError::Namespace {
        message: format!("{operation}: {error}"),
    }
}

pub fn netns_exists(name: &str) -> bool {
    path(name).exists()
}
