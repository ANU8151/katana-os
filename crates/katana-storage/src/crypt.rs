#![deny(unsafe_code)]

use std::path::Path;
use std::process::Command;

use rand::RngCore;
use tracing::info;
use uuid::Uuid;
use zeroize::Zeroize;

use crate::config::StorageConfig;
use crate::error::{Result, StorageError};

pub(crate) fn losetup_command() -> Command {
    let candidates = [
        "/sbin/losetup",
        "/usr/sbin/losetup",
        "/bin/losetup",
        "/usr/bin/losetup",
    ];
    let program = candidates
        .iter()
        .find(|candidate| std::path::Path::new(candidate).exists())
        .copied()
        .unwrap_or("losetup");
    Command::new(program)
}

/// Generate a random encryption key.
pub fn generate_key(key_bytes: usize) -> Result<Vec<u8>> {
    let mut key = vec![0u8; key_bytes];
    rand::thread_rng()
        .try_fill_bytes(&mut key)
        .map_err(|e| StorageError::KeyGenFailed(e.to_string()))?;
    Ok(key)
}

/// Create a sparse backing file for a volume.
pub fn create_backing_file(path: &Path, size_gib: u64) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }

    // Create sparse file with truncate.
    let size_bytes = size_gib
        .checked_mul(1024)
        .and_then(|v| v.checked_mul(1024))
        .and_then(|v| v.checked_mul(1024))
        .ok_or_else(|| StorageError::InvalidVolumeRequest("size_gib overflow".into()))?;
    let file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)?;
    file.set_len(size_bytes)
        .map_err(|e| StorageError::StoreIo(format!("truncate {}: {e}", path.display())))?;

    info!(path = ?path, size_gib, "backing file created");
    Ok(())
}

/// Format a backing file with LUKS2.
///
/// The key is passed via stdin to avoid writing it to disk.
pub fn luks_format(backing_path: &Path, key: &[u8], cfg: &StorageConfig) -> Result<()> {
    let output = Command::new("cryptsetup")
        .arg("luksFormat")
        .arg("--type")
        .arg("luks2")
        .arg("--cipher")
        .arg(&cfg.luks_cipher)
        .arg("--key-size")
        .arg(cfg.luks_key_bits.to_string())
        .arg("--hash")
        .arg(&cfg.luks_hash)
        .arg("--key-file")
        .arg("-") // read key from stdin
        .arg("--batch-mode")
        .arg(backing_path)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .and_then(|mut child| {
            use std::io::Write;
            if let Some(ref mut stdin) = child.stdin {
                stdin.write_all(key)?;
            }
            child.wait_with_output()
        })
        .map_err(|e| StorageError::CryptsetupFailed(format!("luksFormat spawn: {e}")))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(StorageError::CryptsetupFailed(format!(
            "luksFormat: {stderr}"
        )));
    }

    info!(path = ?backing_path, "LUKS2 format complete");
    Ok(())
}

/// Attach a sparse file to a loop device and return the loop path.
pub fn setup_loop_device(backing_path: &Path) -> Result<String> {
    let output = losetup_command()
        .arg("--find")
        .arg("--show")
        .arg(backing_path)
        .output()
        .map_err(|e| StorageError::CryptsetupFailed(format!("losetup spawn: {e}")))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(StorageError::CryptsetupFailed(format!(
            "losetup {}: {stderr}",
            backing_path.display()
        )));
    }

    let loop_dev = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if loop_dev.is_empty() {
        return Err(StorageError::CryptsetupFailed(
            "losetup returned empty loop device".into(),
        ));
    }

    info!(path = ?backing_path, loop_dev, "loop device attached");
    Ok(loop_dev)
}

