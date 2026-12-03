//! DiscoveryController — probes block devices for filesystem metadata.
//!
//! Watches `BlockDevice` resources and probes each device to detect:
//! - Filesystem type (ext4, xfs, vfat, swap, LUKS)
//! - Filesystem label and UUID
//! - GPT partition name and type GUID
//!
//! Publishes `DiscoveredVolume` resources.

use async_trait::async_trait;
use std::io::{Read, Seek, SeekFrom};
use std::sync::Arc;
use tracing::{debug, warn};

use katana_controller::{
    Controller, ControllerError, ReconcileResult, ReconcileTrigger, ResourceKey, ResourceStore,
};

use super::{BlockDeviceSpec, DiscoveredVolumeSpec, RES_BLOCK_DEVICE, RES_DISCOVERED_VOLUME};

pub struct DiscoveryController {
    store: Arc<ResourceStore>,
}

impl DiscoveryController {
    pub fn new(store: Arc<ResourceStore>) -> Self {
        Self { store }
    }
}

/// Detect filesystem type by reading magic bytes.
fn detect_fs_type(dev: &str) -> String {
    let Ok(mut f) = std::fs::File::open(dev) else {
        return String::new();
    };

    // LUKS: magic at offset 0 = "LUKS\xba\xbe"
    let mut buf = [0u8; 6];
    if f.read_exact(&mut buf).is_ok() && &buf[..4] == b"LUKS" {
        return "crypto_LUKS".into();
    }

    // ext4: magic at offset 1080 = 0xEF53
    if f.seek(SeekFrom::Start(1080)).is_ok() {
        let mut magic = [0u8; 2];
        if f.read_exact(&mut magic).is_ok() && magic == [0x53, 0xEF] {
            return "ext4".into();
        }
    }

    // XFS: magic at offset 0 = "XFSB"
    if f.seek(SeekFrom::Start(0)).is_ok() {
        let mut xfs = [0u8; 4];
        if f.read_exact(&mut xfs).is_ok() && &xfs == b"XFSB" {
            return "xfs".into();
        }
    }

    // vFAT/FAT32: check for FAT signature.
    if f.seek(SeekFrom::Start(82)).is_ok() {
        let mut fat = [0u8; 8];
        if f.read_exact(&mut fat).is_ok() && fat.starts_with(b"FAT32") {
            return "vfat".into();
        }
    }
    if f.seek(SeekFrom::Start(54)).is_ok() {
        let mut fat = [0u8; 8];
        if f.read_exact(&mut fat).is_ok()
            && (fat.starts_with(b"FAT16") || fat.starts_with(b"FAT12"))
        {
            return "vfat".into();
        }
    }

    // swap: magic at offset 4086 = "SWAPSPACE2" or at page_size - 10
    if f.seek(SeekFrom::Start(4086)).is_ok() {
        let mut sw = [0u8; 10];
        if f.read_exact(&mut sw).is_ok() && &sw == b"SWAPSPACE2" {
            return "swap".into();
        }
    }

    String::new()
}

/// Read ext4 label from superblock (offset 1144, 16 bytes).
fn read_ext4_label(dev: &str) -> String {
    let Ok(mut f) = std::fs::File::open(dev) else {
        return String::new();
    };
    if f.seek(SeekFrom::Start(1144)).is_err() {
        return String::new();
    }
    let mut label = [0u8; 16];
    if f.read_exact(&mut label).is_err() {
        return String::new();
    }
    let s = std::str::from_utf8(&label).unwrap_or("");
    s.trim_end_matches('\0').to_string()
}

/// Read ext4 UUID from superblock (offset 1128, 16 bytes).
fn read_ext4_uuid(dev: &str) -> String {
    let Ok(mut f) = std::fs::File::open(dev) else {
        return String::new();
    };
    if f.seek(SeekFrom::Start(1128)).is_err() {
        return String::new();
    }
    let mut uuid_bytes = [0u8; 16];
    if f.read_exact(&mut uuid_bytes).is_err() {
        return String::new();
    }
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        uuid_bytes[0], uuid_bytes[1], uuid_bytes[2], uuid_bytes[3],
        uuid_bytes[4], uuid_bytes[5], uuid_bytes[6], uuid_bytes[7],
        uuid_bytes[8], uuid_bytes[9], uuid_bytes[10], uuid_bytes[11],
        uuid_bytes[12], uuid_bytes[13], uuid_bytes[14], uuid_bytes[15],
    )
}

