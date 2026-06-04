//! Disk installer — runs on first boot when no STATE disk is found, or when
//! triggered by `POST /config` with an `install.disk` field.
//!
//! ## Modes
//! - **STATE-only** (legacy): formats a single disk as ext4 KATANA_STATE.
//!   Used when the node boots from ISO and the user only wants persistent
//!   storage without installing the OS to disk.
//!
//! - **Full install**: verifies a signed installer OCI payload, partitions the
//!   target disk into the canonical A/B + dm-verity layout, writes ROOT/VERITY-A,
//!   installs UKIs, and returns `Ok(())` to signal the caller to reboot.
//!
//! ISO and PXE are maintenance boot media only. Full install and upgrade both
//! use the verified files under `/run/katana/installer-payload`.

use std::fs;
use std::io::{self, BufRead, BufWriter, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::Command;

use gpt::mbr::ProtectiveMBR;
use katana_common::disk_layout::{DiskLayout, MIB};
use katana_common::installer_artifact;
use oci_distribution::{
    client::{Client, ClientConfig},
    secrets::RegistryAuth,
    Reference,
};
use tokio::io::AsyncWriteExt;
use tracing::{error, info, warn};

fn install_debug_log(message: impl AsRef<str>) {
    for path in ["/dev/ttyS0", "/tmp/katana-install-debug-fallback.log"] {
        if let Ok(mut file) = fs::OpenOptions::new()
            .create(path.starts_with("/tmp/"))
            .append(true)
            .open(path)
        {
            let _ = writeln!(file, "{}", message.as_ref());
            return;
        }
    }
}

// ── Source artifact paths (squashfs-embedded) ─────────────────────────────────
//
// All artifacts copied to the target disk live at these paths inside the
// running squashfs.  `iso.sh` is responsible for placing them there at build
// time; if any are missing the installer must abort BEFORE touching the disk
// (otherwise we wipe the user's data and then fail to install a working OS).

/// Kernel image (`bzImage`).  Copied to `/katana/vmlinuz` on the ESP.
const SRC_OBJCOPY: &str = "/usr/local/bin/objcopy";
const INSTALLER_PAYLOAD_DIR: &str = "/run/katana/installer-payload";

// ── Mountpoints used during install ──────────────────────────────────────────

const MNT_EFI: &str = "/run/katana-installer/efi";
const MNT_STATE_CFG: &str = "/run/katana-installer/state";

const WIPE_BYTES: u64 = 4 * 1024 * 1024;

// ── Mount guard ──────────────────────────────────────────────────────────────

/// RAII helper for filesystem mounts created during install.
///
/// `mount(target, source, fstype)` mounts the device at the given path; the
/// returned guard `umount`s it on drop — including on panic / `?` propagation.
/// Without this, a failure between `nix::mount::mount` and `nix::mount::umount`
/// leaks the mount and the next reboot is left with stale state.
///
/// The umount is best-effort: errors are logged but not propagated, since
/// dropping is on the failure path and we don't want to mask the original error.
struct MountGuard {
    target: &'static str,
    /// `false` once the caller has explicitly committed (e.g. via `sync_and_release`)
    /// so a successful early-umount in the happy path doesn't trigger a redundant
    /// (and noisy) second umount in `Drop`.
    active: bool,
}

fn mount_options_for(target: &str) -> Option<String> {
    let mounts = fs::read_to_string("/proc/mounts").ok()?;
    mounts.lines().find_map(|line| {
        let mut fields = line.split_whitespace();
        let _source = fields.next()?;
        let mountpoint = fields.next()?;
        let _fstype = fields.next()?;
        let options = fields.next()?;
        if mountpoint == target {
            Some(options.to_string())
        } else {
            None
        }
    })
}

impl MountGuard {
    fn mount(source: &str, target: &'static str, fstype: &str) -> anyhow::Result<Self> {
        install_debug_log(format!(
            "{source}: installer: preparing mountpoint target={target} fstype={fstype}"
        ));
        fs::create_dir_all(target)
            .map_err(|e| anyhow::anyhow!("create mountpoint {target}: {e}"))?;

        let mut mounted = false;
        let mut mount_errors = Vec::new();
        for mount_bin in ["/bin/mount", "mount", "/usr/bin/mount", "/sbin/mount"] {
            install_debug_log(format!(
                "{source}: installer: running mount command={mount_bin} args=\"-t {fstype} -o rw {source} {target}\""
            ));
            match Command::new(mount_bin)
                .arg("-t")
                .arg(fstype)
                .arg("-o")
                .arg("rw")
                .arg(source)
                .arg(target)
                .output()
            {
                Ok(out) if out.status.success() => {
                    let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
                    let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
                    install_debug_log(format!(
                        "{source}: installer: mount command succeeded command={mount_bin} target={target} stdout={stdout:?} stderr={stderr:?}"
                    ));
                    mounted = true;
                    break;
                }
                Ok(out) => {
                    let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
                    let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
                    let err = format!(
                        "{mount_bin} exit={} stdout={stdout:?} stderr={stderr:?}",
                        out.status
                    );
                    install_debug_log(format!(
                        "{source}: installer: mount command failed target={target} error={err}"
                    ));
                    mount_errors.push(err);
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    install_debug_log(format!(
                        "{source}: installer: mount command not found command={mount_bin}"
                    ));
                }
                Err(e) => {
                    let err = format!("{mount_bin} spawn error: {e}");
                    install_debug_log(format!(
                        "{source}: installer: mount command spawn failed target={target} error={err}"
                    ));
                    mount_errors.push(err);
                }
            }
        }

        if !mounted {
            install_debug_log(format!(
                "{source}: installer: falling back to nix mount with explicit rw data target={target}"
            ));
            nix::mount::mount(
                Some(source),
                target,
                Some(fstype),
                nix::mount::MsFlags::empty(),
                Some("rw"),
            )
            .map_err(|e| {
                anyhow::anyhow!(
                    "mount {source} → {target} ({fstype}, rw): {e}; command attempts: {}",
                    mount_errors.join("; ")
                )
            })?;
        }

        let options = mount_options_for(target).unwrap_or_else(|| "(not found)".to_string());
        install_debug_log(format!(
            "{source}: installer: mounted target={target} fstype={fstype} options={options}"
        ));
        if !options.split(',').any(|opt| opt == "rw") {
            let _ = nix::mount::umount(target);
            anyhow::bail!("mount {source} → {target} is not read-write; options={options}");
        }

        Ok(Self {
            target,
            active: true,
        })
    }

    /// Sync, then umount with proper error propagation.  Use this on the
    /// happy path so any sync/umount error is surfaced to the caller — the
    /// `Drop` impl can only log on the unhappy path.
    fn sync_and_release(mut self) -> anyhow::Result<()> {
        nix::unistd::sync();
        nix::mount::umount(self.target)
            .map_err(|e| anyhow::anyhow!("umount {}: {e}", self.target))?;
        self.active = false; // suppress Drop's umount
        Ok(())
    }
}

impl Drop for MountGuard {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        // Best-effort: ensure data is flushed before umount.
        nix::unistd::sync();
        if let Err(e) = nix::mount::umount(self.target) {
            warn!(
                target = self.target,
                error = %e,
                "MountGuard: umount on drop failed (may leak mount)"
            );
        }
    }
}

// ── Kernel printk suppression ─────────────────────────────────────────────────

/// RAII guard that lowers the kernel console loglevel while the interactive
/// installer runs, preventing background kernel messages (TSC calibration,
/// network link events, etc.) from overwriting the prompt on the VGA console.
///
/// On drop the original `/proc/sys/kernel/printk` value is restored.
struct PrintkGuard(String);

impl PrintkGuard {
    fn suppress() -> Self {
        let original = fs::read_to_string("/proc/sys/kernel/printk")
            .unwrap_or_default()
            .trim()
            .to_string();
        // "4 4 1 7" = console_loglevel=WARNING, default=WARNING,
        //             min=EMERG, default_console=DEBUG
        // This silences KERN_NOTICE/INFO/DEBUG messages on the console while
        // still allowing KERN_ERR and KERN_WARNING through.
        let _ = fs::write("/proc/sys/kernel/printk", "4 4 1 7\n");
        Self(original)
    }
}

impl Drop for PrintkGuard {
    fn drop(&mut self) {
        if !self.0.is_empty() {
            let _ = fs::write("/proc/sys/kernel/printk", &self.0);
        }
    }
}

// ── Console prompt ────────────────────────────────────────────────────────────

/// Write `msg` to the VGA console and read one line of keyboard input.
///
/// With `console=tty0 console=ttyS0,115200`, `/dev/console` resolves to ttyS0
/// (the last `console=` wins), so the installer prompt would be invisible on
/// the physical monitor.  We explicitly open `/dev/tty1` (VGA) first so the
/// interactive UI is visible regardless of the console= ordering.
fn prompt(msg: &str) -> String {
    for tty_path in ["/dev/tty1", "/dev/console"] {
        if let Ok(mut tty) = fs::OpenOptions::new().read(true).write(true).open(tty_path) {
            let _ = write!(tty, "{msg}");
            let _ = tty.flush();
            let mut reader = io::BufReader::new(tty);
            let mut line = String::new();
            reader.read_line(&mut line).unwrap_or(0);
            return line.trim().to_string();
        }
    }
    // Fallback: inherited stdio
    print!("{msg}");
    let _ = io::stdout().flush();
    let mut line = String::new();
    io::stdin().lock().read_line(&mut line).unwrap_or(0);
    line.trim().to_string()
}

// ── Disk info helpers ─────────────────────────────────────────────────────────

struct DiskInfo {
    dev: String,
    size_gib: f64,
    model: String,
    kind: &'static str,
}

/// Enumerate all storage block devices from `/sys/block/`.
///
/// Reads the kernel's sysfs block device tree directly, skipping virtual and
/// optical device classes. Returns whole-disk paths followed by their
/// partition paths, sorted alphabetically within each group.
fn enumerate_storage_devices() -> Vec<String> {
    let mut devices = Vec::new();

    let Ok(block_dir) = fs::read_dir("/sys/block") else {
        warn!(target: "installer", "cannot read /sys/block");
        return devices;
    };

    for disk_entry in block_dir.flatten() {
        let disk_name = disk_entry.file_name().to_string_lossy().to_string();

        if disk_name.starts_with("loop")
            || disk_name.starts_with("ram")
            || disk_name.starts_with("sr")
            || disk_name.starts_with("zram")
            || disk_name.starts_with("fd")
            || disk_name.starts_with("dm-")
        {
            continue;
        }

        devices.push(format!("/dev/{disk_name}"));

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

/// Read the logical block size of a disk (typically 512, 4096 on 4Kn drives).
/// Falls back to 512 if `/sys/block/<name>/queue/logical_block_size` is unreadable.
fn logical_block_size(name: &str) -> u64 {
    fs::read_to_string(format!("/sys/block/{name}/queue/logical_block_size"))
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .filter(|&s| s > 0)
        .unwrap_or(512)
}

fn probe_disk(dev: &str) -> DiskInfo {
    let name = dev.trim_start_matches("/dev/");
    let lbs = logical_block_size(name);

    let size_gib = fs::read_to_string(format!("/sys/block/{name}/size"))
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        // /sys/block/*/size is always reported in 512-byte units regardless
        // of physical/logical sector size — see Documentation/ABI/stable/sysfs-block.
        // We multiply by 512 (NOT lbs) for the human-readable size and only use
        // lbs when issuing partition-table arithmetic that depends on sector layout.
        .map(|sectors_512| sectors_512 as f64 * 512.0 / 1_073_741_824.0)
        .unwrap_or(0.0);
    // Note `lbs` is referenced in install paths that need 4Kn-aware sizing;
    // here we keep DiskInfo focused on display.
    let _ = lbs;

    let model = fs::read_to_string(format!("/sys/block/{name}/device/model"))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "—".to_string());

    let kind: &'static str = if name.starts_with("nvme") {
        "NVMe"
    } else if name.starts_with("vd") {
        "virtio"
    } else if name.starts_with("sd") {
        let rotational = fs::read_to_string(format!("/sys/block/{name}/queue/rotational"))
            .map(|s| s.trim() == "1")
            .unwrap_or(true);
        if rotational {
            "HDD"
        } else {
            "SSD"
        }
    } else {
        "block"
    };

    DiskInfo {
        dev: dev.to_string(),
        size_gib,
        model,
        kind,
    }
}

