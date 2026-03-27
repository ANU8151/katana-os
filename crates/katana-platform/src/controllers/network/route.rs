//! RouteController — manages static routes from MachineConfig.

use async_trait::async_trait;
use std::sync::Arc;
use tracing::{info, warn};

use katana_common::machine_config::MachineSpec;
use katana_controller::{
    Controller, ControllerError, ReconcileResult, ReconcileTrigger, ResourceKey, ResourceStore,
};

use super::{RouteStatusSpec, RES_ROUTE_STATUS};

pub struct RouteController {
    store: Arc<ResourceStore>,
}

impl RouteController {
    pub fn new(store: Arc<ResourceStore>) -> Self {
        Self { store }
    }
}

fn add_route(dest: &str, gateway: &str, iface: &str, metric: u32) -> bool {
    let status = std::process::Command::new("ip")
        .args([
            "route",
            "replace",
            dest,
            "via",
            gateway,
            "dev",
            iface,
            "metric",
            &metric.to_string(),
        ])
        .status();
    matches!(status, Ok(s) if s.success())
}

#[async_trait]
impl Controller for RouteController {
    fn name(&self) -> &'static str {
        "network.route"
    }

    fn inputs(&self) -> &'static [&'static str] {
        &["MachineConfig"]
    }

    fn outputs(&self) -> &'static [&'static str] {
        &[RES_ROUTE_STATUS]
    }

    async fn reconcile(
        &self,
        _trigger: ReconcileTrigger,
    ) -> Result<ReconcileResult, ControllerError> {
        let key = ResourceKey::global("MachineConfig", "current");
        let Some(spec) = self.store.get_typed::<MachineSpec>(&key).await else {
            return Ok(ReconcileResult::Requeue(std::time::Duration::from_secs(60)));
        };

        for iface_cfg in &spec.network.interfaces {
            for route in &iface_cfg.routes {
                let metric = route.metric.unwrap_or(100);
                let applied = add_route(&route.network, &route.gateway, &iface_cfg.name, metric);

                if applied {
                    info!(
                        dest = %route.network,
                        gw = %route.gateway,
                        iface = %iface_cfg.name,
                        "route applied"
                    );
                } else {
                    warn!(
                        dest = %route.network,
                        gw = %route.gateway,
                        iface = %iface_cfg.name,
                        "route apply failed"
                    );
                }

                let status = RouteStatusSpec {
                    destination: route.network.clone(),
                    gateway: route.gateway.clone(),
                    interface: iface_cfg.name.clone(),
                    metric,
                    applied,
                };
                let name = format!("{}-{}", iface_cfg.name, route.network.replace('/', "_"));
                let _ = self
                    .store
                    .put_typed(
                        ResourceKey::global(RES_ROUTE_STATUS, &name),
                        if applied { "ready" } else { "error" },
                        &status,
                    )
                    .await;
            }
        }

        Ok(ReconcileResult::Requeue(std::time::Duration::from_secs(60)))
    }
}
