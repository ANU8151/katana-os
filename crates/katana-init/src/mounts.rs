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
/// Optional mounts (e.g. debugfs) log a warning on failure instead of returning an error.
pub fn setup() -> Result<(), MountError> {
    for spec in MOUNTS {
        if is_mounted(spec.target) {
            info!(target: "mounts", mount = spec.target, "already mounted, skipping");
            continue;
        }

        if let Err(e) = ensure_dir(spec.target) {
            if spec.optional {
                tracing::warn!(target: "mounts", mount = spec.target, "skipping optional mount: {e}");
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

const STATE_MOUNT: &str = "/var/lib/katana";
const STATE_SUBDIRS: &[&str] = &[
    "pki",
    "pki/tenants",
    "tenants",
    "volumes",
    "secrets",
    "kernel",
    "kata-rootfs",
    "containerd",
    "etc-katana",
    "log",
];

/// Directories on the read-only squashfs rootfs that need writable backing
/// from the STATE partition. Each tuple is (state_subdir, target_mountpoint).
const WRITABLE_BIND_MOUNTS: &[(&str, &str)] = &[
    ("containerd", "/var/lib/containerd"),
    ("etc-katana", "/etc/katana"),
    ("log", "/var/log/katana"),
];

/// Enumerate all storage block devices from `/sys/block/`.
///
/// Reads the kernel's sysfs block device tree directly — no udev, no static
/// device lists. Returns whole-disk paths followed by their partition paths,
/// sorted alphabetically within each group.
///
/// Skips virtual/optical device types: loop, ram, sr, zram, fd, dm-*.
pub fn enumerate_storage_devices() -> Vec<String> {
    let mut devices = Vec::new();

    let Ok(block_dir) = fs::read_dir("/sys/block") else {
        warn!(target: "mounts", "cannot read /sys/block");
        return devices;
    };

    for disk_entry in block_dir.flatten() {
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
        if let Ok(sub_entries) = fs::read_dir(disk_entry.path()) {
            let mut parts: Vec<String> = sub_entries
                .flatten()
                .filter(|e| {
                    let n = e.file_name().to_string_lossy().to_string();
                    n.starts_with(&disk_name) && e.path().is_dir()
                })
                .map(|e| format!("/dev/{}", e.file_name().to_string_lossy()))
                .collect();
            parts.sort();
            devices.extend(parts);
        }
    }

    devices.sort();
    devices
}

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
    let Ok(mut f) = fs::File::open(disk_dev) else {
        return None;
    };

    // GPT header at LBA 1 = byte 512.
    f.seek(SeekFrom::Start(512)).ok()?;
    let mut hdr = [0u8; 92];
    f.read_exact(&mut hdr).ok()?;

    if &hdr[0..8] != b"EFI PART" {
        return None; // Not a GPT disk.
    }

    let entry_lba = u64::from_le_bytes(hdr[72..80].try_into().ok()?);
    let num_entries = u32::from_le_bytes(hdr[80..84].try_into().ok()?);
    let entry_size = u32::from_le_bytes(hdr[84..88].try_into().ok()?) as u64;

    if entry_size < 128 || num_entries > 128 {
        return None; // Sanity check.
    }

    // GPT partition numbering starts at 1 and counts only non-empty entries.
    let mut part_number: u32 = 0;
    for i in 0..num_entries {
        let offset = entry_lba * 512 + i as u64 * entry_size;
        f.seek(SeekFrom::Start(offset)).ok()?;
        let mut entry = vec![0u8; entry_size as usize];
        f.read_exact(&mut entry).ok()?;

        // Empty entry: type GUID all zeros.
        if entry[0..16].iter().all(|&b| b == 0) {
            continue;
        }
        part_number += 1;

        // Partition name: bytes 56–127, UTF-16LE, null-terminated.
        let name_u16: Vec<u16> = entry[56..128]
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        let part_name: String = char::decode_utf16(name_u16.iter().copied())
            .map(|r| r.unwrap_or(char::REPLACEMENT_CHARACTER))
            .take_while(|&c| c != '\0')
            .collect();

        if part_name != target_name {
            continue;
        }

        // Construct partition device path.
        // NVMe and MMC use a "p" separator: nvme0n1 → nvme0n1p1.
        let disk_base = disk_dev.trim_start_matches("/dev/");
        let part_dev = if disk_base.contains("nvme") || disk_base.contains("mmcblk") {
            format!("/dev/{}p{part_number}", disk_base)
        } else {
            format!("/dev/{}{part_number}", disk_base)
        };

        info!(
            target: "mounts",
            disk = %disk_dev,
            partition = %part_dev,
            name = %part_name,
            "GPT partition match"
        );
        return Some(part_dev);
    }

    None
}

/// Detect the STATE block device.
///
/// Resolution order (mirrors Talos Linux's block device resolution):
///   1. Kernel cmdline `katana.state=<dev>` — explicit override
///   2. `/dev/disk/by-label/KATANA_STATE` symlink — if udev is running
///   3. `/sys/block/` enumeration (hardware-agnostic, no udev):
///      a. ext4 label "KATANA_STATE" read directly from superblock
///      b. GPT partition named "KATANA_STATE" on any disk
///   4. Virtio blank-disk fallback — QEMU bootstrap with unformatted disk
fn detect_state_device() -> Option<String> {
    // 1. Kernel cmdline.
    if let Ok(cmdline) = fs::read_to_string("/proc/cmdline") {
        for token in cmdline.split_whitespace() {
            if let Some(dev) = token.strip_prefix("katana.state=") {
                if Path::new(dev).exists() {
                    info!(target: "mounts", device = %dev, "STATE device from cmdline");
                    return Some(dev.to_string());
                }
                warn!(target: "mounts", device = %dev, "cmdline STATE device not found");
            }
        }
    }

    // 2. by-label symlink (requires udev).
    let label_link = Path::new("/dev/disk/by-label/KATANA_STATE");
    if label_link.exists() {
        if let Ok(canon) = std::fs::canonicalize(label_link) {
            let dev = canon.to_string_lossy().into_owned();
            info!(target: "mounts", device = %dev, "STATE device from by-label");
            return Some(dev);
        }
    }

    // 3. Enumerate /sys/block/ — hardware-agnostic, no udev, no hardcoded paths.
    let candidates = enumerate_storage_devices();
    let mut virtio_fallback: Option<String> = None;

    for dev in &candidates {
        if !Path::new(dev).exists() {
            continue;
        }

        // 3a. ext4 label scan (works on whole disks and pre-formatted partitions).
        if read_ext4_label(dev).as_deref() == Some("KATANA_STATE") {
            info!(target: "mounts", device = %dev, "STATE device found by ext4 label");
            return Some(dev.clone());
        }

        // 3b. GPT partition name scan (works before formatting; whole disks only).
        // Partitions are reported separately in `candidates`; skip them here to
        // avoid reading GPT from a partition device.
        let is_whole_disk = !dev.chars().next_back().is_some_and(|c| c.is_ascii_digit());
        if is_whole_disk {
            if let Some(part_dev) = find_gpt_partition_named(dev, "KATANA_STATE") {
                if Path::new(&part_dev).exists() {
                    info!(target: "mounts", device = %part_dev, "STATE device found by GPT name");
                    return Some(part_dev);
                }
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
    if let Some(dev) = virtio_fallback {
        info!(target: "mounts", device = %dev, "STATE device fallback (blank virtio disk)");
        return Some(dev);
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
    for cmd in &["mkfs.ext4", "mke2fs"] {
        match std::process::Command::new(cmd)
            .args(["-L", "KATANA_STATE", "-F", device])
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

/// Mount the STATE partition at `/var/lib/katana`.
///
/// If encryption is enabled (`katana.state.encrypt=0` absent from cmdline),
/// attempts to open the LUKS2 container (or create one on blank devices).
/// Falls back to plain ext4 if the device is already formatted without LUKS.
///
/// Returns `true` if the partition was successfully mounted, `false` if no
/// device was found or mounting failed (boot continues in ephemeral mode).
pub fn mount_state() -> bool {
    let Some(raw_device) = detect_state_device() else {
        warn!(
            target: "mounts",
            "no STATE partition found — /var/lib/katana is ephemeral \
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
        } else if !is_ext4(&raw_device) {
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
        } else {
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
    } else {
        // Encryption disabled via cmdline.
        info!(target: "mounts", "STATE encryption disabled (katana.state.encrypt=0)");

        // Format plain ext4 if blank.
        if !is_ext4(&raw_device) {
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
                "STATE partition mounted"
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
            Ok(()) => {
                info!(target: "mounts", source = %source, mount = target, "bind-mounted writable dir")
            }
            Err(e) => {
                warn!(target: "mounts", source = %source, mount = target, error = %e, "bind-mount failed")
            }
        }
    }

    true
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
