use std::fs::{self, File};
use std::io::{self, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use katana_common::disk_layout::esp_device;
use nix::mount::{mount, umount, MsFlags};
use nix::sys::statfs::{statfs, MSDOS_SUPER_MAGIC};

use crate::{current_boot_slot, Bootloader, BootloaderError, Slot};

pub(crate) const ESP_MOUNT: &str = "/boot/efi";
const EFI_VARS: &str = "/sys/firmware/efi/efivars";
const EFIVARFS_MAGIC: u32 = 0xde5e81e4;
const LOADER_CONF: &str = "loader/loader.conf";
const LOADER_ONESHOT: &str = "LoaderEntryOneShot-4a67b082-0a4c-41cf-b6c7-440b29bb8c4f";
const LOADER_DEFAULT: &str = "LoaderEntryDefault-4a67b082-0a4c-41cf-b6c7-440b29bb8c4f";

/// systemd-boot uses a one-shot firmware default to try a slot, and loader.conf
/// retains the committed default across a failed trial boot.
pub struct SdBootBootloader {
    esp: PathBuf,
}

impl SdBootBootloader {
    pub fn new(esp: impl Into<PathBuf>) -> Self {
        Self { esp: esp.into() }
    }

    async fn with_esp<T: Send + 'static>(
        &self,
        operation: impl FnOnce(&Path) -> io::Result<T> + Send + 'static,
    ) -> Result<T, BootloaderError> {
        let esp = self.esp.clone();
        tokio::task::spawn_blocking(move || {
            let device = esp_device();
            if is_mounted_esp(&esp, device)? {
                return operation(&esp);
            }
            let device = device.ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    "EFI or KATANA-EFI partition not found",
                )
            })?;
            with_temporary_mount(device, "vfat", operation)
        })
        .await
        .map_err(io::Error::other)?
        .map_err(BootloaderError::from)
    }
}

pub(crate) fn is_installed(esp: &Path) -> io::Result<bool> {
    let device = esp_device();
    if is_mounted_esp(esp, device)?
        && (esp.join(LOADER_CONF).is_file()
            || entry_for_slot(esp, Slot::A).is_ok()
            || entry_for_slot(esp, Slot::B).is_ok())
    {
        return Ok(true);
    }
    // A freshly booted installed node need not have a permanent ESP mount.
    Ok(device.is_some() && Path::new(EFI_VARS).is_dir() && current_boot_slot().is_some())
}

fn is_mounted_esp(path: &Path, device: Option<&str>) -> io::Result<bool> {
    let filesystem = match statfs(path) {
        Ok(filesystem) => filesystem,
        Err(nix::errno::Errno::ENOENT) => return Ok(false),
        Err(error) => return Err(error.into()),
    };
    if filesystem.filesystem_type() != MSDOS_SUPER_MAGIC {
        return Ok(false);
    }
    // Reuse the mounted FAT filesystem only if it is the selected partition.
    match device {
        Some(device) => Ok(fs::metadata(path)?.dev() == fs::metadata(device)?.rdev()),
        None => Ok(true),
    }
}

#[async_trait::async_trait]
impl Bootloader for SdBootBootloader {
    fn name(&self) -> &'static str {
        "sd-boot"
    }

    async fn get_active_slot(&self) -> Result<Slot, BootloaderError> {
        self.with_esp(|esp| {
            if Path::new(EFI_VARS).is_dir() {
                if let Some(slot) = with_efi_vars(read_default_override)? {
                    return Ok(slot);
                }
            }
            let conf = fs::read_to_string(esp.join(LOADER_CONF))?;
            Ok(conf
                .lines()
                .filter_map(default_entry)
                .next_back()
                .and_then(slot_for_entry)
                .unwrap_or(Slot::A))
        })
        .await
    }

    async fn set_next_slot(&self, slot: Slot) -> Result<(), BootloaderError> {
        self.with_esp(move |esp| {
            let entry = entry_for_slot(esp, slot)?;
            with_efi_vars(|vars| write_efi_entry(&vars.join(LOADER_ONESHOT), entry))
        })
        .await?;
        tracing::info!(%slot, "sd-boot one-shot entry set");
        Ok(())
    }

    async fn commit_slot(&self, slot: Slot) -> Result<(), BootloaderError> {
        self.with_esp(move |esp| {
            let entry = commit_loader_default(esp, slot)?;
            if Path::new(EFI_VARS).is_dir() {
                // A firmware default, if set from the menu, takes precedence over the file.
                with_efi_vars(|vars| update_default_override(vars, entry))?;
            }
            Ok(())
        })
        .await?;
        tracing::info!(%slot, "sd-boot default slot committed");
        Ok(())
    }
}

