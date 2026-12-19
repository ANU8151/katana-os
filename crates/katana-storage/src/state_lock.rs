#![deny(unsafe_code)]

//! STATE-partition-locked key derivation.
//!
//! When a volume is created with `lock_to_state = true`, its LUKS key is not
//! stored anywhere — it is derived deterministically from the STATE filesystem
//! UUID and the volume ID. Both creation and unlock must use the same UUID.

use std::fs::{self, File};
use std::io;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::{Path, PathBuf};

use crate::error::{Result, StorageError};
use katana_common::disk_layout::read_ext4_uuid;
use nix::sys::stat::{major, minor};
use uuid::Uuid;

const STATE_MOUNT: &str = "/var/lib/katana";

/// Derive a 32-byte volume key locked to the STATE filesystem UUID.
pub fn derive_state_locked_key(volume_id: &str) -> Result<[u8; 32]> {
    let uuid = get_state_uuid()?;
    let key = blake3::derive_key(
        "katana:volume-key",
        format!("{uuid}:{volume_id}").as_bytes(),
    );
    Ok(key)
}

/// Resolve the mounted STATE filesystem directly, including an unlocked
/// dm-crypt mapper. Production Katana has no udev-generated UUID symlinks.
pub fn get_state_uuid() -> Result<String> {
    // Preserve the existing explicit development/test key derivation override.
    if let Ok(uuid) = std::env::var("KATANA_STATE_UUID") {
        if !uuid.is_empty() {
            return Ok(uuid);
        }
    }

    mounted_state_uuid()
        .map(|uuid| uuid.to_string())
        .map_err(|error| {
            tracing::warn!(%error, "failed to read mounted STATE filesystem UUID");
            StorageError::StateLockUnavailable
        })
}

fn mounted_state_uuid() -> io::Result<Uuid> {
    let device = fs::metadata(STATE_MOUNT)?.dev();
    let device_id = format!("{}:{}", major(device), minor(device));
    let mountinfo = fs::read_to_string("/proc/self/mountinfo")?;
    let source = state_mount_source(&mountinfo, &device_id)
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "STATE is not mounted as ext4"))?;

    // The mount source is normally the partition or mapper. If an alias is
    // unavailable, resolve the same kernel device number through sysfs.
    let file = open_matching_device(Path::new(source), device).or_else(|_| {
        let uevent = fs::read_to_string(format!("/sys/dev/block/{device_id}/uevent"))?;
        let path = kernel_device_path(&uevent).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "STATE block device name unavailable",
            )
        })?;
        open_matching_device(&path, device)
    })?;
    read_ext4_uuid(file)?.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "STATE ext4 UUID missing or invalid",
        )
    })
}

fn state_mount_source<'a>(mountinfo: &'a str, device_id: &str) -> Option<&'a str> {
    mountinfo.lines().find_map(|line| {
        let (mount, filesystem) = line.split_once(" - ")?;
        let mut fields = mount.split_whitespace();
        let mounted_device = fields.nth(2)?;
        let mountpoint = fields.nth(1)?;
        let mut filesystem = filesystem.split_whitespace();
        let fs_type = filesystem.next()?;
        let source = filesystem.next()?;
        (mountpoint == STATE_MOUNT && mounted_device == device_id && fs_type == "ext4")
            .then_some(source)
    })
}

fn kernel_device_path(uevent: &str) -> Option<PathBuf> {
    let name = uevent
        .lines()
        .find_map(|line| line.strip_prefix("DEVNAME="))?;
    (!name.is_empty()).then(|| Path::new("/dev").join(name))
}

fn open_matching_device(path: &Path, device: u64) -> io::Result<File> {
    let metadata = fs::metadata(path)?;
    if !metadata.file_type().is_block_device() || metadata.rdev() != device {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "STATE mount source does not match its block device",
        ));
    }
    File::open(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn state_uuid_resolution_selects_the_mounted_ext4_device_without_udev() {
        let mountinfo = "\
20 1 252:7 / /var/lib/katana rw - ext4 /dev/vda7 rw\n\
21 20 252:8 / /var/lib/katana/volumes rw - ext4 /dev/vda8 rw\n\
22 1 253:0 / /other-state rw - ext4 /dev/dm-0 rw\n";
        assert_eq!(state_mount_source(mountinfo, "252:7"), Some("/dev/vda7"));
        assert_eq!(state_mount_source(mountinfo, "252:8"), None);
        assert_eq!(state_mount_source(mountinfo, "253:0"), None);
        assert_eq!(
            state_mount_source("20 1 0:42 / /var/lib/katana rw - tmpfs tmpfs rw", "0:42"),
            None
        );
    }

    #[test]
    fn encrypted_state_uses_the_unlocked_mapper_and_kernel_device_fallback() {
        let mountinfo = "20 1 253:0 / /var/lib/katana rw - ext4 /dev/mapper/katana-state rw";
        assert_eq!(
            state_mount_source(mountinfo, "253:0"),
            Some("/dev/mapper/katana-state")
        );
        assert_eq!(state_mount_source(mountinfo, "252:7"), None);
        assert_eq!(
            kernel_device_path("MAJOR=253\nMINOR=0\nDEVNAME=dm-0\nDEVTYPE=disk\n"),
            Some(PathBuf::from("/dev/dm-0"))
        );
        assert_eq!(kernel_device_path("MAJOR=252\nMINOR=7\n"), None);
    }
}
