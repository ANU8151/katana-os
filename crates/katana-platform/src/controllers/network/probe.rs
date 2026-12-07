//! ProbeController — network connectivity health checks.
//!
//! Periodically probes configured targets via TCP connect to verify
//! network connectivity. Publishes `ProbeStatus` resources.

use async_trait::async_trait;
use std::sync::Arc;
use std::time::Instant;
use tracing::{debug, warn};

use katana_controller::{
    Controller, ControllerError, ReconcileResult, ReconcileTrigger, ResourceKey, ResourceStore,
};

use super::{ProbeStatusSpec, RES_PROBE_STATUS};

/// Default probe targets for basic connectivity checks.
const DEFAULT_PROBES: &[(&str, &str)] = &[
    ("dns-google", "8.8.8.8:53"),
    ("dns-cloudflare", "1.1.1.1:53"),
];

pub struct ProbeController {
    store: Arc<ResourceStore>,
}

impl ProbeController {
    pub fn new(store: Arc<ResourceStore>) -> Self {
        Self { store }
    }
}

fn tcp_probe(target: &str) -> (bool, Option<u64>, Option<String>) {
    use std::net::{TcpStream, ToSocketAddrs};
    use std::time::Duration;

    let addrs: Vec<_> = match target.to_socket_addrs() {
        Ok(a) => a.collect(),
        Err(e) => return (false, None, Some(format!("resolve: {e}"))),
    };

    let Some(addr) = addrs.first() else {
        return (false, None, Some("no addresses resolved".into()));
    };

    let start = Instant::now();
    match TcpStream::connect_timeout(addr, Duration::from_secs(5)) {
        Ok(_) => {
            let ms = start.elapsed().as_millis() as u64;
            (true, Some(ms), None)
        }
        Err(e) => {
            let ms = start.elapsed().as_millis() as u64;
            (false, Some(ms), Some(e.to_string()))
        }
    }
}

#[async_trait]
impl Controller for ProbeController {
    fn name(&self) -> &'static str {
        "network.probe"
    }

    fn outputs(&self) -> &'static [&'static str] {
        &[RES_PROBE_STATUS]
    }

    async fn reconcile(
        &self,
        _trigger: ReconcileTrigger,
    ) -> Result<ReconcileResult, ControllerError> {
        for (name, target) in DEFAULT_PROBES {
            let (success, latency_ms, error) = tcp_probe(target);

            let status = ProbeStatusSpec {
                target: target.to_string(),
                probe_type: "tcp".into(),
                success,
                latency_ms,
                error: error.clone(),
            };

            let key = ResourceKey::global(RES_PROBE_STATUS, *name);
            let phase = if success { "healthy" } else { "unhealthy" };
            let _ = self.store.put_typed(key, phase, &status).await;

            if !success {
                warn!(
                    controller = "network.probe",
                    probe = name,
                    target = target,
                    error = ?error,
                    "probe failed"
                );
            } else {
                debug!(
                    controller = "network.probe",
                    probe = name,
                    latency_ms = ?latency_ms,
                    "probe ok"
                );
            }
        }

        Ok(ReconcileResult::Requeue(std::time::Duration::from_secs(30)))
    }
}