fn commit_loader_default(esp: &Path, slot: Slot) -> io::Result<&'static str> {
    let entry = entry_for_slot(esp, slot)?;
    write_loader_default(esp, entry)?;
    Ok(entry)
}

fn entry_for_slot(esp: &Path, slot: Slot) -> io::Result<&'static str> {
    let (conf, uki) = match slot {
        Slot::A => ("katana-a.conf", "katana-a.efi"),
        Slot::B => ("katana-b.conf", "katana-b.efi"),
    };
    if esp.join("EFI/Linux").join(uki).is_file() {
        Ok(uki)
    } else if esp.join("loader/entries").join(conf).is_file() {
        Ok(conf)
    } else {
        Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("no sd-boot entry for slot {slot} on {}", esp.display()),
        ))
    }
}

fn slot_for_entry(entry: &str) -> Option<Slot> {
    match entry.to_ascii_lowercase().as_str() {
        "katana-a.conf" | "katana-a.efi" => Some(Slot::A),
        "katana-b.conf" | "katana-b.efi" => Some(Slot::B),
        _ => None,
    }
}

fn default_entry(line: &str) -> Option<&str> {
    let mut parts = line.split_whitespace();
    if parts.next() == Some("default") {
        Some(parts.next().unwrap_or_default())
    } else {
        None
    }
}

fn write_loader_default(esp: &Path, entry: &str) -> io::Result<()> {
    let path = esp.join(LOADER_CONF);
    let dir = esp.join("loader");
    let original = match fs::read_to_string(&path) {
        Ok(contents) => contents,
        Err(error) if error.kind() == io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(error),
    };
    let mut updated = String::new();
    let mut wrote_default = false;
    for line in original.lines() {
        if default_entry(line).is_some() {
            if !wrote_default {
                updated.push_str(&format!("default {entry}\n"));
                wrote_default = true;
            }
        } else {
            updated.push_str(line);
            updated.push('\n');
        }
    }
    if !wrote_default {
        updated.push_str(&format!("default {entry}\n"));
    }
    if updated == original {
        return Ok(());
    }
    fs::create_dir_all(&dir)?;
    let mut staged = tempfile::NamedTempFile::new_in(&dir)?;
    staged.write_all(updated.as_bytes())?;
    staged.as_file().sync_all()?;
    staged.persist(&path)?;
    File::open(dir)?.sync_all()
}

fn with_efi_vars<T>(operation: impl FnOnce(&Path) -> io::Result<T>) -> io::Result<T> {
    let path = Path::new(EFI_VARS);
    if statfs(path)?.filesystem_type().0 as u32 == EFIVARFS_MAGIC {
        operation(path)
    } else {
        with_temporary_mount("efivarfs", "efivarfs", operation)
    }
}

fn read_default_override(vars: &Path) -> io::Result<Option<Slot>> {
    let data = match fs::read(vars.join(LOADER_DEFAULT)) {
        Ok(data) => data,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let payload = data
        .get(4..)
        .filter(|data| data.len() % 2 == 0)
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "malformed sd-boot default EFI variable",
            )
        })?;
    let entry = String::from_utf16(
        &payload
            .chunks_exact(2)
            .map(|part| u16::from_le_bytes([part[0], part[1]]))
            .collect::<Vec<_>>(),
    )
    .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    Ok(slot_for_entry(entry.trim_end_matches('\0')))
}

