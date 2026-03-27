//! SystemDiskController — detects the STATE partition.
//!
//! Watches `DiscoveredVolume` resources and identifies the system STATE
//! partition using the same resolution order as Talos:
//!   1. Kernel cmdline `katana.state=<dev>`
//!   2. ext4 label `KATANA_STATE`
//!   3. GPT partition named `KATANA_STATE`
//!   4. Virtio blank-disk fallback (QEMU only)
//!
//! Publishes a single `SystemDisk` resource.

use async_trait::async_trait;
use std::sync::Arc;
use tracing::{debug, info};

use katana_controller::{
    Controller, ControllerError, ReconcileResult, ReconcileTrigger, ResourceKey, ResourceStore,
};

use super::{DiscoveredVolumeSpec, SystemDiskSpec, RES_DISCOVERED_VOLUME, RES_SYSTEM_DISK};

pub struct SystemDiskController {
    store: Arc<ResourceStore>,
}

impl SystemDiskController {
    pub fn new(store: Arc<ResourceStore>) -> Self {
        Self { store }
    }
}

fn cmdline_state_device() -> Option<String> {
    let cmdline = std::fs::read_to_string("/proc/cmdline").ok()?;
    cmdline
        .split_whitespace()
        .find_map(|t| t.strip_prefix("katana.state=").map(String::from))
        .filter(|dev| std::path::Path::new(dev).exists())
}

#[async_trait]
impl Controller for SystemDiskController {
    fn name(&self) -> &'static str {
        "block.system_disk"
    }

    fn inputs(&self) -> &'static [&'static str] {
        &[RES_DISCOVERED_VOLUME]
    }

    fn outputs(&self) -> &'static [&'static str] {
        &[RES_SYSTEM_DISK]
    }

    async fn reconcile(
        &self,
        _trigger: ReconcileTrigger,
    ) -> Result<ReconcileResult, ControllerError> {
        // 1. Kernel cmdline override.
        if let Some(dev) = cmdline_state_device() {
            info!(controller = "block.system_disk", dev = %dev, method = "cmdline", "STATE device");
            let spec = SystemDiskSpec {
                dev_path: dev,
                discovery_method: "cmdline".into(),
            };
            let _ = self
                .store
                .put_typed(
                    ResourceKey::global(RES_SYSTEM_DISK, "state"),
                    "ready",
                    &spec,
                )
                .await;
            return Ok(ReconcileResult::Requeue(std::time::Duration::from_secs(60)));
        }

        // 2-3. Search discovered volumes.
        let volumes = self.store.list(RES_DISCOVERED_VOLUME).await;
        let mut virtio_fallback: Option<String> = None;

        for entry in &volumes {
            let Ok(vol) = serde_json::from_value::<DiscoveredVolumeSpec>(entry.spec_json.clone())
            else {
                continue;
            };

            // 2. ext4 label match.
            if vol.label == "KATANA_STATE" {
                info!(controller = "block.system_disk", dev = %vol.dev_path, method = "label", "STATE device");
                let spec = SystemDiskSpec {
                    dev_path: vol.dev_path,
                    discovery_method: "label".into(),
                };
                let _ = self
                    .store
                    .put_typed(
                        ResourceKey::global(RES_SYSTEM_DISK, "state"),
                        "ready",
                        &spec,
                    )
                    .await;
                return Ok(ReconcileResult::Requeue(std::time::Duration::from_secs(60)));
            }

            // 3. GPT partition name match.
            if vol.gpt_name == "KATANA_STATE" {
                info!(controller = "block.system_disk", dev = %vol.dev_path, method = "gpt", "STATE device");
                let spec = SystemDiskSpec {
                    dev_path: vol.dev_path,
                    discovery_method: "gpt".into(),
                };
                let _ = self
                    .store
                    .put_typed(
                        ResourceKey::global(RES_SYSTEM_DISK, "state"),
                        "ready",
                        &spec,
                    )
                    .await;
                return Ok(ReconcileResult::Requeue(std::time::Duration::from_secs(60)));
            }

            // 4. Track first virtio whole disk for fallback.
            if virtio_fallback.is_none()
                && vol.dev_path.starts_with("/dev/vd")
                && !vol
                    .dev_path
                    .chars()
                    .last()
                    .is_some_and(|c| c.is_ascii_digit())
            {
                virtio_fallback = Some(vol.dev_path.clone());
            }
        }

        // 4. Virtio fallback (QEMU only).
        if let Some(dev) = virtio_fallback {
            info!(controller = "block.system_disk", dev = %dev, method = "virtio-fallback", "STATE device");
            let spec = SystemDiskSpec {
                dev_path: dev,
                discovery_method: "virtio-fallback".into(),
            };
            let _ = self
                .store
                .put_typed(
                    ResourceKey::global(RES_SYSTEM_DISK, "state"),
                    "ready",
                    &spec,
                )
                .await;
            return Ok(ReconcileResult::Requeue(std::time::Duration::from_secs(60)));
        }

        debug!(
            controller = "block.system_disk",
            "no STATE device found yet"
        );
        Ok(ReconcileResult::Requeue(std::time::Duration::from_secs(10)))
    }
}
