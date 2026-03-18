#![deny(unsafe_code)]

//! STATE-partition-locked key derivation.
//!
//! When a volume is created with `lock_to_state = true`, its LUKS key is not
//! stored anywhere — it is *derived* deterministically from:
//!
//!   BLAKE3-KDF(key = STATE_UUID, context = "ironkata:volume-key", data = volume_id)
//!
//! Security property: destroying the STATE partition (overwriting its UUID
//! sector) permanently destroys the derived keys for all locked volumes.

use crate::error::{Result, StorageError};

/// The expected filesystem label for the STATE partition.
const STATE_LABEL: &str = "IRONKATA_STATE";

/// Derive a 32-byte volume key locked to the STATE partition UUID.
///
/// Reads the STATE partition UUID from `/proc/self/mountinfo` (via blkid-like
/// sysfs path) or falls back to parsing `/proc/mounts` and resolving device
/// UUIDs from sysfs.  In the QEMU/integration environment the STATE device is
/// identified by the `IRONKATA_STATE` ext4 label.
pub fn derive_state_locked_key(volume_id: &str) -> Result<[u8; 32]> {
    let uuid = get_state_uuid()?;
    let key = blake3::derive_key(
        "ironkata:volume-key",
        format!("{uuid}:{volume_id}").as_bytes(),
    );
    Ok(key)
}

/// Return the UUID string of the STATE partition.
///
/// Strategy (in order):
/// 1. Read `IRONKATA_STATE_UUID` env var (testing / dev override).
/// 2. Scan `/dev/disk/by-label/IRONKATA_STATE` symlink → resolve device →
///    read UUID from `/dev/disk/by-uuid/`.
/// 3. Parse `/proc/mounts` to find mount with label `IRONKATA_STATE` and
///    read UUID from sysfs.
pub fn get_state_uuid() -> Result<String> {
    // 1. Dev/test override.
    if let Ok(uuid) = std::env::var("IRONKATA_STATE_UUID") {
        if !uuid.is_empty() {
            return Ok(uuid);
        }
    }

    // 2. Check /dev/disk/by-label symlink.
    let label_path = format!("/dev/disk/by-label/{STATE_LABEL}");
    if let Ok(uuid) = uuid_from_label_path(&label_path) {
        return Ok(uuid);
    }

    // 3. Parse /proc/mounts and look for the device mounted at /var/lib/ironkata.
    if let Ok(content) = std::fs::read_to_string("/proc/mounts") {
        for line in content.lines() {
            let parts: Vec<&str> = line.splitn(6, ' ').collect();
            if parts.len() < 2 {
                continue;
            }
            let device = parts[0];
            let mount = parts[1];
            if mount == "/var/lib/ironkata" || mount == "/var/lib/ironkata/" {
                if let Ok(uuid) = uuid_from_device(device) {
                    return Ok(uuid);
                }
            }
        }
    }

    Err(StorageError::StateLockUnavailable)
}

/// Read UUID by scanning /dev/disk/by-uuid/ for the symlink pointing to `device`.
fn uuid_from_device(device: &str) -> std::result::Result<String, ()> {
    let by_uuid = std::path::Path::new("/dev/disk/by-uuid");
    if !by_uuid.exists() {
        return Err(());
    }
    let entries = std::fs::read_dir(by_uuid).map_err(|_| ())?;
    for entry in entries.flatten() {
        if let Ok(target) = std::fs::read_link(entry.path()) {
            // Symlinks are relative like `../../sda1`; canonicalize via joining.
            let canonical = by_uuid.join(&target);
            let canonical = match canonical.canonicalize() {
                Ok(p) => p,
                Err(_) => {
                    // Try resolving manually: strip leading ../../
                    let t = target.to_string_lossy();
                    let stripped = t.trim_start_matches("../../");
                    std::path::Path::new("/dev").join(stripped)
                }
            };
            if canonical == std::path::Path::new(device) {
                if let Some(uuid) = entry.file_name().to_str() {
                    return Ok(uuid.to_string());
                }
            }
        }
    }
    Err(())
}

/// Resolve UUID from a by-label symlink path.
fn uuid_from_label_path(label_path: &str) -> std::result::Result<String, ()> {
    // The by-label symlink points to the same relative path as by-uuid links.
    // We resolve the device then look up its UUID.
    let p = std::path::Path::new(label_path);
    if !p.exists() {
        return Err(());
    }
    let target = std::fs::read_link(p).map_err(|_| ())?;
    let device_path = std::path::Path::new("/dev/disk/by-label").join(&target);
    let canonical = device_path.canonicalize().map_err(|_| ())?;
    uuid_from_device(canonical.to_str().unwrap_or(""))
}
