use std::path::PathBuf;

use crate::{Bootloader, BootloaderError, Slot};

/// GRUB bootloader — reads and writes the GRUB environment block via `grub-editenv`.
pub struct GrubBootloader {
    env_file: PathBuf,
}

impl GrubBootloader {
    pub fn new(env_file: impl Into<PathBuf>) -> Self {
        Self {
            env_file: env_file.into(),
        }
    }

}

#[async_trait::async_trait]
impl Bootloader for GrubBootloader {
    fn name(&self) -> &'static str {
        "grub"
    }

    async fn get_active_slot(&self) -> Result<Slot, BootloaderError> {
        let output = tokio::task::spawn_blocking({
            let env_file = self.env_file.clone();
            move || {
                let out = std::process::Command::new("grub-editenv")
                    .arg(&env_file)
                    .arg("list")
                    .output()
                    .map_err(|e| BootloaderError::Command(format!("grub-editenv list: {e}")))?;
                Ok::<String, BootloaderError>(String::from_utf8_lossy(&out.stdout).into_owned())
            }
        })
        .await
        .map_err(|e| BootloaderError::Command(format!("spawn_blocking: {e}")))??;

        for line in output.lines() {
            if let Some(val) = line.strip_prefix("active_slot=") {
                return match val.trim() {
                    "a" => Ok(Slot::A),
                    "b" => Ok(Slot::B),
                    other => Err(BootloaderError::Command(format!(
                        "unknown slot: {other}"
                    ))),
                };
            }
        }

        // Default to A if not set.
        Ok(Slot::A)
    }

    async fn set_next_slot(&self, slot: Slot) -> Result<(), BootloaderError> {
        let env_file = self.env_file.clone();
        let slot_str = slot.to_string();
        tokio::task::spawn_blocking(move || {
            let out = std::process::Command::new("grub-editenv")
                .arg(&env_file)
                .arg("set")
                .arg(format!("next_slot={slot_str}"))
                .output()
                .map_err(|e| BootloaderError::Command(format!("grub-editenv set: {e}")))?;
            if !out.status.success() {
                let stderr = String::from_utf8_lossy(&out.stderr);
                return Err(BootloaderError::Command(format!(
                    "grub-editenv set failed: {stderr}"
                )));
            }
            tracing::info!(slot = %slot_str, "GRUB next_slot set");
            Ok(())
        })
        .await
        .map_err(|e| BootloaderError::Command(format!("spawn_blocking: {e}")))?
    }

    async fn commit_slot(&self, slot: Slot) -> Result<(), BootloaderError> {
        let env_file = self.env_file.clone();
        let slot_str = slot.to_string();
        tokio::task::spawn_blocking(move || {
            let out = std::process::Command::new("grub-editenv")
                .arg(&env_file)
                .arg("set")
                .arg(format!("active_slot={slot_str}"))
                .output()
                .map_err(|e| BootloaderError::Command(format!("grub-editenv set: {e}")))?;
            if !out.status.success() {
                let stderr = String::from_utf8_lossy(&out.stderr);
                return Err(BootloaderError::Command(format!(
                    "grub-editenv commit failed: {stderr}"
                )));
            }
            tracing::info!(slot = %slot_str, "GRUB active_slot committed");
            Ok(())
        })
        .await
        .map_err(|e| BootloaderError::Command(format!("spawn_blocking: {e}")))?
    }
}