/// Find the loop device currently attached to a backing file.
pub fn find_loop_device(backing_path: &Path) -> Result<Option<String>> {
    let output = losetup_command()
        .arg("-j")
        .arg(backing_path)
        .output()
        .map_err(|e| StorageError::CryptsetupFailed(format!("losetup -j spawn: {e}")))?;

    if !output.status.success() {
        return Ok(None);
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    Ok(stdout
        .lines()
        .next()
        .and_then(|line| line.split(':').next())
        .filter(|dev| !dev.is_empty())
        .map(ToString::to_string))
}

/// Detach a loop device.
pub fn teardown_loop_device(loop_dev: &str) -> Result<()> {
    let output = losetup_command()
        .arg("-d")
        .arg(loop_dev)
        .output()
        .map_err(|e| StorageError::CryptsetupFailed(format!("losetup -d spawn: {e}")))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(StorageError::CryptsetupFailed(format!(
            "losetup -d {loop_dev}: {stderr}"
        )));
    }

    info!(loop_dev, "loop device detached");
    Ok(())
}

/// Open a LUKS2 volume (creates a dm device).
pub fn luks_open(backing_path: &Path, dm_name: &str, key: &[u8]) -> Result<()> {
    let output = Command::new("cryptsetup")
        .arg("luksOpen")
        .arg("--key-file")
        .arg("-")
        .arg(backing_path)
        .arg(dm_name)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .and_then(|mut child| {
            use std::io::Write;
            if let Some(ref mut stdin) = child.stdin {
                stdin.write_all(key)?;
            }
            child.wait_with_output()
        })
        .map_err(|e| StorageError::CryptsetupFailed(format!("luksOpen spawn: {e}")))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(StorageError::CryptsetupFailed(format!(
            "luksOpen {dm_name}: {stderr}"
        )));
    }

    let mapper_path = format!("/dev/mapper/{dm_name}");
    info!(dm_name, mapper_path, "LUKS2 volume opened");
    Ok(())
}

/// Close a LUKS2 dm device.
pub fn luks_close(dm_name: &str) -> Result<()> {
    let output = Command::new("cryptsetup")
        .arg("luksClose")
        .arg(dm_name)
        .output()
        .map_err(|e| StorageError::CryptsetupFailed(format!("luksClose spawn: {e}")))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(StorageError::CryptsetupFailed(format!(
            "luksClose {dm_name}: {stderr}"
        )));
    }

    info!(dm_name, "LUKS2 volume closed");
    Ok(())
}

/// Create a filesystem on a dm device (ext4).
pub fn ensure_ext4(device: &Path) -> Result<()> {
    with_ext4(device, || {
        let output = Command::new("mkfs.ext4")
            .args(["-q", "-F"])
            .arg(device)
            .output()?;
        if !output.status.success() {
            return Err(StorageError::CryptsetupFailed(format!(
                "mkfs.ext4 {}: {}",
                device.display(),
                String::from_utf8_lossy(&output.stderr)
            )));
        }
        info!(device = %device.display(), "ext4 filesystem created");
        Ok(())
    })
}

fn with_ext4(device: &Path, format: impl FnOnce() -> Result<()>) -> Result<()> {
    use std::os::unix::fs::FileTypeExt;

    let kind = std::fs::metadata(device)?.file_type();
    if !kind.is_file() && !kind.is_block_device() {
        return Err(StorageError::InvalidVolumeRequest(format!(
            "{} is not a block device or image",
            device.display()
        )));
    }
    // Low-level probing detects partition tables as well as filesystems and
    // returns a distinct error for ambiguous signatures. Never format either.
    let probe = Command::new("blkid")
        .args(["-p", "-o", "export"])
        .arg(device)
        .output()?;
    match probe.status.code() {
        Some(0)
            if probe
                .stdout
                .split(|b| *b == b'\n')
                .any(|line| line == b"TYPE=ext4")
                && !probe
                    .stdout
                    .split(|b| *b == b'\n')
                    .any(|line| line.starts_with(b"PTTYPE=")) =>
        {
            Ok(())
        }
        Some(2) if probe.stderr.is_empty() => format(),
        _ => Err(StorageError::InvalidVolumeRequest(format!(
            "{} does not contain an unformatted volume or an ext4 filesystem (blkid: {} {})",
            device.display(),
            String::from_utf8_lossy(&probe.stdout).trim(),
            String::from_utf8_lossy(&probe.stderr).trim()
        ))),
    }
}

