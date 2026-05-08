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

use tracing::{error, info, warn};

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
/// | # | Label         | Size | Type                        |
/// |---|---------------|------|-----------------------------|
/// | 1 | KATANA_EFI    | 256M | FAT32 (EFI system)          |
/// | 2 | KATANA_BOOT_A | 1G   | raw squashfs (active slot)  |
/// | 3 | KATANA_BOOT_B | 1G   | raw squashfs (standby slot) |
/// | 4 | KATANA_STATE  | rest | ext4 (persistent state)     |
///
/// Total minimum disk size: ~2.3 GiB.  Fits inside the 4 GiB test disk.
fn partition_disk(disk: &str) -> anyhow::Result<()> {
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
    info!(disk, size_gib, sectors = size_sectors, "installer: partitioning disk");

    const MIN_GIB: f64 = 2.5;
    if size_gib < MIN_GIB && size_sectors > 0 {
        error!(disk, size_gib, min_gib = MIN_GIB, "installer: disk too small");
        anyhow::bail!("disk {disk} is only {size_gib:.1} GiB; minimum required is {MIN_GIB} GiB");
    }

    // ── Wipe all existing signatures (GPT primary + backup, MBR, fs headers) ───
    // NVMe and SSDs that had a prior OS carry a GPT backup header at the last
    // sector.  A 4 MiB dd-zero only clears the primary header; sfdisk sees the
    // backup and may refuse or produce a corrupt table.  wipefs -a destroys
    // every signature the kernel knows about, making sfdisk start from a clean
    // slate.  Always run wipefs FIRST, then dd for belt-and-suspenders coverage.
    info!(disk, "installer: running wipefs -a to destroy all existing signatures");
    match Command::new("wipefs")
        .args(["-a", "--force", disk])
        .output()
    {
        Ok(o) if o.status.success() => {
            info!(disk, "installer: wipefs: all partition/filesystem signatures destroyed");
        }
        Ok(o) => {
            let stderr = String::from_utf8_lossy(&o.stderr);
            warn!(
                disk,
                exit = %o.status,
                stderr = %stderr.trim(),
                "installer: wipefs returned non-zero (continuing — dd will follow)"
            );
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            warn!(disk, "installer: wipefs not found in PATH — relying on dd wipe only");
        }
        Err(e) => {
            warn!(disk, error = %e, "installer: wipefs failed (continuing)");
        }
    }

    // Zero the first 4 MiB for belt-and-suspenders coverage of any remaining
    // in-band metadata that wipefs may not recognise.
    match Command::new("dd")
        .args(["if=/dev/zero", &format!("of={disk}"), "bs=1M", "count=4", "conv=fsync"])
        .output()
    {
        Ok(o) if o.status.success() => info!(disk, "installer: dd: first 4 MiB zeroed"),
        Ok(o) => warn!(
            disk,
            stderr = %String::from_utf8_lossy(&o.stderr).trim(),
            "installer: dd wipe returned non-zero (continuing)"
        ),
        Err(e) => warn!(disk, error = %e, "installer: dd not found — skipping secondary wipe"),
    }

    // ── Write GPT partition table ──────────────────────────────────────────────
    // Sizes chosen to fit in a 4 GiB disk (256M + 1G + 1G + rest ≈ 1.75G).
    // BOOT-A/B hold raw squashfs images (≤86 MiB for the current ISO); 1G gives
    // >10× headroom for future growth.  TYPE codes: U = EFI, L = Linux data.
    let script = "label: gpt\n\
                  size=256M, type=U, name=KATANA_EFI\n\
                  size=1G,   type=L, name=KATANA_BOOT_A\n\
                  size=1G,   type=L, name=KATANA_BOOT_B\n\
                  name=KATANA_STATE\n";

    info!(disk, script = %script.trim(), "installer: running sfdisk");

    let mut child = Command::new("sfdisk")
        .arg("--no-reread")
        .arg("--force")
        .arg(disk)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| anyhow::anyhow!("sfdisk not found — install util-linux: {e}"))?;

    // Explicitly close stdin after writing so sfdisk sees EOF and never blocks
    // waiting for interactive confirmation prompts.
    {
        let mut stdin = child.stdin.take().expect("stdin was piped");
        stdin.write_all(script.as_bytes())?;
        // drop(stdin) closes the pipe here
    }
    let out = child.wait_with_output()?;
    let stdout_str = String::from_utf8_lossy(&out.stdout);
    let stderr_str = String::from_utf8_lossy(&out.stderr);

    // Always log sfdisk output — it's our only window into what happened.
    if !stdout_str.trim().is_empty() {
        info!(disk, output = %stdout_str.trim(), "sfdisk stdout");
    }
    if !stderr_str.trim().is_empty() {
        info!(disk, output = %stderr_str.trim(), "sfdisk stderr");
    }

    if !out.status.success() {
        error!(
            disk,
            exit = %out.status,
            stdout = %stdout_str.trim(),
            stderr = %stderr_str.trim(),
            "installer: sfdisk FAILED"
        );
        anyhow::bail!(
            "sfdisk failed (exit={})\n  stdout: {}\n  stderr: {}",
            out.status,
            stdout_str.trim(),
            stderr_str.trim()
        );
    }
    info!(disk, "installer: sfdisk succeeded");

    // ── Ask kernel to re-read the new partition table ──────────────────────────
    for cmd in &[&["blockdev", "--rereadpt", disk] as &[&str], &["partprobe", disk]] {
        match Command::new(cmd[0]).args(&cmd[1..]).output() {
            Ok(o) if o.status.success() => {
                info!(disk, tool = cmd[0], "installer: partition table re-read OK");
                break;
            }
            Ok(o) => warn!(
                disk,
                tool = cmd[0],
                stderr = %String::from_utf8_lossy(&o.stderr).trim(),
                "installer: partition re-read returned non-zero"
            ),
            Err(e) => warn!(disk, tool = cmd[0], error = %e, "installer: re-read tool not found"),
        }
    }

    // ── Wait for the kernel to create partition device nodes ──────────────────
    let part1 = partition_dev(disk, 1);
    wait_for_device(&part1, 15).map_err(|e| {
        error!(
            disk,
            device = %part1,
            "installer: partition device nodes never appeared after sfdisk"
        );
        e
    })?;
    info!(disk, "installer: all partition device nodes are ready");
    Ok(())
}

