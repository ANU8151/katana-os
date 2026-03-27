//! ConfigController — reads cluster configuration from MachineConfig.

use async_trait::async_trait;
use std::sync::Arc;
use tracing::debug;

use katana_common::machine_config::MachineSpec;
use katana_controller::{
    Controller, ControllerError, ReconcileResult, ReconcileTrigger, ResourceKey, ResourceStore,
};

use super::{ClusterConfigSpec, RES_CLUSTER_CONFIG};

pub struct ConfigController {
    store: Arc<ResourceStore>,
}

impl ConfigController {
    pub fn new(store: Arc<ResourceStore>) -> Self {
        Self { store }
    }
}

/// Derive a stable cluster ID from the cluster name.
fn cluster_id_from_name(name: &str) -> String {
    // Simple FNV-1a hash for a deterministic short ID.
    let mut hash: u64 = 0xcbf29ce484222325;
    for byte in name.as_bytes() {
        hash ^= *byte as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("{hash:016x}")
}

#[async_trait]
impl Controller for ConfigController {
    fn name(&self) -> &'static str {
        "cluster.config"
    }

    fn inputs(&self) -> &'static [&'static str] {
        &["MachineConfig"]
    }

    fn outputs(&self) -> &'static [&'static str] {
        &[RES_CLUSTER_CONFIG]
    }

    async fn reconcile(
        &self,
        _trigger: ReconcileTrigger,
    ) -> Result<ReconcileResult, ControllerError> {
        let key = ResourceKey::global("MachineConfig", "current");
        let machine_spec = self.store.get_typed::<MachineSpec>(&key).await;

        let cluster_name = machine_spec
            .as_ref()
            .and_then(|s| s.cluster.name.clone())
            .unwrap_or_else(|| "default".to_string());

        let endpoint = machine_spec
            .as_ref()
            .and_then(|s| s.cluster.endpoint.clone())
            .unwrap_or_default();

        let cluster_id = cluster_id_from_name(&cluster_name);

        let spec = ClusterConfigSpec {
            cluster_name: cluster_name.clone(),
            cluster_id,
            endpoint,
            discovery_enabled: machine_spec.is_some(),
        };

        debug!(
            controller = "cluster.config",
            cluster = %cluster_name,
            "cluster config"
        );

        let _ = self
            .store
            .put_typed(
                ResourceKey::global(RES_CLUSTER_CONFIG, "current"),
                "ready",
                &spec,
            )
            .await;

        Ok(ReconcileResult::Requeue(std::time::Duration::from_secs(60)))
    }
}
