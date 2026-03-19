use async_trait::async_trait;
use std::sync::Arc;
use tracing::{info, warn};

use ironkata_storage::{StorageManager, VolumeState};

use crate::{Controller, ControllerError, ReconcileResult, ReconcileTrigger};

pub struct VolumeController {
    storage: Arc<StorageManager>,
}

impl VolumeController {
    pub fn new(storage: Arc<StorageManager>) -> Self {
        Self { storage }
    }
}

/// Returns true if `path` is listed as a mount point in /proc/mounts.
fn is_mounted(path: &str) -> bool {
    let Ok(contents) = std::fs::read_to_string("/proc/mounts") else {
        return false;
    };
    contents.lines().any(|line| {
        line.split_whitespace()
            .nth(1)
            .is_some_and(|mp| mp == path)
    })
}

#[async_trait]
impl Controller for VolumeController {
    fn name(&self) -> &'static str {
        "volume"
    }

    fn inputs(&self) -> &'static [&'static str] {
        &["volume-config", "tenant"]
    }

    fn outputs(&self) -> &'static [&'static str] {
        &["volume", "dm-crypt-device", "mount"]
    }

    async fn reconcile(
        &self,
        trigger: ReconcileTrigger,
    ) -> Result<ReconcileResult, ControllerError> {
        match trigger {
            ReconcileTrigger::Periodic => {
                let volumes = self.storage.list_all_volumes().await;
                info!(
                    controller = "volume",
                    count = volumes.len(),
                    "periodic reconcile — checking device presence"
                );

                for vol in &volumes {
                    match vol.state {
                        VolumeState::Attached => {
                            // Verify the mount point is present in /proc/mounts.
                            let mounted = vol
                                .mount_path
                                .as_ref()
                                .map(|p| is_mounted(&p.to_string_lossy()))
                                .unwrap_or(false);

                            if !mounted {
                                warn!(
                                    controller = "volume",
                                    vol_id = %vol.id,
                                    name = %vol.name,
                                    "attached volume not mounted — marking detached"
                                );
                                self.storage.mark_volume_detached(&vol.id).await;
                            }
                        }
                        VolumeState::Opened => {
                            // Verify the dm-crypt device node exists.
                            let exists = vol
                                .dm_name
                                .as_ref()
                                .map(|n| {
                                    std::path::Path::new(&format!("/dev/mapper/{n}")).exists()
                                })
                                .unwrap_or(false);

                            if !exists {
                                warn!(
                                    controller = "volume",
                                    vol_id = %vol.id,
                                    name = %vol.name,
                                    "dm device missing for opened volume — marking detached"
                                );
                                self.storage.mark_volume_detached(&vol.id).await;
                            }
                        }
                        _ => {}
                    }
                }

                Ok(ReconcileResult::Requeue(std::time::Duration::from_secs(30)))
            }
            ReconcileTrigger::ResourceCreated(id) | ReconcileTrigger::ResourceUpdated(id) => {
                info!(controller = "volume", id, "reconcile triggered by event");
                Ok(ReconcileResult::Ok)
            }
            ReconcileTrigger::ResourceDeleted(id) => {
                info!(controller = "volume", id, "reconcile: volume deleted");
                Ok(ReconcileResult::Ok)
            }
            ReconcileTrigger::StoreEvent(event) => {
                info!(
                    controller = "volume",
                    kind = event.kind(),
                    name = %event.entry().key.name,
                    "store event received"
                );
                Ok(ReconcileResult::Ok)
            }
        }
    }
}
