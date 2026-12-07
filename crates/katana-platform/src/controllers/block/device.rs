//! DeviceController — enumerates block devices from `/sys/block/`.
//!
//! Publishes a `BlockDevice` resource for each non-virtual block device and
//! its partitions. Re-scans every reconcile cycle (30s by default).

use async_trait::async_trait;
use std::sync::Arc;
use tracing::{debug, info, warn};

use katana_controller::{
    Controller, ControllerError, ReconcileResult, ReconcileTrigger, ResourceKey, ResourceStore,
};

use super::{BlockDeviceSpec, RES_BLOCK_DEVICE};

pub struct DeviceController {
    store: Arc<ResourceStore>,
}

impl DeviceController {
    pub fn new(store: Arc<ResourceStore>) -> Self {
        Self { store }
    }
}

/// Skip virtual/pseudo device classes.
fn is_virtual(name: &str) -> bool {
    name.starts_with("loop")
        || name.starts_with("ram")
        || name.starts_with("sr")
        || name.starts_with("zram")
        || name.starts_with("fd")
        || name.starts_with("dm-")
        || name.starts_with("nbd")
        || name.starts_with("md")
}

fn read_sysfs(path: &str) -> String {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .trim()
        .to_string()
}

fn detect_bus_type(disk_name: &str) -> String {
    if disk_name.starts_with("vd") {
        "virtio".into()
    } else if disk_name.starts_with("nvme") {
        "nvme".into()
    } else if disk_name.starts_with("sd") {
        // Could be SCSI, SATA, or USB — check removable flag.
        let removable = read_sysfs(&format!("/sys/block/{disk_name}/removable"));
        if removable == "1" {
            "usb".into()
        } else {
            "scsi".into()
        }
    } else if disk_name.starts_with("mmcblk") {
        "mmc".into()
    } else {
        "unknown".into()
    }
}

fn scan_devices() -> Vec<BlockDeviceSpec> {
    let mut devices = Vec::new();

    let Ok(block_dir) = std::fs::read_dir("/sys/block") else {
        warn!("cannot read /sys/block");
        return devices;
    };

    for entry in block_dir.flatten() {
        let disk_name = entry.file_name().to_string_lossy().to_string();
        if is_virtual(&disk_name) {
            continue;
        }

        let sys_path = format!("/sys/block/{disk_name}");
        let size_sectors: u64 = read_sysfs(&format!("{sys_path}/size")).parse().unwrap_or(0);
        let size_bytes = size_sectors * 512;

        if size_bytes == 0 {
            continue;
        }

        let model = read_sysfs(&format!("{sys_path}/device/model"));
        let ro = read_sysfs(&format!("{sys_path}/ro")) == "1";
        let bus_type = detect_bus_type(&disk_name);

        // Whole disk.
        devices.push(BlockDeviceSpec {
            dev_path: format!("/dev/{disk_name}"),
            name: disk_name.clone(),
            size_bytes,
            model: model.clone(),
            whole_disk: true,
            parent: None,
            partition_number: None,
            bus_type: bus_type.clone(),
            read_only: ro,
        });

        // Partitions: subdirs whose name starts with the disk name.
        if let Ok(sub_entries) = std::fs::read_dir(&sys_path) {
            let mut parts: Vec<_> = sub_entries
                .flatten()
                .filter(|e| {
                    let n = e.file_name().to_string_lossy().to_string();
                    n.starts_with(&disk_name) && e.path().is_dir()
                })
                .collect();
            parts.sort_by_key(|e| e.file_name());

            for part_entry in parts {
                let part_name = part_entry.file_name().to_string_lossy().to_string();
                let part_size: u64 = read_sysfs(&format!("{sys_path}/{part_name}/size"))
                    .parse()
                    .unwrap_or(0);
                let part_num: u32 = part_name
                    .trim_start_matches(&disk_name)
                    .trim_start_matches('p')
                    .parse()
                    .unwrap_or(0);

                devices.push(BlockDeviceSpec {
                    dev_path: format!("/dev/{part_name}"),
                    name: part_name,
                    size_bytes: part_size * 512,
                    model: model.clone(),
                    whole_disk: false,
                    parent: Some(disk_name.clone()),
                    partition_number: Some(part_num),
                    bus_type: bus_type.clone(),
                    read_only: ro,
                });
            }
        }
    }

    devices
}

#[async_trait]
impl Controller for DeviceController {
    fn name(&self) -> &'static str {
        "block.device"
    }

    fn outputs(&self) -> &'static [&'static str] {
        &[RES_BLOCK_DEVICE]
    }

    async fn reconcile(
        &self,
        _trigger: ReconcileTrigger,
    ) -> Result<ReconcileResult, ControllerError> {
        let devices = scan_devices();
        debug!(
            controller = "block.device",
            count = devices.len(),
            "scan complete"
        );

        // Track which devices we published this cycle.
        let mut seen_keys = std::collections::HashSet::new();

        for dev in &devices {
            let key = ResourceKey::global(RES_BLOCK_DEVICE, &dev.name);
            seen_keys.insert(key.clone());
            if let Err(e) = self.store.put_typed(key, "ready", dev).await {
                warn!(controller = "block.device", dev = %dev.dev_path, error = %e, "failed to publish");
            }
        }

        // Remove stale entries (devices that disappeared).
        let existing = self.store.list(RES_BLOCK_DEVICE).await;
        for entry in existing {
            if !seen_keys.contains(&entry.key) {
                info!(controller = "block.device", name = %entry.key.name, "device removed");
                self.store.delete(&entry.key).await;
            }
        }

        Ok(ReconcileResult::Requeue(std::time::Duration::from_secs(30)))
    }
}
