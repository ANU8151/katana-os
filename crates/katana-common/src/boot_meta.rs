use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

pub const META_PARTITION_PATH: &str = "/dev/disk/by-partlabel/KATANA-META";
pub const META_MAGIC: &[u8; 8] = b"IKMETA01";
pub const META_SIZE_BYTES: usize = 1024 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct BootMetaRecord {
    pub active_slot: String,
    pub next_slot: String,
    pub sequence: u64,
    pub boot_attempts: u32,
    pub last_boot_slot: Option<String>,
    pub schematic_id: Option<String>,
    pub installed_version: Option<String>,
    pub architecture: Option<String>,
    pub platform: Option<String>,
    pub installer_image: Option<String>,
    pub rootfs_sha256: Option<String>,
    pub verity_root_hash: Option<String>,
    pub last_successful_boot_unix: Option<u64>,
    pub boot_confirmed_at_unix: Option<u64>,
}

impl Default for BootMetaRecord {
    fn default() -> Self {
        Self {
            active_slot: "a".into(),
            next_slot: "a".into(),
            sequence: 0,
            boot_attempts: 0,
            last_boot_slot: None,
            schematic_id: None,
            installed_version: None,
            architecture: None,
            platform: None,
            installer_image: None,
            rootfs_sha256: None,
            verity_root_hash: None,
            last_successful_boot_unix: None,
            boot_confirmed_at_unix: None,
        }
    }
}

impl BootMetaRecord {
    pub fn encode(&self) -> Result<Vec<u8>> {
        let json = serde_json::to_vec(self).context("serialize boot META record")?;
        if META_MAGIC.len() + json.len() > META_SIZE_BYTES {
            bail!("boot META record exceeds {META_SIZE_BYTES} bytes");
        }
        let mut data = META_MAGIC.to_vec();
        data.extend_from_slice(&json);
        data.resize(META_SIZE_BYTES, 0);
        Ok(data)
    }

    pub fn decode(data: &[u8]) -> Result<Self> {
        if data.len() < META_MAGIC.len() || &data[..META_MAGIC.len()] != META_MAGIC {
            bail!("invalid boot META magic");
        }
        let json = std::str::from_utf8(&data[META_MAGIC.len()..])
            .context("boot META JSON is not UTF-8")?
            .trim_end_matches('\0')
            .trim();
        if json.is_empty() {
            return Ok(Self::default());
        }
        serde_json::from_str(json).context("parse boot META JSON")
    }

    /// Record a boot attempt for `current_slot`.
    ///
    /// Returns `Some(rollback_slot)` when the current pending slot exceeded the
    /// allowed attempts and the caller should ask the bootloader to boot the
    /// previous committed active slot.
    pub fn record_boot_attempt(&mut self, current_slot: &str, max_attempts: u32) -> Option<String> {
        let current_slot = normalize_slot(current_slot)?;
        self.last_boot_slot = Some(current_slot.clone());

        if self.next_slot == current_slot && self.active_slot != current_slot {
            self.boot_attempts = self.boot_attempts.saturating_add(1);
            if self.boot_attempts > max_attempts {
                let rollback_slot = normalize_slot(&self.active_slot).unwrap_or_else(|| {
                    opposite_slot(&current_slot).unwrap_or_else(|| "a".to_string())
                });
                self.next_slot = rollback_slot.clone();
                self.boot_attempts = 0;
                self.sequence = self.sequence.saturating_add(1);
                return Some(rollback_slot);
            }
        } else {
            self.boot_attempts = 0;
        }

        None
    }

    /// Mark `current_slot` as healthy and committed.
    pub fn record_boot_success(&mut self, current_slot: &str) {
        if let Some(current_slot) = normalize_slot(current_slot) {
            let now = unix_now();
            self.active_slot = current_slot.clone();
            self.next_slot = current_slot.clone();
            self.last_boot_slot = Some(current_slot);
            self.boot_attempts = 0;
            self.last_successful_boot_unix = Some(now);
            self.boot_confirmed_at_unix = Some(now);
        }
    }
}

