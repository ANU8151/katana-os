//! Interactive disk installer — runs on first boot when no STATE disk is found.
//!
//! Works on both VGA and serial consoles. Uses plain stdout/stdin (no ratatui)
//! so it operates correctly over ttyS0 without raw-mode issues.

use std::fs;
use std::io::{self, BufRead, Write};

use tracing::{info, warn};

use crate::mounts::enumerate_storage_devices;

struct DiskInfo {
    dev: String,
    size_gib: f64,
    model: String,
    kind: &'static str,
}

/// Read basic disk information from sysfs.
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

/// Format `device` as ext4 with label IRONKATA_STATE. Returns true on success.
fn format_state_disk(device: &str) -> bool {
    for cmd in &["mkfs.ext4", "mke2fs"] {
        match std::process::Command::new(cmd)
            .args(["-L", "IRONKATA_STATE", "-F", device])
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

fn prompt(msg: &str) -> String {
    print!("{msg}");
    let _ = io::stdout().flush();
    let stdin = io::stdin();
    let mut line = String::new();
    stdin.lock().read_line(&mut line).unwrap_or(0);
    line.trim().to_string()
}

/// Run the unattended installer using the disk specified in the kernel cmdline.
///
/// Called when `ironkata.install.disk=<dev>` is present. No prompts — formats
/// immediately. Returns the device path on success.
#[allow(dead_code)]
pub fn run_unattended(disk: &str) -> Option<String> {
    if !std::path::Path::new(disk).exists() {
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
///
/// Called when `ironkata.install.unattended=1` is present in the kernel cmdline.
/// Returns the device path on success.
#[allow(dead_code)]
pub fn run_autoselect() -> Option<String> {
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
    println!("  Set ironkata.install.unattended=0 to cancel.");

    for remaining in (0..10).rev() {
        println!("  Formatting in {}s...", remaining + 1);
        std::thread::sleep(std::time::Duration::from_secs(1));
    }

    info!(
        device = %first.dev,
        size_gib = first.size_gib,
        "auto-select install: formatting"
    );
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
/// formats it as ext4 with label `IRONKATA_STATE`, and returns its path.
/// Returns `None` if the user skips installation.
pub fn run() -> Option<String> {
    // Collect whole disks only (skip partitions — last char digit means partition).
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

    println!("\n\x1b[1;34m━━━ IronKata First-Boot Installer ━━━\x1b[0m");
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

    println!(
        "\n  Formatting {} as ext4 (IRONKATA_STATE)...",
        selected.dev
    );
    if !format_state_disk(&selected.dev) {
        eprintln!("  ERROR: format failed. Continuing with ephemeral storage.");
        return None;
    }

    println!("  \x1b[1;32m✓\x1b[0m STATE disk ready: {}\n", selected.dev);
    info!(device = %selected.dev, "STATE disk installed and formatted");
    Some(selected.dev.clone())
}
