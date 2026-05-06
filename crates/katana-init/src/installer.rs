//! Disk installer — runs on first boot when no STATE disk is found, or when
//! triggered by `POST /config` with an `install.disk` field.
//!
//! ## Modes
//! - **STATE-only** (legacy): formats a single disk as ext4 KATANA_STATE.
//!   Used when the node boots from ISO and the user only wants persistent
//!   storage without installing the OS to disk.
//!
//! - **Full install**: partitions the target disk into 4 GPT partitions
//!   (EFI, BOOT-A, BOOT-B, STATE), copies the running squashfs + bootloader
//!   files, and returns `Ok(true)` to signal the caller to reboot.
//!
//! The full install requires the following artifacts in the running squashfs:
//! - `/usr/lib/katana/kernel/vmlinuz`    — kernel (embedded by iso.sh)
//! - `/usr/lib/katana/kernel/initrd`     — disk-boot initrd (embedded by iso.sh)
//! - `/usr/lib/katana/efi/systemd-bootx64.efi` — EFI binary (bundled by iso.sh)

use std::fs;
use std::io::{self, BufRead, BufWriter, Read, Write};
use std::path::Path;
use std::process::Command;

use tracing::{info, warn};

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
/// With `console=tty1 console=ttyS0,115200`, `/dev/console` resolves to ttyS0
/// (the last `console=` wins), so the installer prompt would be invisible on
/// the physical monitor.  We explicitly open `/dev/tty1` (VGA) first so the
/// interactive UI is visible regardless of the console= ordering.
fn prompt(msg: &str) -> String {
    for tty_path in ["/dev/tty1", "/dev/console"] {
        if let Ok(mut tty) = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(tty_path)
        {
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

fn probe_disk(dev: &str) -> DiskInfo {
    let name = dev.trim_start_matches("/dev/");

    let size_gib = fs::read_to_string(format!("/sys/block/{name}/size"))
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .map(|sectors| sectors as f64 * 512.0 / 1_073_741_824.0)
        .unwrap_or(0.0);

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
/// NVMe / eMMC use a `p` separator: `/dev/nvme0n1` → `/dev/nvme0n1p1`.
/// All other devices append the number directly: `/dev/sda` → `/dev/sda1`.
pub fn partition_dev(disk: &str, n: u8) -> String {
    if disk.contains("nvme") || disk.contains("mmcblk") {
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
/// Used to stream the squashfs from a loop device to a file on BOOT-A.
fn copy_to_file(src: &str, dst: &str) -> anyhow::Result<u64> {
    let mut src_file = fs::File::open(src)?;
    let dst_file = fs::File::create(dst)?;
    let mut writer = BufWriter::with_capacity(4 * 1024 * 1024, dst_file);
    let mut buf = vec![0u8; 4 * 1024 * 1024];
    let mut total: u64 = 0;
    loop {
        let n = src_file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        writer.write_all(&buf[..n])?;
        total += n as u64;
    }
    writer.flush()?;
    Ok(total)
}

// ── STATE-only (legacy) installer ─────────────────────────────────────────────

/// Format `device` as ext4 with label KATANA_STATE. Returns true on success.
fn format_state_disk(device: &str) -> bool {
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

/// Create a GPT on `disk` with 4 partitions:
///
/// | # | Label          | Size    | Type |
/// |---|----------------|---------|------|
/// | 1 | KATANA_EFI     | 512 MiB | EFI  |
/// | 2 | KATANA_BOOT_A  | 3 GiB   | ext4 |
/// | 3 | KATANA_BOOT_B  | 3 GiB   | ext4 |
/// | 4 | KATANA_STATE   | rest    | ext4 |
fn partition_disk(disk: &str) -> anyhow::Result<()> {
    // Wipe any existing partition table first.
    let _ = Command::new("dd")
        .args(["if=/dev/zero", &format!("of={disk}"), "bs=1M", "count=2"])
        .output();

    let script = "label: gpt\n\
                  size=512M, type=U, name=KATANA_EFI\n\
                  size=3G,   type=L, name=KATANA_BOOT_A\n\
                  size=3G,   type=L, name=KATANA_BOOT_B\n\
                  name=KATANA_STATE\n";

    let mut child = Command::new("sfdisk")
        .arg("--no-reread")
        .arg("--force")
        .arg(disk)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| anyhow::anyhow!("cannot run sfdisk: {e}"))?;

    child.stdin.as_mut().unwrap().write_all(script.as_bytes())?;
    let out = child.wait_with_output()?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        anyhow::bail!("sfdisk failed: {stderr}");
    }

    // Ask kernel to re-read the new partition table.
    let _ = Command::new("blockdev")
        .arg("--rereadpt")
        .arg(disk)
        .output();
    std::thread::sleep(std::time::Duration::from_secs(1));
    Ok(())
}

/// Format the EFI and STATE partitions on `disk`.
///
/// BOOT-A and BOOT-B are NOT formatted here — they receive the raw squashfs
/// image written directly to the block device by `install_squashfs()`.  The
/// disk-boot loader mounts them directly as squashfs via `katana.squashfs=`
/// in the kernel cmdline, so no filesystem layer is needed.
fn format_partitions(disk: &str) -> anyhow::Result<()> {
    let esp = partition_dev(disk, 1);
    let state = partition_dev(disk, 4);

    // EFI → FAT32
    let out = Command::new("mkfs.fat")
        .args(["-F", "32", "-n", "KATANA_EFI", &esp])
        .output()
        .or_else(|_| {
            Command::new("mkdosfs")
                .args(["-F", "32", "-n", "KATANA_EFI", &esp])
                .output()
        })
        .map_err(|e| anyhow::anyhow!("mkfs.fat not found: {e}"))?;
    if !out.status.success() {
        anyhow::bail!(
            "mkfs.fat ESP failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    // STATE → ext4
    let out = Command::new("mkfs.ext4")
        .args(["-L", "KATANA_STATE", "-F", &state])
        .output()?;
    if !out.status.success() {
        anyhow::bail!(
            "mkfs.ext4 STATE failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    Ok(())
}

/// Install the EFI bootloader, kernel, initrd, and loader entries to the ESP.
fn install_efi(
    esp_dev: &str,
    boot_a_dev: &str,
    boot_b_dev: &str,
    state_dev: &str,
    extra_kernel_args: &[String],
) -> anyhow::Result<()> {
    const MNT: &str = "/mnt/katana-efi";
    fs::create_dir_all(MNT)?;

    nix::mount::mount(
        Some(esp_dev),
        MNT,
        Some("vfat"),
        nix::mount::MsFlags::empty(),
        None::<&str>,
    )
    .map_err(|e| anyhow::anyhow!("mount ESP {esp_dev}: {e}"))?;

    // Directory structure.
    for dir in &["EFI/BOOT", "EFI/systemd", "loader/entries", "katana"] {
        fs::create_dir_all(format!("{MNT}/{dir}"))?;
    }

    // systemd-boot EFI binary.
    let sdboot = "/usr/lib/katana/efi/systemd-bootx64.efi";
    if Path::new(sdboot).exists() {
        fs::copy(sdboot, format!("{MNT}/EFI/BOOT/BOOTX64.EFI"))?;
        fs::copy(sdboot, format!("{MNT}/EFI/systemd/systemd-bootx64.efi"))?;
        info!("EFI: systemd-boot installed");
    } else {
        warn!("systemd-bootx64.efi not found — UEFI boot will not work");
    }

    // Kernel — embedded in the squashfs rootfs by iso.sh at build time.
    let vmlinuz_src = "/usr/lib/katana/kernel/vmlinuz";
    if Path::new(vmlinuz_src).exists() {
        fs::copy(vmlinuz_src, format!("{MNT}/katana/vmlinuz"))?;
        info!("EFI: vmlinuz copied");
    } else {
        anyhow::bail!("vmlinuz not found at {vmlinuz_src} — rebuild the ISO");
    }

    // Disk-boot initrd — lightweight cpio (no embedded squashfs) embedded by iso.sh.
    // The disk-boot loader reads katana.squashfs= from the kernel cmdline and mounts
    // the BOOT-A raw partition directly, so the initrd only needs to carry katana-loader
    // and the squashfs/loop kernel modules.
    let initrd_src = "/usr/lib/katana/kernel/initrd";
    if Path::new(initrd_src).exists() {
        fs::copy(initrd_src, format!("{MNT}/katana/initrd"))?;
        info!("EFI: disk-boot initrd copied");
    } else {
        anyhow::bail!("disk-boot initrd not found at {initrd_src} — rebuild the ISO");
    }

    // loader.conf
    fs::write(
        format!("{MNT}/loader/loader.conf"),
        "default        katana-slot-a.conf\ntimeout        3\neditor         yes\n",
    )?;

    // Build base kernel cmdline.
    let extra = if extra_kernel_args.is_empty() {
        String::new()
    } else {
        format!(" {}", extra_kernel_args.join(" "))
    };
    let base_a = format!(
        "console=ttyS0,115200 console=tty0 katana.squashfs={boot_a_dev} \
         katana.state={state_dev} KATANA_CGROUP_DIR=/sys/fs/cgroup/katana \
         panic=10 loglevel=3{extra}"
    );
    let base_b = format!(
        "console=ttyS0,115200 console=tty0 katana.squashfs={boot_b_dev} \
         katana.state={state_dev} KATANA_CGROUP_DIR=/sys/fs/cgroup/katana \
         panic=10 loglevel=3{extra}"
    );

    // Slot-A entry (default).
    fs::write(
        format!("{MNT}/loader/entries/katana-slot-a.conf"),
        format!("title   Katana OS [slot-a]\nlinux   /katana/vmlinuz\ninitrd  /katana/initrd\noptions {base_a} katana.slot=a\n"),
    )?;

    // Slot-B entry.
    fs::write(
        format!("{MNT}/loader/entries/katana-slot-b.conf"),
        format!("title   Katana OS [slot-b]\nlinux   /katana/vmlinuz\ninitrd  /katana/initrd\noptions {base_b} katana.slot=b\n"),
    )?;

    let _ = nix::mount::umount(MNT);
    Ok(())
}

/// Stream the running squashfs directly to the raw BOOT-A block device.
///
/// BOOT-A is a raw partition (no filesystem): the squashfs image is written
/// byte-for-byte to the device.  The disk-boot `katana-loader` reads
/// `katana.squashfs=/dev/sdaX` from the kernel cmdline and mounts BOOT-A
/// directly as squashfs — no intermediate ext4 layer is needed.
fn install_squashfs(boot_a_dev: &str) -> anyhow::Result<()> {
    let loop_dev = find_squashfs_loop_device()
        .ok_or_else(|| anyhow::anyhow!("cannot find squashfs loop device in /proc/mounts"))?;

    info!(src = %loop_dev, dst = %boot_a_dev, "writing squashfs to raw BOOT-A partition");
    let bytes = copy_to_file(&loop_dev, boot_a_dev)?;
    info!(
        bytes,
        "squashfs written to BOOT-A ({:.1} MiB)",
        bytes as f64 / 1_048_576.0
    );
    Ok(())
}

// ── Public interface ──────────────────────────────────────────────────────────

/// Persist `/etc/katana/config.yaml` (currently on tmpfs) to the freshly
/// formatted STATE partition so it survives the reboot into the installed OS.
///
/// STATE is mounted at a temporary path, the `etc-katana/` directory is
/// created (matching the layout that `mounts.rs` expects to bind-mount), and
/// the YAML is written + synced before the mount is released.
fn save_config_to_state(state_dev: &str) -> anyhow::Result<()> {
    const MNT: &str = "/mnt/katana-state-cfg";
    // Tmpfs staging path written by ApplyConfig when /etc/katana is read-only
    // (live ISO boot).  Falls back to the canonical path on disk-boot.
    const PENDING: &str = "/tmp/katana-pending-config.yaml";

    fs::create_dir_all(MNT)?;

    nix::mount::mount(
        Some(state_dev),
        MNT,
        Some("ext4"),
        nix::mount::MsFlags::empty(),
        None::<&str>,
    )
    .map_err(|e| anyhow::anyhow!("mount STATE {state_dev} for config persist: {e}"))?;

    fs::create_dir_all(format!("{MNT}/etc-katana"))?;

    let config = if Path::new(PENDING).exists() {
        info!("installer: reading operator config from {PENDING} (live ISO mode)");
        fs::read_to_string(PENDING)
            .map_err(|e| anyhow::anyhow!("read pending config {PENDING}: {e}"))?
    } else {
        fs::read_to_string("/etc/katana/config.yaml").unwrap_or_default()
    };

    fs::write(format!("{MNT}/etc-katana/config.yaml"), &config)
        .map_err(|e| anyhow::anyhow!("write config to STATE: {e}"))?;

    // If the config carries an operator CA, write node-configured so that the
    // first boot after installation does not re-enter maintenance mode.
    // maintenance.rs normally writes this flag but cannot reach /var/lib/katana
    // during live ISO boot (STATE not yet mounted).
    if !config.is_empty() {
        if let Ok(cfg) = katana_common::machine_config::parse_machine_config(&config) {
            if cfg.machine.security.ca.is_some() {
                let _ = fs::write(format!("{MNT}/node-configured"), b"1");
                info!("installer: node-configured flag written to STATE (operator CA present)");
            }
        }
    }

    nix::unistd::sync();
    let _ = nix::mount::umount(MNT);

    info!(state_dev, "operator config persisted to STATE/etc-katana/config.yaml");
    Ok(())
}

/// Run the full OS installation to `disk`.
///
/// Returns `Ok(())` on success; the caller should then reboot.
/// Errors are printed and returned; the caller should NOT reboot on error.
pub fn run_full_install(disk: &str, extra_kernel_args: &[String]) -> anyhow::Result<()> {
    let _printk = PrintkGuard::suppress();
    let info = probe_disk(disk);

    // Compute partition device paths up front — used throughout the steps.
    let esp_dev   = partition_dev(disk, 1);
    let boot_a_dev = partition_dev(disk, 2);
    let boot_b_dev = partition_dev(disk, 3);
    let state_dev  = partition_dev(disk, 4);

    println!("\n\x1b[1;33m━━━ Katana Disk Installer ━━━\x1b[0m");
    println!(
        "  Target : {} ({:.1} GiB, {}, {})",
        info.dev, info.size_gib, info.kind, info.model
    );
    println!("  Layout : EFI(512M) + BOOT-A(squashfs) + BOOT-B(squashfs) + STATE(ext4)");
    println!();

    println!("[1/5] Partitioning {}...", disk);
    partition_disk(disk)?;
    info!(disk, "GPT partitioned");

    println!("[2/5] Formatting EFI + STATE partitions...");
    format_partitions(disk)?;
    info!(disk, "EFI and STATE formatted");

    // Persist the operator config to STATE now — before anything is overwritten.
    // /etc/katana/config.yaml lives on tmpfs during live/maintenance mode; writing
    // it here ensures the installed system has the CA, cluster name, and endpoint
    // available on first boot.
    save_config_to_state(&state_dev)?;

    println!("[3/5] Installing bootloader to {}...", esp_dev);
    install_efi(
        &esp_dev,
        &boot_a_dev,
        &boot_b_dev,
        &state_dev,
        extra_kernel_args,
    )?;
    info!(esp_dev, "EFI bootloader installed");

    println!("[4/5] Writing OS image to raw BOOT-A ({})...", boot_a_dev);
    install_squashfs(&boot_a_dev)?;

    nix::unistd::sync();
    println!("[5/5] Syncing disks...");
    println!("\n  \x1b[1;32m✓\x1b[0m Installation complete — rebooting...\n");
    info!(disk, "full install complete");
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
    let disks: Vec<DiskInfo> = crate::mounts::enumerate_storage_devices()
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
    let disks: Vec<DiskInfo> = crate::mounts::enumerate_storage_devices()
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
    if confirm != "yes" {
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