// ── Partition helpers ─────────────────────────────────────────────────────────

/// Return the partition device path for partition number `n` on `disk`.
///
/// NVMe / eMMC / loop devices use a `p` separator:
/// `/dev/nvme0n1` -> `/dev/nvme0n1p1`, `/dev/loop0` -> `/dev/loop0p1`.
/// All other devices append the number directly: `/dev/sda` -> `/dev/sda1`.
pub fn partition_dev(disk: &str, n: u8) -> String {
    if disk.contains("nvme")
        || disk.contains("mmcblk")
        || disk.contains("loop")
        || disk.chars().last().is_some_and(|c| c.is_ascii_digit())
    {
        format!("{disk}p{n}")
    } else {
        format!("{disk}{n}")
    }
}

/// Find the loop device that backs the running squashfs rootfs by inspecting
/// `/proc/mounts`. Returns e.g. `"/dev/loop0"`.
fn find_squashfs_loop_device() -> Option<String> {
    let mounts = fs::read_to_string("/proc/mounts").ok()?;
    for line in mounts.lines() {
        let mut parts = line.split_whitespace();
        let dev = parts.next()?;
        let mountpoint = parts.next()?;
        let fstype = parts.next()?;
        if mountpoint == "/" && fstype == "squashfs" && dev.starts_with("/dev/loop") {
            return Some(dev.to_string());
        }
    }
    None
}

/// Copy a block device (or regular file) to `dst_path`, reading in 4 MiB chunks.
/// Used to stream the embedded squashfs payload to raw ROOT-A.
///
/// Calls `fsync(2)` on the destination after the buffered write completes:
/// without that, the data sits in the kernel page cache and a power loss
/// before the global `sync` at the end of the install would leave ROOT-A
/// silently corrupt (kernel boots, but loop-mounting the squashfs fails).
fn copy_to_file(src: &str, dst: &str, label: &str) -> anyhow::Result<u64> {
    install_debug_log(format!(
        "{dst}: installer: STEP 4 opening source label={label} src={src}"
    ));
    let mut src_file = fs::File::open(src).map_err(|e| {
        install_debug_log(format!(
            "{dst}: installer: STEP 4 source open FAILED label={label} src={src} error={e}"
        ));
        anyhow::anyhow!("open STEP 4 source {src}: {e}")
    })?;
    let source_len = src_file.metadata().map(|m| m.len()).unwrap_or(0);
    if source_len == 0 {
        install_debug_log("FATAL: squashfs source payload image file not found!");
        return Err(anyhow::anyhow!(
            "squashfs source payload image file is empty: {src}"
        ));
    }
    install_debug_log(format!(
        "{dst}: installer: STEP 4 source opened label={label} src={src} bytes={source_len}"
    ));

    install_debug_log(format!(
        "{dst}: installer: STEP 4 opening ROOT-A target for write label={label} dst={dst}"
    ));
    let dst_file = fs::OpenOptions::new().write(true).open(dst).map_err(|e| {
        install_debug_log(format!(
            "{dst}: installer: STEP 4 target open FAILED label={label} dst={dst} error={e}"
        ));
        anyhow::anyhow!("open STEP 4 target {dst}: {e}")
    })?;
    install_debug_log(format!(
        "{dst}: installer: STEP 4 target opened label={label} dst={dst}"
    ));

    let mut writer = BufWriter::with_capacity(4 * 1024 * 1024, dst_file);
    let mut buf = vec![0u8; 4 * 1024 * 1024];
    let mut total: u64 = 0;
    let mut next_progress: u64 = 32 * 1024 * 1024;
    install_debug_log(format!(
        "{dst}: installer: STEP 4 Copying rootfs.squashfs to {dst} - THIS WILL TAKE TIME"
    ));
    loop {
        let n = src_file.read(&mut buf).map_err(|e| {
            install_debug_log(format!(
                "{dst}: installer: STEP 4 read FAILED label={label} src={src} total={total} error={e}"
            ));
            anyhow::anyhow!("read STEP 4 source {src} after {total} bytes: {e}")
        })?;
        if n == 0 {
            break;
        }
        writer.write_all(&buf[..n]).map_err(|e| {
            install_debug_log(format!(
                "{dst}: installer: STEP 4 write FAILED label={label} dst={dst} total={total} chunk={n} error={e}"
            ));
            anyhow::anyhow!("write STEP 4 target {dst} after {total} bytes: {e}")
        })?;
        total += n as u64;
        if total >= next_progress {
            install_debug_log(format!(
                "{dst}: installer: STEP 4 copy progress label={label} bytes={total} mib={:.1}",
                total as f64 / 1_048_576.0
            ));
            next_progress += 32 * 1024 * 1024;
        }
    }
    install_debug_log(format!(
        "{dst}: installer: STEP 4 copy loop completed label={label} bytes={total}"
    ));
    if total == 0 {
        install_debug_log("FATAL: squashfs source payload image file not found!");
        return Err(anyhow::anyhow!(
            "squashfs source payload image produced zero bytes: {src}"
        ));
    }
    writer.flush().map_err(|e| {
        install_debug_log(format!(
            "{dst}: installer: STEP 4 flush FAILED label={label} dst={dst} bytes={total} error={e}"
        ));
        anyhow::anyhow!("flush STEP 4 target {dst}: {e}")
    })?;
    install_debug_log(format!(
        "{dst}: installer: STEP 4 buffered writer flushed label={label} bytes={total}"
    ));

    // Recover the underlying File so we can fsync it explicitly.
    install_debug_log(format!(
        "{dst}: installer: STEP 4 recovering target file for sync_all label={label}"
    ));
    let dst_file = writer.into_inner().map_err(|e| {
        install_debug_log(format!(
            "{dst}: installer: STEP 4 BufWriter into_inner FAILED label={label} error={e}"
        ));
        anyhow::anyhow!("BufWriter into_inner for STEP 4 target {dst}: {e}")
    })?;
    install_debug_log(format!(
        "{dst}: installer: STEP 4 sync_all starting label={label} bytes={total}"
    ));
    dst_file.sync_all().map_err(|e| {
        install_debug_log(format!(
            "{dst}: installer: STEP 4 sync_all FAILED label={label} dst={dst} error={e}"
        ));
        anyhow::anyhow!("fsync STEP 4 target {dst}: {e}")
    })?;
    install_debug_log(format!(
        "{dst}: installer: STEP 4 sync_all completed label={label} bytes={total}"
    ));
    install_debug_log(format!(
        "{dst}: installer: STEP 4 total bytes copied to ROOT-A: {total}"
    ));
    Ok(total)
}

/// Return the size in bytes of a block device or regular file.
fn file_or_block_size(path: &str) -> anyhow::Result<u64> {
    use std::os::unix::fs::FileTypeExt;
    let meta = fs::metadata(path)?;
    if meta.file_type().is_block_device() {
        // /sys/class/block/<basename>/size  is in 512-byte units.
        let basename = Path::new(path)
            .file_name()
            .and_then(|s| s.to_str())
            .ok_or_else(|| anyhow::anyhow!("cannot determine basename of {path}"))?;
        let s = fs::read_to_string(format!("/sys/class/block/{basename}/size"))?;
        let sectors: u64 = s.trim().parse()?;
        Ok(sectors * 512)
    } else {
        Ok(meta.len())
    }
}

// ── STATE-only (legacy) installer ─────────────────────────────────────────────

/// Format `device` as ext4 with label KATANA_STATE. Returns true on success.
///
/// Always runs `wipefs -a` first to destroy any pre-existing filesystem
/// signatures (GPT primary+backup, MBR, ext4/xfs/btrfs supers).  Without
/// the wipe, mkfs.ext4 may refuse to overwrite an existing fs of a
/// different type even with `-F`, and a leftover GPT backup at the last
/// sector confuses kernel partition probes on the next boot.
fn format_state_disk(device: &str) -> bool {
    // ── Wipe pre-existing signatures (best-effort) ────────────────────────────
    match Command::new("wipefs")
        .args(["-a", "--force", device])
        .output()
    {
        Ok(o) if o.status.success() => {
            info!(device = %device, "STATE format: wipefs cleared signatures");
        }
        Ok(o) => warn!(
            device = %device,
            stderr = %String::from_utf8_lossy(&o.stderr).trim(),
            "STATE format: wipefs returned non-zero (continuing)"
        ),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            warn!(device = %device, "STATE format: wipefs not in PATH — skipping pre-wipe");
        }
        Err(e) => warn!(device = %device, error = %e, "STATE format: wipefs error (continuing)"),
    }

    // ── Format ────────────────────────────────────────────────────────────────
    for cmd in &["mkfs.ext4", "mke2fs"] {
        match Command::new(cmd)
            .args(["-L", "KATANA_STATE", "-F", device])
            .output()
        {
            Ok(out) if out.status.success() => {
                info!(device = %device, formatter = %cmd, "STATE disk formatted");
                return true;
            }
            Ok(out) => {
                warn!(
                    device = %device,
                    "format failed: {}",
                    String::from_utf8_lossy(&out.stderr).trim()
                );
                return false;
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => {
                warn!(device = %device, error = %e, "format command error");
                return false;
            }
        }
    }
    warn!("no ext4 formatter found (mkfs.ext4, mke2fs)");
    false
}

// ── Full disk installer ───────────────────────────────────────────────────────

