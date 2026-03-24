/// Server-side multi-node fan-out.
///
/// When a gRPC request arrives with the `x-ironkata-nodes` metadata header,
/// the receiving node fans out the request to each listed node in parallel and
/// merges the responses before returning them to the caller.
///
/// This makes server-side fan-out transparent to any gRPC client — not just
/// katactl (which has its own client-side `--nodes` fan-out via `multi_node.rs`).
///
/// # Header format
///
/// ```
/// x-ironkata-nodes: http://10.0.0.1:50051,http://10.0.0.2:50051
/// ```
///
/// Comma-separated list of node endpoint URIs.  The receiving node fans out to
/// each listed node (it does NOT include itself unless its own address appears
/// in the list).
///
/// # Connection pool
///
/// `FanOutPool` caches one `tonic::transport::Channel` per endpoint.  Channels
/// idle for more than 30 seconds are evicted on the next access.
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::Mutex;
use tonic::metadata::MetadataMap;
use tonic::transport::Channel;
use tracing::{debug, warn};

use ironkata_proto::machine::machine_service_client::MachineServiceClient;
use ironkata_proto::machine::{
    DiagnosticCheck, DiagnosticsRequest, DiagnosticsResponse, ServiceEntry, ServiceListRequest,
    ServiceListResponse, VersionRequest, VersionResponse,
};

const IDLE_TIMEOUT: Duration = Duration::from_secs(30);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const NODES_HEADER: &str = "x-ironkata-nodes";

// ── Connection pool ──────────────────────────────────────────────────────────

struct PoolEntry {
    channel: Channel,
    last_used: Instant,
}

#[derive(Clone, Default)]
pub struct FanOutPool {
    inner: Arc<Mutex<HashMap<String, PoolEntry>>>,
}

impl FanOutPool {
    pub fn new() -> Self {
        Self::default()
    }

    /// Get or create a channel for the given endpoint.
    async fn get_channel(&self, endpoint: &str) -> Option<Channel> {
        let mut pool = self.inner.lock().await;

        // Evict stale entries.
        pool.retain(|_, e| e.last_used.elapsed() < IDLE_TIMEOUT);

        if let Some(entry) = pool.get_mut(endpoint) {
            entry.last_used = Instant::now();
            return Some(entry.channel.clone());
        }

        // Connect — non-blocking (lazy connect in tonic).
        let channel = match tonic::transport::Endpoint::new(endpoint.to_string()) {
            Ok(ep) => ep
                .connect_timeout(CONNECT_TIMEOUT)
                .tcp_keepalive(Some(Duration::from_secs(10)))
                .connect_lazy(),
            Err(e) => {
                warn!(endpoint, error = %e, "fanout: invalid endpoint URI");
                return None;
            }
        };

        pool.insert(
            endpoint.to_string(),
            PoolEntry {
                channel: channel.clone(),
                last_used: Instant::now(),
            },
        );
        Some(channel)
    }
}

// ── Header parsing ───────────────────────────────────────────────────────────

/// Extract the list of target nodes from `x-ironkata-nodes` metadata.
/// Returns an empty Vec if the header is absent.
pub fn parse_nodes_header(metadata: &MetadataMap) -> Vec<String> {
    let Some(val) = metadata.get(NODES_HEADER) else {
        return vec![];
    };
    let Ok(s) = val.to_str() else { return vec![] };
    s.split(',')
        .map(|n| n.trim().to_string())
        .filter(|n| !n.is_empty())
        .collect()
}

// ── Per-RPC fan-out helpers ──────────────────────────────────────────────────

