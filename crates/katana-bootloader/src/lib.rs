mod grub;
mod sdboot;

pub use grub::GrubBootloader;
pub use sdboot::SdBootBootloader;

use std::path::Path;

use thiserror::Error;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Slot {
    A,
    B,
}

impl Slot {
    fn from_name(name: &str) -> Option<Self> {
        match name.trim() {
            "a" | "A" => Some(Self::A),
            "b" | "B" => Some(Self::B),
            _ => None,
        }
    }

    pub fn payload_devices(self) -> (&'static str, &'static str) {
        match self {
            Self::A => (
                "/dev/disk/by-partlabel/KATANA-ROOT-A",
                "/dev/disk/by-partlabel/KATANA-VERITY-A",
            ),
            Self::B => (
                "/dev/disk/by-partlabel/KATANA-ROOT-B",
                "/dev/disk/by-partlabel/KATANA-VERITY-B",
            ),
        }
    }
}

const ACTIVE_SLOT_PATH: &str = "/run/katana/active-slot";

/// Resolve the running slot independently of the bootloader's configured default.
pub fn current_boot_slot() -> Option<Slot> {
    std::fs::read_to_string("/proc/cmdline")
        .ok()
        .and_then(|cmdline| slot_from_cmdline(&cmdline))
        .or_else(confirmed_boot_slot)
}

/// The slot committed by the health policy during this boot.
/// The marker lives on tmpfs and is written by `confirm_boot`.
pub fn confirmed_boot_slot() -> Option<Slot> {
    std::fs::read_to_string(ACTIVE_SLOT_PATH)
        .ok()
        .and_then(|marker| Slot::from_name(&marker))
}

fn slot_from_cmdline(cmdline: &str) -> Option<Slot> {
    let mut args = cmdline.split_whitespace();
    let root_slot = args
        .clone()
        .find_map(|arg| arg.strip_prefix("katana.squashfs="))
        .and_then(|root| {
            [Slot::A, Slot::B]
                .into_iter()
                .find(|slot| slot.payload_devices().0 == root)
        });
    root_slot.or_else(|| {
        args.find_map(|arg| arg.strip_prefix("katana.slot="))
            .and_then(Slot::from_name)
    })
}

pub fn inactive_upgrade_slot() -> Slot {
    let current = current_boot_slot();
    if current.is_none() {
        tracing::warn!("running boot slot is unknown; targeting slot B for upgrade");
    }
    upgrade_target(current)
}

fn upgrade_target(current: Option<Slot>) -> Slot {
    match current {
        Some(Slot::B) => Slot::A,
        Some(Slot::A) | None => Slot::B,
    }
}

impl std::fmt::Display for Slot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Slot::A => write!(f, "a"),
            Slot::B => write!(f, "b"),
        }
    }
}

#[derive(Debug, Error)]
pub enum BootloaderError {
    #[error("bootloader command failed: {0}")]
    Command(String),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("bootloader not found")]
    NotFound,
}

/// Trait implemented by each supported bootloader backend.
#[async_trait::async_trait]
pub trait Bootloader: Send + Sync {
    fn name(&self) -> &'static str;
    async fn get_active_slot(&self) -> Result<Slot, BootloaderError>;
    async fn set_next_slot(&self, slot: Slot) -> Result<(), BootloaderError>;
    /// Mark the current active slot as good (clears any pending rollback).
    async fn commit_slot(&self, slot: Slot) -> Result<(), BootloaderError>;
}