/// Create a GPT on `disk` with the canonical A/B + dm-verity partitions:
///
/// | # | Label         | Size | Type                        |
/// |---|---------------|------|-----------------------------|
/// | 1 | KATANA_EFI      | fixed         | FAT32 (EFI system)       |
/// | 2 | KATANA-ROOT-A   | payload-sized | raw squashfs slot A      |
/// | 3 | KATANA-VERITY-A | payload-sized | raw dm-verity tree A     |
/// | 4 | KATANA-ROOT-B   | payload-sized | raw squashfs slot B      |
/// | 5 | KATANA-VERITY-B | payload-sized | raw dm-verity tree B     |
/// | 6 | KATANA-META     | fixed         | A/B metadata             |
/// | 7 | KATANA_STATE    | fixed         | ext4 identity/config/PKI|
/// | 8 | KATANA_EPHEMERAL| rest | ext4 operational data      |
///
/// Sizes come from the same payload-derived contract used for raw images.
fn partition_disk(disk: &str, layout: DiskLayout) -> anyhow::Result<()> {
    // ── Pre-flight: verify device exists and is large enough ──────────────────
    if !Path::new(disk).exists() {
        error!(disk, "installer: target disk device does not exist");
        anyhow::bail!("disk device {disk} does not exist — check install.disk in machineconfig");
    }
    let disk_name = disk.trim_start_matches("/dev/");
    let size_sectors: u64 = fs::read_to_string(format!("/sys/block/{disk_name}/size"))
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(0);
    let size_gib = size_sectors as f64 * 512.0 / 1_073_741_824.0;
    info!(
        disk,
        size_gib,
        sectors = size_sectors,
        "installer: partitioning disk"
    );

    let minimum_disk_gib = layout.minimum_disk_bytes() as f64 / 1_073_741_824.0;
    if size_gib < minimum_disk_gib && size_sectors > 0 {
        error!(
            disk,
            size_gib,
            min_gib = minimum_disk_gib,
            "installer: disk too small"
        );
        anyhow::bail!(
            "disk {disk} is only {size_gib:.1} GiB; payload layout requires {minimum_disk_gib:.1} GiB"
        );
    }

    let mut file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(disk)
        .map_err(|e| anyhow::anyhow!("open target disk {disk} read/write: {e}"))?;
    let disk_size_bytes = if size_sectors > 0 {
        size_sectors * 512
    } else {
        file.metadata()
            .map(|m| m.len())
            .map_err(|e| anyhow::anyhow!("stat target disk {disk}: {e}"))?
    };

    wipe_disk_edges(&mut file, disk, size_sectors)?;

    // ── Write GPT partition table ──────────────────────────────────────────────
    info!(disk, "installer: writing native GPT");
    let efi_type = gpt::partition_types::Type {
        guid: uuid::Uuid::parse_str("C12A7328-F81F-11D2-BA4B-00A0C93EC93B")?,
        os: gpt::partition_types::OperatingSystem::None,
    };
    let linux_type = gpt::partition_types::Type {
        guid: uuid::Uuid::parse_str("0FC63DAF-8483-4772-8E79-3D69D8477DE4")?,
        os: gpt::partition_types::OperatingSystem::Linux,
    };
    let mut gpt_disk = gpt::GptConfig::new()
        .writable(true)
        .logical_block_size(gpt::disk::LogicalBlockSize::Lb512)
        .create_from_device(file, None)
        .map_err(|e| anyhow::anyhow!("initialize blank GPT on {disk}: {e}"))?;

    let efi_id = gpt_disk
        .add_partition("EFI", layout.efi_mib * MIB, efi_type, 0, None)
        .map_err(|e| anyhow::anyhow!("add EFI GPT partition: {e}"))?;
    let root_a_id = gpt_disk
        .add_partition(
            "KATANA-ROOT-A",
            layout.root_bytes(),
            linux_type.clone(),
            0,
            None,
        )
        .map_err(|e| anyhow::anyhow!("add KATANA-ROOT-A GPT partition: {e}"))?;
    let verity_a_id = gpt_disk
        .add_partition(
            "KATANA-VERITY-A",
            layout.verity_bytes(),
            linux_type.clone(),
            0,
            None,
        )
        .map_err(|e| anyhow::anyhow!("add KATANA-VERITY-A GPT partition: {e}"))?;
    let root_b_id = gpt_disk
        .add_partition(
            "KATANA-ROOT-B",
            layout.root_bytes(),
            linux_type.clone(),
            0,
            None,
        )
        .map_err(|e| anyhow::anyhow!("add KATANA-ROOT-B GPT partition: {e}"))?;
    let verity_b_id = gpt_disk
        .add_partition(
            "KATANA-VERITY-B",
            layout.verity_bytes(),
            linux_type.clone(),
            0,
            None,
        )
        .map_err(|e| anyhow::anyhow!("add KATANA-VERITY-B GPT partition: {e}"))?;
    let meta_id = gpt_disk
        .add_partition(
            "KATANA-META",
            layout.meta_mib * MIB,
            linux_type.clone(),
            0,
            None,
        )
        .map_err(|e| anyhow::anyhow!("add KATANA-META GPT partition: {e}"))?;
    let state_id = gpt_disk
        .add_partition(
            "KATANA_STATE",
            layout.state_mib * MIB,
            linux_type.clone(),
            0,
            None,
        )
        .map_err(|e| anyhow::anyhow!("add KATANA_STATE GPT partition: {e}"))?;
    let ephemeral_bytes = gpt_disk
        .find_free_sectors()
        .into_iter()
        .map(|(_start, len)| len * 512)
        .max()
        .ok_or_else(|| anyhow::anyhow!("GPT has no remaining usable space for KATANA_EPHEMERAL"))?;
    let ephemeral_id = gpt_disk
        .add_partition("KATANA_EPHEMERAL", ephemeral_bytes, linux_type, 0, None)
        .map_err(|e| anyhow::anyhow!("add KATANA_EPHEMERAL GPT partition: {e}"))?;

    let msg = format!("{disk}: installer: writing GPT structures to disk");
    install_debug_log(&msg);
    info!(disk, "installer: writing GPT structures to disk");
    let mut disk_file = gpt_disk
        .write()
        .map_err(|e| anyhow::anyhow!("write GPT to {disk}: {e}"))?;
    install_debug_log(format!(
        "{disk}: installer: GPT structures written by gpt crate"
    ));
    info!(disk, "installer: GPT structures written by gpt crate");
    let total_blocks = disk_size_bytes / 512;
    let pmbr_size = u32::try_from(total_blocks.saturating_sub(1)).unwrap_or(u32::MAX);
    let mbr = ProtectiveMBR::with_lb_size(pmbr_size);
    install_debug_log(format!(
        "{disk}: installer: writing Protective MBR to LBA 0 total_blocks={total_blocks} pmbr_size={pmbr_size}"
    ));
    info!(
        disk,
        total_blocks, pmbr_size, "installer: writing Protective MBR to LBA 0"
    );
    mbr.overwrite_lba0(&mut disk_file)
        .map_err(|e| anyhow::anyhow!("write Protective MBR to LBA 0 on {disk}: {e}"))?;
    install_debug_log(format!(
        "{disk}: installer: Protective MBR written to LBA 0"
    ));
    info!(disk, "installer: Protective MBR written to LBA 0");
    install_debug_log(format!("{disk}: installer: syncing GPT + PMBR writes"));
    info!(disk, "installer: syncing GPT + PMBR writes");
    disk_file
        .sync_all()
        .map_err(|e| anyhow::anyhow!("sync GPT writes to {disk}: {e}"))?;
    install_debug_log(format!(
        "{disk}: installer: sync_all completed for GPT + PMBR writes"
    ));
    info!(disk, "installer: sync_all completed for GPT + PMBR writes");
    info!(
        disk,
        efi = efi_id,
        root_a = root_a_id,
        verity_a = verity_a_id,
        root_b = root_b_id,
        verity_b = verity_b_id,
        meta = meta_id,
        state = state_id,
        ephemeral = ephemeral_id,
        pmbr_size,
        "installer: native GPT + Protective MBR written"
    );
    install_debug_log(format!(
        "{disk}: installer: native GPT + Protective MBR written efi={efi_id} root_a={root_a_id} verity_a={verity_a_id} root_b={root_b_id} verity_b={verity_b_id} meta={meta_id} state={state_id} ephemeral={ephemeral_id} pmbr_size={pmbr_size}"
    ));

    // BLKRRPART can fail with EBUSY if the GPT writer fd is still open with
    // write access. Reopen read-only before asking the kernel to re-scan.
    install_debug_log(format!(
        "{disk}: installer: dropping GPT write fd before BLKRRPART"
    ));
    info!(disk, "installer: dropping GPT write fd before BLKRRPART");
    drop(disk_file);
    install_debug_log(format!("{disk}: installer: GPT write fd dropped"));
    info!(disk, "installer: GPT write fd dropped");
    install_debug_log(format!(
        "{disk}: installer: reopening disk read-only for BLKRRPART"
    ));
    info!(disk, "installer: reopening disk read-only for BLKRRPART");
    let reread_file = fs::File::open(disk)
        .map_err(|e| anyhow::anyhow!("open target disk {disk} read-only for BLKRRPART: {e}"))?;
    install_debug_log(format!(
        "{disk}: installer: disk reopened read-only for BLKRRPART fd={}",
        reread_file.as_raw_fd()
    ));
    info!(
        disk,
        fd = reread_file.as_raw_fd(),
        "installer: disk reopened read-only for BLKRRPART"
    );
    reread_partition_table(reread_file.as_raw_fd(), disk)?;
    install_debug_log(format!(
        "{disk}: installer: dropping read-only BLKRRPART fd"
    ));
    info!(disk, "installer: dropping read-only BLKRRPART fd");
    drop(reread_file);
    install_debug_log(format!("{disk}: installer: read-only BLKRRPART fd dropped"));
    info!(disk, "installer: read-only BLKRRPART fd dropped");
    install_debug_log(format!(
        "{disk}: installer: sleeping after BLKRRPART before polling partition nodes"
    ));
    info!(
        disk,
        "installer: sleeping after BLKRRPART before polling partition nodes"
    );
    sleep_after_partition_reread(std::time::Duration::from_secs(1));
    install_debug_log(format!("{disk}: installer: post-BLKRRPART sleep complete"));
    info!(disk, "installer: post-BLKRRPART sleep complete");

    // ── Wait for the kernel to create partition device nodes ──────────────────
    for partition in 1..=8 {
        wait_for_partition_device(disk, partition, 20, std::time::Duration::from_millis(500))
            .inspect_err(|_e| {
                let dev = partition_dev(disk, partition);
                error!(
                    disk,
                    device = %dev,
                    "installer: partition device node never appeared after GPT write"
                );
            })?;
    }
    info!(disk, "installer: all partition device nodes are ready");
    Ok(())
}

fn sleep_after_partition_reread(delay: std::time::Duration) {
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        tokio::task::block_in_place(|| handle.block_on(tokio::time::sleep(delay)));
    } else {
        std::thread::sleep(delay);
    }
}

fn wipe_disk_edges(file: &mut fs::File, disk: &str, size_sectors: u64) -> anyhow::Result<()> {
    let disk_bytes = if size_sectors > 0 {
        size_sectors * 512
    } else {
        file.metadata()
            .map(|m| m.len())
            .map_err(|e| anyhow::anyhow!("stat target disk {disk}: {e}"))?
    };
    if disk_bytes < WIPE_BYTES * 2 {
        anyhow::bail!("disk {disk} is too small to wipe GPT header regions safely");
    }

    let zeroes = vec![0u8; 1024 * 1024];
    file.seek(SeekFrom::Start(0))?;
    write_zeroes(file, &zeroes, WIPE_BYTES)?;
    file.seek(SeekFrom::Start(disk_bytes.saturating_sub(WIPE_BYTES)))?;
    write_zeroes(file, &zeroes, WIPE_BYTES)?;
    file.sync_all()?;
    info!(
        disk,
        wipe_mib = WIPE_BYTES / 1_048_576,
        "installer: wiped first and last disk regions"
    );
    Ok(())
}

fn write_zeroes(file: &mut fs::File, zeroes: &[u8], mut bytes: u64) -> anyhow::Result<()> {
    while bytes > 0 {
        let n = zeroes.len().min(bytes as usize);
        file.write_all(&zeroes[..n])?;
        bytes -= n as u64;
    }
    Ok(())
}

