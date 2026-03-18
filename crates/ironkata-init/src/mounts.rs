use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use nix::mount::{mount, MsFlags};
use thiserror::Error;
use tracing::{info, warn};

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

// ── STATE partition ───────────────────────────────────────────────────────────

const STATE_MOUNT: &str = "/var/lib/ironkata";
const STATE_SUBDIRS: &[&str] = &[
    "pki",
    "pki/tenants",
    "tenants",
    "volumes",
    "secrets",
    "kernel",
    "kata-rootfs",
    "containerd",
];

/// Directories on the read-only squashfs rootfs that need writable backing
/// from the STATE partition. Each tuple is (state_subdir, target_mountpoint).
const WRITABLE_BIND_MOUNTS: &[(&str, &str)] = &[
    ("containerd", "/var/lib/containerd"),
];

/// Read the ext4 volume label from a block device's superblock (no udev required).
///
/// The ext4 superblock starts at byte 1024; `s_volume_name` is at offset 120
/// within the superblock (absolute byte 1144), and is 16 null-padded bytes.
fn read_ext4_label(device: &str) -> Option<String> {
    let Ok(mut f) = fs::File::open(device) else {
        return None;
    };
    if f.seek(SeekFrom::Start(1144)).is_err() {
        return None;
    }
    let mut label = [0u8; 16];
    if f.read_exact(&mut label).is_err() {
        return None;
    }
    let label = std::str::from_utf8(&label).ok()?;
    let label = label.trim_end_matches('\0');
    if label.is_empty() {
        None
    } else {
        Some(label.to_string())
    }
}

/// Detect the STATE block device.
///
/// Resolution order:
///   1. Kernel cmdline `ironkata.state=<dev>`
///   2. `/dev/disk/by-label/IRONKATA_STATE` symlink (if udev is running)
///   3. Label scan: reads ext4 superblock on all common block devices (virtio,
///      SATA, NVMe) — works without udev on real hardware
///   4. Virtio fallback for blank-disk QEMU bootstrap (no label yet)
fn detect_state_device() -> Option<String> {
    // All candidate block devices: virtio, SATA, NVMe (whole disks + common partitions).
    const CANDIDATES: &[&str] = &[
        "/dev/vda",
        "/dev/vdb",
        "/dev/vdc",
        "/dev/sda",
        "/dev/sdb",
        "/dev/sdc",
        "/dev/nvme0n1",
        "/dev/nvme0n1p1",
        "/dev/nvme0n1p2",
        "/dev/nvme1n1",
        "/dev/nvme1n1p1",
    ];

    // 1. Kernel cmdline.
    if let Ok(cmdline) = fs::read_to_string("/proc/cmdline") {
        for token in cmdline.split_whitespace() {
            if let Some(dev) = token.strip_prefix("ironkata.state=") {
                if Path::new(dev).exists() {
                    info!(target: "mounts", device = %dev, "STATE device from cmdline");
                    return Some(dev.to_string());
                }
                warn!(target: "mounts", device = %dev, "cmdline STATE device not found");
            }
        }
    }

    // 2. by-label symlink (requires udev).
    let label_link = Path::new("/dev/disk/by-label/IRONKATA_STATE");
    if label_link.exists() {
        if let Ok(canon) = std::fs::canonicalize(label_link) {
            let dev = canon.to_string_lossy().into_owned();
            info!(target: "mounts", device = %dev, "STATE device from by-label");
            return Some(dev);
        }
    }

    // 3. Scan all candidates by reading the ext4 label directly from the superblock.
    // This works on real hardware (SATA, NVMe) without udev running.
    for dev in CANDIDATES {
        if !Path::new(dev).exists() {
            continue;
        }
        if read_ext4_label(dev).as_deref() == Some("IRONKATA_STATE") {
            info!(target: "mounts", device = %dev, "STATE device found by ext4 label scan");
            return Some((*dev).to_string());
        }
    }

    // 4. Virtio fallback for blank-disk QEMU bootstrap (disk not yet labeled).
    // Only applies to virtio disks to avoid accidentally picking a SATA/NVMe
    // system drive on real hardware.
    for dev in &["/dev/vda", "/dev/vdb", "/dev/vdc"] {
        if Path::new(dev).exists() {
            info!(target: "mounts", device = %dev, "STATE device fallback (blank virtio disk)");
            return Some((*dev).to_string());
        }
    }

    None
}

/// Return true if `device` contains an ext4 superblock.
///
/// Checks the magic bytes at offset 1080 (superblock base 1024 + magic offset 56).
fn is_ext4(device: &str) -> bool {
    let Ok(mut f) = fs::File::open(device) else {
        return false;
    };
    if f.seek(SeekFrom::Start(1080)).is_err() {
        return false;
    }
    let mut magic = [0u8; 2];
    if f.read_exact(&mut magic).is_err() {
        return false;
    }
    // ext4 magic: 0xEF53 little-endian → bytes [0x53, 0xEF]
    magic == [0x53, 0xEF]
}

