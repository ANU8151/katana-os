//! EndpointController — manages API endpoints for peer communication.
//!
//! For each known member, publishes an `Endpoint` resource with their
//! gRPC address and health status (TCP probe).

use async_trait::async_trait;
use std::sync::Arc;
use tracing::debug;

use katana_controller::{
    Controller, ControllerError, ReconcileResult, ReconcileTrigger, ResourceKey, ResourceStore,
};

use super::{EndpointSpec, MemberSpec, RES_ENDPOINT, RES_MEMBER};

const GRPC_PORT: u16 = 50051;

pub struct EndpointController {
    store: Arc<ResourceStore>,
}

impl EndpointController {
    pub fn new(store: Arc<ResourceStore>) -> Self {
        Self { store }
    }
}

fn probe_endpoint(addr: &str, port: u16) -> bool {
    use std::net::{TcpStream, ToSocketAddrs};
    let target = format!("{addr}:{port}");
    target
        .to_socket_addrs()
        .ok()
        .and_then(|mut addrs| addrs.next())
        .map(|sa| TcpStream::connect_timeout(&sa, std::time::Duration::from_secs(2)).is_ok())
        .unwrap_or(false)
}

#[async_trait]
impl Controller for EndpointController {
    fn name(&self) -> &'static str {
        "cluster.endpoint"
    }

    fn inputs(&self) -> &'static [&'static str] {
        &[RES_MEMBER]
    }

    fn outputs(&self) -> &'static [&'static str] {
        &[RES_ENDPOINT]
    }

    async fn reconcile(
        &self,
        _trigger: ReconcileTrigger,
    ) -> Result<ReconcileResult, ControllerError> {
        let members = self.store.list(RES_MEMBER).await;
        let mut endpoint_count = 0u32;

        for entry in &members {
            let Ok(member) = serde_json::from_value::<MemberSpec>(entry.spec_json.clone()) else {
                continue;
            };

            // Use the first address as the gRPC endpoint.
            let Some(addr) = member.addresses.first() else {
                continue;
            };

            let grpc_endpoint = format!("{addr}:{GRPC_PORT}");
            let healthy = member.online && probe_endpoint(addr, GRPC_PORT);

            let spec = EndpointSpec {
                node_id: member.node_id.clone(),
                grpc_endpoint,
                healthy,
            };

            let _ = self
                .store
                .put_typed(
                    ResourceKey::global(RES_ENDPOINT, &member.node_id),
                    if healthy { "healthy" } else { "unhealthy" },
                    &spec,
                )
                .await;

            endpoint_count += 1;
        }

        debug!(
            controller = "cluster.endpoint",
            endpoints = endpoint_count,
            "endpoints updated"
        );

        Ok(ReconcileResult::Requeue(std::time::Duration::from_secs(30)))
    }
}
