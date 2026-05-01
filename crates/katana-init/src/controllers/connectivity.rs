use std::sync::Arc;
use std::time::Duration;

use tracing::{info, warn};

use crate::registry::{AddressStatus, ConnectivityStatus, Registry};

const PROBE_HOST: &str = "8.8.8.8:53"; // Google DNS — TCP probe (no ICMP raw socket needed)
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);
const CHECK_INTERVAL: Duration = Duration::from_secs(30);
const FAIL_THRESHOLD: u32 = 3; // consecutive failures before Degraded

/// ConnectivityController — watches `registry.address` and probes external reachability.
///
/// Architecture:
///   - Subscribes to `registry.address` via `watch::Receiver::changed()`.
///   - When `AddressStatus::Assigned`: starts periodic TCP probes to `8.8.8.8:53`.
///   - When `AddressStatus::None`: immediately transitions to `ConnectivityStatus::Unknown`.
///   - `FAIL_THRESHOLD` consecutive probe failures transition to `Degraded`.
///   - Recovery (probe success after failure) immediately transitions back to `Connected`.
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
                    // Reset interval timer so probes don't fire immediately on re-connect.
                    check_interval.reset();
                }
                // If address just appeared, fall through to probe immediately.
            }
            _ = check_interval.tick() => {}
        }

        // Only probe when an address is assigned.
        if !matches!(*addr_rx.borrow(), AddressStatus::Assigned { .. }) {
            continue;
        }

        let is_reachable = probe_connectivity().await;
        let current = registry.connectivity.borrow().clone();

        match (is_reachable, &current) {
            (true, ConnectivityStatus::Connected) => {
                consecutive_failures = 0;
            }
            (true, _) => {
                consecutive_failures = 0;
                info!("ConnectivityController: external connectivity confirmed ({})", PROBE_HOST);
                let _ = registry.connectivity.send(ConnectivityStatus::Connected);
                registry.notify();
            }
            (false, ConnectivityStatus::Degraded { .. }) => {
                consecutive_failures += 1;
                warn!(
                    failures = consecutive_failures,
                    "ConnectivityController: probe failed ({})", PROBE_HOST
                );
            }
            (false, _) => {
                consecutive_failures += 1;
                if consecutive_failures >= FAIL_THRESHOLD {
                    let reason = format!("TCP probe to {PROBE_HOST} failed {consecutive_failures}x");
                    warn!("ConnectivityController: {reason}");
                    let _ = registry.connectivity.send(ConnectivityStatus::Degraded { reason });
                    registry.notify();
                }
            }
        }
    }
}

/// Probe external connectivity by opening a TCP connection to `PROBE_HOST`.
///
/// Uses TCP (not ICMP) so no raw sockets or root privileges beyond what PID 1 has.
/// Returns `true` if the connection is established within `PROBE_TIMEOUT`.
async fn probe_connectivity() -> bool {
    tokio::time::timeout(PROBE_TIMEOUT, tokio::net::TcpStream::connect(PROBE_HOST))
        .await
        .map(|r| r.is_ok())
        .unwrap_or(false)
}
