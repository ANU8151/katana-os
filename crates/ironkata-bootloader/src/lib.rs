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
///   2. sd-boot — `/boot/efi/loader/loader.conf` exists
///   3. Fallback to GRUB (stub)
pub fn detect() -> Box<dyn Bootloader> {
    if Path::new("/boot/grub/grubenv").exists() {
        tracing::info!(bootloader = "grub", "bootloader detected");
        return Box::new(GrubBootloader::new("/boot/grub/grubenv"));
    }
    if Path::new("/boot/efi/loader/loader.conf").exists() {
        tracing::info!(bootloader = "sd-boot", "bootloader detected");
        return Box::new(SdBootBootloader::new("/boot/efi"));
    }
    tracing::warn!("no bootloader detected — using GRUB stub");
    Box::new(GrubBootloader::new("/boot/grub/grubenv"))
}
