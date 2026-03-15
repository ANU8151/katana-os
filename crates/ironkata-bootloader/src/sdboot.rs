use std::path::PathBuf;

use crate::{Bootloader, BootloaderError, Slot};

/// systemd-boot (sd-boot) bootloader — manages slots via loader.conf entries.
///
/// Slot entries are named `ironkata-a.conf` and `ironkata-b.conf` under
/// `<esp>/loader/entries/`. The active slot is set by writing `default ironkata-<slot>.conf`
/// to `<esp>/loader/loader.conf`.
pub struct SdBootBootloader {
    esp: PathBuf,
}

impl SdBootBootloader {
    pub fn new(esp: impl Into<PathBuf>) -> Self {
        Self { esp: esp.into() }
    }

    fn loader_conf(&self) -> PathBuf {
        self.esp.join("loader/loader.conf")
    }
}

#[async_trait::async_trait]
impl Bootloader for SdBootBootloader {
    fn name(&self) -> &'static str {
        "sd-boot"
    }

    async fn get_active_slot(&self) -> Result<Slot, BootloaderError> {
        let conf_path = self.loader_conf();
        let content = tokio::fs::read_to_string(&conf_path).await?;

        for line in content.lines() {
            if let Some(val) = line.strip_prefix("default ") {
                let entry = val.trim();
                if entry.contains("-a") {
                    return Ok(Slot::A);
                }
                if entry.contains("-b") {
                    return Ok(Slot::B);
                }
            }
        }

        Ok(Slot::A) // Default
    }

    async fn set_next_slot(&self, slot: Slot) -> Result<(), BootloaderError> {
        // For sd-boot, set_next_slot writes a oneshot loader entry via bootctl.
        let slot_str = slot.to_string();
        let entry = format!("ironkata-{slot_str}.conf");
        let out = tokio::process::Command::new("bootctl")
            .args(["set-oneshot", &entry])
            .output()
            .await
            .map_err(|e| BootloaderError::Command(format!("bootctl set-oneshot: {e}")))?;

        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            return Err(BootloaderError::Command(format!(
                "bootctl set-oneshot failed: {stderr}"
            )));
        }

        tracing::info!(slot = %slot_str, "sd-boot oneshot entry set");
        Ok(())
    }

    async fn commit_slot(&self, slot: Slot) -> Result<(), BootloaderError> {
        // Update loader.conf default= to commit the slot permanently.
        let conf_path = self.loader_conf();
        let content = tokio::fs::read_to_string(&conf_path)
            .await
            .unwrap_or_default();

        let slot_str = slot.to_string();
        let new_default = format!("default ironkata-{slot_str}.conf");

        let updated: String = content
            .lines()
            .map(|line: &str| -> &str {
                if line.starts_with("default ") {
                    new_default.as_str()
                } else {
                    line
                }
            })
            .collect::<Vec<_>>()
            .join("\n");

        // Ensure the default line exists even if it wasn't there.
        let final_content = if updated.contains("default ") {
            updated
        } else {
            format!("{updated}\n{new_default}")
        };

        tokio::fs::write(&conf_path, final_content).await?;
        tracing::info!(slot = %slot_str, "sd-boot default slot committed");
        Ok(())
    }
}