fn reread_partition_table(fd: std::os::unix::io::RawFd, disk: &str) -> anyhow::Result<()> {
    #[cfg(target_env = "musl")]
    const BLKRRPART: libc::c_int = 0x125f;
    #[cfg(not(target_env = "musl"))]
    const BLKRRPART: libc::c_ulong = 0x125f;

    install_debug_log(format!(
        "{disk}: installer: issuing BLKRRPART ioctl fd={fd}"
    ));
    info!(disk, fd, "installer: issuing BLKRRPART ioctl");
    let rc = unsafe { libc::ioctl(fd, BLKRRPART) };
    install_debug_log(format!(
        "{disk}: installer: BLKRRPART ioctl returned fd={fd} rc={rc}"
    ));
    info!(disk, fd, rc, "installer: BLKRRPART ioctl returned");
    dump_dmesg_tail_after_blkrrepart(disk);
    if rc < 0 {
        let errno = std::io::Error::last_os_error();
        install_debug_log(format!(
            "{disk}: installer: BLKRRPART ioctl failed fd={fd} rc={rc} error={errno}"
        ));
        error!(
            disk,
            fd,
            rc,
            error = %errno,
            "installer: BLKRRPART ioctl failed"
        );
        anyhow::bail!("BLKRRPART ioctl failed for {disk}: {errno}");
    }
    info!(
        disk,
        "installer: kernel partition table re-read requested via BLKRRPART"
    );
    Ok(())
}

fn dump_dmesg_tail_after_blkrrepart(disk: &str) {
    match Command::new("dmesg").output() {
        Ok(output) => {
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            let tail = stdout
                .lines()
                .rev()
                .take(20)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect::<Vec<_>>()
                .join("\n");
            install_debug_log(format!(
                "{disk}: installer: dmesg tail after BLKRRPART status={:?} stderr={} stdout_tail=\n{}",
                output.status,
                stderr.trim(),
                tail
            ));
            info!(
                disk,
                status = ?output.status,
                stdout_tail = %tail,
                stderr = %stderr.trim(),
                "installer: dmesg tail after BLKRRPART"
            );
        }
        Err(e) => {
            install_debug_log(format!(
                "{disk}: installer: failed to execute dmesg after BLKRRPART error={e}"
            ));
            warn!(
                disk,
                error = %e,
                "installer: failed to execute dmesg after BLKRRPART"
            );
        }
    }
}

/// Poll until partition `n` exists (kernel creates device nodes after re-read).
fn wait_for_partition_device(
    disk: &str,
    n: u8,
    attempts: u32,
    delay: std::time::Duration,
) -> anyhow::Result<()> {
    let dev = partition_dev(disk, n);
    for i in 0..attempts {
        let exists = Path::new(&dev).exists();
        install_debug_log(format!(
            "{disk}: installer: polling partition device node device={dev} attempt={}/{} exists={exists}",
            i + 1,
            attempts
        ));
        info!(
            disk,
            device = %dev,
            attempt = i + 1,
            attempts,
            exists,
            "installer: polling partition device node"
        );
        if exists {
            install_debug_log(format!(
                "{disk}: installer: partition device node ready device={dev} elapsed_ms={}",
                i as u128 * delay.as_millis()
            ));
            info!(
                disk,
                device = %dev,
                elapsed_ms = i as u128 * delay.as_millis(),
                "installer: partition device node ready"
            );
            return Ok(());
        }
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            tokio::task::block_in_place(|| handle.block_on(tokio::time::sleep(delay)));
        } else {
            std::thread::sleep(delay);
        }
    }
    anyhow::bail!(
        "partition device {dev} did not appear within {}ms after GPT write; \
         kernel may not have re-read the partition table",
        attempts as u128 * delay.as_millis()
    )
}

/// Format the EFI, STATE, and EPHEMERAL partitions on `disk`.
///
/// ROOT-A is NOT formatted here — it receives the raw squashfs image written
/// directly to the block device by `install_squashfs()`.  The disk-boot loader
/// mounts it directly as squashfs via `katana.squashfs=`
/// in the kernel cmdline, so no filesystem layer is needed.
fn format_partitions(disk: &str) -> anyhow::Result<()> {
    let esp = partition_dev(disk, 1);
    let root = partition_dev(disk, 2);
    let meta = partition_dev(disk, 6);
    let state = partition_dev(disk, 7);
    let ephemeral = partition_dev(disk, 8);

    // Verify partition device nodes exist before attempting to format them.
    // If they are missing, partitioning failed silently.
    for dev in [&esp, &state, &ephemeral] {
        if !Path::new(dev.as_str()).exists() {
            error!(
                disk,
                device = %dev,
                "installer: partition device node missing before format — GPT write or re-read failed"
            );
            anyhow::bail!(
                "partition device {dev} does not exist; GPT write or kernel partition re-read likely failed"
            );
        }
        info!(disk, device = %dev, "installer: partition device node confirmed present");
    }

    // EFI → FAT32 (retry once if udev / kernel hasn't released the device).
    info!(disk, esp, "installer: formatting EFI partition (FAT32)");
    run_mkfs_with_retry(
        "mkfs.fat",
        &["-F", "32", "-n", "KATANA_EFI", &esp],
        Some(&("mkdosfs", &["-F", "32", "-n", "KATANA_EFI", &esp])),
        disk,
        &esp,
    )?;
    info!(disk, esp, "installer: EFI partition formatted OK (FAT32)");

    // STATE → ext4
    info!(disk, state, "installer: formatting STATE partition (ext4)");
    run_mkfs_with_retry(
        "mkfs.ext4",
        &["-L", "KATANA_STATE", "-F", &state],
        None,
        disk,
        &state,
    )?;
    info!(
        disk,
        state, "installer: STATE partition formatted OK (ext4)"
    );
    install_debug_log(format!(
        "{disk}: installer: STATE partition format returned success state={state}"
    ));
    info!(
        disk,
        ephemeral, "installer: formatting EPHEMERAL partition (ext4)"
    );
    run_mkfs_with_retry(
        "mkfs.ext4",
        &["-L", "KATANA_EPHEMERAL", "-F", &ephemeral],
        None,
        disk,
        &ephemeral,
    )?;
    info!(
        disk,
        ephemeral, "installer: EPHEMERAL partition formatted OK (ext4)"
    );

    // ROOT-A intentionally stays raw. Step 4 writes the verified squashfs image
    // directly to this partition, so formatting it here would destroy the
    // expected disk-boot layout.
    info!(
        disk,
        root,
        "installer: ROOT-A intentionally not formatted; squashfs will be written raw in STEP 4"
    );
    install_debug_log(format!(
        "{disk}: installer: ROOT-A intentionally not formatted root={root}; continuing after STEP 2"
    ));

    let meta_record = katana_common::boot_meta::BootMetaRecord::default();
    katana_common::boot_meta::write_boot_meta(&meta, &meta_record)?;
    info!(
        disk,
        meta, "installer: META partition initialized with boot metadata"
    );

    Ok(())
}

/// Run a mkfs command with one retry on EBUSY-style failure.
///
/// Right after GPT write + `BLKRRPART`, udev / kernel is sometimes still
/// holding the device for IDENTIFY / probing, and mkfs fails with
/// "Device or resource busy".  A single 1-second backoff and retry is
/// nearly always enough to clear it.
///
/// `fallback` is used when the primary binary is not installed (e.g. some
/// distros ship `mkdosfs` instead of `mkfs.fat`).  Errors from each step are
/// surfaced to the caller via `anyhow::bail!` so the installer's STEP-2
/// failure log carries the actual mkfs stderr.
fn run_mkfs_with_retry(
    primary: &str,
    args: &[&str],
    fallback: Option<&(&str, &[&str])>,
    disk: &str,
    target: &str,
) -> anyhow::Result<()> {
    fn command_paths(cmd: &str) -> Vec<String> {
        let mut paths = Vec::new();
        for candidate in [
            cmd.to_string(),
            format!("/usr/sbin/{cmd}"),
            format!("/sbin/{cmd}"),
            format!("/usr/bin/{cmd}"),
            format!("/bin/{cmd}"),
        ] {
            if !paths.contains(&candidate) {
                paths.push(candidate);
            }
        }
        paths
    }

    fn format_args(args: &[&str]) -> String {
        args.join(" ")
    }

    let mut last_err: Option<String> = None;
    for attempt in 1..=2 {
        let mut commands: Vec<(&str, &[&str])> = vec![(primary, args)];
        if let Some((alt, alt_args)) = fallback {
            commands.push((alt, alt_args));
        }

        let mut found_formatter = false;
        let mut retry_busy = false;

        'commands: for (cmd, cmd_args) in commands {
            for cmd_path in command_paths(cmd) {
                install_debug_log(format!(
                    "{disk}: installer: mkfs attempt={attempt}/2 command={cmd_path} args=\"{}\" target={target}",
                    format_args(cmd_args)
                ));
                info!(
                    disk,
                    target,
                    attempt,
                    command = %cmd_path,
                    args = %format_args(cmd_args),
                    "installer: running formatter"
                );

                let out = match Command::new(&cmd_path).args(cmd_args).output() {
                    Ok(o) => {
                        found_formatter = true;
                        o
                    }
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {
                        install_debug_log(format!(
                            "{disk}: installer: mkfs command not found command={cmd_path} error={e}"
                        ));
                        continue;
                    }
                    Err(e) => {
                        let err = format!("{cmd_path} spawn error: {e}");
                        install_debug_log(format!(
                            "{disk}: installer: mkfs spawn failed command={cmd_path} target={target} error={e}"
                        ));
                        error!(disk, target, command = %cmd_path, error = %e, "installer: mkfs spawn failed");
                        anyhow::bail!(err);
                    }
                };

                let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
                let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();

                install_debug_log(format!(
                    "{disk}: installer: mkfs finished command={cmd_path} target={target} status={} stdout={stdout:?} stderr={stderr:?}",
                    out.status
                ));

                if out.status.success() {
                    info!(
                        disk,
                        target,
                        command = %cmd_path,
                        stdout = %stdout,
                        stderr = %stderr,
                        "installer: formatter succeeded"
                    );
                    return Ok(());
                }

                last_err = Some(format!(
                    "command={cmd_path}, exit={}, stdout={stdout:?}, stderr={stderr:?}",
                    out.status
                ));

                error!(
                    disk,
                    target,
                    command = %cmd_path,
                    status = %out.status,
                    stdout = %stdout,
                    stderr = %stderr,
                    "installer: formatter failed"
                );

                // Retry only on transient busy errors.  Permanent errors
                // (bad-arg, no-space) fail immediately.
                let combined = format!("{stdout}\n{stderr}").to_ascii_lowercase();
                retry_busy =
                    combined.contains("busy") || combined.contains("device or resource busy");
                break 'commands;
            }
        }

        if !found_formatter {
            let mut tried = command_paths(primary);
            if let Some((alt, _)) = fallback {
                tried.extend(command_paths(alt));
            }
            let err = format!("no formatter found; tried {}", tried.join(", "));
            install_debug_log(format!(
                "{disk}: installer: mkfs failed target={target} error={err}"
            ));
            anyhow::bail!(err);
        }

        if attempt < 2 && retry_busy {
            warn!(
                disk,
                target,
                attempt,
                error = %last_err.as_deref().unwrap_or("unknown"),
                "installer: {primary} reports device busy — retrying after 1 s"
            );
            install_debug_log(format!(
                "{disk}: installer: mkfs busy target={target} attempt={attempt}/2 retrying after 1s error={}",
                last_err.as_deref().unwrap_or("unknown")
            ));
            std::thread::sleep(std::time::Duration::from_secs(1));
            continue;
        }
        break;
    }

    let err = last_err.unwrap_or_else(|| "unknown error".into());
    install_debug_log(format!(
        "{disk}: installer: {primary} FAILED target={target} error={err}"
    ));
    error!(disk, target, error = %err, "installer: {primary} FAILED");
    anyhow::bail!("{primary} on {target} failed: {err}");
}

