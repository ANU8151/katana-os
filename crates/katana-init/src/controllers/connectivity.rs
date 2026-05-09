use std::sync::Arc;
use std::time::Duration;

use tracing::{info, warn};

use crate::registry::{AddressStatus, ConnectivityStatus, Registry};

const PROBE_TIMEOUT: Duration = Duration::from_secs(5);
const CHECK_INTERVAL: Duration = Duration::from_secs(30);
const FAIL_THRESHOLD: u32 = 3; // consecutive failures before Degraded

/// ConnectivityController — watches `registry.address` and probes local reachability.
///
/// Architecture:
///   - Subscribes to `registry.address` via `watch::Receiver::changed()`.
///   - When `AddressStatus::Assigned`: probes the DHCP-provided DNS servers on port 53
///     (guaranteed to be open), then falls back to the default gateway on common ports.
///   - Never probes hardcoded external addresses (8.8.8.8, 1.1.1.1 etc.) — those are
///     blocked on networks with local-only DNS policies.
///   - `FAIL_THRESHOLD` consecutive probe failures transition to `Degraded`.
///   - Recovery immediately transitions back to `Connected`.
///   - Calls `registry.notify()` on every state change so `wait_for_deps()` wakes.
///
/// Called by `main.rs` as a detached tokio task; runs for the lifetime of the process.
pub async fn run(registry: Arc<Registry>) {
    let mut addr_rx = registry.address.subscribe();
    let mut check_interval = tokio::time::interval(CHECK_INTERVAL);
    let mut consecutive_failures: u32 = 0;

    loop {
        // Wait for either an address-status change or the next check interval.
        tokio::select! {
            res = addr_rx.changed() => {
                if res.is_err() { break; }
                let status = addr_rx.borrow().clone();
                if matches!(status, AddressStatus::None) {
                    let was_known = !matches!(*registry.connectivity.borrow(), ConnectivityStatus::Unknown);
                    if was_known {
                        info!("ConnectivityController: address lost — clearing connectivity status");
                        let _ = registry.connectivity.send(ConnectivityStatus::Unknown);
                        registry.notify();
                    }
                    consecutive_failures = 0;
                    check_interval.reset();
                }
                // If address just appeared, fall through to probe immediately.
            }
            _ = check_interval.tick() => {}
        }

        // Only probe when an address is assigned.
        let (gateway, dns_servers) = match &*addr_rx.borrow() {
            AddressStatus::Assigned {
                gateway,
                dns_servers,
                ..
            } => (gateway.clone(), dns_servers.clone()),
            _ => continue,
        };

        let (is_reachable, probe_target) = probe_connectivity(&dns_servers, &gateway).await;
        let current = registry.connectivity.borrow().clone();

        match (is_reachable, &current) {
            (true, ConnectivityStatus::Connected) => {
                consecutive_failures = 0;
            }
            (true, _) => {
                consecutive_failures = 0;
                info!("ConnectivityController: connectivity confirmed via {probe_target}");
                let _ = registry.connectivity.send(ConnectivityStatus::Connected);
                registry.notify();
            }
            (false, ConnectivityStatus::Degraded { .. }) => {
                consecutive_failures += 1;
                warn!(
                    failures = consecutive_failures,
                    targets = %probe_target,
                    "ConnectivityController: probe failed"
                );
            }
            (false, _) => {
                consecutive_failures += 1;
                if consecutive_failures >= FAIL_THRESHOLD {
                    let reason =
                        format!("probe failed {consecutive_failures}x (targets: {probe_target})");
                    warn!("ConnectivityController: {reason}");
                    let _ = registry
                        .connectivity
                        .send(ConnectivityStatus::Degraded { reason });
                    registry.notify();
                }
            }
        }
    }
}

/// Probe reachability using DHCP-provided targets only — no hardcoded external addresses.
///
/// Strategy (in order):
///   1. TCP connect to each DHCP DNS server on port 53 — DNS servers MUST have
///      port 53 open by definition, making this a reliable local-network probe.
///   2. TCP connect to the default gateway on ports 53, 80, 443 — covers routers
///      that double as DNS forwarders or have a web management interface.
///
/// Returns `(reachable, description)` where `description` names the target that
/// succeeded (or lists all targets tried on failure).
async fn probe_connectivity(dns_servers: &[String], gateway: &Option<String>) -> (bool, String) {
    // 1. Probe each DHCP DNS server on port 53.
    for server in dns_servers {
        let target = format!("{server}:53");
        if tcp_probe(&target).await {
            return (true, target);
        }
    }

    // 2. Probe the gateway on ports 53, 80, 443.
    if let Some(gw) = gateway {
        for port in [53u16, 80, 443] {
            let target = format!("{gw}:{port}");
            if tcp_probe(&target).await {
                return (true, target);
            }
        }
    }

    // Build a description of what we tried for the failure log.
    let tried: Vec<String> = dns_servers
        .iter()
        .map(|s| format!("{s}:53"))
        .chain(gateway.iter().flat_map(|gw| {
            [53u16, 80, 443]
                .iter()
                .map(|p| format!("{gw}:{p}"))
                .collect::<Vec<_>>()
        }))
        .collect();

    let desc = if tried.is_empty() {
        "no targets (DHCP provided no DNS/gateway)".to_string()
    } else {
        tried.join(", ")
    };

    (false, desc)
}

async fn tcp_probe(target: &str) -> bool {
    tokio::time::timeout(PROBE_TIMEOUT, tokio::net::TcpStream::connect(target))
        .await
        .is_ok_and(|r| r.is_ok())
}