fn update_default_override(vars: &Path, entry: &str) -> io::Result<()> {
    let path = vars.join(LOADER_DEFAULT);
    if path.try_exists()? {
        write_efi_entry(&path, entry)?;
    }
    Ok(())
}

fn write_efi_entry(path: &Path, entry: &str) -> io::Result<()> {
    // efivarfs writes a little-endian attributes word followed by a UTF-16 string.
    let data: Vec<u8> = 7_u32
        .to_le_bytes()
        .into_iter()
        .chain(entry.encode_utf16().chain([0]).flat_map(u16::to_le_bytes))
        .collect();
    match fs::write(path, &data) {
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
            write_immutable_efi_entry(path, &data, error)
        }
        result => result,
    }
}

fn write_immutable_efi_entry(path: &Path, data: &[u8], original: io::Error) -> io::Result<()> {
    use nix::libc::{c_int, ioctl, FS_IOC_GETFLAGS, FS_IOC_SETFLAGS};
    const FS_IMMUTABLE_FL: c_int = 0x10;

    let file = File::open(path)?;
    let mut flags: c_int = 0;
    // SAFETY: `file` keeps the fd valid, and both ioctls take pointers to initialized c_int flags.
    let get = unsafe { ioctl(file.as_raw_fd(), FS_IOC_GETFLAGS, &mut flags) };
    if get != 0 {
        return Err(io::Error::last_os_error());
    }
    if flags & FS_IMMUTABLE_FL == 0 {
        return Err(original);
    }
    let set_flags = |flags: c_int| {
        // SAFETY: the fd and flags live for the duration of the syscall.
        if unsafe { ioctl(file.as_raw_fd(), FS_IOC_SETFLAGS, &flags) } == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    };
    set_flags(flags & !FS_IMMUTABLE_FL)?;
    let write_result = fs::write(path, data);
    let restore_result = set_flags(flags);
    write_result.and(restore_result)
}

fn with_temporary_mount<T>(
    source: &str,
    filesystem: &str,
    operation: impl FnOnce(&Path) -> io::Result<T>,
) -> io::Result<T> {
    const RUNTIME_DIR: &str = "/run/katana";
    fs::create_dir_all(RUNTIME_DIR)?;
    let path = tempfile::Builder::new()
        .prefix("bootloader-")
        .tempdir_in(RUNTIME_DIR)?
        .keep();
    // Keep the temporary directory out of TempDir's recursive cleanup while mounted.
    let mut guard = TemporaryMount {
        path,
        mounted: false,
    };
    mount(
        Some(source),
        &guard.path,
        Some(filesystem),
        MsFlags::MS_NODEV | MsFlags::MS_NOSUID | MsFlags::MS_NOEXEC,
        None::<&str>,
    )
    .map_err(|error| io::Error::other(format!("mount {source} as {filesystem}: {error}")))?;
    guard.mounted = true;
    let result = operation(&guard.path);
    let unmount = guard.unmount();
    match (result, unmount) {
        (Ok(value), Ok(())) => Ok(value),
        (Err(error), _) | (_, Err(error)) => Err(error),
    }
}

struct TemporaryMount {
    path: PathBuf,
    mounted: bool,
}

impl TemporaryMount {
    fn unmount(&mut self) -> io::Result<()> {
        if self.mounted {
            umount(&self.path)?;
            self.mounted = false;
        }
        Ok(())
    }
}

impl Drop for TemporaryMount {
    fn drop(&mut self) {
        if let Err(error) = self.unmount().and_then(|()| fs::remove_dir(&self.path)) {
            tracing::warn!(%error, path = %self.path.display(), "failed to clean up bootloader mount");
        }
    }
}

#[cfg(test)]
mod tests;