/// Verify all source artifacts that the installer copies onto the disk are
/// present in the running squashfs.  Called BEFORE any destructive disk
/// operation — if any artifact is missing we abort the install with a clear
/// error and the operator's existing data is untouched.
fn preflight_source_artifacts(payload_dir: &Path) -> anyhow::Result<()> {
    let required: [(PathBuf, &str); 8] = [
        (
            payload_dir.join(installer_artifact::KERNEL_FILE),
            "kernel image",
        ),
        (
            payload_dir.join(installer_artifact::INITRD_FILE),
            "disk-boot initrd",
        ),
        (
            payload_dir.join(installer_artifact::SYSTEMD_BOOT_FILE),
            "systemd-boot UEFI binary",
        ),
        (
            payload_dir.join(installer_artifact::UKI_STUB_FILE),
            "UKI EFI stub",
        ),
        (
            payload_dir.join(installer_artifact::ROOTFS_FILE),
            "rootfs squashfs",
        ),
        (
            payload_dir.join(installer_artifact::VERITY_FILE),
            "rootfs verity tree",
        ),
        (
            payload_dir.join(installer_artifact::VERITY_PARAMS_FILE),
            "rootfs verity parameters",
        ),
        (PathBuf::from(SRC_OBJCOPY), "UKI assembler"),
    ];

    let missing: Vec<String> = required
        .iter()
        .filter(|(p, _)| !p.exists())
        .map(|(p, _)| p.display().to_string())
        .collect();

    if !missing.is_empty() {
        for (path, what) in required.iter() {
            if !path.exists() {
                error!(
                    path = %path.display(),
                    what, "installer pre-flight: REQUIRED ARTIFACT MISSING"
                );
            } else {
                info!(path = %path.display(), what, "installer pre-flight: present");
            }
        }
        anyhow::bail!(
            "installer pre-flight FAILED: missing source artifact(s) {:?} — \
             fetch a complete signed installer image; aborting BEFORE any disk modification",
            missing
        );
    }

    let squashfs_src = payload_dir.join(installer_artifact::ROOTFS_FILE);
    info!(
        path = %squashfs_src.display(),
        "installer pre-flight: rootfs squashfs payload present"
    );
    info!("installer pre-flight: all source artifacts present");
    Ok(())
}

fn payload_file(payload_dir: &Path, filename: &str) -> String {
    payload_dir.join(filename).display().to_string()
}

