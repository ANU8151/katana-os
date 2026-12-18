use std::fs;
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::Context;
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
    #[error("failed to {operation} {path}: {source}")]
    IoFailed {
        operation: &'static str,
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

/// All mounts required for a minimal Katana boot, in dependency order.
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
        source: "tmpfs",
        target: "/tmp",
        fstype: "tmpfs",
        flags: MsFlags::MS_NOSUID.union(MsFlags::MS_NODEV),
        data: Some("mode=1777"),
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
        source: "bpffs",
        target: "/sys/fs/bpf",
        fstype: "bpf",
        flags: MsFlags::empty(),
        data: None,
        optional: true,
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
    mount_options_at(&contents, target).is_some()
}

fn mount_options_at<'a>(contents: &'a str, target: &str) -> Option<&'a str> {
    contents.lines().rev().find_map(|line| {
        let mut fields = line.split_whitespace();
        let path = fields.nth(1)?;
        (path == target).then(|| fields.nth(1)).flatten()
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

fn require_mount_dir(path: &str) -> anyhow::Result<()> {
    let metadata = fs::metadata(path).with_context(|| format!("inspect mountpoint {path}"))?;
    anyhow::ensure!(metadata.is_dir(), "mountpoint {path} is not a directory");
    Ok(())
}

/// Ensure `/run` is mounted as tmpfs before PID 1 creates runtime state.
pub fn setup_run() -> Result<(), MountError> {
    ensure_dir("/run")?;
    if is_mounted("/run") {
        info!(target: "mounts", mount = "/run", "already mounted, skipping");
        return Ok(());
    }

    mount(
        Some("tmpfs"),
        "/run",
        Some("tmpfs"),
        MsFlags::MS_NOSUID.union(MsFlags::MS_NODEV),
        Some("mode=0755"),
    )
    .map_err(|e| MountError::MountFailed {
        target: "/run".into(),
        fstype: "tmpfs".into(),
        source: e,
    })?;

    info!(target: "mounts", source = "tmpfs", mount = "/run", fstype = "tmpfs", "mounted");
    Ok(())
}

/// Mount all required filesystems for Katana boot.
///
/// Each mount is idempotent — already-mounted targets are skipped.
/// Optional mounts (e.g. debugfs) report unavailability without failing boot.
pub fn setup() -> Result<(), MountError> {
    for spec in MOUNTS {
        if is_mounted(spec.target) {
            info!(target: "mounts", mount = spec.target, "already mounted, skipping");
            continue;
        }

        if let Err(e) = ensure_dir(spec.target) {
            if spec.optional {
                tracing::info!(
                    target: "mounts",
                    mount = spec.target,
                    error = %e,
                    "optional mount unavailable, skipping"
                );
                continue;
            }
            return Err(e);
        }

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
                tracing::info!(
                    target: "mounts",
                    mount = spec.target,
                    error = %e,
                    "optional mount unavailable, skipping"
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

fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<(), MountError> {
    fs::create_dir_all(dst).map_err(|source| MountError::IoFailed {
        operation: "create directory",
        path: dst.display().to_string(),
        source,
    })?;

    for entry in fs::read_dir(src).map_err(|source| MountError::IoFailed {
        operation: "read directory",
        path: src.display().to_string(),
        source,
    })? {
        let entry = entry.map_err(|source| MountError::IoFailed {
            operation: "read directory entry in",
            path: src.display().to_string(),
            source,
        })?;
        let source_path = entry.path();
        let destination_path = dst.join(entry.file_name());
        let file_type = entry.file_type().map_err(|source| MountError::IoFailed {
            operation: "inspect",
            path: source_path.display().to_string(),
            source,
        })?;

        if file_type.is_dir() {
            copy_dir_recursive(&source_path, &destination_path)?;
        } else if file_type.is_symlink() {
            let target = fs::read_link(&source_path).map_err(|source| MountError::IoFailed {
                operation: "read symlink",
                path: source_path.display().to_string(),
                source,
            })?;
            symlink(&target, &destination_path).map_err(|source| MountError::IoFailed {
                operation: "create symlink",
                path: destination_path.display().to_string(),
                source,
            })?;
        } else if file_type.is_file() {
            fs::copy(&source_path, &destination_path).map_err(|source| MountError::IoFailed {
                operation: "copy file to",
                path: destination_path.display().to_string(),
                source,
            })?;
        }
    }

    Ok(())
}

/// Ensure Kata configuration is writable before any service can start.
///
/// The loader normally establishes this bind mount before switch_root. PID 1
/// repeats the contract as an idempotent fallback for boot paths that bypass or
/// lose the loader mount.
pub fn setup_kata_config_overlay() -> Result<(), MountError> {
    const SOURCE: &str = "/etc/kata-containers";
    const STAGING: &str = "/run/katana/kata-containers";

    if is_mounted(SOURCE) {
        ensure_writable_kata_config(Path::new(SOURCE))?;
        info!(target: "mounts", mount = SOURCE, "Kata config overlay already mounted");
        return Ok(());
    }

    let source = Path::new(SOURCE);
    if !source.is_dir() {
        return Err(MountError::IoFailed {
            operation: "find Kata configuration directory",
            path: SOURCE.into(),
            source: std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "embedded Kata configuration directory is missing",
            ),
        });
    }

    let staging = Path::new(STAGING);
    if staging.exists() {
        fs::remove_dir_all(staging).map_err(|source| MountError::IoFailed {
            operation: "clear transient Kata configuration directory",
            path: STAGING.into(),
            source,
        })?;
    }
    copy_dir_recursive(source, staging)?;
    ensure_writable_kata_config(staging)?;

    mount(
        Some(STAGING),
        SOURCE,
        None::<&str>,
        MsFlags::MS_BIND,
        None::<&str>,
    )
    .map_err(|source| MountError::MountFailed {
        target: SOURCE.into(),
        fstype: "bind".into(),
        source,
    })?;

    info!(
        target: "mounts",
        source = STAGING,
        mount = SOURCE,
        "bind-mounted writable Kata configuration overlay"
    );
    Ok(())
}

fn ensure_writable_kata_config(root: &Path) -> Result<(), MountError> {
    let runtime_dir = root.join("runtime-rs");
    let config = runtime_dir.join("configuration.toml");
    let target = Path::new("../configuration-dragonball.toml");
    let result = (|| -> std::io::Result<()> {
        if root.join("configuration-dragonball.toml").is_file()
            && !fs::read_link(&config).is_ok_and(|link| link == target)
        {
            fs::create_dir_all(&runtime_dir)?;
            match fs::remove_file(&config) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
            symlink(target, &config)?;
        }
        fs::OpenOptions::new().write(true).open(&config)?;
        Ok(())
    })();
    result.map_err(|source| MountError::IoFailed {
        operation: "open writable Kata configuration",
        path: config.display().to_string(),
        source,
    })
}

// ── STATE partition ───────────────────────────────────────────────────────────

const STATE_MOUNT: &str = "/var/lib/katana";
const EPHEMERAL_MOUNT: &str = "/var/lib/katana-data";
const STATE_SUBDIRS: &[&str] = &[
    "pki",
    "pki/tenants",
    "secrets",
    "kernel",
    "etc-katana",
    "workloads",
];

/// Identity and configuration remain on the small persistent STATE partition.
const STATE_BIND_MOUNTS: &[(&str, &str)] = &[("etc-katana", "/etc/katana")];

/// Operational writable state belongs on EPHEMERAL, never on identity STATE.
const OPERATIONAL_SUBDIRS: &[&str] = &["containerd", "tenants", "volumes", "kata-rootfs", "log"];
const OPERATIONAL_BIND_MOUNTS: &[(&str, &str)] = &[
    ("containerd", "/var/lib/containerd"),
    ("tenants", "/var/lib/katana/tenants"),
    ("volumes", "/var/lib/katana/volumes"),
    ("kata-rootfs", "/var/lib/katana/kata-rootfs"),
    ("log", "/var/log/katana"),
];

/// Enumerate all storage block devices from `/sys/block/`.
///
/// Reads the kernel's sysfs block device tree directly — no udev, no static
/// device lists. Returns whole-disk paths followed by their partition paths,
/// sorted alphabetically within each group.
///
/// Skips virtual/optical device types: loop, ram, sr, zram, fd, dm-*.
fn try_enumerate_storage_devices() -> std::io::Result<Vec<String>> {
    let mut devices = Vec::new();

    let block_dir = fs::read_dir("/sys/block")?;

    for disk_entry in block_dir {
        let disk_entry = match disk_entry {
            Ok(entry) => entry,
            Err(e) => {
                warn!(target: "mounts", error = %e, "cannot read sysfs block device entry");
                continue;
            }
        };
        let disk_name = disk_entry.file_name().to_string_lossy().to_string();

        // Skip non-storage device classes.
        if disk_name.starts_with("loop")
            || disk_name.starts_with("ram")
            || disk_name.starts_with("sr")
            || disk_name.starts_with("zram")
            || disk_name.starts_with("fd")
            || disk_name.starts_with("dm-")
        {
            continue;
        }

        // Whole disk.
        devices.push(format!("/dev/{disk_name}"));

        // Partitions: subdirs of /sys/block/<disk>/ whose name starts with the
        // disk name (e.g. "sda" → "sda1"; "nvme0n1" → "nvme0n1p1").
        let sub_entries = match fs::read_dir(disk_entry.path()) {
            Ok(entries) => entries,
            Err(e) => {
                warn!(target: "mounts", disk = %disk_name, error = %e, "cannot enumerate disk partitions");
                continue;
            }
        };
        let mut parts = Vec::new();
        for part_entry in sub_entries {
            let part_entry = match part_entry {
                Ok(entry) => entry,
                Err(e) => {
                    warn!(target: "mounts", disk = %disk_name, error = %e, "cannot read partition sysfs entry");
                    continue;
                }
            };
            let part_name = part_entry.file_name().to_string_lossy().to_string();
            if part_name.starts_with(&disk_name) && part_entry.path().is_dir() {
                parts.push(format!("/dev/{part_name}"));
            }
        }
        parts.sort();
        devices.extend(parts);
    }

    devices.sort();
    Ok(devices)
}

/// Read the ext4 volume label from a block device's superblock (no udev required).
///
/// The ext4 superblock starts at byte 1024; `s_volume_name` is at offset 120
/// within the superblock (absolute byte 1144), and is 16 null-padded bytes.
fn read_ext4_label(device: &str) -> Option<String> {
    match try_read_ext4_label(device) {
        Ok(label) => label,
        Err(e) => {
            warn!(target: "mounts", device = %device, error = %e, "failed to probe ext4 label");
            None
        }
    }
}

fn try_read_ext4_label(device: &str) -> std::io::Result<Option<String>> {
    let mut f = fs::File::open(device)?;
    f.seek(SeekFrom::Start(1080))?;
    let mut magic = [0u8; 2];
    f.read_exact(&mut magic)?;
    if u16::from_le_bytes(magic) != 0xEF53 {
        return Ok(None);
    }
    f.seek(SeekFrom::Start(1144))?;
    let mut label = [0u8; 16];
    f.read_exact(&mut label)?;
    let label = std::str::from_utf8(&label)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    let label = label.trim_end_matches('\0');
    if label.is_empty() {
        Ok(None)
    } else {
        Ok(Some(label.to_string()))
    }
}

/// Search a GPT disk's partition table for a partition named `target_name`.
///
/// Reads the GPT header and partition entries directly from the block device
/// (pure Rust, no external tools). Returns the kernel device path for the
/// matching partition (e.g. `/dev/sda1`, `/dev/nvme0n1p2`), or `None` if the
/// disk has no GPT or no matching partition.
///
/// GPT layout (UEFI spec §5.3):
///   - LBA 0 : Protective MBR
///   - LBA 1 : GPT header — signature "EFI PART" at offset 0
///   - LBA 2+: Partition entry array (128 bytes per entry by default)
///     - bytes 0–15  : partition type GUID
///     - bytes 56–127: partition name, UTF-16LE, null-padded
fn find_gpt_partition_named(disk_dev: &str, target_name: &str) -> Option<String> {
    match try_find_gpt_partition_named(disk_dev, target_name) {
        Ok(partition) => partition,
        Err(e) => {
            warn!(target: "mounts", device = %disk_dev, error = %e, "failed to probe GPT partition table");
            None
        }
    }
}

fn try_find_gpt_partition_named(
    disk_dev: &str,
    target_name: &str,
) -> std::io::Result<Option<String>> {
    let mut f = fs::File::open(disk_dev)?;

    // GPT header at LBA 1 = byte 512.
    f.seek(SeekFrom::Start(512))?;
    let mut hdr = [0u8; 92];
    f.read_exact(&mut hdr)?;

    if hdr.get(0..8) != Some(b"EFI PART".as_slice()) {
        return Ok(None); // Not a GPT disk.
    }

    let entry_lba = u64::from_le_bytes(read_array::<8>(&hdr, 72, "GPT entry LBA")?);
    let num_entries = u32::from_le_bytes(read_array::<4>(&hdr, 80, "GPT entry count")?);
    let entry_size = u64::from(u32::from_le_bytes(read_array::<4>(
        &hdr,
        84,
        "GPT entry size",
    )?));

    if entry_size < 128 || num_entries > 128 {
        warn!(
            target: "mounts",
            device = %disk_dev,
            num_entries,
            entry_size,
            "GPT header failed sanity check"
        );
        return Ok(None);
    }
    let entry_len = usize::try_from(entry_size).map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "GPT entry size is too large",
        )
    })?;

    for i in 0..num_entries {
        let offset = entry_lba
            .checked_mul(512)
            .and_then(|base| {
                u64::from(i)
                    .checked_mul(entry_size)
                    .and_then(|delta| base.checked_add(delta))
            })
            .ok_or_else(|| {
                std::io::Error::new(std::io::ErrorKind::InvalidData, "GPT entry offset overflow")
            })?;
        f.seek(SeekFrom::Start(offset))?;
        let mut entry = vec![0u8; entry_len];
        f.read_exact(&mut entry)?;

        // Empty entry: type GUID all zeros.
        let partition_type = entry.get(0..16).ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::InvalidData, "GPT entry is truncated")
        })?;
        if partition_type.iter().all(|&b| b == 0) {
            continue;
        }

        // Partition name: bytes 56–127, UTF-16LE, null-terminated.
        let name_bytes = entry.get(56..128).ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "GPT name field is truncated",
            )
        })?;
        let mut name_u16 = Vec::with_capacity(name_bytes.len() / 2);
        for pair in name_bytes.chunks_exact(2) {
            name_u16.push(u16::from_le_bytes(read_array::<2>(
                pair,
                0,
                "GPT name code unit",
            )?));
        }
        let part_name: String = char::decode_utf16(name_u16.iter().copied())
            .map(|r| r.unwrap_or(char::REPLACEMENT_CHARACTER))
            .take_while(|&c| c != '\0')
            .collect();

        if part_name != target_name {
            continue;
        }

        // Linux partition device numbers match GPT entry indexes, not the
        // count of non-empty entries.
        let part_number = i + 1;
        let part_dev = partition_device_path(disk_dev, part_number);

        info!(
            target: "mounts",
            disk = %disk_dev,
            partition = %part_dev,
            name = %part_name,
            "GPT partition match"
        );
        return Ok(Some(part_dev));
    }

    Ok(None)
}

