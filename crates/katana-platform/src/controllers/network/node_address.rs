//! NodeAddressController — publishes the node's primary addresses as a resource.
//!
//! Scans `LinkStatus` resources and selects the primary non-loopback addresses.
//! Other controllers (e.g. PKI, API) use this to know the node's IP.

use async_trait::async_trait;
use std::sync::Arc;
use tracing::{debug, warn};

use katana_controller::{
    Controller, ControllerError, ReconcileResult, ReconcileTrigger, ResourceKey, ResourceStore,
};

use super::{LinkStatusSpec, NodeAddressSpec, RES_LINK_STATUS, RES_NODE_ADDRESS};

pub struct NodeAddressController {
    store: Arc<ResourceStore>,
}

impl NodeAddressController {
    pub fn new(store: Arc<ResourceStore>) -> Self {
        Self { store }
    }
}

fn get_hostname() -> String {
    std::fs::read_to_string("/etc/hostname")
        .unwrap_or_default()
        .trim()
        .to_string()
}

#[async_trait]
impl Controller for NodeAddressController {
    fn name(&self) -> &'static str {
        "network.node_address"
    }

    fn inputs(&self) -> &'static [&'static str] {
        &[RES_LINK_STATUS]
    }

    fn outputs(&self) -> &'static [&'static str] {
        &[RES_NODE_ADDRESS]
    }

    async fn reconcile(
        &self,
        _trigger: ReconcileTrigger,
    ) -> Result<ReconcileResult, ControllerError> {
        let links = self.store.list(RES_LINK_STATUS).await;
        let mut all_addresses = Vec::new();

        for entry in &links {
            let Ok(link) = serde_json::from_value::<LinkStatusSpec>(entry.spec_json.clone()) else {
                continue;
            };
            // Skip loopback.
            if link.name == "lo" {
                continue;
            }
            for addr in &link.addresses {
                // Skip link-local (169.254.x.x).
                if addr.starts_with("169.254.") {
                    continue;
                }
                all_addresses.push(addr.clone());
            }
        }

        let hostname = get_hostname();

        debug!(
            controller = "network.node_address",
            addresses = ?all_addresses,
            hostname = %hostname,
            "node addresses collected"
        );

        let spec = NodeAddressSpec {
            addresses: all_addresses,
            hostname,
        };

        if let Err(e) = self
            .store
            .put_typed(
                ResourceKey::global(RES_NODE_ADDRESS, "current"),
                "ready",
                &spec,
            )
            .await
        {
            warn!(controller = "network.node_address", error = %e, "publish failed");
        }

        Ok(ReconcileResult::Requeue(std::time::Duration::from_secs(30)))
    }
}
