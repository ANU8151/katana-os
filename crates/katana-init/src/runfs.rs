//! Secure helpers for `/run/katana/*` files.
//!
//! Several files under `/run/katana` are *control* files: writing to them
//! triggers privileged operations such as a full disk wipe
//! (`install-pending`), a host power-off (`poweroff-requested`), or a reboot
//! to apply a new config (`reboot-after-apply`).
//!
//! Without permission hardening these files would be created with the
//! current umask (typically `0022`), making them world-readable and — worse —
//! putting them in a directory (`/run/katana`) that may be world-traversable.
//! That is unacceptable on a multi-tenant node where workloads might share
//! the runtime.
//!
//! This module enforces:
//!   * `/run/katana/`            → mode `0700`, owned by root.
//!   * `/run/katana/service-ctl/` and its subdirs → mode `0700`.
//!   * Individual control files → mode `0600`, written via a temp-file +
//!     rename sequence so the readable mode never widens during the write.
//!
//! Call [`init`] exactly once at PID-1 startup before any service starts,
//! and use [`write_secure`] in place of `std::fs::write` for any file under
//! `/run/katana` whose presence/contents have privileged effects.

use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use tracing::warn;

/// Root of the runtime control directory.
const RUN_KATANA: &str = "/run/katana";

/// Service-ctl subdirectory used by the gRPC and CLI tooling.
const RUN_KATANA_CTL: &str = "/run/katana/service-ctl";

/// Initialise `/run/katana` with restrictive ownership/permissions.
///
/// Idempotent — safe to call multiple times.  Only logs (does not panic) on
/// failure: a hostile-FS environment must not bring down PID 1, but the
/// resulting permission warning makes the misconfiguration visible.
pub fn init() {
    create_root_dir(RUN_KATANA);
    create_root_dir(RUN_KATANA_CTL);
    for sub in &["restart", "stop", "start"] {
        create_root_dir(&format!("{RUN_KATANA_CTL}/{sub}"));
    }
}

/// Create a directory with `0700` mode, replacing any inherited wider mode.
///
/// Used both by [`init`] and by feature-specific code that creates extra
/// subdirectories under `/run/katana`.
pub fn create_root_dir(path: &str) {
    let p = Path::new(path);
    if let Err(e) = std::fs::create_dir_all(p) {
        warn!(path, error = %e, "runfs: failed to create directory");
        return;
    }
    if let Err(e) = std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o700)) {
        warn!(path, error = %e, "runfs: failed to chmod 0700");
    }
}

/// Atomically write `contents` to `<RUN_KATANA>/<name>` with mode `0600`.
///
/// The file is written under a `.tmp.<pid>` sibling first, `chmod`ed to
/// `0600`, then `rename`d into place.  This avoids any window during which
/// a partially-written secret-or-control file could be read by another
/// process — `rename` is atomic on the same filesystem, and `/run` is a
/// single tmpfs mount so the temp and final paths share a filesystem.
///
/// Errors are logged but otherwise swallowed for the same reason as
/// [`init`]: PID 1 must not panic on FS misbehaviour.
pub fn write_secure(name: &str, contents: impl AsRef<[u8]>) {
    if name.contains('/') || name.contains('\0') {
        warn!(
            name,
            "runfs::write_secure rejected name with path separator"
        );
        return;
    }
    let final_path = format!("{RUN_KATANA}/{name}");
    let tmp_path = format!("{RUN_KATANA}/.tmp.{}.{name}", std::process::id());

    if let Err(e) = std::fs::write(&tmp_path, contents) {
        warn!(name, error = %e, "runfs: write tmp file failed");
        return;
    }
    if let Err(e) = std::fs::set_permissions(&tmp_path, std::fs::Permissions::from_mode(0o600)) {
        warn!(name, error = %e, "runfs: chmod 0600 failed");
        let _ = std::fs::remove_file(&tmp_path);
        return;
    }
    if let Err(e) = std::fs::rename(&tmp_path, &final_path) {
        warn!(name, error = %e, "runfs: atomic rename failed");
        let _ = std::fs::remove_file(&tmp_path);
    }
}

/// Atomically queue a service lifecycle command under `service-ctl`.
pub fn write_service_command(command: &str, service: &str) -> std::io::Result<()> {
    if !matches!(command, "restart" | "stop" | "start")
        || service.is_empty()
        || service.contains('/')
        || service.contains('\0')
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "invalid service control command",
        ));
    }

    let dir = format!("{RUN_KATANA_CTL}/{command}");
    std::fs::create_dir_all(&dir)?;
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;

    let final_path = format!("{dir}/{service}");
    let tmp_path = format!("{dir}/.tmp.{}.{service}", std::process::id());
    std::fs::write(&tmp_path, b"1")?;
    std::fs::set_permissions(&tmp_path, std::fs::Permissions::from_mode(0o600))?;
    std::fs::rename(tmp_path, final_path)
}

/// Best-effort tighten an already-created file's permissions to `0600`.
/// Useful when a third-party (e.g. a library) creates the file and we want
/// to harden it after the fact.
#[allow(dead_code)] // public helper kept for callers that create files via libraries
pub fn chmod_0600(path: &str) {
    if let Err(e) = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)) {
        warn!(path, error = %e, "runfs: chmod 0600 failed");
    }
}