pub fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or_default()
}

pub fn normalize_slot(slot: &str) -> Option<String> {
    match slot.trim().to_ascii_lowercase().as_str() {
        "a" => Some("a".into()),
        "b" => Some("b".into()),
        _ => None,
    }
}

pub fn opposite_slot(slot: &str) -> Option<String> {
    match slot.trim().to_ascii_lowercase().as_str() {
        "a" => Some("b".into()),
        "b" => Some("a".into()),
        _ => None,
    }
}

pub struct BootMetaPartition {
    path: PathBuf,
}

impl BootMetaPartition {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    pub fn canonical() -> Self {
        Self::new(META_PARTITION_PATH)
    }

    pub fn read(&self) -> Result<BootMetaRecord> {
        read_boot_meta(&self.path)
    }

    pub fn write(&self, record: &BootMetaRecord) -> Result<()> {
        write_boot_meta(&self.path, record)
    }
}

pub fn read_boot_meta(path: impl AsRef<Path>) -> Result<BootMetaRecord> {
    let path = path.as_ref();
    let data = std::fs::read(path).with_context(|| format!("read boot META {}", path.display()))?;
    BootMetaRecord::decode(&data)
}

pub fn write_boot_meta(path: impl AsRef<Path>, record: &BootMetaRecord) -> Result<()> {
    let path = path.as_ref();
    let data = record.encode()?;
    std::fs::write(path, data).with_context(|| format!("write boot META {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn boot_meta_round_trips_with_magic_and_padding() {
        let record = BootMetaRecord {
            active_slot: "a".into(),
            next_slot: "b".into(),
            sequence: 7,
            boot_attempts: 2,
            last_boot_slot: Some("b".into()),
            schematic_id: Some("ab".repeat(32)),
            installed_version: Some("v1.0.0".into()),
            architecture: Some("amd64".into()),
            platform: Some("metal".into()),
            installer_image: Some("factory.example.com/installer/ab:v1.0.0".into()),
            rootfs_sha256: Some("cd".repeat(32)),
            verity_root_hash: Some("ef".repeat(32)),
            last_successful_boot_unix: Some(1),
            boot_confirmed_at_unix: Some(2),
        };

        let encoded = record.encode().unwrap();
        assert_eq!(encoded.len(), META_SIZE_BYTES);
        assert_eq!(&encoded[..META_MAGIC.len()], META_MAGIC);
        assert_eq!(BootMetaRecord::decode(&encoded).unwrap(), record);
    }

    #[test]
    fn boot_meta_rejects_bad_magic() {
        assert!(BootMetaRecord::decode(b"BADMAGIC{}").is_err());
    }

    #[test]
    fn boot_meta_tracks_pending_slot_attempts_and_rolls_back() {
        let mut record = BootMetaRecord {
            active_slot: "a".into(),
            next_slot: "b".into(),
            ..Default::default()
        };

        assert_eq!(record.record_boot_attempt("b", 2), None);
        assert_eq!(record.boot_attempts, 1);
        assert_eq!(record.record_boot_attempt("b", 2), None);
        assert_eq!(record.boot_attempts, 2);
        assert_eq!(record.record_boot_attempt("b", 2), Some("a".into()));
        assert_eq!(record.next_slot, "a");
        assert_eq!(record.boot_attempts, 0);
    }

    #[test]
    fn boot_meta_success_commits_current_slot() {
        let mut record = BootMetaRecord {
            active_slot: "a".into(),
            next_slot: "b".into(),
            boot_attempts: 2,
            ..Default::default()
        };

        record.record_boot_success("b");
        assert_eq!(record.active_slot, "b");
        assert_eq!(record.next_slot, "b");
        assert_eq!(record.boot_attempts, 0);
        assert!(record.last_successful_boot_unix.is_some());
        assert!(record.boot_confirmed_at_unix.is_some());
    }
}