/// Install systemd-boot and a target-specific Type #2 UKI to the ESP.
fn install_efi(
    payload_dir: &Path,
    esp_dev: &str,
    boot_a_dev: &str,
    verity_a_dev: &str,
    boot_b_dev: &str,
    verity_b_dev: &str,
    state_dev: &str,
    ephemeral_dev: &str,
    verity: &installer_artifact::VerityDescriptor,
    extra_kernel_args: &[String],
) -> anyhow::Result<()> {
    fn copy_with_trace(esp_dev: &str, src: &str, dst: &str, label: &str) -> anyhow::Result<u64> {
        let src_bytes = file_or_block_size(src).unwrap_or(0);
        install_debug_log(format!(
            "{esp_dev}: installer: EFI copy starting label={label} src={src} dst={dst} src_bytes={src_bytes}"
        ));
        info!(
            esp = esp_dev,
            label, src, dst, src_bytes, "installer: EFI copy starting"
        );

        match fs::copy(src, dst) {
            Ok(bytes) => {
                install_debug_log(format!(
                    "{esp_dev}: installer: EFI copy completed label={label} dst={dst} bytes={bytes}"
                ));
                info!(
                    esp = esp_dev,
                    label, dst, bytes, "installer: EFI copy completed"
                );
                Ok(bytes)
            }
            Err(e) => {
                install_debug_log(format!(
                    "{esp_dev}: installer: EFI copy FAILED label={label} src={src} dst={dst} error={e}"
                ));
                error!(
                    esp = esp_dev,
                    label,
                    src,
                    dst,
                    error = %e,
                    "installer: EFI copy failed"
                );
                Err(anyhow::anyhow!(
                    "copy {label} from {src} to {dst} failed: {e}"
                ))
            }
        }
    }

    install_debug_log(format!(
        "{esp_dev}: installer: STEP 3 install_efi starting mountpoint={MNT_EFI}"
    ));
    let guard = MountGuard::mount(esp_dev, MNT_EFI, "vfat")?;
    install_debug_log(format!(
        "{esp_dev}: installer: STEP 3 ESP mounted; beginning directory creation"
    ));

    // Directory structure.
    for dir in &["EFI/BOOT", "EFI/systemd", "EFI/Linux"] {
        let path = format!("{MNT_EFI}/{dir}");
        install_debug_log(format!(
            "{esp_dev}: installer: creating EFI directory {path}"
        ));
        fs::create_dir_all(&path).map_err(|e| {
            install_debug_log(format!(
                "{esp_dev}: installer: create EFI directory FAILED path={path} error={e}"
            ));
            anyhow::anyhow!("create EFI directory {path}: {e}")
        })?;
        install_debug_log(format!(
            "{esp_dev}: installer: created EFI directory {path}"
        ));
    }

    let systemd_boot = payload_file(payload_dir, installer_artifact::SYSTEMD_BOOT_FILE);
    let uki_stub = payload_file(payload_dir, installer_artifact::UKI_STUB_FILE);
    let kernel = payload_file(payload_dir, installer_artifact::KERNEL_FILE);
    let initrd = payload_file(payload_dir, installer_artifact::INITRD_FILE);

    // systemd-boot EFI binary (existence already verified by preflight).
    copy_with_trace(
        esp_dev,
        &systemd_boot,
        &format!("{MNT_EFI}/EFI/BOOT/BOOTX64.EFI"),
        "BOOTX64.EFI",
    )?;
    copy_with_trace(
        esp_dev,
        &systemd_boot,
        &format!("{MNT_EFI}/EFI/systemd/systemd-bootx64.efi"),
        "systemd-bootx64.efi",
    )?;
    info!(src = %systemd_boot, "EFI: systemd-boot installed");

    let extra = if extra_kernel_args.is_empty() {
        String::new()
    } else {
        format!(" {}", extra_kernel_args.join(" "))
    };
    let base = |root: &str, hash: &str, slot: &str| {
        format!(
            "console=tty0 console=ttyS0,115200 katana.squashfs={root} katana.verity={hash} \
         katana.verity_data_blocks={} katana.verity_hash_start={} \
         katana.verity_root={} katana.verity_salt={} \
         katana.state={state_dev} katana.ephemeral={ephemeral_dev} \
         KATANA_CGROUP_DIR=/sys/fs/cgroup/katana \
         panic=10 loglevel=7{extra} katana.slot={slot}",
            verity.data_blocks, verity.hash_start, verity.root_hash, verity.salt
        )
    };
    let cmdline_path = "/run/katana-installer/installed-uki.cmdline";
    let osrel_path = "/run/katana-installer/installed-uki.os-release";
    fs::write(
        osrel_path,
        b"NAME=\"Katana OS\"\nID=katana\nPRETTY_NAME=\"Katana OS\"\n",
    )
    .map_err(|e| anyhow::anyhow!("write installed UKI os-release: {e}"))?;

    let image_base = pe_image_base(&uki_stub)?;
    let kernel_len = fs::metadata(&kernel)
        .map_err(|e| anyhow::anyhow!("read installed UKI kernel size: {e}"))?
        .len();
    let osrel_vma = image_base + 0x20_000;
    let cmdline_vma = image_base + 0x30_000;
    let linux_vma = image_base + 0x40_000;
    let initrd_rva = (0x40_000_u64 + kernel_len).max(0x300_0000).div_ceil(0x1000) * 0x1000;
    let initrd_vma = image_base + initrd_rva;
    for (slot, root, hash) in [
        ("a", boot_a_dev, verity_a_dev),
        ("b", boot_b_dev, verity_b_dev),
    ] {
        fs::write(cmdline_path, base(root, hash, slot))
            .map_err(|e| anyhow::anyhow!("write installed UKI cmdline: {e}"))?;
        let uki_path = format!("{MNT_EFI}/EFI/Linux/katana-{slot}.efi");
        let output = Command::new(SRC_OBJCOPY)
            .arg(format!("--add-section=.osrel={osrel_path}"))
            .arg(format!("--change-section-vma=.osrel=0x{osrel_vma:x}"))
            .arg(format!("--add-section=.cmdline={cmdline_path}"))
            .arg(format!("--change-section-vma=.cmdline=0x{cmdline_vma:x}"))
            .arg(format!("--add-section=.linux={kernel}"))
            .arg(format!("--change-section-vma=.linux=0x{linux_vma:x}"))
            .arg(format!("--add-section=.initrd={initrd}"))
            .arg(format!("--change-section-vma=.initrd=0x{initrd_vma:x}"))
            .arg(&uki_stub)
            .arg(&uki_path)
            .output()
            .map_err(|e| anyhow::anyhow!("execute installed UKI assembler: {e}"))?;
        if !output.status.success() {
            anyhow::bail!(
                "installed UKI assembly failed for slot {slot}: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        info!(esp = esp_dev, uki = %uki_path, slot, "EFI: installed UKI assembled");
    }
    install_debug_log(format!(
        "{esp_dev}: installer: EFI copy and config write operations completed; syncing ESP"
    ));

    // Surface umount errors instead of silently swallowing them — a failed
    // umount means dirty FAT32 metadata that may render the ESP unbootable.
    guard.sync_and_release()?;
    install_debug_log(format!(
        "{esp_dev}: installer: ESP synced and unmounted after EFI install"
    ));
    Ok(())
}

fn pe_image_base(stub_path: &str) -> anyhow::Result<u64> {
    let bytes = fs::read(stub_path)
        .map_err(|e| anyhow::anyhow!("read UKI PE stub {stub_path} for image base: {e}"))?;
    let pe_offset = bytes
        .get(0x3c..0x40)
        .and_then(|field| field.try_into().ok())
        .map(u32::from_le_bytes)
        .ok_or_else(|| anyhow::anyhow!("UKI PE stub has no DOS PE header pointer"))?
        as usize;
    let optional = pe_offset
        .checked_add(24)
        .ok_or_else(|| anyhow::anyhow!("UKI PE stub optional header offset overflow"))?;
    if bytes.get(pe_offset..pe_offset + 4) != Some(b"PE\0\0") {
        anyhow::bail!("UKI stub is not a valid PE executable");
    }
    if bytes.get(optional..optional + 2) != Some(&[0x0b, 0x02]) {
        anyhow::bail!("UKI stub is not a PE32+ EFI executable");
    }
    bytes
        .get(optional + 24..optional + 32)
        .and_then(|field| field.try_into().ok())
        .map(u64::from_le_bytes)
        .ok_or_else(|| anyhow::anyhow!("UKI PE stub has no readable image base"))
}

/// Stream the embedded squashfs payload directly to the raw ROOT-A block device.
///
/// ROOT-A is a raw partition (no filesystem): the squashfs image is written
/// byte-for-byte to the device.  The disk-boot `katana-loader` reads
/// `katana.squashfs=/dev/sdaX` from the kernel cmdline and mounts ROOT-A
/// directly as squashfs — no intermediate ext4 layer is needed.
///
/// Pre-flight: verifies the running squashfs fits inside ROOT-A.  If it does
/// not, the install aborts BEFORE writing — partial writes leave the
/// partition with a half-truncated squashfs which the disk-boot loader
/// silently fails on (kernel mounts the device, mount returns EINVAL because
/// the squashfs trailer is missing).
fn install_squashfs(
    payload_dir: &Path,
    boot_a_dev: &str,
    verity_a_dev: &str,
    root_capacity: u64,
) -> anyhow::Result<()> {
    install_debug_log(format!(
        "{boot_a_dev}: installer: STEP 4 install_squashfs starting"
    ));
    let squashfs_src = payload_file(payload_dir, installer_artifact::ROOTFS_FILE);
    install_debug_log(format!(
        "{boot_a_dev}: installer: STEP 4 squashfs source resolved src={squashfs_src}"
    ));

    // Size pre-flight — refuse to start if squashfs > ROOT-A capacity.
    install_debug_log(format!(
        "{boot_a_dev}: installer: STEP 4 reading source size src={squashfs_src}"
    ));
    let src_bytes = file_or_block_size(&squashfs_src).map_err(|e| {
        install_debug_log(format!(
            "{boot_a_dev}: installer: STEP 4 source size FAILED src={squashfs_src} error={e}"
        ));
        e
    })?;
    if src_bytes == 0 {
        install_debug_log("FATAL: squashfs source payload image file not found!");
        return Err(anyhow::anyhow!(
            "squashfs source payload image file is empty: {squashfs_src}"
        ));
    }
    install_debug_log(format!(
        "{boot_a_dev}: installer: STEP 4 source size bytes={src_bytes}"
    ));
    install_debug_log(format!(
        "{boot_a_dev}: installer: STEP 4 reading ROOT-A target size"
    ));
    let dst_bytes = file_or_block_size(boot_a_dev).unwrap_or(root_capacity);
    install_debug_log(format!(
        "{boot_a_dev}: installer: STEP 4 ROOT-A target size bytes={dst_bytes}"
    ));
    if src_bytes > dst_bytes {
        install_debug_log(format!(
            "{boot_a_dev}: installer: STEP 4 aborting because squashfs is larger than ROOT-A src_bytes={src_bytes} dst_bytes={dst_bytes}"
        ));
        error!(
            src = %squashfs_src,
            dst = %boot_a_dev,
            src_bytes,
            dst_bytes,
            "installer: squashfs is LARGER than ROOT-A partition — refusing to truncate"
        );
        anyhow::bail!(
            "squashfs size {} bytes ({:.1} MiB) exceeds ROOT-A partition size {} bytes \
             ({:.1} MiB) — increase ROOT-A partition size or shrink the rootfs",
            src_bytes,
            src_bytes as f64 / 1_048_576.0,
            dst_bytes,
            dst_bytes as f64 / 1_048_576.0,
        );
    }

    info!(
        src = %squashfs_src,
        src_mib = src_bytes as f64 / 1_048_576.0,
        dst = %boot_a_dev,
        dst_mib = dst_bytes as f64 / 1_048_576.0,
        "installer: writing squashfs to raw ROOT-A"
    );
    install_debug_log(format!(
        "{boot_a_dev}: installer: STEP 4 starting pure Rust copy src={squashfs_src} dst={boot_a_dev} src_bytes={src_bytes} dst_bytes={dst_bytes}"
    ));
    let bytes = copy_to_file(&squashfs_src, boot_a_dev, "rootfs squashfs").inspect_err(|e| {
        install_debug_log(format!(
            "{boot_a_dev}: installer: STEP 4 squashfs copy FAILED error={e}"
        ));
        error!(
            src = %squashfs_src,
            dst = %boot_a_dev,
            error = %e,
            "installer: squashfs copy to ROOT-A FAILED"
        );
    })?;
    if bytes != src_bytes {
        install_debug_log(format!(
            "{boot_a_dev}: installer: STEP 4 copy byte count mismatch src_bytes={src_bytes} copied={bytes}"
        ));
        anyhow::bail!("squashfs copy wrote {bytes} bytes, expected {src_bytes}");
    }
    install_debug_log(format!(
        "{boot_a_dev}: installer: STEP 4 pure Rust copy completed bytes={bytes}"
    ));
    info!(
        dst = %boot_a_dev,
        bytes,
        mib = bytes as f64 / 1_048_576.0,
        "installer: squashfs written and fsynced to ROOT-A"
    );
    let verity_src = payload_file(payload_dir, installer_artifact::VERITY_FILE);
    copy_to_file(&verity_src, verity_a_dev, "rootfs verity tree")
        .map_err(|e| anyhow::anyhow!("write verity tree to {verity_a_dev}: {e}"))?;
    info!(src = %verity_src, dst = %verity_a_dev, "installer: verity tree written to VERITY-A");
    install_debug_log(format!(
        "{boot_a_dev}: installer: STEP 4 install_squashfs completed successfully"
    ));
    Ok(())
}

// ── Public interface ──────────────────────────────────────────────────────────

/// Pull a signed installer OCI image and verify every payload blob before a
/// destructive install or upgrade operation begins.
pub async fn pull_and_verify_installer(
    image: &str,
    public_key_hex: &str,
    cosign_public_key: Option<&str>,
) -> anyhow::Result<(PathBuf, installer_artifact::InstallerManifest)> {
    if let Some(cosign_key) = cosign_public_key.filter(|key| !key.trim().is_empty()) {
        let key_path = PathBuf::from("/run/katana/cosign-installer.pub");
        tokio::fs::write(&key_path, cosign_key)
            .await
            .map_err(|e| anyhow::anyhow!("stage cosign public key: {e}"))?;
        let output = tokio::process::Command::new("cosign")
            .args(["verify", "--key"])
            .arg(&key_path)
            .arg(image)
            .output()
            .await
            .map_err(|e| anyhow::anyhow!("execute cosign verify for {image}: {e}"))?;
        if !output.status.success() {
            anyhow::bail!(
                "cosign verification failed for {image}: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        info!(image, "installer: cosign OCI signature verified");
    }
    let payload_dir = PathBuf::from(INSTALLER_PAYLOAD_DIR);
    if payload_dir.exists() {
        tokio::fs::remove_dir_all(&payload_dir)
            .await
            .map_err(|e| anyhow::anyhow!("remove prior installer payload: {e}"))?;
    }
    tokio::fs::create_dir_all(&payload_dir)
        .await
        .map_err(|e| anyhow::anyhow!("create installer payload directory: {e}"))?;

    let reference: Reference = image
        .parse()
        .map_err(|e| anyhow::anyhow!("parse installer OCI reference {image}: {e}"))?;
    let client = Client::new(ClientConfig {
        max_concurrent_download: 1,
        ..ClientConfig::default()
    });
    let (manifest, digest) = client
        .pull_image_manifest(&reference, &RegistryAuth::Anonymous)
        .await
        .map_err(|e| anyhow::anyhow!("pull installer OCI manifest {image}: {e}"))?;
    info!(image, manifest_digest = %digest, "installer: downloaded OCI manifest for verification");

    for descriptor in &manifest.layers {
        let filename = match descriptor.media_type.as_str() {
            installer_artifact::MEDIA_TYPE_KERNEL => Some(installer_artifact::KERNEL_FILE),
            installer_artifact::MEDIA_TYPE_INITRD => Some(installer_artifact::INITRD_FILE),
            installer_artifact::MEDIA_TYPE_ROOTFS => Some(installer_artifact::ROOTFS_FILE),
            installer_artifact::MEDIA_TYPE_VERITY => Some(installer_artifact::VERITY_FILE),
            installer_artifact::MEDIA_TYPE_VERITY_PARAMS => {
                Some(installer_artifact::VERITY_PARAMS_FILE)
            }
            installer_artifact::MEDIA_TYPE_SYSTEMD_BOOT_EFI => {
                Some(installer_artifact::SYSTEMD_BOOT_FILE)
            }
            installer_artifact::MEDIA_TYPE_UKI_STUB => Some(installer_artifact::UKI_STUB_FILE),
            installer_artifact::MEDIA_TYPE_INSTALLER_MANIFEST => {
                Some(installer_artifact::MANIFEST_FILE)
            }
            installer_artifact::MEDIA_TYPE_INSTALLER_SIGNATURE => {
                Some(installer_artifact::SIGNATURE_FILE)
            }
            installer_artifact::MEDIA_TYPE_EXTENSION_CATALOG => None,
            other => anyhow::bail!("unsupported installer OCI layer media type {other}"),
        };
        let Some(filename) = filename else {
            continue;
        };
        let path = payload_dir.join(filename);
        let file = tokio::fs::File::create(&path)
            .await
            .map_err(|e| anyhow::anyhow!("create installer layer {}: {e}", path.display()))?;
        let mut writer = tokio::io::BufWriter::new(file);
        client
            .pull_blob(&reference, descriptor, &mut writer)
            .await
            .map_err(|e| anyhow::anyhow!("pull installer layer {filename}: {e}"))?;
        writer
            .flush()
            .await
            .map_err(|e| anyhow::anyhow!("flush installer layer {filename}: {e}"))?;
    }
    let verified = installer_artifact::verify_payload_dir(&payload_dir, public_key_hex)
        .map_err(|e| anyhow::anyhow!("installer payload verification failed: {e}"))?;
    info!(
        image,
        schematic_id = %verified.schematic_id,
        version = %verified.version,
        "installer: signed OCI payload verified"
    );
    Ok((payload_dir, verified))
}

/// Write a previously verified installer payload to a raw ROOT/VERITY slot.
/// The caller must update that slot's UKI with the manifest root hash before
/// selecting it for boot.
pub fn write_verified_slot_payload(
    payload_dir: &Path,
    slot: &str,
    root_dev: &str,
    verity_dev: &str,
    public_key_hex: &str,
) -> anyhow::Result<installer_artifact::InstallerManifest> {
    if slot != "a" && slot != "b" {
        anyhow::bail!("upgrade slot must be a or b");
    }
    let manifest = installer_artifact::verify_payload_dir(payload_dir, public_key_hex)?;
    copy_to_file(
        &payload_file(payload_dir, installer_artifact::ROOTFS_FILE),
        root_dev,
        "upgrade rootfs squashfs",
    )?;
    copy_to_file(
        &payload_file(payload_dir, installer_artifact::VERITY_FILE),
        verity_dev,
        "upgrade rootfs verity tree",
    )?;

    let esp_dev = "/dev/disk/by-partlabel/EFI";
    let guard = MountGuard::mount(esp_dev, MNT_EFI, "vfat")?;
    fs::create_dir_all(format!("{MNT_EFI}/EFI/Linux"))?;
    let cmdline_path = "/run/katana-installer/upgrade-uki.cmdline";
    let osrel_path = "/run/katana-installer/upgrade-uki.os-release";
    let cmdline = format!(
        "console=tty0 console=ttyS0,115200 katana.squashfs={root_dev} katana.verity={verity_dev} \
         katana.verity_data_blocks={} katana.verity_hash_start={} katana.verity_root={} \
         katana.verity_salt={} katana.state=/dev/disk/by-partlabel/KATANA_STATE \
         katana.ephemeral=/dev/disk/by-partlabel/KATANA_EPHEMERAL \
         KATANA_CGROUP_DIR=/sys/fs/cgroup/katana panic=10 loglevel=7 katana.slot={slot}",
        manifest.verity_params.data_blocks,
        manifest.verity_params.hash_start,
        manifest.verity_params.root_hash,
        manifest.verity_params.salt,
    );
    fs::write(cmdline_path, cmdline)?;
    fs::write(
        osrel_path,
        b"NAME=\"Katana OS\"\nID=katana\nPRETTY_NAME=\"Katana OS\"\n",
    )?;
    let kernel = payload_file(payload_dir, installer_artifact::KERNEL_FILE);
    let initrd = payload_file(payload_dir, installer_artifact::INITRD_FILE);
    let stub = payload_file(payload_dir, installer_artifact::UKI_STUB_FILE);
    let image_base = pe_image_base(&stub)?;
    let kernel_len = fs::metadata(&kernel)?.len();
    let initrd_rva = (0x40_000_u64 + kernel_len).max(0x300_0000).div_ceil(0x1000) * 0x1000;
    let uki_path = format!("{MNT_EFI}/EFI/Linux/katana-{slot}.efi");
    let output = Command::new(SRC_OBJCOPY)
        .arg(format!("--add-section=.osrel={osrel_path}"))
        .arg(format!(
            "--change-section-vma=.osrel=0x{:x}",
            image_base + 0x20_000
        ))
        .arg(format!("--add-section=.cmdline={cmdline_path}"))
        .arg(format!(
            "--change-section-vma=.cmdline=0x{:x}",
            image_base + 0x30_000
        ))
        .arg(format!("--add-section=.linux={kernel}"))
        .arg(format!(
            "--change-section-vma=.linux=0x{:x}",
            image_base + 0x40_000
        ))
        .arg(format!("--add-section=.initrd={initrd}"))
        .arg(format!(
            "--change-section-vma=.initrd=0x{:x}",
            image_base + initrd_rva
        ))
        .arg(&stub)
        .arg(&uki_path)
        .output()?;
    if !output.status.success() {
        anyhow::bail!(
            "upgrade UKI assembly failed for slot {slot}: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    guard.sync_and_release()?;
    info!(slot, uki = %uki_path, "installer: verified upgrade UKI installed");
    Ok(manifest)
}

/// Persist `/etc/katana/config.yaml` (currently on tmpfs) to the freshly
/// formatted STATE partition so it survives the reboot into the installed OS.
///
/// STATE is mounted at a temporary path, the `etc-katana/` directory is
/// created (matching the layout that `mounts.rs` expects to bind-mount), and
/// the YAML is written, `chmod`ed to `0600` (it may carry the operator CA
/// private key), and synced before the mount is released via `MountGuard`.
fn save_config_to_state(state_dev: &str, config_yaml: &str) -> anyhow::Result<()> {
    install_debug_log(format!(
        "{state_dev}: installer: save_config_to_state starting"
    ));
    info!(
        state_dev,
        "installer: mounting STATE to persist operator config"
    );
    let guard = MountGuard::mount(state_dev, MNT_STATE_CFG, "ext4")?;
    install_debug_log(format!(
        "{state_dev}: installer: STATE mounted at {MNT_STATE_CFG}"
    ));
    info!(
        state_dev,
        mountpoint = MNT_STATE_CFG,
        "installer: STATE mounted for operator config persistence"
    );

    // 0700 on the etc-katana directory so even root-owned listings are clean
    // and any future world-readable directory mode inheritance is suppressed.
    let etc_dir = format!("{MNT_STATE_CFG}/etc-katana");
    install_debug_log(format!(
        "{state_dev}: installer: creating STATE config directory {etc_dir}"
    ));
    fs::create_dir_all(&etc_dir).map_err(|e| {
        install_debug_log(format!(
            "{state_dev}: installer: failed to create STATE config directory {etc_dir} error={e}"
        ));
        anyhow::anyhow!("create STATE config directory {etc_dir}: {e}")
    })?;
    fs::set_permissions(&etc_dir, fs::Permissions::from_mode(0o700)).map_err(|e| {
        install_debug_log(format!(
            "{state_dev}: installer: failed to chmod STATE config directory {etc_dir} error={e}"
        ));
        anyhow::anyhow!("chmod STATE config directory {etc_dir}: {e}")
    })?;

    let cfg_path = format!("{etc_dir}/config.yaml");
    install_debug_log(format!(
        "{state_dev}: installer: writing operator config to {cfg_path} bytes={}",
        config_yaml.len()
    ));
    fs::write(&cfg_path, config_yaml).map_err(|e| {
        install_debug_log(format!(
            "{state_dev}: installer: failed to write operator config to {cfg_path} error={e}"
        ));
        anyhow::anyhow!("write config to STATE {cfg_path}: {e}")
    })?;
    // 0600 — the YAML may carry the operator CA private key under
    // machine.security.ca.key.  A wider mode would expose it to any
    // unprivileged process that obtains the STATE disk in offline analysis.
    fs::set_permissions(&cfg_path, fs::Permissions::from_mode(0o600)).map_err(|e| {
        install_debug_log(format!(
            "{state_dev}: installer: failed to chmod operator config {cfg_path} error={e}"
        ));
        anyhow::anyhow!("chmod operator config {cfg_path}: {e}")
    })?;

    // If the config carries an operator CA, write node-configured so that the
    // first boot after installation does not re-enter maintenance mode.
    // maintenance.rs normally writes this flag but cannot reach /var/lib/katana
    // during live ISO boot (STATE not yet mounted).
    if !config_yaml.is_empty() {
        install_debug_log(format!(
            "{state_dev}: installer: parsing operator config before node-configured flag"
        ));
        match katana_common::machine_config::parse_machine_config(config_yaml) {
            Ok(cfg) => {
                install_debug_log(format!(
                    "{state_dev}: installer: operator config parsed successfully"
                ));
                if cfg.machine.security.ca.is_some() {
                    let flag_path = format!("{MNT_STATE_CFG}/node-configured");
                    install_debug_log(format!(
                        "{state_dev}: installer: writing node-configured flag to {flag_path}"
                    ));
                    fs::write(&flag_path, b"1").map_err(|e| {
                        install_debug_log(format!(
                            "{state_dev}: installer: failed to write node-configured flag {flag_path} error={e}"
                        ));
                        anyhow::anyhow!("write node-configured flag {flag_path}: {e}")
                    })?;
                    fs::set_permissions(&flag_path, fs::Permissions::from_mode(0o600)).map_err(
                        |e| {
                            install_debug_log(format!(
                                "{state_dev}: installer: failed to chmod node-configured flag {flag_path} error={e}"
                            ));
                            anyhow::anyhow!("chmod node-configured flag {flag_path}: {e}")
                        },
                    )?;
                    info!("installer: node-configured flag written to STATE (operator CA present)");
                    install_debug_log(format!(
                        "{state_dev}: installer: node-configured flag written"
                    ));
                }
            }
            Err(e) => {
                // Logging at warn level — invalid YAML is the operator's
                // problem, but we still persist what was passed so they can
                // inspect it post-boot.  Subsequent boot will show the error
                // when machine_config::parse_machine_config is called again.
                warn!(
                    error = %e,
                    "installer: operator config YAML is invalid — \
                     node-configured flag NOT written, node will boot into maintenance mode"
                );
                install_debug_log(format!(
                    "{state_dev}: installer: operator config parse failed error={e}"
                ));
            }
        }
    }

    install_debug_log(format!(
        "{state_dev}: installer: syncing and unmounting STATE config mount"
    ));
    guard.sync_and_release()?;
    install_debug_log(format!(
        "{state_dev}: installer: STATE config mount synced and unmounted"
    ));

    info!(
        state_dev,
        "operator config persisted to STATE/etc-katana/config.yaml (mode 0600)"
    );
    Ok(())
}

/// Run the full OS installation to `disk`.
///
/// `config_yaml` is the operator machineconfig passed in-memory from the
/// ApplyConfig handler (staged at `/run/katana/install-config`).  On a
/// disk-booted node this may be the content of `/etc/katana/config.yaml`.
///
/// Returns `Ok(())` on success; the caller should then reboot.
/// Errors are logged with `error!` and returned; the caller must reboot
/// regardless so the node doesn't hang in a zombie install state.
pub fn run_full_install(
    disk: &str,
    config_yaml: &str,
    extra_kernel_args: &[String],
    payload_dir: &Path,
) -> anyhow::Result<()> {
    let _printk = PrintkGuard::suppress();

    // ── Pre-flight ────────────────────────────────────────────────────────────
    info!(
        disk,
        "installer: ══════════════ FULL DISK INSTALL STARTING ══════════════"
    );

    // CRITICAL: verify EVERY source artifact (kernel, initrd, EFI binary)
    // exists in the running squashfs BEFORE we touch the disk.  If any is
    // missing the previous code would wipe the disk and only fail at step 3,
    // leaving the operator's hardware with destroyed data and no working OS.
    preflight_source_artifacts(payload_dir)?;
    let layout = DiskLayout::for_payload(
        fs::metadata(payload_dir.join(installer_artifact::ROOTFS_FILE))?.len(),
        fs::metadata(payload_dir.join(installer_artifact::VERITY_FILE))?.len(),
    );

    if !Path::new(disk).exists() {
        error!(
            disk,
            "installer: ABORT — target disk device does not exist. \
             Check install.disk in machineconfig.yaml matches an actual block device."
        );
        anyhow::bail!("target disk {disk} does not exist");
    }

    // Verify the source squashfs fits in ROOT-A BEFORE wiping the disk.
    // (install_squashfs re-checks this against the actual partition once
    // it exists, but we want to fail-fast on a clearly oversized image.)
    if let Some(loop_dev) = find_squashfs_loop_device() {
        if let Ok(sz) = file_or_block_size(&loop_dev) {
            if sz > layout.root_bytes() {
                error!(
                    loop_dev,
                    bytes = sz,
                    limit = layout.root_bytes(),
                    "installer: squashfs exceeds ROOT-A partition size — aborting BEFORE wipe"
                );
                anyhow::bail!(
                    "running squashfs is {} bytes ({:.1} MiB) — \
                     larger than ROOT-A capacity {} bytes ({:.1} MiB)",
                    sz,
                    sz as f64 / 1_048_576.0,
                    layout.root_bytes(),
                    layout.root_bytes() as f64 / 1_048_576.0,
                );
            }
        }
    }

    let disk_info = probe_disk(disk);
    info!(
        disk,
        size_gib = disk_info.size_gib,
        kind = %disk_info.kind,
        model = %disk_info.model,
        "installer: disk probe"
    );

    // Compute partition device paths up front — used throughout the steps.
    let esp_dev = partition_dev(disk, 1);
    let root_dev = partition_dev(disk, 2);
    let verity_dev = partition_dev(disk, 3);
    let root_b_dev = partition_dev(disk, 4);
    let verity_b_dev = partition_dev(disk, 5);
    let state_dev = partition_dev(disk, 7);
    let ephemeral_dev = partition_dev(disk, 8);

    info!(
        disk,
        esp = %esp_dev,
        root = %root_dev,
        verity = %verity_dev,
        state = %state_dev,
        ephemeral = %ephemeral_dev,
        "installer: partition device paths"
    );

    println!("\n\x1b[1;33m━━━ Katana Disk Installer ━━━\x1b[0m");
    println!(
        "  Target : {} ({:.1} GiB, {}, {})",
        disk_info.dev, disk_info.size_gib, disk_info.kind, disk_info.model
    );
    println!("  Layout : EFI + ROOT/VERITY-A + ROOT/VERITY-B + META + STATE + EPHEMERAL");
    println!();

    // ── Step 1: GPT partitioning ──────────────────────────────────────────────
    println!("[1/5] Partitioning {}...", disk);
    info!(disk, "installer: STEP 1/5 — partitioning");
    partition_disk(disk, layout).map_err(|e| {
        error!(disk, error = %e, "installer: STEP 1 FAILED — partitioning");
        e
    })?;
    info!(disk, "installer: STEP 1/5 complete — GPT written");

    // ── Step 2: Format EFI + STATE ────────────────────────────────────────────
    println!("[2/5] Formatting EFI + STATE + EPHEMERAL partitions...");
    info!(disk, "installer: STEP 2/5 — formatting partitions");
    format_partitions(disk).map_err(|e| {
        error!(disk, error = %e, "installer: STEP 2 FAILED — format");
        install_debug_log(format!(
            "{disk}: installer: STEP 2 FAILED — format error={e}"
        ));
        e
    })?;
    install_debug_log(format!(
        "{disk}: installer: STEP 2 format_partitions returned Ok"
    ));
    info!(
        disk,
        "installer: STEP 2/5 complete — EFI+STATE+EPHEMERAL formatted"
    );
    install_debug_log(format!(
        "{disk}: installer: STEP 2/5 complete — EFI+STATE+EPHEMERAL formatted; preparing to persist config before STEP 3"
    ));

    // Persist operator config to STATE now — before anything is overwritten.
    // Config passed in-memory (staged at /run/katana/install-config by ApplyConfig).
    if config_yaml.is_empty() {
        warn!(
            disk,
            "installer: config_yaml is empty — no operator config will be persisted to STATE"
        );
    } else {
        info!(
            disk,
            config_len = config_yaml.len(),
            "installer: persisting operator config to STATE"
        );
    }
    install_debug_log(format!(
        "{disk}: installer: calling save_config_to_state state={state_dev} config_len={}",
        config_yaml.len()
    ));
    save_config_to_state(&state_dev, config_yaml).map_err(|e| {
        error!(disk, state = %state_dev, error = %e, "installer: FAILED to persist config to STATE");
        install_debug_log(format!(
            "{disk}: installer: FAILED to persist config to STATE state={state_dev} error={e}"
        ));
        e
    })?;
    install_debug_log(format!(
        "{disk}: installer: save_config_to_state returned Ok; entering STEP 3"
    ));
    info!(
        disk,
        state = %state_dev,
        "installer: config persisted to STATE; entering STEP 3"
    );

    // ── Step 3: EFI bootloader ────────────────────────────────────────────────
    println!("[3/5] Installing bootloader to {}...", esp_dev);
    install_debug_log(format!(
        "{disk}: installer: STEP 3/5 starting — installing EFI bootloader esp={esp_dev}"
    ));
    info!(disk, esp = %esp_dev, "installer: STEP 3/5 — installing EFI bootloader");
    let install_config = katana_common::machine_config::parse_machine_config(config_yaml)?
        .machine
        .install
        .ok_or_else(|| anyhow::anyhow!("machine.install is required"))?;
    let manifest = installer_artifact::verify_payload_dir(
        payload_dir,
        &install_config
            .image_public_key
            .ok_or_else(|| anyhow::anyhow!("validated installer public key is absent"))?,
    )?;
    if let Some(expected) = install_config.schematic_id.as_deref() {
        if manifest.schematic_id != expected {
            anyhow::bail!(
                "installer schematic mismatch: config expected {expected}, payload is {}",
                manifest.schematic_id
            );
        }
    }
    install_efi(
        payload_dir,
        &esp_dev,
        &root_dev,
        &verity_dev,
        &root_b_dev,
        &verity_b_dev,
        &state_dev,
        &ephemeral_dev,
        &manifest.verity_params,
        extra_kernel_args,
    )
    .map_err(|e| {
        error!(disk, esp = %esp_dev, error = %e, "installer: STEP 3 FAILED — EFI install");
        e
    })?;
    info!(disk, esp = %esp_dev, "installer: STEP 3/5 complete — EFI bootloader installed");

    // ── Step 4: Write squashfs to ROOT-A ─────────────────────────────────────
    println!("[4/5] Writing OS image to raw ROOT-A ({})...", root_dev);
    install_debug_log(format!(
        "{disk}: installer: STEP 4/5 starting — writing squashfs to ROOT-A root={root_dev}"
    ));
    info!(disk, root = %root_dev, "installer: STEP 4/5 — writing squashfs to ROOT-A");
    install_squashfs(payload_dir, &root_dev, &verity_dev, layout.root_bytes()).map_err(|e| {
        error!(disk, root = %root_dev, error = %e, "installer: STEP 4 FAILED — squashfs write");
        install_debug_log(format!(
            "{disk}: installer: STEP 4 FAILED — squashfs write root={root_dev} error={e}"
        ));
        e
    })?;
    install_debug_log(format!(
        "{disk}: installer: STEP 4/5 complete — squashfs written root={root_dev}"
    ));
    info!(disk, root = %root_dev, "installer: STEP 4/5 complete — squashfs written");

    // ── Step 5: Sync ──────────────────────────────────────────────────────────
    println!("[5/5] Syncing disks...");
    info!(disk, "installer: STEP 5/5 — syncing");
    nix::unistd::sync();

    println!("\n  \x1b[1;32m✓\x1b[0m Installation complete — rebooting...\n");
    info!(
        disk,
        "installer: ══════════════ FULL DISK INSTALL COMPLETE ══════════════"
    );
    Ok(())
}

// ── Legacy STATE-only installer (interactive / unattended) ────────────────────

/// Run the unattended installer using the disk specified in the kernel cmdline.
///
/// Called when `katana.install.disk=<dev>` is present. No prompts — formats
/// immediately. Returns the device path on success.
pub fn run_unattended(disk: &str) -> Option<String> {
    if !Path::new(disk).exists() {
        warn!(device = %disk, "unattended install: device not found");
        return None;
    }
    let info = probe_disk(disk);
    info!(
        device = %disk,
        size_gib = info.size_gib,
        kind = %info.kind,
        "unattended install: formatting disk (no prompts)"
    );
    if !format_state_disk(disk) {
        warn!(device = %disk, "unattended install: format failed");
        return None;
    }
    info!(device = %disk, "unattended install complete");
    Some(disk.to_string())
}

/// Run the auto-select installer: picks the first available disk with a 10s
/// countdown warning, then formats it.
pub fn run_autoselect() -> Option<String> {
    let _printk = PrintkGuard::suppress();
    let disks: Vec<DiskInfo> = enumerate_storage_devices()
        .into_iter()
        .filter(|dev| !dev.chars().next_back().is_some_and(|c| c.is_ascii_digit()))
        .map(|dev| probe_disk(&dev))
        .filter(|d| d.size_gib > 0.1)
        .collect();

    let first = disks.into_iter().next()?;

    println!(
        "\n\x1b[1;33mWARNING: Unattended install — {} ({:.1} GiB, {}) will be ERASED in 10 seconds.\x1b[0m",
        first.dev, first.size_gib, first.kind
    );
    println!("  Set katana.install.unattended=0 to cancel.");

    for remaining in (0..10).rev() {
        println!("  Formatting in {}s...", remaining + 1);
        std::thread::sleep(std::time::Duration::from_secs(1));
    }

    info!(device = %first.dev, size_gib = first.size_gib, "auto-select install: formatting");
    if !format_state_disk(&first.dev) {
        warn!(device = %first.dev, "auto-select install: format failed");
        return None;
    }
    info!(device = %first.dev, "auto-select install complete");
    Some(first.dev)
}

/// Run the interactive STATE disk installer.
///
/// Enumerates storage block devices, prompts the user to select one,
/// formats it as ext4 with label `KATANA_STATE`, and returns its path.
/// Returns `None` if the user skips installation.
pub fn run() -> Option<String> {
    let disks: Vec<DiskInfo> = enumerate_storage_devices()
        .into_iter()
        .filter(|dev| !dev.chars().next_back().is_some_and(|c| c.is_ascii_digit()))
        .map(|dev| probe_disk(&dev))
        .filter(|d| d.size_gib > 0.1)
        .collect();

    if disks.is_empty() {
        eprintln!("\n  No storage disks found. Continuing with ephemeral storage.\n");
        return None;
    }

    // Suppress kernel printk to the console while the interactive prompt is
    // displayed so that kernel messages don't overwrite user input on tty0.
    // The guard restores the original loglevel when it goes out of scope.
    let _printk = PrintkGuard::suppress();

    println!("\n\x1b[1;34m━━━ Katana First-Boot Installer ━━━\x1b[0m");
    println!("No STATE disk found. Select a disk to use as persistent storage.\n");
    println!(
        "  {:<4} {:<16} {:>10}  {:<8}  Model",
        "#", "Device", "Size", "Type"
    );
    println!("  {}", "─".repeat(60));
    for (i, d) in disks.iter().enumerate() {
        println!(
            "  [{:<2}] {:<16} {:>9.1} GiB  {:<8}  {}",
            i + 1,
            d.dev,
            d.size_gib,
            d.kind,
            d.model
        );
    }
    println!(
        "  [{:<2}] Skip — boot with ephemeral storage (data lost on reboot)",
        0
    );
    println!();

    let choice = loop {
        let input = prompt("Select disk [0 to skip]: ");
        match input.parse::<usize>() {
            Ok(0) => return None,
            Ok(n) if n <= disks.len() => break n - 1,
            _ => println!("  Enter a number between 0 and {}.", disks.len()),
        }
    };

    let selected = &disks[choice];
    println!();
    println!(
        "\x1b[1;33mWARNING:\x1b[0m {} ({:.1} GiB, {}) will be \x1b[1;31mCOMPLETELY ERASED\x1b[0m.",
        selected.dev, selected.size_gib, selected.kind
    );
    println!("All existing data will be lost.");
    println!();

    let confirm = prompt("Type \"yes\" to confirm, or press Enter to cancel: ");
    // Accept y/yes in any case so a stressed operator typing "YES" is not
    // surprised by a silent cancel.  Anything else (including empty input)
    // cancels the install.
    if !matches!(confirm.to_ascii_lowercase().as_str(), "yes" | "y") {
        println!("  Cancelled. Booting with ephemeral storage.");
        return None;
    }

    println!("\n  Formatting {} as ext4 (KATANA_STATE)...", selected.dev);
    if !format_state_disk(&selected.dev) {
        eprintln!("  ERROR: format failed. Continuing with ephemeral storage.");
        return None;
    }

    println!("  \x1b[1;32m✓\x1b[0m STATE disk ready: {}\n", selected.dev);
    info!(device = %selected.dev, "STATE disk installed and formatted");
    Some(selected.dev.clone())
}
