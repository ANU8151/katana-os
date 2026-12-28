//! Check the signed next-boot filesystem before mutating a target disk.
//! Use a private, read-only loop and mount. Never execute the candidate tools.
use super::*;
use nix::mount::{mount, umount, MsFlags};
use std::os::unix::fs::PermissionsExt;

const MARKER: &str = "usr/share/katana/dev-state";
const DEV_ARGS: &str = "katana.dev=1 katana.state.encrypt=0";
const LOOP: &str = "/usr/sbin/losetup";

pub(super) fn dev_boot(cmdline: &str, root: &Path) -> Result<bool> {
    let has = |flag| cmdline.split_whitespace().any(|token| token == flag);
    if !has("katana.state.encrypt=0") {
        return Ok(false);
    }
    ensure!(
        has("katana.dev=1") && root.join(MARKER).is_file(),
        "plaintext STATE requires a development image and both development flags"
    );
    Ok(true)
}

fn check_root(
    root: &Path,
    active: Option<&tpm::StateEnrollment>,
    extra_args: &[String],
) -> Result<&'static str> {
    // Never copy recovery keys or allow an install request to change the STATE mode.
    for arg in extra_args.iter().flat_map(|s| s.split_whitespace()) {
        let name = arg.split('=').next().unwrap_or_default().trim_matches('"');
        let reserved = name.starts_with("katana.state")
            || name.starts_with("KATANA_TPM_")
            || (name == "katana.dev" && active.is_none());
        ensure!(!reserved, "reserved STATE boot argument");
    }
    let dev = root.join(MARKER).is_file();
    let Some(live) = active else {
        ensure!(
            dev,
            "plaintext development STATE cannot boot a production image"
        );
        return Ok(DEV_ARGS);
    };
    ensure!(!dev, "refusing a development target for encrypted STATE");
    let enrolled =
        tpm::image_state_enrollment(root).context("missing or invalid target STATE enrollment")?;
    ensure!(
        live == &enrolled,
        "target STATE handle, PCR policy or AK does not match this node"
    );
    for tool in [
        "usr/local/bin/tpm2_readpublic",
        "usr/local/bin/tpm2_unseal",
        "usr/sbin/cryptsetup",
        "usr/sbin/losetup",
    ] {
        let metadata = fs::symlink_metadata(root.join(tool))
            .with_context(|| format!("missing target STATE executable {tool}"))?;
        ensure!(
            metadata.is_file() && metadata.permissions().mode() & 0o111 != 0,
            "invalid target STATE executable {tool}"
        );
    }
    Ok("")
}

struct ReadOnlyLoop(String);
impl Drop for ReadOnlyLoop {
    fn drop(&mut self) {
        if !Command::new(LOOP)
            .args(["--detach", &self.0])
            .status()
            .is_ok_and(|s| s.success())
        {
            tracing::warn!("could not release STATE preflight loop");
        }
    }
}

pub(crate) fn check_payload(
    access: &StateAccess,
    payload: &Path,
    args: &[String],
) -> Result<&'static str> {
    let enrollment = access
        .key
        .is_some()
        .then(tpm::validate_fde_lifecycle_policy)
        .transpose()?;
    let target = tempfile::tempdir_in("/run")?;
    let device = Command::new(LOOP)
        .args(["--read-only", "--find", "--show", "--"])
        .arg(payload.join(katana_common::installer_artifact::ROOTFS_FILE))
        .output()
        .context("attach signed rootfs for STATE preflight")?;
    ensure!(
        device.status.success(),
        "attach target rootfs: {}",
        String::from_utf8_lossy(&device.stderr).trim()
    );
    let device = ReadOnlyLoop(String::from_utf8(device.stdout)?.trim().into());
    let flags = MsFlags::MS_RDONLY | MsFlags::MS_NODEV | MsFlags::MS_NOSUID | MsFlags::MS_NOEXEC;
    mount(
        Some(device.0.as_str()),
        target.path(),
        Some("squashfs"),
        flags,
        None::<&str>,
    )
    .context("mount verified target rootfs for STATE preflight")?;
    let check = check_root(target.path(), enrollment.as_ref(), args);
    umount(target.path()).context("release target STATE preflight mount")?;
    check
}

#[cfg(test)]
mod tests;