/// Format `device` as ext4 with label IRONKATA_STATE.
///
/// Tries `mkfs.ext4` then `mke2fs`. Returns true on success.
fn format_ext4(device: &str) -> bool {
    for cmd in &["mkfs.ext4", "mke2fs"] {
        match std::process::Command::new(cmd)
            .args(["-L", "IRONKATA_STATE", "-F", device])
            .output()
        {
            Ok(out) if out.status.success() => {
                info!(target: "mounts", device = %device, formatter = %cmd, "formatted STATE partition as ext4");
                return true;
            }
            Ok(out) => {
                warn!(
                    target: "mounts",
                    device = %device,
                    "ext4 format failed: {}",
                    String::from_utf8_lossy(&out.stderr).trim()
                );
                return false;
            }
            // Binary not found — try the next one.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => {
                warn!(target: "mounts", device = %device, error = %e, "ext4 format command error");
                return false;
            }
        }
    }
    warn!(target: "mounts", device = %device, "no ext4 formatter found (mkfs.ext4, mke2fs) — run: make state-disk");
    false
}

/// Mount the STATE partition at `/var/lib/ironkata`.
///
/// Returns `true` if the partition was successfully mounted, `false` if no
/// device was found or mounting failed (boot continues in ephemeral mode).
pub fn mount_state() -> bool {
    let Some(device) = detect_state_device() else {
        warn!(
            target: "mounts",
            "no STATE partition found — /var/lib/ironkata is ephemeral \
             (create one with: make -C build state-disk)"
        );
        return false;
    };

    if is_mounted(STATE_MOUNT) {
        info!(target: "mounts", mount = STATE_MOUNT, "STATE already mounted, skipping");
        return true;
    }

    if let Err(e) = ensure_dir(STATE_MOUNT) {
        warn!(target: "mounts", error = %e, "failed to create STATE mount point");
        return false;
    }

    // Format if the device is blank.
    if !is_ext4(&device) {
        warn!(target: "mounts", device = %device, "STATE device is not ext4, attempting format");
        if !format_ext4(&device) {
            warn!(target: "mounts", "STATE partition unusable — continuing in ephemeral mode");
            return false;
        }
    }

    match mount(
        Some(device.as_str()),
        STATE_MOUNT,
        Some("ext4"),
        MsFlags::MS_RELATIME,
        None::<&str>,
    ) {
        Ok(()) => {
            info!(target: "mounts", device = %device, mount = STATE_MOUNT, "STATE partition mounted");
        }
        Err(e) => {
            warn!(target: "mounts", device = %device, error = %e, "STATE mount failed — continuing in ephemeral mode");
            return false;
        }
    }

    // Ensure required subdirectories exist on the STATE partition.
    for subdir in STATE_SUBDIRS {
        let path = format!("{STATE_MOUNT}/{subdir}");
        if let Err(e) = ensure_dir(&path) {
            warn!(target: "mounts", path = %path, error = %e, "failed to create STATE subdir");
        }
    }

    // Bind-mount writable STATE subdirs over read-only rootfs paths so that
    // system daemons (containerd, etc.) can write to them.
    for (subdir, target) in WRITABLE_BIND_MOUNTS {
        let source = format!("{STATE_MOUNT}/{subdir}");
        if let Err(e) = ensure_dir(target) {
            warn!(target: "mounts", path = %target, error = %e, "failed to create bind-mount target");
            continue;
        }
        if is_mounted(target) {
            info!(target: "mounts", mount = target, "already bind-mounted, skipping");
            continue;
        }
        match mount(
            Some(source.as_str()),
            *target,
            None::<&str>,
            MsFlags::MS_BIND,
            None::<&str>,
        ) {
            Ok(()) => info!(target: "mounts", source = %source, mount = target, "bind-mounted writable dir"),
            Err(e) => warn!(target: "mounts", source = %source, mount = target, error = %e, "bind-mount failed"),
        }
    }

    true
}

/// Unmount the STATE partition. Called during shutdown before virtual FS teardown.
pub fn teardown_state() {
    if !is_mounted(STATE_MOUNT) {
        return;
    }
    match nix::mount::umount(STATE_MOUNT) {
        Ok(()) => info!(target: "mounts", mount = STATE_MOUNT, "STATE partition unmounted"),
        Err(e) => warn!(target: "mounts", mount = STATE_MOUNT, error = %e, "STATE unmount failed"),
    }
}

// ── Virtual filesystem teardown ───────────────────────────────────────────────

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