fn read_array<const N: usize>(bytes: &[u8], start: usize, field: &str) -> std::io::Result<[u8; N]> {
    let end = start.checked_add(N).ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::InvalidData, "byte range overflow")
    })?;
    let slice = bytes.get(start..end).ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("{field} is truncated"),
        )
    })?;
    slice.try_into().map_err(|_| {
        std::io::Error::new(std::io::ErrorKind::InvalidData, format!("invalid {field}"))
    })
}

fn block_device_name(dev: &str) -> Option<&str> {
    dev.strip_prefix("/dev/").filter(|name| !name.is_empty())
}

fn is_partition_device(dev: &str) -> std::io::Result<bool> {
    let Some(name) = block_device_name(dev) else {
        return Ok(false);
    };
    let path = Path::new("/sys/class/block").join(name).join("partition");
    match fs::metadata(path) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

fn partition_device_path(disk_dev: &str, partition_number: u32) -> String {
    let disk_base = disk_dev.trim_start_matches("/dev/");
    if disk_base
        .chars()
        .next_back()
        .is_some_and(|c| c.is_ascii_digit())
    {
        format!("/dev/{disk_base}p{partition_number}")
    } else {
        format!("/dev/{disk_base}{partition_number}")
    }
}

fn early_block_discovery_enabled() -> bool {
    fs::read_to_string("/proc/cmdline")
        .map(|cmdline| {
            cmdline
                .split_whitespace()
                .any(|token| token == "katana.storage.early-discovery=1")
        })
        .unwrap_or(false)
}

/// Detect the STATE block device.
///
/// Resolution order (mirrors Talos Linux's block device resolution):
///   1. Kernel cmdline `katana.state=<dev>` — explicit override
///   2. `/dev/disk/by-label/KATANA_STATE` symlink — if udev is running
///   3. `/sys/block/` enumeration:
///      a. ext4 label "KATANA_STATE" read directly from superblock
///      b. GPT partition named "KATANA_STATE" on any disk
///   4. Opt-in recovery only: virtio blank-disk fallback
fn detect_state_device() -> std::io::Result<Option<String>> {
    if let Ok(dev) = std::env::var("KATANA_STATE_DEVICE_BOOTSTRAP") {
        if Path::new(&dev).exists() {
            info!(target: "mounts", device = %dev, "STATE device selected by installer");
            return Ok(Some(dev));
        }
    }

    // 1. Kernel cmdline.
    if let Ok(cmdline) = fs::read_to_string("/proc/cmdline") {
        for token in cmdline.split_whitespace() {
            if let Some(dev) = token.strip_prefix("katana.state=") {
                if Path::new(dev).exists() {
                    info!(target: "mounts", device = %dev, "STATE device from cmdline");
                    return Ok(Some(dev.to_string()));
                }
                warn!(target: "mounts", device = %dev, "cmdline STATE device not found");
            }
        }
    }

    // The loader publishes GPT links for the disk supplying the verified root.
    for link in [
        "/dev/disk/by-partlabel/KATANA_STATE",
        "/dev/disk/by-label/KATANA_STATE",
    ] {
        match fs::canonicalize(link) {
            Ok(device) => return Ok(Some(device.to_string_lossy().into_owned())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => warn!(target: "mounts", "resolve STATE device {link}: {e}"),
        }
    }

    // 3. Enumerate /sys/block/ — hardware-agnostic, no udev, no hardcoded paths.
    // Reading existing ext4 labels and GPT names is non-destructive and is
    // required before udev-style symlinks exist. The blank-disk fallback below
    // remains explicitly opt-in so PID 1 never claims an arbitrary disk.
    let candidates = try_enumerate_storage_devices()?;
    let mut virtio_fallback: Option<String> = None;

    for dev in &candidates {
        if !Path::new(dev).exists() {
            continue;
        }

        // 3a. ext4 label scan (works on whole disks and pre-formatted partitions).
        if read_ext4_label(dev).as_deref() == Some("KATANA_STATE") {
            info!(target: "mounts", device = %dev, "STATE device found by ext4 label");
            return Ok(Some(dev.clone()));
        }

        // 3b. GPT partition name scan (works before formatting; whole disks only).
        // Partitions are reported separately in `candidates`; skip them here to
        // avoid reading GPT from a partition device.
        let is_whole_disk = match is_partition_device(dev) {
            Ok(is_partition) => !is_partition,
            Err(e) => {
                warn!(target: "mounts", device = %dev, error = %e, "cannot determine block-device partition status");
                continue;
            }
        };
        if is_whole_disk {
            if let Some(part_dev) = find_gpt_partition_named(dev, "KATANA_STATE") {
                if Path::new(&part_dev).exists() {
                    info!(target: "mounts", device = %part_dev, "STATE device found by GPT name");
                    return Ok(Some(part_dev));
                }
                warn!(target: "mounts", device = %part_dev, "GPT STATE partition has no device node");
            }
        }

        // Track the first existing virtio whole disk for the blank-disk fallback.
        if virtio_fallback.is_none() && dev.starts_with("/dev/vd") && is_whole_disk {
            virtio_fallback = Some(dev.clone());
        }
    }

    // 4. Virtio blank-disk fallback for QEMU bootstrap (no label/GPT yet).
    // Restricted to virtio to avoid accidentally claiming a SATA/NVMe drive
    // on real hardware.
    let blank_fallback_enabled = early_block_discovery_enabled();
    if blank_fallback_enabled {
        if let Some(dev) = virtio_fallback {
            info!(target: "mounts", device = %dev, "STATE device fallback (blank virtio disk)");
            return Ok(Some(dev));
        }
    }

    Ok(None)
}

fn emit_state_retry_telemetry() {
    let message = "STATE partition not settled yet, retrying...";
    tracing::trace!(target: "mounts", "{message}");
    let line = format!("<5>katana-machine: {message}\n");
    for destination in ["/dev/kmsg", "/dev/ttyS0"] {
        if let Ok(mut output) = fs::OpenOptions::new().write(true).open(destination) {
            let _ = output.write_all(line.as_bytes());
        }
    }
}

fn wait_for_state_device_with<F>(
    timeout: Duration,
    interval: Duration,
    mut probe: F,
) -> std::io::Result<Option<PathBuf>>
where
    F: FnMut() -> std::io::Result<Option<PathBuf>>,
{
    let deadline = Instant::now() + timeout;
    let mut retry_logged = false;

    loop {
        let probe_error = match probe() {
            Ok(Some(device)) => {
                if retry_logged {
                    info!(target: "mounts", device = %device.display(), "STATE partition settled during early-boot discovery window");
                }
                return Ok(Some(device));
            }
            Ok(None) => None,
            Err(error) => Some(error),
        };

        if !retry_logged {
            emit_state_retry_telemetry();
            retry_logged = true;
        }

        let now = Instant::now();
        if now >= deadline {
            if let Some(error) = probe_error {
                return Err(error);
            }
            info!(target: "mounts", timeout_ms = timeout.as_millis(), "STATE partition absent after bounded discovery window");
            return Ok(None);
        }
        std::thread::sleep(interval.min(deadline - now));
    }
}

/// Resolve a persistent STATE device during a bounded physical-storage settle
/// window. This function intentionally blocks and must run through an awaited
/// `tokio::task::spawn_blocking` handle in PID 1.
pub fn wait_for_state_device(
    timeout: Duration,
    interval: Duration,
) -> std::io::Result<Option<PathBuf>> {
    wait_for_state_device_with(timeout, interval, || {
        detect_state_device().map(|device| device.map(PathBuf::from))
    })
}

/// Locate the operational writable-data partition. Unlike STATE, there is no
/// blank-device fallback: claiming an arbitrary disk for runtime data is unsafe.
fn detect_ephemeral_device() -> std::io::Result<Option<String>> {
    if let Ok(cmdline) = fs::read_to_string("/proc/cmdline") {
        for token in cmdline.split_whitespace() {
            if let Some(dev) = token.strip_prefix("katana.ephemeral=") {
                if Path::new(dev).exists() {
                    info!(target: "mounts", device = %dev, "EPHEMERAL device from cmdline");
                    return Ok(Some(dev.to_string()));
                }
                warn!(target: "mounts", device = %dev, "cmdline EPHEMERAL device not found");
            }
        }
    }

    for link in [
        "/dev/disk/by-partlabel/KATANA_EPHEMERAL",
        "/dev/disk/by-label/KATANA_EPHEMERAL",
    ] {
        match fs::canonicalize(link) {
            Ok(device) => return Ok(Some(device.to_string_lossy().into_owned())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => warn!(target: "mounts", "resolve EPHEMERAL device {link}: {e}"),
        }
    }

    if !early_block_discovery_enabled() {
        return Ok(None);
    }

    for dev in try_enumerate_storage_devices()? {
        if !Path::new(&dev).exists() {
            continue;
        }
        if read_ext4_label(&dev).as_deref() == Some("KATANA_EPHEMERAL") {
            return Ok(Some(dev));
        }
        let is_whole_disk = match is_partition_device(&dev) {
            Ok(partition) => !partition,
            Err(e) => {
                warn!(target: "mounts", device = %dev, error = %e, "cannot determine EPHEMERAL candidate type");
                continue;
            }
        };
        if is_whole_disk {
            if let Some(part_dev) = find_gpt_partition_named(&dev, "KATANA_EPHEMERAL") {
                if Path::new(&part_dev).exists() {
                    return Ok(Some(part_dev));
                }
            }
        }
    }
    Ok(None)
}

/// Return true if `device` contains an ext4 superblock.
///
/// Checks the magic bytes at offset 1080 (superblock base 1024 + magic offset 56).
fn is_ext4(device: &str) -> Option<bool> {
    match try_is_ext4(device) {
        Ok(is_ext4) => Some(is_ext4),
        Err(e) => {
            warn!(target: "mounts", device = %device, error = %e, "failed to probe ext4 magic");
            None
        }
    }
}

fn try_is_ext4(device: &str) -> std::io::Result<bool> {
    let mut f = fs::File::open(device)?;
    f.seek(SeekFrom::Start(1080))?;
    let mut magic = [0u8; 2];
    f.read_exact(&mut magic)?;
    // ext4 magic: 0xEF53 little-endian → bytes [0x53, 0xEF]
    Ok(magic == [0x53, 0xEF])
}

// ── LUKS2 encryption helpers ──────────────────────────────────────────────────

/// Check if `device` has a LUKS2 header (by running `cryptsetup isLuks`).
pub fn is_luks2(device: &str) -> bool {
    match std::process::Command::new("cryptsetup")
        .args(["isLuks", "--verbose", device])
        .status()
    {
        Ok(s) => s.success(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            warn!(target: "mounts", "cryptsetup not found — cannot check LUKS2 header");
            false
        }
        Err(e) => {
            warn!(target: "mounts", device = %device, error = %e, "cryptsetup isLuks error");
            false
        }
    }
}

/// Format `device` as LUKS2 + ext4.
///
/// `key_file` must be a path to a file containing the raw encryption key.
/// Returns `true` on success.
pub fn format_luks2_state(device: &str, key_file: &str) -> bool {
    // luksFormat
    let fmt = std::process::Command::new("cryptsetup")
        .args([
            "luksFormat",
            "--type",
            "luks2",
            "--batch-mode",
            "--key-file",
            key_file,
            device,
        ])
        .output();
    match fmt {
        Ok(out) if out.status.success() => {
            info!(target: "mounts", device = %device, "LUKS2 header created");
        }
        Ok(out) => {
            warn!(
                target: "mounts",
                device = %device,
                "cryptsetup luksFormat failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
            return false;
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            warn!(target: "mounts", "cryptsetup not found — cannot create LUKS2 volume");
            return false;
        }
        Err(e) => {
            warn!(target: "mounts", error = %e, "luksFormat command error");
            return false;
        }
    }

    // luksOpen → /dev/mapper/katana-state
    let open = std::process::Command::new("cryptsetup")
        .args(["luksOpen", "--key-file", key_file, device, "katana-state"])
        .status();
    match open {
        Ok(s) if s.success() => info!(target: "mounts", "LUKS2 device opened as katana-state"),
        Ok(s) => {
            warn!(target: "mounts", code = %s, "cryptsetup luksOpen failed after format");
            return false;
        }
        Err(e) => {
            warn!(target: "mounts", error = %e, "luksOpen command error");
            return false;
        }
    }

    // mkfs.ext4 on the mapper device.
    let formatted = format_ext4("/dev/mapper/katana-state");
    if !formatted {
        warn!(target: "mounts", "ext4 format on LUKS2 mapper failed");
        let _ = std::process::Command::new("cryptsetup")
            .args(["luksClose", "katana-state"])
            .status();
        return false;
    }

    // Close — caller will re-open before mounting.
    let _ = std::process::Command::new("cryptsetup")
        .args(["luksClose", "katana-state"])
        .status();

    true
}

/// Open an existing LUKS2 device and map to `/dev/mapper/katana-state`.
///
/// Returns the mapper device path (`/dev/mapper/katana-state`) on success.
pub fn open_luks_state(device: &str, key_file: &str) -> Option<String> {
    let mapper = "/dev/mapper/katana-state";

    // Already open?
    if Path::new(mapper).exists() {
        info!(target: "mounts", mapper = %mapper, "LUKS2 device already open");
        return Some(mapper.to_string());
    }

    let status = std::process::Command::new("cryptsetup")
        .args(["luksOpen", "--key-file", key_file, device, "katana-state"])
        .status();

    match status {
        Ok(s) if s.success() => {
            info!(target: "mounts", device = %device, mapper = %mapper, "LUKS2 device opened");
            Some(mapper.to_string())
        }
        Ok(s) => {
            warn!(target: "mounts", device = %device, code = %s, "cryptsetup luksOpen failed");
            None
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            warn!(target: "mounts", "cryptsetup not found — cannot open LUKS2 device");
            None
        }
        Err(e) => {
            warn!(target: "mounts", error = %e, "luksOpen command error");
            None
        }
    }
}

/// Format `device` as ext4 with label KATANA_STATE.
///
/// Tries `mkfs.ext4` then `mke2fs`. Returns true on success.
fn format_ext4(device: &str) -> bool {
    match format_named_ext4(device, "KATANA_STATE") {
        Ok(()) => true,
        Err(error) => {
            warn!(target: "mounts", "{error:#}");
            false
        }
    }
}

fn format_named_ext4(device: &str, label: &str) -> anyhow::Result<()> {
    for cmd in &["mkfs.ext4", "mke2fs"] {
        match std::process::Command::new(cmd)
            .args(["-L", label, "-F", device])
            .output()
        {
            Ok(out) if out.status.success() => {
                info!(target: "mounts", "formatted {device} as ext4 with label {label}");
                return Ok(());
            }
            Ok(out) => {
                anyhow::bail!(
                    "{cmd} failed to format {device} as {label}: {}",
                    String::from_utf8_lossy(&out.stderr).trim()
                );
            }
            // Binary not found — try the next one.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => {
                return Err(e)
                    .with_context(|| format!("execute {cmd} to format {device} as {label}"))
            }
        }
    }
    anyhow::bail!("no ext4 formatter found (mkfs.ext4, mke2fs) for {device} ({label})")
}

/// Mount the STATE partition at `/var/lib/katana`.
///
/// If encryption is enabled (`katana.state.encrypt=0` absent from cmdline),
/// attempts to open the LUKS2 container (or create one on blank devices).
/// Falls back to plain ext4 if the device is already formatted without LUKS.
///
/// Returns `true` if the partition was successfully mounted, `false` if no
/// device was found or mounting failed (boot continues in ephemeral mode).
pub fn mount_state() -> bool {
    mount_state_catching(None)
}

/// Mount a STATE device already resolved by the awaited early-boot discovery
/// task. Using the returned path avoids a second discovery race.
pub fn mount_state_device(device: &Path) -> bool {
    mount_state_catching(Some(device.to_string_lossy().into_owned()))
}

fn mount_state_catching(device: Option<String>) -> bool {
    match std::panic::catch_unwind(|| mount_state_inner(device)) {
        Ok(mounted) => mounted,
        Err(payload) => {
            let msg = if let Some(s) = payload.downcast_ref::<&str>() {
                *s
            } else if let Some(s) = payload.downcast_ref::<String>() {
                s.as_str()
            } else {
                "unknown panic"
            };
            tracing::error!(
                target: "mounts",
                panic = %msg,
                "STATE mount path panicked — continuing in ephemeral mode"
            );
            false
        }
    }
}

fn mount_state_inner(resolved_device: Option<String>) -> bool {
    let raw_device = match resolved_device {
        Some(device) => device,
        None => match detect_state_device() {
            Ok(Some(device)) => device,
            Ok(None) => {
                warn!(
                    target: "mounts",
                    "no STATE partition found — /var/lib/katana is ephemeral \
                     (create one with: make -C build state-disk)"
                );
                return false;
            }
            Err(e) => {
                warn!(
                    target: "mounts",
                    error = %e,
                    "STATE device discovery failed — continuing in ephemeral mode"
                );
                return false;
            }
        },
    };

    if is_mounted(STATE_MOUNT) {
        info!(target: "mounts", mount = STATE_MOUNT, "STATE already mounted, skipping");
        return true;
    }

    if let Err(e) = require_mount_dir(STATE_MOUNT) {
        warn!(target: "mounts", "STATE mountpoint for {raw_device}: {e:#}");
        return false;
    }

    // ── LUKS2 encryption path ─────────────────────────────────────────────────
    let mount_device: String = if crate::key_manager::is_encryption_enabled() {
        let key = match crate::key_manager::load_or_generate_key() {
            Ok(k) => k,
            Err(e) => {
                tracing::error!(error = %e, "/dev/urandom unavailable — cannot generate STATE encryption key; aborting mount");
                return false;
            }
        };
        crate::key_manager::write_key_to_tmpfs(&key);
        let key_file = "/run/katana/state.key";

        if is_luks2(&raw_device) {
            // Existing LUKS2 volume — just open it.
            match open_luks_state(&raw_device, key_file) {
                Some(mapper) => mapper,
                None => {
                    warn!(
                        target: "mounts",
                        device = %raw_device,
                        "failed to open LUKS2 device — \
                         check that the correct key is supplied via katana.state.key="
                    );
                    return false;
                }
            }
        } else {
            match is_ext4(&raw_device) {
                Some(false) => {
                    // Blank device — format as LUKS2 + ext4.
                    warn!(
                        target: "mounts",
                        device = %raw_device,
                        "blank device: creating LUKS2 encrypted STATE partition"
                    );
                    if !format_luks2_state(&raw_device, key_file) {
                        warn!(target: "mounts", "LUKS2 format failed — continuing in ephemeral mode");
                        return false;
                    }
                    match open_luks_state(&raw_device, key_file) {
                        Some(mapper) => mapper,
                        None => {
                            warn!(target: "mounts", "failed to open LUKS2 device after format");
                            return false;
                        }
                    }
                }
                Some(true) => {
                    // Device already has a plain ext4 filesystem — migration path.
                    // Mount as-is and warn the operator.
                    warn!(
                        target: "mounts",
                        device = %raw_device,
                        "STATE device has unencrypted ext4 — mounting as plain ext4 \
                         (migration: backup, wipe, and let Katana re-format as LUKS2)"
                    );
                    raw_device.clone()
                }
                None => {
                    warn!(target: "mounts", device = %raw_device, "STATE filesystem probe failed — continuing in ephemeral mode");
                    return false;
                }
            }
        }
    } else {
        // Encryption disabled via cmdline.
        info!(target: "mounts", "STATE encryption disabled (katana.state.encrypt=0)");

        // Format plain ext4 if blank.
        let Some(device_is_ext4) = is_ext4(&raw_device) else {
            warn!(target: "mounts", device = %raw_device, "STATE filesystem probe failed — continuing in ephemeral mode");
            return false;
        };
        if !device_is_ext4 {
            warn!(target: "mounts", device = %raw_device, "STATE device is not ext4, attempting format");
            if !format_ext4(&raw_device) {
                warn!(target: "mounts", "STATE partition unusable — continuing in ephemeral mode");
                return false;
            }
        }
        raw_device.clone()
    };

    match mount(
        Some(mount_device.as_str()),
        STATE_MOUNT,
        Some("ext4"),
        MsFlags::MS_RELATIME,
        None::<&str>,
    ) {
        Ok(()) => {
            info!(
                target: "mounts",
                device = %mount_device,
                raw = %raw_device,
                mount = STATE_MOUNT,
                "STATE partition mounted on {mount_device} at {STATE_MOUNT}"
            );
        }
        Err(e) => {
            warn!(target: "mounts", device = %mount_device, error = %e, "STATE mount failed — continuing in ephemeral mode");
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

    // Seed STATE/etc-katana with missing squashfs defaults on first use.
    //
    // The bind-mount below overlays STATE/etc-katana onto /etc/katana, hiding the
    // squashfs copies of api.yaml, runtime.yaml, etc. On an installed STATE disk,
    // the installer may have written only config.yaml, so the directory is not
    // empty but still lacks service defaults. Copy any missing defaults before
    // mounting so they are visible after the overlay is applied. Existing files
    // in STATE are never overwritten.
    {
        let state_etc = format!("{STATE_MOUNT}/etc-katana");
        let squashfs_etc = "/etc/katana";
        if let Ok(entries) = fs::read_dir(squashfs_etc) {
            let mut seeded = 0usize;
            for entry in entries.flatten() {
                let dst = std::path::PathBuf::from(&state_etc).join(entry.file_name());
                if !dst.exists() {
                    if let Err(e) = fs::copy(entry.path(), &dst) {
                        warn!(
                            target: "mounts",
                            src = %entry.path().display(),
                            dst = %dst.display(),
                            error = %e,
                            "failed to seed etc-katana default"
                        );
                    } else {
                        seeded += 1;
                    }
                }
            }
            if seeded > 0 {
                info!(
                    target: "mounts",
                    seeded,
                    "seeded missing STATE/etc-katana squashfs defaults"
                );
            }
        }
    }

    true
}

fn require_writable_mount(target: &str) -> anyhow::Result<()> {
    let mounts = fs::read_to_string("/proc/mounts").context("read /proc/mounts")?;
    anyhow::ensure!(
        mount_options_at(&mounts, target)
            .is_some_and(|options| options.split(',').any(|option| option == "rw")),
        "{target} is not mounted read-write"
    );
    Ok(())
}

fn bind_subdirectories(source_root: &str, bindings: &[(&str, &str)]) -> anyhow::Result<()> {
    for (subdir, target) in bindings {
        let source = format!("{source_root}/{subdir}");
        // Only the targets below the already-mounted STATE can be created.
        // The other targets are packaged directories on immutable squashfs.
        if Path::new(target).starts_with(STATE_MOUNT) {
            ensure_dir(target)?;
        } else {
            require_mount_dir(target)?;
        }
        if !is_mounted(target) {
            mount(
                Some(source.as_str()),
                *target,
                None::<&str>,
                MsFlags::MS_BIND,
                None::<&str>,
            )
            .with_context(|| format!("bind-mount {source} on {target}"))?;
        }
        require_writable_mount(target)?;
        info!(target: "mounts", "bind-mounted writable dir {source} on {target}");
    }
    Ok(())
}

/// Complete the persistent storage mounts before PID 1 launches services.
/// A disk boot requires the installed EPHEMERAL partition. A live boot with
/// only a STATE disk can still use tmpfs for runtime data.
pub fn setup_persistent_runtime(boot_root: Option<&str>) -> anyhow::Result<()> {
    require_writable_mount(STATE_MOUNT)?;
    bind_subdirectories(STATE_MOUNT, STATE_BIND_MOUNTS)?;

    require_mount_dir(EPHEMERAL_MOUNT)?;
    if !is_mounted(EPHEMERAL_MOUNT) {
        if let Err(error) = mount_ephemeral_partition(boot_root) {
            if boot_root.is_some() {
                return Err(error);
            }
            warn!(target: "mounts", "using tmpfs at {EPHEMERAL_MOUNT}: {error:#}");
            mount(
                Some("tmpfs"),
                EPHEMERAL_MOUNT,
                Some("tmpfs"),
                MsFlags::MS_NOSUID | MsFlags::MS_NODEV,
                Some("mode=0755"),
            )
            .with_context(|| format!("mount tmpfs on {EPHEMERAL_MOUNT}"))?;
        }
    }
    require_writable_mount(EPHEMERAL_MOUNT)?;
    for subdir in OPERATIONAL_SUBDIRS {
        ensure_dir(&format!("{EPHEMERAL_MOUNT}/{subdir}"))?;
    }
    bind_subdirectories(EPHEMERAL_MOUNT, OPERATIONAL_BIND_MOUNTS)
}

fn mount_ephemeral_partition(boot_root: Option<&str>) -> anyhow::Result<()> {
    let device = detect_ephemeral_device()
        .context("discover KATANA_EPHEMERAL")?
        .context("no KATANA_EPHEMERAL partition found")?;
    if !try_is_ext4(&device).with_context(|| format!("probe ext4 on {device}"))? {
        let root = boot_root.with_context(|| format!("{device} is not ext4"))?;
        format_blank_ephemeral(&device, root)?;
    }
    mount(
        Some(device.as_str()),
        EPHEMERAL_MOUNT,
        Some("ext4"),
        MsFlags::MS_RELATIME,
        None::<&str>,
    )
    .with_context(|| format!("mount EPHEMERAL {device} at {EPHEMERAL_MOUNT}"))?;
    info!(target: "mounts", "EPHEMERAL partition mounted on {device} at {EPHEMERAL_MOUNT}");
    Ok(())
}

fn format_blank_ephemeral(device: &str, boot_root: &str) -> anyhow::Result<()> {
    let sysfs_device = |path: &str| -> anyhow::Result<PathBuf> {
        let path =
            fs::canonicalize(path).with_context(|| format!("resolve block device {path}"))?;
        let name = path
            .file_name()
            .with_context(|| format!("missing device name in {}", path.display()))?;
        let sysfs = Path::new("/sys/class/block").join(name);
        fs::canonicalize(&sysfs)
            .with_context(|| format!("resolve sysfs device {}", sysfs.display()))
    };
    let partition = sysfs_device(device)?;
    let root_partition = sysfs_device(boot_root)?;
    let uevent = partition.join("uevent");
    let properties =
        fs::read_to_string(&uevent).with_context(|| format!("read {}", uevent.display()))?;
    anyhow::ensure!(
        partition.parent() == root_partition.parent()
            && root_partition.join("partition").is_file()
            && properties
                .lines()
                .any(|line| line == "PARTNAME=KATANA_EPHEMERAL"),
        "{device} is not the KATANA_EPHEMERAL partition on the boot disk for {boot_root}"
    );

    // A missing ext4 superblock alone cannot distinguish a blank partition
    // from a different filesystem. Probe signatures without changing them.
    let output = std::process::Command::new("wipefs")
        .args(["--no-act", "--noheadings", "--output", "TYPE", "--", device])
        .output()
        .with_context(|| format!("probe existing signatures on {device} with wipefs"))?;
    anyhow::ensure!(
        output.status.success(),
        "wipefs could not probe {device}: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    anyhow::ensure!(
        output.stdout.iter().all(u8::is_ascii_whitespace),
        "{device} has existing signatures ({}), refusing to format EPHEMERAL",
        String::from_utf8_lossy(&output.stdout).trim()
    );
    format_named_ext4(device, "KATANA_EPHEMERAL")
}

/// Construct the writable runtime directory tree for ephemeral (no STATE disk) mode.
///
/// Talos principle: the supervisor must never start with missing directories.
/// When no persistent STATE partition is available we mount tmpfs shadows over the
/// read-only squashfs paths and then explicitly create every directory that a
/// supervised service might need.  This eliminates "cannot open persistent log"
/// and "Exit 1" crashes caused by EROFS / ENOENT on the immutable rootfs.
///
/// Called by `katana-init` immediately after `mount_state()` returns `false`.
pub fn setup_ephemeral_dirs() {
    info!(target: "mounts", "STATE disk absent — building ephemeral writable dir tree");

    // Mount a tmpfs over /var/lib and /var/log which are read-only on the squashfs
    // rootfs.  This shadows the squashfs paths, giving all services a writable base.
    // /run is already on tmpfs (mounted by setup() above).
    for (target, opts) in &[("/var/lib", "mode=0755"), ("/var/log", "mode=0755")] {
        if is_mounted(target) {
            info!(target: "mounts", mount = target, "already mounted — skipping ephemeral tmpfs");
            continue;
        }
        if let Err(e) = ensure_dir(target) {
            warn!(target: "mounts", path = target, error = %e, "ephemeral: cannot create mount point");
            continue;
        }
        match mount(
            Some("tmpfs"),
            *target,
            Some("tmpfs"),
            MsFlags::MS_NOSUID | MsFlags::MS_NODEV,
            Some(*opts),
        ) {
            Ok(()) => info!(target: "mounts", mount = target, "ephemeral: tmpfs mounted"),
            Err(e) => {
                warn!(target: "mounts", mount = target, error = %e, "ephemeral: tmpfs mount failed — dirs may be read-only")
            }
        }
    }

    // Explicit directory tree matching what the STATE partition normally provides.
    // Every entry is intentional: a missing dir is a silent crash cause.
    let dirs: &[&str] = &[
        // katana state
        "/var/lib/katana",
        "/var/lib/katana/pki",
        "/var/lib/katana/pki/tenants",
        "/var/lib/katana/tenants",
        "/var/lib/katana/volumes",
        "/var/lib/katana/workloads",
        "/var/lib/katana/secrets",
        "/var/lib/katana/kernel",
        "/var/lib/katana/kata-rootfs",
        "/var/lib/katana/containerd",
        "/var/lib/katana/etc-katana",
        "/var/lib/katana/log",
        // containerd runtime
        "/var/lib/containerd",
        "/var/lib/containerd/io.containerd.snapshotter.v1.overlayfs",
        // logs
        "/var/log/katana",
        // runtime sockets / tmpfiles (already on /run tmpfs — ensure subdirs exist)
        "/run/katana",
        "/run/containerd",
        "/run/kata-containers",
    ];

    for dir in dirs {
        match fs::create_dir_all(dir) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => {
                warn!(target: "mounts", path = dir, error = %e, "ephemeral: failed to create dir")
            }
        }
    }

    // Seed ephemeral /var/lib/katana/etc-katana from squashfs defaults so that
    // services find their config files.  Mirrors the STATE-mounted seed logic.
    let squashfs_etc = "/etc/katana";
    let ephemeral_etc = "/var/lib/katana/etc-katana";
    if let Ok(entries) = fs::read_dir(squashfs_etc) {
        for entry in entries.flatten() {
            let dst = std::path::PathBuf::from(ephemeral_etc).join(entry.file_name());
            if !dst.exists() {
                let _ = fs::copy(entry.path(), &dst);
            }
        }
    }

    info!(target: "mounts", "ephemeral dir tree ready — all service data paths are writable");
}

/// Unmount the STATE partition. Called during shutdown before virtual FS teardown.
pub fn teardown_state() {
    for (_, target) in OPERATIONAL_BIND_MOUNTS
        .iter()
        .rev()
        .chain(STATE_BIND_MOUNTS.iter().rev())
    {
        if is_mounted(target) {
            if let Err(e) = nix::mount::umount(*target) {
                warn!(target: "mounts", mount = %target, error = %e, "bind mount unmount failed");
            }
        }
    }
    if is_mounted(EPHEMERAL_MOUNT) {
        match nix::mount::umount(EPHEMERAL_MOUNT) {
            Ok(()) => {
                info!(target: "mounts", mount = EPHEMERAL_MOUNT, "EPHEMERAL partition unmounted")
            }
            Err(e) => {
                warn!(target: "mounts", mount = EPHEMERAL_MOUNT, error = %e, "EPHEMERAL unmount failed")
            }
        }
    }
    if !is_mounted(STATE_MOUNT) {
        return;
    }
    match nix::mount::umount(STATE_MOUNT) {
        Ok(()) => info!(target: "mounts", mount = STATE_MOUNT, "STATE partition unmounted"),
        Err(e) => warn!(target: "mounts", mount = STATE_MOUNT, error = %e, "STATE unmount failed"),
    }
}

// ── Virtual filesystem teardown ───────────────────────────────────────────────

/// Unmount all Katana mounts in reverse order. Best-effort — errors are logged.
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

#[cfg(test)]
mod tests {
    use super::{mount_options_at, wait_for_state_device_with, Duration, PathBuf};

    #[test]
    fn writable_runtime_mounts_must_have_their_own_mount_entries() {
        let installed = "/dev/dm-0 / squashfs ro 0 0\n\
            /dev/vda7 /var/lib/katana ext4 rw,relatime 0 0\n\
            /dev/vda8 /var/lib/katana-data ext4 rw,relatime 0 0\n";
        assert_eq!(
            mount_options_at(installed, "/var/lib/katana"),
            Some("rw,relatime")
        );
        assert_eq!(mount_options_at(installed, "/var/lib/containerd"), None);

        let bound = format!("{installed}/dev/vda8 /var/lib/containerd ext4 rw,relatime 0 0\n");
        assert_eq!(
            mount_options_at(&bound, "/var/lib/containerd"),
            Some("rw,relatime")
        );
    }

    #[test]
    fn state_settle_worker_returns_late_partition_path() -> std::io::Result<()> {
        let mut probes = 0;
        let settled =
            wait_for_state_device_with(Duration::from_secs(1), Duration::from_millis(1), || {
                probes += 1;
                Ok((probes >= 3).then(|| PathBuf::from("/dev/test-state")))
            })?;

        assert_eq!(settled, Some(PathBuf::from("/dev/test-state")));
        assert_eq!(probes, 3);
        Ok(())
    }

    #[test]
    fn state_settle_worker_stops_at_bounded_timeout() -> std::io::Result<()> {
        let mut probes = 0;
        let settled =
            wait_for_state_device_with(Duration::from_millis(5), Duration::from_millis(1), || {
                probes += 1;
                Ok(None)
            })?;

        assert_eq!(settled, None);
        assert!(probes >= 2);
        Ok(())
    }
}
