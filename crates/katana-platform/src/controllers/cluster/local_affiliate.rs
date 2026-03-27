//! LocalAffiliateController — publishes this node as a cluster affiliate.
//!
//! Aggregates node identity, addresses, version, and machine type into
//! an `Affiliate` resource that peer nodes can discover.

use async_trait::async_trait;
use std::sync::Arc;
use tracing::debug;

use katana_controller::{
    Controller, ControllerError, ReconcileResult, ReconcileTrigger, ResourceKey, ResourceStore,
};

use super::{AffiliateSpec, NodeIdentitySpec, RES_AFFILIATE, RES_NODE_IDENTITY};
use crate::controllers::hardware::{SmbiosSpec, RES_SMBIOS};
use crate::controllers::network::{NodeAddressSpec, RES_NODE_ADDRESS};
use crate::controllers::runtime::{MachineStatusSpec, RES_MACHINE_STATUS};

pub struct LocalAffiliateController {
    store: Arc<ResourceStore>,
}

impl LocalAffiliateController {
    pub fn new(store: Arc<ResourceStore>) -> Self {
        Self { store }
    }
}

#[async_trait]
impl Controller for LocalAffiliateController {
    fn name(&self) -> &'static str {
        "cluster.local_affiliate"
    }

    fn inputs(&self) -> &'static [&'static str] {
        &[
            RES_NODE_IDENTITY,
            RES_NODE_ADDRESS,
            RES_MACHINE_STATUS,
            RES_SMBIOS,
        ]
    }

    fn outputs(&self) -> &'static [&'static str] {
        &[RES_AFFILIATE]
    }

    async fn reconcile(
        &self,
        _trigger: ReconcileTrigger,
    ) -> Result<ReconcileResult, ControllerError> {
        let identity = self
            .store
            .get_typed::<NodeIdentitySpec>(&ResourceKey::global(RES_NODE_IDENTITY, "current"))
            .await;

        let node_id = identity
            .as_ref()
            .map(|i| i.node_id.clone())
            .unwrap_or_else(|| "unknown".to_string());

        let node_addr = self
            .store
            .get_typed::<NodeAddressSpec>(&ResourceKey::global(RES_NODE_ADDRESS, "current"))
            .await;

        let hostname = node_addr
            .as_ref()
            .map(|a| a.hostname.clone())
            .unwrap_or_default();
        let addresses = node_addr
            .as_ref()
            .map(|a| a.addresses.clone())
            .unwrap_or_default();

        let status = self
            .store
            .get_typed::<MachineStatusSpec>(&ResourceKey::global(RES_MACHINE_STATUS, "current"))
            .await;

        let os_version = status
            .as_ref()
            .map(|s| s.version.clone())
            .unwrap_or_default();
        let kvm_available = status.as_ref().map(|s| s.kvm_available).unwrap_or(false);

        let smbios = self
            .store
            .get_typed::<SmbiosSpec>(&ResourceKey::global(RES_SMBIOS, "system"))
            .await;

        let machine_type = smbios
            .map(|s| format!("{} {}", s.manufacturer, s.product_name))
            .unwrap_or_else(|| "unknown".to_string());

        let spec = AffiliateSpec {
            node_id: node_id.clone(),
            hostname,
            addresses,
            os_version,
            machine_type,
            kvm_available,
        };

        debug!(
            controller = "cluster.local_affiliate",
            node_id = %node_id,
            "local affiliate published"
        );

        let _ = self
            .store
            .put_typed(ResourceKey::global(RES_AFFILIATE, &node_id), "ready", &spec)
            .await;

        Ok(ReconcileResult::Requeue(std::time::Duration::from_secs(30)))
    }
}
