use async_trait::async_trait;
use std::sync::Arc;
use tracing::info;

use ironkata_runtime::RuntimeManager;

use crate::{Controller, ControllerError, ReconcileResult, ReconcileTrigger};

pub struct WorkloadController {
    runtime: Arc<RuntimeManager>,
}

impl WorkloadController {
    pub fn new(runtime: Arc<RuntimeManager>) -> Self {
        Self { runtime }
    }
}

#[async_trait]
impl Controller for WorkloadController {
    fn name(&self) -> &'static str {
        "workload"
    }

    async fn reconcile(
        &self,
        trigger: ReconcileTrigger,
    ) -> Result<ReconcileResult, ControllerError> {
        match trigger {
            ReconcileTrigger::Periodic => {
                let workloads = self.runtime.list_workloads(None).await;
                info!(
                    controller = "workload",
                    count = workloads.len(),
                    "reconcile: listed workloads"
                );
            }
            ReconcileTrigger::ResourceCreated(id) | ReconcileTrigger::ResourceUpdated(id) => {
                info!(controller = "workload", id, "reconcile triggered");
            }
            ReconcileTrigger::ResourceDeleted(id) => {
                info!(controller = "workload", id, "reconcile: workload deleted");
            }
        }
        Ok(ReconcileResult::Ok)
    }
}
