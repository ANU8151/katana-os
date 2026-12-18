use async_trait::async_trait;
use std::sync::Arc;
use tracing::{info, warn};

use katana_storage::{StorageManager, VolumeState};

use crate::{Controller, ControllerError, ReconcileResult, ReconcileTrigger};

pub struct VolumeController {
    storage: Arc<StorageManager>,
}

impl VolumeController {
    pub fn new(storage: Arc<StorageManager>) -> Self {
        Self { storage }
    }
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
                        VolumeState::Attached | VolumeState::Opened => {
                            if matches!(vol.has_active_device(), Ok(false)) {
                                warn!(
                                    controller = "volume",
                                    vol_id = %vol.id,
                                    name = %vol.name,
                                    "volume block device missing — marking detached"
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
