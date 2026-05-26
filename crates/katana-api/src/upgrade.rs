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

pub fn configured_installer_image() -> anyhow::Result<String> {
    let config = std::fs::read_to_string("/etc/katana/config.yaml")?;
    katana_common::machine_config::parse_machine_config(&config)?
        .machine
        .install
        .and_then(|install| install.image)
        .ok_or_else(|| anyhow::anyhow!("machine.install.image is required for upgrade"))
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
    image: &str,
    target_slot: Slot,
    progress_tx: tokio::sync::mpsc::Sender<(u32, String)>,
) -> anyhow::Result<()> {
    info!(%target_slot, image, "starting upgrade");

    let _ = progress_tx
        .send((10, format!("Preparing slot {target_slot}")))
        .await;

    let config = tokio::fs::read_to_string("/etc/katana/config.yaml").await?;
    let install = katana_common::machine_config::parse_machine_config(&config)?
        .machine
        .install
        .ok_or_else(|| anyhow::anyhow!("machine.install is required for upgrade"))?;
    let configured_image = install
        .image
        .ok_or_else(|| anyhow::anyhow!("machine.install.image is required for upgrade"))?;
    if image != configured_image {
        anyhow::bail!(
            "requested upgrade image is not machine.install.image; apply the desired signed installer image in machine config first"
        );
    }
    let public_key = install.image_public_key.ok_or_else(|| {
        anyhow::anyhow!("machine.install.image_public_key is required for upgrade")
    })?;
    let _ = progress_tx
        .send((20, "Pulling and verifying signed installer OCI".into()))
        .await;
    let (payload_dir, _manifest) =
        katana_installer::pull_and_verify_installer(&configured_image, &public_key).await?;
    let (root, verity) = match target_slot {
        Slot::A => (
            "/dev/disk/by-partlabel/KATANA-ROOT-A",
            "/dev/disk/by-partlabel/KATANA-VERITY-A",
        ),
        Slot::B => (
            "/dev/disk/by-partlabel/KATANA-ROOT-B",
            "/dev/disk/by-partlabel/KATANA-VERITY-B",
        ),
    };
    let _ = progress_tx
        .send((40, "Writing verified rootfs and verity slot".into()))
        .await;
    katana_installer::write_verified_slot_payload(
        &payload_dir,
        &target_slot.to_string(),
        root,
        verity,
        &public_key,
    )?;

    let _ = progress_tx
        .send((70, "Updating boot metadata".into()))
        .await;

    // Update META partition
    let meta = MetaPartition::new("/dev/disk/by-partlabel/KATANA-META");
    let mut record = meta.read().unwrap_or(MetaRecord {
        active_slot: "a".into(),
        next_slot: "a".into(),
        sequence: 0,
    });
    record.next_slot = target_slot.to_string();
    record.sequence += 1;
    meta.write(&record)?;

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
