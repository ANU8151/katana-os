use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use tracing::{info, warn};

use crate::registry::{AddressStatus, ConnectivityStatus, Registry};

const PROBE_TIMEOUT: Duration = Duration::from_secs(5);
const CHECK_INTERVAL: Duration = Duration::from_secs(30);
const FAIL_THRESHOLD: u32 = 3; // consecutive failures before Degraded
const DNS_ROOT_NS_QUERY: &[u8] = &[
    0x4b, 0x54, // transaction id
    0x01, 0x00, // standard query, recursion desired
    0x00, 0x01, // one question
    0x00, 0x00, // no answers
    0x00, 0x00, // no authority records
    0x00, 0x00, // no additional records
    0x00, // root label
    0x00, 0x02, // QTYPE=NS
    0x00, 0x01, // QCLASS=IN
];

/// ConnectivityController — watches `registry.address` and probes local reachability.
///
/// Architecture:
///   - Subscribes to `registry.address` via `watch::Receiver::changed()`.
///   - When `AddressStatus::Assigned`: probes the effective DNS servers on port 53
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
    let mut dns_rx = registry.effective_dns.subscribe();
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
                        registry.connectivity.send_replace(ConnectivityStatus::Unknown);
                        registry.notify();
                    }
                    consecutive_failures = 0;
                    check_interval.reset();
                }
                // If address just appeared, fall through to probe immediately.
            }
            changed = dns_rx.changed() => {
                if changed.is_err() { break; }
                consecutive_failures = 0;
            }
            _ = check_interval.tick() => {}
        }

        // Only probe when an address is assigned.
        let address = addr_rx.borrow_and_update().clone();
        let AddressStatus::Assigned { gateway, .. } = &address else {
            continue;
        };
        let dns_servers = dns_rx.borrow_and_update().clone();
        let (is_reachable, probe_target) = probe_connectivity(&dns_servers, gateway).await;
        if *addr_rx.borrow() != address || *dns_rx.borrow() != dns_servers {
            // The pending address change will trigger another probe.
            continue;
        }
        let current = registry.connectivity.borrow().clone();

        match (is_reachable, &current) {
            (true, ConnectivityStatus::Connected) => {
                consecutive_failures = 0;
            }
            (true, _) => {
                consecutive_failures = 0;
                info!("ConnectivityController: connectivity confirmed via {probe_target}");
                registry
                    .connectivity
                    .send_replace(ConnectivityStatus::Connected);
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
                    registry
                        .connectivity
                        .send_replace(ConnectivityStatus::Degraded { reason });
                    registry.notify();
                }
            }
        }
    }
}

/// Probe reachability using reconciled network targets only — no hardcoded external addresses.
///
/// Strategy (in order):
///   1. UDP-connect to each effective DNS server on port 53. UDP avoids opening a TCP
///      socket for the periodic health check, so the kernel does not accumulate
///      TIME_WAIT entries after every probe.
///   2. UDP-connect to the default gateway on port 53 — covers routers that
///      double as DNS forwarders.
///
/// Returns `(reachable, description)` where `description` names the target that
/// succeeded (or lists all targets tried on failure).
async fn probe_connectivity(dns_servers: &[String], gateway: &Option<String>) -> (bool, String) {
    // 1. Probe each effective DNS server on port 53.
    for server in dns_servers {
        let Some(target) = parse_probe_target(server, 53) else {
            continue;
        };
        if udp_probe(target).await {
            return (true, target.to_string());
        }
    }

    // 2. Probe the gateway on port 53.
    if let Some(gw) = gateway {
        if let Some(target) = parse_probe_target(gw, 53) {
            if udp_probe(target).await {
                return (true, target.to_string());
            }
        }
    }

    // Build a description of what we tried for the failure log.
    let tried: Vec<String> = dns_servers
        .iter()
        .filter_map(|s| parse_probe_target(s, 53))
        .chain(gateway.iter().filter_map(|gw| parse_probe_target(gw, 53)))
        .map(|target| target.to_string())
        .collect();

    let desc = if tried.is_empty() {
        "no targets (no DNS/gateway configured)".to_string()
    } else {
        tried.join(", ")
    };

    (false, desc)
}

fn parse_probe_target(host: &str, port: u16) -> Option<SocketAddr> {
    host.parse::<IpAddr>()
        .ok()
        .map(|addr| SocketAddr::new(addr, port))
}

async fn udp_probe(target: SocketAddr) -> bool {
    tokio::time::timeout(PROBE_TIMEOUT, async move {
        let bind_addr = if target.is_ipv4() {
            SocketAddr::from(([0, 0, 0, 0], 0))
        } else {
            SocketAddr::from(([0, 0, 0, 0, 0, 0, 0, 0], 0))
        };

        let socket = tokio::net::UdpSocket::bind(bind_addr).await?;
        socket.connect(target).await?;
        socket.send(DNS_ROOT_NS_QUERY).await?;

        let mut buf = [0u8; 512];
        let received = socket.recv(&mut buf).await?;
        Ok::<bool, std::io::Error>(
            received >= 12 && buf[..2] == DNS_ROOT_NS_QUERY[..2] && buf[2] & 0x80 != 0,
        )
    })
    .await
    .is_ok_and(|r| r.unwrap_or(false))
}
