/// A/B slot upgrade logic for the API server.
use std::path::PathBuf;

use chrono::{DateTime, Utc};
use katana_common::boot_meta::{BootMetaPartition, BootMetaRecord};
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

pub async fn perform_upgrade(
    image: &str,
    target_slot: Slot,
    progress_tx: tokio::sync::mpsc::Sender<(u32, String)>,
) -> anyhow::Result<()> {
    info!(%target_slot, image, "starting upgrade");

    let _ = progress_tx
        .send((10, format!("Preparing slot {target_slot}")))
        .await;

    let loaded =
        tokio::task::spawn_blocking(katana_common::machine_config::load_canonical_machine_config)
            .await??;
    let config = loaded.config;
    let install = config
        .machine
        .install
        .clone()
        .ok_or_else(|| anyhow::anyhow!("machine.install is required for upgrade"))?;
    let public_key = install.image_public_key.ok_or_else(|| {
        anyhow::anyhow!("machine.install.image_public_key is required for upgrade")
    })?;
    let cosign_public_key = install.image_cosign_public_key;
    let _ = progress_tx
        .send((20, "Pulling and verifying signed installer OCI".into()))
        .await;
    let (payload_dir, manifest) = katana_installer::pull_and_verify_installer(
        image,
        &public_key,
        cosign_public_key.as_deref(),
    )
    .await?;
    katana_common::installer_artifact::verify_manifest_matches_machine_config(
        &manifest,
        &config,
        Some(image),
    )?;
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
    let slot_manifest = katana_installer::write_verified_slot_payload(
        &payload_dir,
        &target_slot.to_string(),
        root,
        verity,
        &public_key,
    )?;

    let _ = progress_tx
        .send((70, "Updating boot metadata".into()))
        .await;

    // Update META partition.
    let meta = BootMetaPartition::canonical();
    let mut record = meta.read().unwrap_or_else(|_| BootMetaRecord::default());
    record.next_slot = target_slot.to_string();
    record.boot_attempts = 0;
    record.last_boot_slot = None;
    record.sequence += 1;
    record.schematic_id = Some(slot_manifest.schematic_id.clone());
    record.installed_version = Some(slot_manifest.version.clone());
    record.architecture = Some(slot_manifest.architecture.clone());
    record.platform = Some(slot_manifest.platform.clone());
    record.installer_image = Some(image.to_string());
    record.rootfs_sha256 = Some(slot_manifest.rootfs.sha256.clone());
    record.verity_root_hash = Some(slot_manifest.verity_params.root_hash.clone());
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
