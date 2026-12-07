//! MemberController — tracks cluster members from affiliate data.
//!
//! Converts `Affiliate` resources into `Member` resources, adding
//! online/offline status. Currently all local affiliates are considered
//! online; remote affiliates will use generation-based staleness checks.

use async_trait::async_trait;
use std::sync::Arc;
use tracing::debug;

use katana_controller::{
    Controller, ControllerError, ReconcileResult, ReconcileTrigger, ResourceKey, ResourceStore,
};

use super::{AffiliateSpec, MemberSpec, RES_AFFILIATE, RES_MEMBER};

pub struct MemberController {
    store: Arc<ResourceStore>,
}

impl MemberController {
    pub fn new(store: Arc<ResourceStore>) -> Self {
        Self { store }
    }
}

#[async_trait]
impl Controller for MemberController {
    fn name(&self) -> &'static str {
        "cluster.member"
    }

    fn inputs(&self) -> &'static [&'static str] {
        &[RES_AFFILIATE]
    }

    fn outputs(&self) -> &'static [&'static str] {
        &[RES_MEMBER]
    }

    async fn reconcile(
        &self,
        _trigger: ReconcileTrigger,
    ) -> Result<ReconcileResult, ControllerError> {
        let affiliates = self.store.list(RES_AFFILIATE).await;
        let now = chrono::Utc::now().to_rfc3339();

        for entry in &affiliates {
            let Ok(affiliate) = serde_json::from_value::<AffiliateSpec>(entry.spec_json.clone())
            else {
                continue;
            };

            // Local affiliates are always online; remote staleness would be
            // determined by a discovery protocol updating the generation.
            let online = !affiliate.addresses.is_empty();

            let member = MemberSpec {
                node_id: affiliate.node_id.clone(),
                hostname: affiliate.hostname,
                addresses: affiliate.addresses,
                os_version: affiliate.os_version,
                machine_type: affiliate.machine_type,
                last_seen: now.clone(),
                online,
            };

            let _ = self
                .store
                .put_typed(
                    ResourceKey::global(RES_MEMBER, &affiliate.node_id),
                    if online { "online" } else { "offline" },
                    &member,
                )
                .await;
        }

        debug!(
            controller = "cluster.member",
            count = affiliates.len(),
            "members updated"
        );

        Ok(ReconcileResult::Requeue(std::time::Duration::from_secs(30)))
    }
}
