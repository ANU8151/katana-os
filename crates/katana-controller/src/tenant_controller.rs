use async_trait::async_trait;
use std::sync::Arc;
use tracing::{info, warn};

use katana_tenant::TenantManager;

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

    fn inputs(&self) -> &'static [&'static str] {
        &["tenant-config"]
    }

    fn outputs(&self) -> &'static [&'static str] {
        &["tenant", "netns", "vxlan"]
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
                    "periodic reconcile — checking network namespaces"
                );

                // Check each tenant's netns; if missing, the reconcile() call will
                // re-create it along with the VXLAN interface.
                let missing = tenants
                    .iter()
                    .filter(|t| {
                        !std::path::Path::new(&format!("/var/run/netns/{}", t.netns_name)).exists()
                    })
                    .count();

                if missing > 0 {
                    warn!(
                        controller = "tenant",
                        missing, "netns missing for some tenants — reconciling"
                    );
                    self.tenant.reconcile().await;
                } else {
                    self.tenant.sync_bpf().await;
                }

                Ok(ReconcileResult::Requeue(std::time::Duration::from_secs(60)))
            }
            ReconcileTrigger::ResourceCreated(id) | ReconcileTrigger::ResourceUpdated(id) => {
                info!(controller = "tenant", id, "reconcile triggered by event");
                Ok(ReconcileResult::Ok)
            }
            ReconcileTrigger::ResourceDeleted(id) => {
                info!(controller = "tenant", id, "reconcile: tenant deleted");
                Ok(ReconcileResult::Ok)
            }
            ReconcileTrigger::StoreEvent(event) => {
                info!(
                    controller = "tenant",
                    kind = event.kind(),
                    name = %event.entry().key.name,
                    "store event received"
                );
                Ok(ReconcileResult::Ok)
            }
        }
    }
}
