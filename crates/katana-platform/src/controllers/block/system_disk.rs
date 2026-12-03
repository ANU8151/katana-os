//! SystemDiskController — detects STATE and EPHEMERAL partitions.
//!
//! Watches `DiscoveredVolume` resources and identifies system partitions:
//!   1. Kernel cmdline `katana.state=<dev>`
//!   2. ext4 label `KATANA_STATE`
//!   3. GPT partition named `KATANA_STATE`
//!   4. Virtio blank-disk fallback (QEMU only)
//!
//! Publishes `SystemDisk/state` and, when present, `SystemDisk/ephemeral`.

use async_trait::async_trait;
use std::sync::Arc;
use tracing::{debug, info, warn};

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

    async fn publish(&self, name: &str, dev_path: String, method: &str) {
        let spec = SystemDiskSpec {
            dev_path,
            discovery_method: method.into(),
        };
        if let Err(e) = self
            .store
            .put_typed(ResourceKey::global(RES_SYSTEM_DISK, name), "ready", &spec)
            .await
        {
            warn!(controller = "block.system_disk", partition = name, error = %e, "failed to publish system partition");
        }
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

    fn coalesce_store_events(&self) -> bool {
        true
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
            self.publish("state", dev, "cmdline").await;
        }

        // 2-3. Search discovered volumes.
        let volumes = self.store.list(RES_DISCOVERED_VOLUME).await;
        let mut virtio_fallback: Option<String> = None;
        let mut state_found = self
            .store
            .get(&ResourceKey::global(RES_SYSTEM_DISK, "state"))
            .await
            .is_some();

        for entry in &volumes {
            let Ok(vol) = serde_json::from_value::<DiscoveredVolumeSpec>(entry.spec_json.clone())
            else {
                continue;
            };

            // 2. ext4 label match.
            if !state_found && vol.label == "KATANA_STATE" {
                info!(controller = "block.system_disk", dev = %vol.dev_path, method = "label", "STATE device");
                self.publish("state", vol.dev_path.clone(), "label").await;
                state_found = true;
            }

            // 3. GPT partition name match.
            if !state_found && vol.gpt_name == "KATANA_STATE" {
                info!(controller = "block.system_disk", dev = %vol.dev_path, method = "gpt", "STATE device");
                self.publish("state", vol.dev_path.clone(), "gpt").await;
                state_found = true;
            }

            if vol.label == "KATANA_EPHEMERAL" || vol.gpt_name == "KATANA_EPHEMERAL" {
                let method = if vol.label == "KATANA_EPHEMERAL" {
                    "label"
                } else {
                    "gpt"
                };
                info!(controller = "block.system_disk", dev = %vol.dev_path, method, "EPHEMERAL device");
                self.publish("ephemeral", vol.dev_path.clone(), method)
                    .await;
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
        if !state_found {
            if let Some(dev) = virtio_fallback {
                info!(controller = "block.system_disk", dev = %dev, method = "virtio-fallback", "STATE device");
                self.publish("state", dev, "virtio-fallback").await;
                state_found = true;
            }
        }

        if !state_found {
            debug!(
                controller = "block.system_disk",
                "no STATE device found yet"
            );
        }
        Ok(ReconcileResult::Requeue(std::time::Duration::from_secs(
            if state_found { 60 } else { 10 },
        )))
    }
}
