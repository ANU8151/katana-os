use std::fs;
use std::io::{self, Write};
use std::path::Path;

use anyhow::{ensure, Context};
use gpt::partition::Partition;
use nix::mount::{mount, MsFlags};

const EFI_VARS: &str = "/sys/firmware/efi/efivars";
const GLOBAL_GUID: &str = "8be4df61-93ca-11d2-aa0d-00e098032b8c";
const ATTRIBUTES: [u8; 4] = 7_u32.to_le_bytes();

/// Recovery runs in PID 1 before firmware registration. Mount efivarfs
/// temporarily for reading without changing the flags of an existing mount.
pub(super) fn read_recovery_variable(path: &Path) -> anyhow::Result<Vec<u8>> {
    let mounted = ensure_efivars(
        MsFlags::MS_RDONLY | MsFlags::MS_NOSUID | MsFlags::MS_NODEV | MsFlags::MS_NOEXEC,
    )?;
    let variable = fs::read(path);
    if mounted {
        nix::mount::umount(EFI_VARS).context("unmount recovery efivarfs")?;
    }
    Ok(variable?)
}

fn ensure_efivars(flags: MsFlags) -> anyhow::Result<bool> {
    let vars = Path::new(EFI_VARS);
    let metadata = fs::metadata(vars)
        .with_context(|| format!("inspect EFI variable mountpoint {EFI_VARS}"))?;
    ensure!(
        metadata.is_dir(),
        "EFI variable mountpoint {EFI_VARS} is not a directory"
    );
    if super::mount_options_for(EFI_VARS)?.is_none() {
        mount(
            Some("efivarfs"),
            vars,
            Some("efivarfs"),
            flags,
            None::<&str>,
        )
        .with_context(|| format!("mount efivarfs at {EFI_VARS}"))?;
        return Ok(true);
    }
    Ok(false)
}

pub fn register(esp: &Partition) -> anyhow::Result<()> {
    ensure_efivars(MsFlags::empty())?;
    let vars = Path::new(EFI_VARS);
    let entry = load_option(esp);
    let order_path = vars.join(format!("BootOrder-{GLOBAL_GUID}"));
    let order = match fs::read(&order_path) {
        Ok(order) => order,
        Err(err) if err.kind() == io::ErrorKind::NotFound => ATTRIBUTES.to_vec(),
        Err(err) => {
            return Err(err)
                .with_context(|| format!("read EFI BootOrder variable {}", order_path.display()))
        }
    };
    ensure!(
        order.len() >= 4 && order.len() % 2 == 0,
        "invalid EFI BootOrder length at {}",
        order_path.display()
    );

    let mut available = None;
    let mut existing = None;
    for item in fs::read_dir(vars).with_context(|| format!("list EFI variables in {EFI_VARS}"))? {
        let item = item.with_context(|| format!("read EFI directory entry in {EFI_VARS}"))?;
        let name = item.file_name();
        if let Some(number) = name.to_str().and_then(boot_number) {
            let path = item.path();
            if fs::read(&path)
                .with_context(|| format!("read EFI boot variable {}", path.display()))?
                == entry
            {
                existing = Some(number);
                break;
            }
        }
    }
    if existing.is_none() {
        for number in 0..=u16::MAX {
            let path = vars.join(format!("Boot{number:04X}-{GLOBAL_GUID}"));
            match fs::OpenOptions::new()
                .create_new(true)
                .write(true)
                .open(&path)
            {
                Ok(mut file) => {
                    file.write_all(&entry)
                        .with_context(|| format!("write EFI boot variable {}", path.display()))?;
                    available = Some((number, path));
                    break;
                }
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(err) => {
                    return Err(err)
                        .with_context(|| format!("create EFI boot variable {}", path.display()))
                }
            }
        }
    }
    let number = existing
        .or_else(|| available.as_ref().map(|(number, _)| *number))
        .with_context(|| format!("no free UEFI Boot entry in {EFI_VARS}"))?;
    let number = number.to_le_bytes();
    let mut new_order = order[..4].to_vec();
    new_order.extend(number);
    for item in order[4..].chunks_exact(2) {
        if item != number {
            new_order.extend(item);
        }
    }
    if new_order != order {
        if let Err(error) = fs::write(&order_path, new_order) {
            if let Some((_, path)) = available {
                if let Err(err) = fs::remove_file(&path) {
                    tracing::warn!(
                        "installer: remove EFI boot variable {}: {err}",
                        path.display()
                    );
                }
            }
            return Err(error).with_context(|| {
                format!("update EFI BootOrder variable {}", order_path.display())
            });
        }
    }
    tracing::info!("installer: registered Katana UEFI boot entry");
    Ok(())
}

fn boot_number(name: &str) -> Option<u16> {
    let (prefix, guid) = name.split_once('-')?;
    let number = prefix.strip_prefix("Boot")?;
    (guid == GLOBAL_GUID && number.len() == 4)
        .then(|| u16::from_str_radix(number, 16).ok())
        .flatten()
}

fn utf16z(value: &str) -> Vec<u8> {
    value
        .encode_utf16()
        .chain([0])
        .flat_map(u16::to_le_bytes)
        .collect()
}

fn load_option(esp: &Partition) -> Vec<u8> {
    // Hard-drive media device path with a GPT partition signature. A shortened
    // HD() path lets firmware resolve the ESP without a PCI topology dependency.
    let mut device_path = vec![0x04, 0x01, 42, 0];
    device_path.extend(1_u32.to_le_bytes());
    device_path.extend(esp.first_lba.to_le_bytes());
    device_path.extend((esp.last_lba - esp.first_lba + 1).to_le_bytes());
    device_path.extend(esp.part_guid.to_bytes_le());
    device_path.extend([0x02, 0x02]); // GPT and GUID signature

    let filename = utf16z(r"\EFI\BOOT\BOOTX64.EFI");
    device_path.extend([0x04, 0x04]);
    device_path.extend(((4 + filename.len()) as u16).to_le_bytes());
    device_path.extend(filename);
    device_path.extend([0x7f, 0xff, 4, 0]);

    let mut entry = ATTRIBUTES.to_vec(); // efivarfs attributes prefix
    entry.extend(1_u32.to_le_bytes()); // LOAD_OPTION_ACTIVE
    entry.extend((device_path.len() as u16).to_le_bytes());
    entry.extend(utf16z("Katana OS"));
    entry.extend(device_path);
    entry
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn load_option_targets_the_gpt_esp_and_fallback_loader() {
        let esp = Partition {
            part_type_guid: gpt::partition_types::EFI,
            part_guid: uuid::Uuid::from_u128(0x01234567_89ab_cdef_0123_456789abcdef),
            first_lba: 2048,
            last_lba: 526335,
            flags: 0,
            name: "EFI".into(),
        };
        let entry = load_option(&esp);
        let path = &entry[10 + utf16z("Katana OS").len()..];
        assert_eq!(&entry[8..10], &(path.len() as u16).to_le_bytes());
        assert_eq!(&path[8..16], &esp.first_lba.to_le_bytes());
        assert_eq!(&path[16..24], &524288_u64.to_le_bytes());
        assert_eq!(&path[24..40], &esp.part_guid.to_bytes_le());
        assert_eq!(&path[46..path.len() - 4], &utf16z(r"\EFI\BOOT\BOOTX64.EFI"));
    }
}
