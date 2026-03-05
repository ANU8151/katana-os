#![deny(unsafe_code)]

use std::path::Path;
use std::process::Command;

use tracing::info;

use crate::error::{Result, StorageError};

/// Create a dm-snapshot COW device on top of an origin dm device.
///
/// This creates a snapshot using device-mapper's snapshot target.
/// The COW device stores only the changed blocks.
pub fn create_snapshot(
    origin_dm_name: &str,
    snapshot_dm_name: &str,
    cow_path: &Path,
    cow_size_gib: u64,
) -> Result<()> {
    // 1. Create a sparse COW backing file.
    let cow_bytes = cow_size_gib * 1024 * 1024 * 1024;
    if let Some(parent) = cow_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let file = std::fs::File::create(cow_path)?;
    file.set_len(cow_bytes)
        .map_err(|e| StorageError::DmSnapshotFailed(format!("truncate cow: {e}")))?;

    // 2. Set up a loop device for the COW file.
    let loop_dev = setup_loop_device(cow_path)?;

    // 3. Get the size of the origin device in 512-byte sectors.
    let origin_path = format!("/dev/mapper/{origin_dm_name}");
    let sectors = get_device_sectors(&origin_path)?;

    // 4. Create the snapshot via dmsetup.
    // Table: 0 <size> snapshot <origin> <cow> P 8
    // P = persistent, 8 = chunk size in sectors.
    let table = format!(
        "0 {sectors} snapshot /dev/mapper/{origin_dm_name} {loop_dev} P 8"
    );

    let output = Command::new("dmsetup")
        .arg("create")
        .arg(snapshot_dm_name)
        .arg("--table")
        .arg(&table)
        .output()
        .map_err(|e| StorageError::DmSnapshotFailed(format!("dmsetup create spawn: {e}")))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        // Cleanup the loop device on failure.
        let _ = teardown_loop_device(&loop_dev);
        return Err(StorageError::DmSnapshotFailed(format!(
            "dmsetup create {snapshot_dm_name}: {stderr}"
        )));
    }

    info!(
        origin = origin_dm_name,
        snapshot = snapshot_dm_name,
        cow = ?cow_path,
        "dm-snapshot created"
    );

    Ok(())
}

/// Remove a dm-snapshot device.
pub fn delete_snapshot(snapshot_dm_name: &str) -> Result<()> {
    let output = Command::new("dmsetup")
        .arg("remove")
        .arg(snapshot_dm_name)
        .output()
        .map_err(|e| StorageError::DmSnapshotFailed(format!("dmsetup remove spawn: {e}")))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(StorageError::DmSnapshotFailed(format!(
            "dmsetup remove {snapshot_dm_name}: {stderr}"
        )));
    }

    info!(snapshot = snapshot_dm_name, "dm-snapshot removed");
    Ok(())
}

/// Merge a snapshot back into the origin (restore).
///
/// This suspends the origin, loads a snapshot-merge target, and resumes.
pub fn merge_snapshot(
    origin_dm_name: &str,
    snapshot_dm_name: &str,
) -> Result<()> {
    // 1. Suspend the origin.
    run_dmsetup(&["suspend", origin_dm_name])?;

    // 2. Get the current table of the snapshot to extract devices.
    let table = get_dm_table(snapshot_dm_name)?;

    // 3. Replace "snapshot" with "snapshot-merge" in the table.
    let merge_table = table.replace("snapshot", "snapshot-merge");

    // 4. Remove the snapshot device.
    run_dmsetup(&["remove", snapshot_dm_name])?;

    // 5. Load the merge table onto the origin.
    let load_output = Command::new("dmsetup")
        .arg("load")
        .arg(origin_dm_name)
        .arg("--table")
        .arg(&merge_table)
        .output()
        .map_err(|e| StorageError::DmSnapshotFailed(format!("dmsetup load spawn: {e}")))?;

    if !load_output.status.success() {
        // Try to resume origin even if load fails.
        let _ = run_dmsetup(&["resume", origin_dm_name]);
        let stderr = String::from_utf8_lossy(&load_output.stderr);
        return Err(StorageError::DmSnapshotFailed(format!(
            "dmsetup load merge: {stderr}"
        )));
    }

    // 6. Resume the origin (merge begins in background).
    run_dmsetup(&["resume", origin_dm_name])?;

    info!(
        origin = origin_dm_name,
        snapshot = snapshot_dm_name,
        "snapshot merge initiated"
    );

    Ok(())
}

// ── Internal helpers ─────────────────────────────────────────────────────────

fn setup_loop_device(file: &Path) -> Result<String> {
    let output = Command::new("losetup")
        .arg("--find")
        .arg("--show")
        .arg(file)
        .output()
        .map_err(|e| StorageError::DmSnapshotFailed(format!("losetup spawn: {e}")))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(StorageError::DmSnapshotFailed(format!(
            "losetup: {stderr}"
        )));
    }

    let dev = String::from_utf8_lossy(&output.stdout).trim().to_string();
    Ok(dev)
}

fn teardown_loop_device(loop_dev: &str) -> Result<()> {
    let output = Command::new("losetup")
        .arg("-d")
        .arg(loop_dev)
        .output()
        .map_err(|e| StorageError::DmSnapshotFailed(format!("losetup -d spawn: {e}")))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(StorageError::DmSnapshotFailed(format!(
            "losetup -d {loop_dev}: {stderr}"
        )));
    }

    Ok(())
}

fn get_device_sectors(device: &str) -> Result<u64> {
    let output = Command::new("blockdev")
        .arg("--getsz")
        .arg(device)
        .output()
        .map_err(|e| StorageError::DmSnapshotFailed(format!("blockdev spawn: {e}")))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(StorageError::DmSnapshotFailed(format!(
            "blockdev --getsz {device}: {stderr}"
        )));
    }

    let s = String::from_utf8_lossy(&output.stdout);
    s.trim()
        .parse::<u64>()
        .map_err(|e| StorageError::DmSnapshotFailed(format!("parse sectors: {e}")))
}

fn get_dm_table(dm_name: &str) -> Result<String> {
    let output = Command::new("dmsetup")
        .arg("table")
        .arg(dm_name)
        .output()
        .map_err(|e| StorageError::DmSnapshotFailed(format!("dmsetup table spawn: {e}")))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(StorageError::DmSnapshotFailed(format!(
            "dmsetup table {dm_name}: {stderr}"
        )));
    }

    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

fn run_dmsetup(args: &[&str]) -> Result<()> {
    let output = Command::new("dmsetup")
        .args(args)
        .output()
        .map_err(|e| StorageError::DmSnapshotFailed(format!("dmsetup spawn: {e}")))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(StorageError::DmSnapshotFailed(format!(
            "dmsetup {}: {stderr}",
            args.join(" ")
        )));
    }

    Ok(())
}
