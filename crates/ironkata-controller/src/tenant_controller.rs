use async_trait::async_trait;
use std::sync::Arc;
use tracing::info;

use ironkata_tenant::TenantManager;

use crate::{Controller, ControllerError, ReconcileResult, ReconcileTrigger};

pub struct TenantController {
    tenant: Arc<TenantManager>,
}

impl TenantController {
    pub fn new(tenant: Arc<TenantManager>) -> Self {
        Self { tenant }
    }
}

#[async_trait]
impl Controller for TenantController {
    fn name(&self) -> &'static str {
        "tenant"
    }

    async fn reconcile(
        &self,
        trigger: ReconcileTrigger,
    ) -> Result<ReconcileResult, ControllerError> {
        match trigger {
            ReconcileTrigger::Periodic => {
                let tenants = self.tenant.list().await;
                info!(
                    controller = "tenant",
                    count = tenants.len(),
                    "reconcile: listed tenants"
                );
            }
            ReconcileTrigger::ResourceCreated(id) | ReconcileTrigger::ResourceUpdated(id) => {
                info!(controller = "tenant", id, "reconcile triggered");
            }
            ReconcileTrigger::ResourceDeleted(id) => {
                info!(controller = "tenant", id, "reconcile: tenant deleted");
            }
        }
        Ok(ReconcileResult::Ok)
    }
}