/// Change the filesystem root only, leaving any existing files untouched.
pub(crate) fn set_ext4_root_owner(device: &Path, uid: u32, gid: u32) -> Result<()> {
    use nix::mount::{mount, umount, umount2, MntFlags, MsFlags};
    use std::os::unix::fs::{chown, FileTypeExt};

    if !std::fs::metadata(device)?.file_type().is_block_device() {
        return Err(StorageError::InvalidVolumeRequest(format!(
            "{} is not a block device",
            device.display()
        )));
    }
    let dir = tempfile::Builder::new()
        .prefix("katana-volume-owner-")
        .tempdir()?;
    let mount_path = dir.path().join("fs");
    std::fs::create_dir(&mount_path)?;
    mount(
        Some(device),
        &mount_path,
        Some("ext4"),
        MsFlags::MS_NOSUID | MsFlags::MS_NODEV | MsFlags::MS_NOEXEC,
        None::<&str>,
    )
    .map_err(|error| {
        StorageError::InvalidVolumeRequest(format!("mount ext4 {}: {error}", device.display()))
    })?;
    let ownership = chown(&mount_path, Some(uid), Some(gid));
    if let Err(error) = umount(&mount_path) {
        if umount2(&mount_path, MntFlags::MNT_DETACH).is_err() {
            // Avoid recursively removing the mounted filesystem on cleanup.
            let _ = dir.keep();
        }
        return Err(StorageError::InvalidVolumeRequest(format!(
            "unmount ext4 {}: {error}",
            device.display()
        )));
    }
    ownership?;
    Ok(())
}

/// Mount a dm device at a given path.
pub fn mount_volume(dm_name: &str, mount_path: &Path) -> Result<()> {
    std::fs::create_dir_all(mount_path)?;
    let dm_path = format!("/dev/mapper/{dm_name}");

    let output = Command::new("mount")
        .arg(&dm_path)
        .arg(mount_path)
        .output()
        .map_err(|e| StorageError::CryptsetupFailed(format!("mount spawn: {e}")))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(StorageError::CryptsetupFailed(format!(
            "mount {dm_path}: {stderr}"
        )));
    }

    info!(dm_name, mount = ?mount_path, "volume mounted");
    Ok(())
}

/// Unmount a path.
pub fn umount(mount_path: &Path) -> Result<()> {
    let output = Command::new("umount")
        .arg(mount_path)
        .output()
        .map_err(|e| StorageError::CryptsetupFailed(format!("umount spawn: {e}")))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(StorageError::CryptsetupFailed(format!(
            "umount {}: {stderr}",
            mount_path.display()
        )));
    }

    Ok(())
}

/// RAII guard that zeroizes a key and cleans up a temp directory on drop.
pub struct KeyGuard {
    pub key: Vec<u8>,
    temp_dir: Option<std::path::PathBuf>,
}

impl KeyGuard {
    pub fn new(key: Vec<u8>) -> Self {
        Self {
            key,
            temp_dir: None,
        }
    }

    /// Create a guard with an associated temp directory that will be cleaned on drop.
    pub fn with_temp_dir(key: Vec<u8>) -> Result<Self> {
        let dir = std::path::PathBuf::from(format!("/tmp/{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir)?;
        Ok(Self {
            key,
            temp_dir: Some(dir),
        })
    }

    pub fn temp_dir(&self) -> Option<&Path> {
        self.temp_dir.as_deref()
    }
}

impl Drop for KeyGuard {
    fn drop(&mut self) {
        self.key.zeroize();
        if let Some(ref dir) = self.temp_dir {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_existing_ext4_image_is_never_reformatted() {
        if ["blkid", "mkfs.ext4"]
            .iter()
            .any(|tool| Command::new(tool).arg("-V").output().is_err())
        {
            eprintln!("skipping filesystem probe test: blkid and mkfs.ext4 are required");
            return;
        }
        let file = tempfile::NamedTempFile::new().unwrap();
        file.as_file().set_len(16 * 1024 * 1024).unwrap();
        let called = std::cell::Cell::new(false);
        with_ext4(file.path(), || {
            called.set(true);
            ensure_ext4(file.path())
        })
        .unwrap();
        assert!(called.get());
        with_ext4(file.path(), || {
            panic!("an existing filesystem must not be reformatted")
        })
        .unwrap();
    }
}
