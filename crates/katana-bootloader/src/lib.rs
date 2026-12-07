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
///   2. sd-boot — loader configuration or a Type #2 UKI exists on the ESP
pub fn detect() -> Result<Box<dyn Bootloader>, BootloaderError> {
    if Path::new("/boot/grub/grubenv").exists() {
        tracing::info!(bootloader = "grub", "bootloader detected");
        return Ok(Box::new(GrubBootloader::new("/boot/grub/grubenv")));
    }
    if Path::new("/boot/efi/loader/loader.conf").exists()
        || Path::new("/boot/efi/EFI/Linux/katana.efi").exists()
        || Path::new("/boot/efi/EFI/Linux/katana-a.efi").exists()
    {
        tracing::info!(bootloader = "sd-boot", "bootloader detected");
        return Ok(Box::new(SdBootBootloader::new("/boot/efi")));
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
    std::fs::write("/run/katana/active-slot", format!("{slot}").to_uppercase())?;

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
