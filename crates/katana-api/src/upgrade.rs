/// A/B slot upgrade logic for the API server.
use std::path::PathBuf;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use tracing::info;

// ── Staged upgrade ────────────────────────────────────────────────────────────

const STAGED_UPGRADE_PATH: &str = "/var/lib/katana/staged-upgrade.json";

/// Record written to STATE when `upgrade --stage` is requested.
/// katana-init reads this on next boot and executes the upgrade before
/// starting services.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StagedUpgrade {
    pub image: String,
    pub preserve: bool,
    pub staged_at: DateTime<Utc>,
}

pub fn write_staged_upgrade(record: &StagedUpgrade) -> anyhow::Result<()> {
    let dir = PathBuf::from(STAGED_UPGRADE_PATH)
        .parent()
        .unwrap_or_else(|| std::path::Path::new("."))
        .to_path_buf();
    std::fs::create_dir_all(&dir)?;
    let json = serde_json::to_string_pretty(record)?;
    std::fs::write(STAGED_UPGRADE_PATH, json)?;
    Ok(())
}

#[allow(dead_code)]
pub fn read_staged_upgrade() -> Option<StagedUpgrade> {
    let data = std::fs::read_to_string(STAGED_UPGRADE_PATH).ok()?;
    serde_json::from_str(&data).ok()
}

#[allow(dead_code)]
pub fn clear_staged_upgrade() {
    let _ = std::fs::remove_file(STAGED_UPGRADE_PATH);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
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

#[derive(Debug, Serialize, Deserialize)]
pub struct MetaRecord {
    pub active_slot: String,
    pub next_slot: String,
    pub sequence: u64,
}

pub struct MetaPartition {
    path: PathBuf,
}

const META_MAGIC: &[u8; 8] = b"IKMETA01";

impl MetaPartition {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    pub fn read(&self) -> anyhow::Result<MetaRecord> {
        let data = std::fs::read(&self.path)?;
        if data.len() < 8 || &data[..8] != META_MAGIC {
            anyhow::bail!("invalid meta partition magic");
        }
        let json = std::str::from_utf8(&data[8..])?.trim_end_matches('\0');
        Ok(serde_json::from_str(json)?)
    }

    pub fn write(&self, record: &MetaRecord) -> anyhow::Result<()> {
        let json = serde_json::to_string(record)?;
        let mut data = META_MAGIC.to_vec();
        data.extend_from_slice(json.as_bytes());
        // Pad to 1 MiB
        data.resize(1024 * 1024, 0);
        std::fs::write(&self.path, data)?;
        Ok(())
    }
}

pub async fn perform_upgrade(
    image_path: &str,
    target_slot: Slot,
    progress_tx: tokio::sync::mpsc::Sender<(u32, String)>,
) -> anyhow::Result<()> {
    info!(%target_slot, image = image_path, "starting upgrade");

    let _ = progress_tx
        .send((10, format!("Preparing slot {target_slot}")))
        .await;

    let slot_path = PathBuf::from(format!("/boot/katana-{target_slot}"));
    tokio::fs::create_dir_all(&slot_path).await?;

    let _ = progress_tx.send((30, "Copying image".into())).await;

    // Copy image to inactive slot
    tokio::fs::copy(image_path, slot_path.join("katana.squashfs")).await?;

    let _ = progress_tx
        .send((70, "Updating boot metadata".into()))
        .await;

    // Update META partition
    let meta = MetaPartition::new("/dev/disk/by-label/KATANA_META");
    if let Ok(mut record) = meta.read() {
        record.next_slot = target_slot.to_string();
        record.sequence += 1;
        let _ = meta.write(&record);
    }

    let _ = progress_tx.send((90, "Updating bootloader".into())).await;

    // Use the Bootloader trait — works for both GRUB and sd-boot.
    let bootloader = katana_bootloader::detect()
        .map_err(|e| anyhow::anyhow!("bootloader detection failed: {e}"))?;
    let bl_slot = match target_slot {
        Slot::A => katana_bootloader::Slot::A,
        Slot::B => katana_bootloader::Slot::B,
    };
    bootloader
        .set_next_slot(bl_slot)
        .await
        .map_err(|e| anyhow::anyhow!("bootloader set_next_slot failed: {e}"))?;

    let _ = progress_tx
        .send((100, "Upgrade complete — reboot to apply".into()))
        .await;

    info!("upgrade complete");
    Ok(())
}