/// Fan out `GetVersion` to all listed nodes.
/// Returns `(node_endpoint, VersionResponse)` pairs for nodes that responded.
pub async fn fan_out_version(
    nodes: &[String],
    pool: &FanOutPool,
) -> Vec<(String, VersionResponse)> {
    let futures: Vec<_> = nodes
        .iter()
        .map(|node| {
            let node = node.clone();
            let pool = pool.clone();
            async move {
                let channel = pool.get_channel(&node).await?;
                let mut client = MachineServiceClient::new(channel);
                match client.get_version(VersionRequest {}).await {
                    Ok(resp) => {
                        debug!(node = %node, "fanout: GetVersion OK");
                        Some((node, resp.into_inner()))
                    }
                    Err(e) => {
                        warn!(node = %node, error = %e, "fanout: GetVersion failed");
                        None
                    }
                }
            }
        })
        .collect();

    futures::future::join_all(futures)
        .await
        .into_iter()
        .flatten()
        .collect()
}

/// Fan out `GetDiagnostics` to all listed nodes.
/// Returns a merged `DiagnosticsResponse` with each check name prefixed by
/// `<node_endpoint>::`.
pub async fn fan_out_diagnostics(nodes: &[String], pool: &FanOutPool) -> DiagnosticsResponse {
    let futures: Vec<_> = nodes
        .iter()
        .map(|node| {
            let node = node.clone();
            let pool = pool.clone();
            async move {
                let channel = pool.get_channel(&node).await?;
                let mut client = MachineServiceClient::new(channel);
                match client.get_diagnostics(DiagnosticsRequest {}).await {
                    Ok(resp) => {
                        debug!(node = %node, "fanout: GetDiagnostics OK");
                        let inner = resp.into_inner();
                        // Prefix each check name with the node endpoint.
                        let checks: Vec<DiagnosticCheck> = inner
                            .checks
                            .into_iter()
                            .map(|mut c| {
                                c.name = format!("{node}::{}", c.name);
                                c
                            })
                            .collect();
                        Some(checks)
                    }
                    Err(e) => {
                        warn!(node = %node, error = %e, "fanout: GetDiagnostics failed");
                        // Emit a synthetic FAIL check so the caller can see the node was unreachable.
                        Some(vec![DiagnosticCheck {
                            name: format!("{node}::fanout-error"),
                            status: 2, // DIAG_FAIL
                            message: format!("unreachable: {e}"),
                            last_changed_unix: 0,
                        }])
                    }
                }
            }
        })
        .collect();

    let all_checks: Vec<DiagnosticCheck> = futures::future::join_all(futures)
        .await
        .into_iter()
        .flatten()
        .flatten()
        .collect();

    DiagnosticsResponse { checks: all_checks }
}

/// Fan out `ServiceList` to all listed nodes.
/// Returns a merged `ServiceListResponse` with each service name prefixed by
/// `<node_endpoint>::`.
pub async fn fan_out_service_list(nodes: &[String], pool: &FanOutPool) -> ServiceListResponse {
    let futures: Vec<_> = nodes
        .iter()
        .map(|node| {
            let node = node.clone();
            let pool = pool.clone();
            async move {
                let channel = pool.get_channel(&node).await?;
                let mut client = MachineServiceClient::new(channel);
                match client.service_list(ServiceListRequest {}).await {
                    Ok(resp) => {
                        debug!(node = %node, "fanout: ServiceList OK");
                        let inner = resp.into_inner();
                        let services: Vec<ServiceEntry> = inner
                            .services
                            .into_iter()
                            .map(|mut s| {
                                s.name = format!("{node}::{}", s.name);
                                s
                            })
                            .collect();
                        Some(services)
                    }
                    Err(e) => {
                        warn!(node = %node, error = %e, "fanout: ServiceList failed");
                        // Emit a placeholder so the caller sees the node failure.
                        Some(vec![ServiceEntry {
                            name: format!("{node}::fanout-error"),
                            state: "failed".to_string(),
                            pid: 0,
                            restart_count: 0,
                            health: format!("unreachable: {e}"),
                        }])
                    }
                }
            }
        })
        .collect();

    let all_services: Vec<ServiceEntry> = futures::future::join_all(futures)
        .await
        .into_iter()
        .flatten()
        .flatten()
        .collect();

    ServiceListResponse {
        services: all_services,
    }
}