/// Poll until `dev` exists (kernel creates device nodes after partition re-read).
/// Returns Err after `timeout_secs` with a descriptive message.
fn wait_for_device(dev: &str, timeout_secs: u64) -> anyhow::Result<()> {
    for i in 0..timeout_secs * 10 {
        if Path::new(dev).exists() {
            info!(device = %dev, elapsed_ms = i * 100, "installer: device node ready");
            return Ok(());
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    anyhow::bail!(
        "partition device {dev} did not appear within {timeout_secs}s after sfdisk; \
         kernel may not have re-read the partition table"
    )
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

    // Verify partition device nodes exist before attempting to format them.
    // If they are missing, partitioning failed silently.
    for dev in [&esp, &state] {
        if !Path::new(dev.as_str()).exists() {
            error!(
                disk,
                device = %dev,
                "installer: partition device node missing before format — sfdisk or re-read failed"
            );
            anyhow::bail!(
                "partition device {dev} does not exist; sfdisk or kernel partition re-read likely failed"
            );
        }
        info!(disk, device = %dev, "installer: partition device node confirmed present");
    }

    // EFI → FAT32
    info!(disk, esp, "installer: formatting EFI partition (FAT32)");
    let out = Command::new("mkfs.fat")
        .args(["-F", "32", "-n", "KATANA_EFI", &esp])
        .output()
        .or_else(|_| {
            Command::new("mkdosfs")
                .args(["-F", "32", "-n", "KATANA_EFI", &esp])
                .output()
        })
        .map_err(|e| anyhow::anyhow!("mkfs.fat/mkdosfs not found in PATH: {e}"))?;
    if !out.status.success() {
        let stdout_str = String::from_utf8_lossy(&out.stdout);
        let stderr_str = String::from_utf8_lossy(&out.stderr);
        error!(
            disk,
            esp,
            exit = %out.status,
            stdout = %stdout_str.trim(),
            stderr = %stderr_str.trim(),
            "installer: mkfs.fat FAILED"
        );
        anyhow::bail!(
            "mkfs.fat ESP {esp} failed (exit={})\n  stdout: {}\n  stderr: {}",
            out.status,
            stdout_str.trim(),
            stderr_str.trim()
        );
    }
    info!(disk, esp, "installer: EFI partition formatted OK (FAT32)");

    // STATE → ext4
    info!(disk, state, "installer: formatting STATE partition (ext4)");
    let out = Command::new("mkfs.ext4")
        .args(["-L", "KATANA_STATE", "-F", &state])
        .output()
        .map_err(|e| {
            error!(disk, state, error = %e, "installer: mkfs.ext4 not found in PATH");
            e
        })?;
    if !out.status.success() {
        let stdout_str = String::from_utf8_lossy(&out.stdout);
        let stderr_str = String::from_utf8_lossy(&out.stderr);
        error!(
            disk,
            state,
            exit = %out.status,
            stdout = %stdout_str.trim(),
            stderr = %stderr_str.trim(),
            "installer: mkfs.ext4 FAILED"
        );
        anyhow::bail!(
            "mkfs.ext4 STATE {state} failed (exit={})\n  stdout: {}\n  stderr: {}",
            out.status,
            stdout_str.trim(),
            stderr_str.trim()
        );
    }
    info!(disk, state, "installer: STATE partition formatted OK (ext4)");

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
    let loop_dev = find_squashfs_loop_device().ok_or_else(|| {
        error!(
            "installer: cannot find squashfs loop device in /proc/mounts — \
             is the rootfs mounted as squashfs?"
        );
        anyhow::anyhow!(
            "cannot find squashfs loop device in /proc/mounts; \
             rootfs may not be a squashfs (check that / is mounted from /dev/loopN)"
        )
    })?;

    info!(src = %loop_dev, dst = %boot_a_dev, "installer: writing squashfs to raw BOOT-A");
    let bytes = copy_to_file(&loop_dev, boot_a_dev).map_err(|e| {
        error!(
            src = %loop_dev,
            dst = %boot_a_dev,
            error = %e,
            "installer: squashfs copy to BOOT-A FAILED"
        );
        e
    })?;
    info!(
        dst = %boot_a_dev,
        bytes,
        mib = bytes as f64 / 1_048_576.0,
        "installer: squashfs written to BOOT-A"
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
fn save_config_to_state(state_dev: &str, config_yaml: &str) -> anyhow::Result<()> {
    const MNT: &str = "/mnt/katana-state-cfg";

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

    let config = config_yaml;

    fs::write(format!("{MNT}/etc-katana/config.yaml"), config)
        .map_err(|e| anyhow::anyhow!("write config to STATE: {e}"))?;

    // If the config carries an operator CA, write node-configured so that the
    // first boot after installation does not re-enter maintenance mode.
    // maintenance.rs normally writes this flag but cannot reach /var/lib/katana
    // during live ISO boot (STATE not yet mounted).
    if !config.is_empty() {
        if let Ok(cfg) = katana_common::machine_config::parse_machine_config(config) {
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
) -> anyhow::Result<()> {
    let _printk = PrintkGuard::suppress();

    // ── Pre-flight ────────────────────────────────────────────────────────────
    info!(disk, "installer: ══════════════ FULL DISK INSTALL STARTING ══════════════");

    if !Path::new(disk).exists() {
        error!(
            disk,
            "installer: ABORT — target disk device does not exist. \
             Check install.disk in machineconfig.yaml matches an actual block device."
        );
        anyhow::bail!("target disk {disk} does not exist");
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
    let esp_dev    = partition_dev(disk, 1);
    let boot_a_dev = partition_dev(disk, 2);
    let boot_b_dev = partition_dev(disk, 3);
    let state_dev  = partition_dev(disk, 4);

    info!(
        disk,
        esp = %esp_dev,
        boot_a = %boot_a_dev,
        boot_b = %boot_b_dev,
        state = %state_dev,
        "installer: partition device paths"
    );

    println!("\n\x1b[1;33m━━━ Katana Disk Installer ━━━\x1b[0m");
    println!(
        "  Target : {} ({:.1} GiB, {}, {})",
        disk_info.dev, disk_info.size_gib, disk_info.kind, disk_info.model
    );
    println!("  Layout : EFI(256M) + BOOT-A(1G) + BOOT-B(1G) + STATE(rest)");
    println!();

    // ── Step 1: GPT partitioning ──────────────────────────────────────────────
    println!("[1/5] Partitioning {}...", disk);
    info!(disk, "installer: STEP 1/5 — partitioning");
    partition_disk(disk).map_err(|e| {
        error!(disk, error = %e, "installer: STEP 1 FAILED — partitioning");
        e
    })?;
    info!(disk, "installer: STEP 1/5 complete — GPT written");

    // ── Step 2: Format EFI + STATE ────────────────────────────────────────────
    println!("[2/5] Formatting EFI + STATE partitions...");
    info!(disk, "installer: STEP 2/5 — formatting partitions");
    format_partitions(disk).map_err(|e| {
        error!(disk, error = %e, "installer: STEP 2 FAILED — format");
        e
    })?;
    info!(disk, "installer: STEP 2/5 complete — EFI+STATE formatted");

    // Persist operator config to STATE now — before anything is overwritten.
    // Config passed in-memory (staged at /run/katana/install-config by ApplyConfig).
    if config_yaml.is_empty() {
        warn!(disk, "installer: config_yaml is empty — no operator config will be persisted to STATE");
    } else {
        info!(disk, config_len = config_yaml.len(), "installer: persisting operator config to STATE");
    }
    save_config_to_state(&state_dev, config_yaml).map_err(|e| {
        error!(disk, state = %state_dev, error = %e, "installer: FAILED to persist config to STATE");
        e
    })?;

    // ── Step 3: EFI bootloader ────────────────────────────────────────────────
    println!("[3/5] Installing bootloader to {}...", esp_dev);
    info!(disk, esp = %esp_dev, "installer: STEP 3/5 — installing EFI bootloader");
    install_efi(&esp_dev, &boot_a_dev, &boot_b_dev, &state_dev, extra_kernel_args).map_err(
        |e| {
            error!(disk, esp = %esp_dev, error = %e, "installer: STEP 3 FAILED — EFI install");
            e
        },
    )?;
    info!(disk, esp = %esp_dev, "installer: STEP 3/5 complete — EFI bootloader installed");

    // ── Step 4: Write squashfs to BOOT-A ─────────────────────────────────────
    println!("[4/5] Writing OS image to raw BOOT-A ({})...", boot_a_dev);
    info!(disk, boot_a = %boot_a_dev, "installer: STEP 4/5 — writing squashfs to BOOT-A");
    install_squashfs(&boot_a_dev).map_err(|e| {
        error!(disk, boot_a = %boot_a_dev, error = %e, "installer: STEP 4 FAILED — squashfs write");
        e
    })?;
    info!(disk, boot_a = %boot_a_dev, "installer: STEP 4/5 complete — squashfs written");

    // ── Step 5: Sync ──────────────────────────────────────────────────────────
    println!("[5/5] Syncing disks...");
    info!(disk, "installer: STEP 5/5 — syncing");
    nix::unistd::sync();

    println!("\n  \x1b[1;32m✓\x1b[0m Installation complete — rebooting...\n");
    info!(disk, "installer: ══════════════ FULL DISK INSTALL COMPLETE ══════════════");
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
