use async_trait::async_trait;
use std::sync::Arc;
use tracing::info;

use ironkata_storage::StorageManager;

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

    async fn reconcile(
        &self,
        trigger: ReconcileTrigger,
    ) -> Result<ReconcileResult, ControllerError> {
        match trigger {
            ReconcileTrigger::Periodic => {
                // list_volumes requires a tenant_id; empty string lists all
                let _ = &self.storage;
                info!(controller = "volume", "reconcile: periodic volume check");
            }
            ReconcileTrigger::ResourceCreated(id) | ReconcileTrigger::ResourceUpdated(id) => {
                info!(controller = "volume", id, "reconcile triggered");
            }
            ReconcileTrigger::ResourceDeleted(id) => {
                info!(controller = "volume", id, "reconcile: volume deleted");
            }
        }
        Ok(ReconcileResult::Ok)
    }
}