/// Auto-detect the bootloader from the running system.
///
/// Resolution order:
///   1. GRUB    — `/boot/grub/grubenv` exists
///   2. sd-boot — a mounted Katana ESP or the installed node's ESP block device
pub fn detect() -> Result<Box<dyn Bootloader>, BootloaderError> {
    if Path::new("/boot/grub/grubenv").exists() {
        tracing::info!(bootloader = "grub", "bootloader detected");
        return Ok(Box::new(GrubBootloader::new("/boot/grub/grubenv")));
    }
    if sdboot::is_installed(Path::new(sdboot::ESP_MOUNT))? {
        tracing::info!(bootloader = "sd-boot", "bootloader detected");
        return Ok(Box::new(SdBootBootloader::new(sdboot::ESP_MOUNT)));
    }
    // Live ISO/Ventoy boots intentionally have no installed-disk bootloader.
    // Callers that require one (install/upgrade/rollback) add the appropriate
    // operational context, so detection itself must not emit a false error.
    tracing::debug!("no installed-disk bootloader detected");
    Err(BootloaderError::NotFound)
}

// ── Boot confirmation ─────────────────────────────────────────────────────────

/// GUID used for the Katana EFI confirmation variable.
const KATANA_EFI_GUID: &str = "7c436110-ab2a-4bbb-a880-fe41995c9f82";

/// Write a boot-confirmed marker.
///
/// On EFI systems: writes the `KatanaBootConfirmed` EFI variable.
/// On BIOS/non-EFI systems: writes `/run/katana/boot-confirmed`.
///
/// Also writes the active slot name to `/run/katana/active-slot`.
pub fn confirm_boot(slot: Slot) -> std::io::Result<()> {
    // Write active slot file for GetBootStatus RPC.
    let _ = std::fs::create_dir_all("/run/katana");
    std::fs::write(ACTIVE_SLOT_PATH, format!("{slot}").to_uppercase())?;

    let efi_vars = Path::new("/sys/firmware/efi/efivars");
    if efi_vars.exists() {
        // EFI variable format: 4-byte attributes (little-endian u32) + value bytes.
        // Attributes: EFI_VARIABLE_NON_VOLATILE | EFI_VARIABLE_BOOTSERVICE_ACCESS | EFI_VARIABLE_RUNTIME_ACCESS = 0x07
        let var_path = efi_vars.join(format!("KatanaBootConfirmed-{KATANA_EFI_GUID}"));
        // Attributes LE u32 = 0x00000007, value = 0x01
        let payload: [u8; 5] = [0x07, 0x00, 0x00, 0x00, 0x01];
        // Remove immutable flag if set, then write.
        // If the variable is immutable (common on some firmware), the write may fail silently.
        let _ = std::process::Command::new("chattr")
            .args(["-i", &var_path.to_string_lossy()])
            .output();
        if let Err(e) = std::fs::write(&var_path, payload) {
            tracing::warn!(error = %e, "EFI: cannot write KatanaBootConfirmed — falling back to file marker");
            std::fs::write("/run/katana/boot-confirmed", "1")?;
        } else {
            tracing::info!(slot = %slot, "EFI: boot confirmed via EFI variable");
        }
    } else {
        std::fs::write("/run/katana/boot-confirmed", "1")?;
        tracing::info!(slot = %slot, "boot confirmed via file marker (non-EFI)");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upgrading_from_running_slot_a_targets_slot_b() {
        assert_eq!(
            upgrade_target(slot_from_cmdline("quiet katana.slot=a")),
            Slot::B
        );
    }

    #[test]
    fn upgrading_from_running_slot_b_targets_slot_a() {
        assert_eq!(
            upgrade_target(slot_from_cmdline("quiet katana.slot=b")),
            Slot::A
        );
    }

    #[test]
    fn running_root_device_takes_precedence_over_the_slot_label() {
        assert_eq!(
            slot_from_cmdline("katana.slot=a katana.squashfs=/dev/disk/by-partlabel/KATANA-ROOT-B"),
            Some(Slot::B)
        );
    }

    #[test]
    fn upgrading_with_an_unknown_running_slot_defaults_to_b() {
        assert_eq!(slot_from_cmdline("quiet katana.slot=invalid"), None);
        assert_eq!(upgrade_target(None), Slot::B);
    }
}