/// Read GPT partition name for a given partition device.
///
/// Finds the parent whole disk, reads the GPT table, and extracts the
/// UTF-16LE partition name for the matching partition number.
fn read_gpt_partition_name(_dev: &str, parent: &str, part_num: u32) -> (String, String) {
    let disk_dev = format!("/dev/{parent}");
    let Ok(mut f) = std::fs::File::open(&disk_dev) else {
        return (String::new(), String::new());
    };

    // GPT header at LBA 1 = byte 512.
    if f.seek(SeekFrom::Start(512)).is_err() {
        return (String::new(), String::new());
    }
    let mut hdr = [0u8; 92];
    if f.read_exact(&mut hdr).is_err() || &hdr[0..8] != b"EFI PART" {
        return (String::new(), String::new());
    }

    let entry_lba = u64::from_le_bytes(hdr[72..80].try_into().unwrap_or_default());
    let num_entries = u32::from_le_bytes(hdr[80..84].try_into().unwrap_or_default());
    let entry_size = u32::from_le_bytes(hdr[84..88].try_into().unwrap_or_default()) as u64;

    if entry_size < 128 || num_entries > 256 {
        return (String::new(), String::new());
    }

    let mut current_part: u32 = 0;
    for i in 0..num_entries {
        let offset = entry_lba * 512 + i as u64 * entry_size;
        if f.seek(SeekFrom::Start(offset)).is_err() {
            break;
        }
        let mut entry = vec![0u8; entry_size as usize];
        if f.read_exact(&mut entry).is_err() {
            break;
        }
        // Skip empty entries.
        if entry[0..16].iter().all(|&b| b == 0) {
            continue;
        }
        current_part += 1;
        if current_part != part_num {
            continue;
        }

        // Type GUID (bytes 0-15, mixed-endian).
        let type_guid = format!(
            "{:08x}-{:04x}-{:04x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
            u32::from_le_bytes(entry[0..4].try_into().unwrap_or_default()),
            u16::from_le_bytes(entry[4..6].try_into().unwrap_or_default()),
            u16::from_le_bytes(entry[6..8].try_into().unwrap_or_default()),
            entry[8],
            entry[9],
            entry[10],
            entry[11],
            entry[12],
            entry[13],
            entry[14],
            entry[15],
        );

        // Name (bytes 56-127, UTF-16LE).
        let name_u16: Vec<u16> = entry[56..128]
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        let name: String = char::decode_utf16(name_u16.iter().copied())
            .map(|r| r.unwrap_or(char::REPLACEMENT_CHARACTER))
            .take_while(|&c| c != '\0')
            .collect();

        return (name, type_guid);
    }

    (String::new(), String::new())
}

fn probe_device(dev_spec: &BlockDeviceSpec) -> DiscoveredVolumeSpec {
    let dev = &dev_spec.dev_path;
    let fs_type = detect_fs_type(dev);

    let (label, uuid) = if fs_type == "ext4" {
        (read_ext4_label(dev), read_ext4_uuid(dev))
    } else {
        (String::new(), String::new())
    };

    let (gpt_name, gpt_type_guid) =
        if let (Some(parent), Some(part_num)) = (&dev_spec.parent, dev_spec.partition_number) {
            read_gpt_partition_name(dev, parent, part_num)
        } else {
            (String::new(), String::new())
        };

    DiscoveredVolumeSpec {
        dev_path: dev.clone(),
        fs_type,
        label,
        uuid,
        gpt_name,
        gpt_type_guid,
        size_bytes: dev_spec.size_bytes,
    }
}

#[async_trait]
impl Controller for DiscoveryController {
    fn name(&self) -> &'static str {
        "block.discovery"
    }

    fn inputs(&self) -> &'static [&'static str] {
        &[RES_BLOCK_DEVICE]
    }

    fn coalesce_store_events(&self) -> bool {
        true
    }

    fn outputs(&self) -> &'static [&'static str] {
        &[RES_DISCOVERED_VOLUME]
    }

    async fn reconcile(
        &self,
        _trigger: ReconcileTrigger,
    ) -> Result<ReconcileResult, ControllerError> {
        let block_devices = self.store.list(RES_BLOCK_DEVICE).await;
        let mut probed = 0;

        for entry in &block_devices {
            let Ok(spec) = serde_json::from_value::<BlockDeviceSpec>(entry.spec_json.clone())
            else {
                continue;
            };

            // Only probe partition devices and whole disks without partitions.
            // Skip whole disks that have partition children (they'll be probed individually).
            if spec.whole_disk {
                let has_partitions = block_devices.iter().any(|e| {
                    serde_json::from_value::<BlockDeviceSpec>(e.spec_json.clone())
                        .ok()
                        .and_then(|s| s.parent)
                        .as_deref()
                        == Some(&spec.name)
                });
                if has_partitions {
                    continue;
                }
            }

            let discovered = probe_device(&spec);
            let key = ResourceKey::global(RES_DISCOVERED_VOLUME, &spec.name);
            let phase = if discovered.fs_type.is_empty() {
                "unknown"
            } else {
                "ready"
            };

            if let Err(e) = self.store.put_typed(key, phase, &discovered).await {
                warn!(controller = "block.discovery", dev = %spec.dev_path, error = %e, "publish failed");
            }
            probed += 1;
        }

        debug!(controller = "block.discovery", probed, "discovery complete");
        Ok(ReconcileResult::Requeue(std::time::Duration::from_secs(30)))
    }
}
