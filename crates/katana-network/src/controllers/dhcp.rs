use std::sync::Arc;
use std::time::Duration;

use tokio::task::JoinHandle;
use tracing::{info, warn};

use crate::controllers::netdev;
use crate::registry::{AddressStatus, ConnectivityStatus, LinkStatus, Registry};

/// DhcpController — watches `registry.link` and acquires/renews DHCP leases.
///
/// Architecture:
///   - Subscribes to `registry.link` via `watch::Receiver::changed()` — zero CPU wait.
///   - On `LinkStatus::Up`: calls the native Rust DHCP client (`katana_platform::dhcp`),
///     applies the lease to the interface, publishes lease DNS, and updates
///     `registry.address`.
///   - On `LinkStatus::Down`: sends DHCPRELEASE, aborts any in-flight renew task,
///     and clears `registry.address` (services with `AddressAssigned` network dep
///     will be transitioned back to `Restarting` by the ServiceReconciler).
///   - Spawns a background task for lease renewal at 50% of the lease TTL.
///     The JoinHandle is tracked and aborted on link-down or re-acquisition,
///     so a flapping NIC never produces overlapping renew loops.
///   - Always calls `registry.notify()` after any address change so that
///     `wait_for_deps()` in the ServiceReconciler wakes instantly.
///
/// Called by `main.rs` as a detached tokio task; runs for the lifetime of the process.
pub async fn run(registry: Arc<Registry>) {
    let mut link_rx = registry.link.subscribe();
    // Tracks the in-flight acquisition task. DHCP acquisition includes socket
    // timeouts and retry sleeps, so it must not run inline in this event loop;
    // otherwise link-down/link-up events can be delayed behind a stale future.
    let mut acquire_handle: Option<JoinHandle<Option<katana_platform::dhcp::DhcpLease>>> = None;
    // Tracks the in-flight renew task so we can cancel it on link-down /
    // re-acquisition. Without this, a flapping NIC accumulates parallel renew
    // loops which fight over `registry.address`.
    let mut renew_handle: Option<JoinHandle<()>> = None;
    // Most recent lease — used to send DHCPRELEASE when the link drops.
    let mut active_lease: Option<katana_platform::dhcp::DhcpLease> = None;
    // Incremented on every link transition. Acquisition tasks capture the
    // generation and self-cancel after debounce if a newer flap arrived.
    let mut link_generation: u64 = 0;
    let mut rescue_tick = tokio::time::interval(Duration::from_secs(2));

    loop {
        tokio::select! {
            changed = link_rx.changed() => {
                if changed.is_err() {
                    break;
                }
                let status = link_rx.borrow().clone();
                link_generation = link_generation.wrapping_add(1);
                match status {
                    LinkStatus::Up { iface } => {
                        if !interface_allows_dhcp(&iface) {
                            registry.dhcp_dns.send_replace(None);
                            info!(
                                iface = %iface,
                                "DhcpController: declarative static network config owns interface — skipping DHCP"
                            );
                            abort_task(&mut acquire_handle, "DHCP acquisition");
                            abort_task(&mut renew_handle, "DHCP renewal");
                            if let Some(lease) = active_lease.take() {
                                clear_lease(&lease, true).await;
                            }
                            continue;
                        }

                        // Link-UP events after a flap must always start a clean
                        // DHCP instance. Abort stale acquire/renew tasks even
                        // when the interface name is unchanged.
                        abort_task(&mut acquire_handle, "DHCP acquisition");
                        abort_task(&mut renew_handle, "DHCP renewal");
                        if let Some(lease) = active_lease.take() {
                            clear_lease(&lease, false).await;
                        }

                        let generation = link_generation;
                        info!(
                            iface = %iface,
                            generation,
                            "DhcpController: carrier UP — scheduling fresh DHCP acquisition after hysteresis"
                        );
                        registry.dhcp_dns.send_replace(None);
                        registry.address.send_replace(AddressStatus::None);
                        registry.connectivity.send_replace(ConnectivityStatus::Unknown);
                        registry.notify();

                        let registry2 = Arc::clone(&registry);
                        acquire_handle = Some(tokio::spawn(async move {
                            tokio::time::sleep(Duration::from_secs(1)).await;
                            if !link_is_still_up(&registry2, &iface) {
                                info!(
                                    iface = %iface,
                                    generation,
                                    "DhcpController: carrier did not survive hysteresis — skipping DHCP"
                                );
                                return None;
                            }
                            info!(
                                iface = %iface,
                                generation,
                                "DhcpController: hysteresis elapsed — opening fresh DHCP socket and starting DISCOVER"
                            );
                            acquire_loop(registry2, iface).await
                        }));
                    }
                    LinkStatus::Down { iface } => {
                        warn!(
                            iface = %iface,
                            generation = link_generation,
                            "DhcpController: carrier DOWN — cancelling DHCP, clearing timers, and clearing address"
                        );
                        abort_task(&mut acquire_handle, "DHCP acquisition");
                        abort_task(&mut renew_handle, "DHCP renewal");
                        if let Some(lease) = active_lease.take() {
                            clear_lease(&lease, true).await;
                        }
                        registry.dhcp_dns.send_replace(None);
                        registry.address.send_replace(AddressStatus::None);
                        registry.connectivity.send_replace(ConnectivityStatus::Degraded {
                            reason: format!("link down on {iface}"),
                        });
                        registry.notify();
                    }
                    LinkStatus::Unknown => {
                        warn!("DhcpController: link UNKNOWN — cancelling DHCP and clearing address");
                        abort_task(&mut acquire_handle, "DHCP acquisition");
                        abort_task(&mut renew_handle, "DHCP renewal");
                        if let Some(lease) = active_lease.take() {
                            clear_lease(&lease, false).await;
                        }
                        registry.dhcp_dns.send_replace(None);
                        registry.address.send_replace(AddressStatus::None);
                        registry.connectivity.send_replace(ConnectivityStatus::Unknown);
                        registry.notify();
                    }
                }
            }
            result = async {
                match acquire_handle.as_mut() {
                    Some(handle) => handle.await,
                    None => std::future::pending().await,
                }
            }, if acquire_handle.is_some() => {
                let joined = result;
                acquire_handle = None;
                match joined {
                    Ok(Some(lease)) => {
                        if link_is_still_up(&registry, &lease.interface) {
                            active_lease = Some(lease.clone());
                            let registry2 = Arc::clone(&registry);
                            renew_handle = Some(tokio::spawn(async move {
                                renew_loop(registry2, lease).await;
                            }));
                        } else {
                            clear_lease(&lease, false).await;
                        }
                    }
                    Ok(None) => {}
                    Err(error) if error.is_cancelled() => {}
                    Err(error) => {
                        warn!(%error, "DhcpController: DHCP acquisition task ended unexpectedly");
                        registry.dhcp_dns.send_replace(None);
                        registry.address.send_replace(AddressStatus::None);
                        registry.notify();
                    }
                }
            }
            _ = rescue_tick.tick() => {
                let LinkStatus::Up { iface } = registry.link.borrow().clone() else {
                    continue;
                };
                if active_lease.is_none() && acquire_handle.is_none() && renew_handle.is_none()
                    && !matches!(&*registry.address.borrow(), AddressStatus::None) {
                    continue;
                }
                // NO_REBOOT can change ownership without a carrier event.
                if !interface_allows_dhcp(&iface) {
                    if acquire_handle.is_some() || renew_handle.is_some() || active_lease.is_some() {
                        abort_task(&mut acquire_handle, "DHCP acquisition");
                        abort_task(&mut renew_handle, "DHCP renewal");
                        active_lease = None;
                        registry.dhcp_dns.send_replace(None);
                    }
                    continue;
                }
                if acquire_handle.is_some() || !matches!(&*registry.address.borrow(), AddressStatus::None) {
                    continue;
                }

                abort_task(&mut renew_handle, "DHCP renewal");
                active_lease = None;
                link_generation = link_generation.wrapping_add(1);
                let generation = link_generation;
                let registry2 = Arc::clone(&registry);
                info!(
                    iface = %iface,
                    generation,
                    "DhcpController: link is UP but address is absent — starting rescue DHCP acquisition"
                );
                acquire_handle = Some(tokio::spawn(async move {
                    if !link_is_still_up(&registry2, &iface) {
                        return None;
                    }
                    acquire_loop(registry2, iface).await
                }));
            }
        }
    }

    // Channel closed (shutdown) — clean up any lingering tasks.
    abort_task(&mut acquire_handle, "DHCP acquisition");
    abort_task(&mut renew_handle, "DHCP renewal");
}

/// Abort and clear an in-flight task, if any.
fn abort_task<T>(handle: &mut Option<JoinHandle<T>>, label: &'static str) {
    if let Some(h) = handle.take() {
        info!(task = label, "DhcpController: aborting stale task");
        h.abort();
    }
}

fn link_is_still_up(registry: &Registry, expected_iface: &str) -> bool {
    matches!(
        &*registry.link.borrow(),
        LinkStatus::Up { iface } if iface == expected_iface
    )
}

pub(super) fn allows_dhcp(
    config: &katana_common::machine_config::MachineConfig,
    iface: &str,
) -> bool {
    config
        .machine
        .network
        .interfaces
        .iter()
        .find(|spec| {
            spec.name == iface
                || super::declarative::resolve_interface(spec).as_deref() == Some(iface)
        })
        .is_none_or(|spec| spec.dhcp || spec.addresses.is_empty())
}

fn interface_allows_dhcp(iface: &str) -> bool {
    match katana_common::machine_config::load_canonical_machine_config_or_default() {
        Ok(loaded) => allows_dhcp(&loaded.config, iface),
        Err(error) => {
            warn!(%error, "DhcpController: failed to read MachineConfig — allowing DHCP");
            true
        }
    }
}

// ── Helpers ───────────────────────────────────────────────────────────────────

async fn acquire_loop(
    registry: Arc<Registry>,
    iface: String,
) -> Option<katana_platform::dhcp::DhcpLease> {
    // Use the native Rust DHCP client (no udhcpc subprocess). Keep retrying
    // while carrier stays up; late DHCP servers, slow switches, and cable
    // hot-plug races must not require a reboot.
    loop {
        if !link_is_still_up(&registry, &iface) {
            return None;
        }
        match katana_platform::dhcp::dhcp_acquire(&iface).await {
            Ok(lease) => {
                if !link_is_still_up(&registry, &iface) {
                    return Some(lease);
                }

                if let Err(error) = apply_lease(&lease).await {
                    warn!(
                        iface = %iface,
                        error = %error,
                        "DhcpController: DHCP lease received but address apply failed — retrying"
                    );
                    registry.dhcp_dns.send_replace(None);
                    registry.address.send_replace(AddressStatus::None);
                    registry.notify();
                    tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                    continue;
                }
                registry.dhcp_dns.send_replace(Some((
                    lease.interface.clone(),
                    lease_dns(&lease.dns_servers, lease.gateway),
                )));

                let gateway = lease.gateway.map(|g| g.to_string());
                let ip = format!("{}/{}", lease.ip, lease.prefix_len);
                info!(
                    iface = %iface,
                    ip = %ip,
                    gateway = ?gateway,
                    dns = ?lease.dns_servers,
                    lease_secs = lease.lease_secs,
                    "DhcpController: DHCP lease acquired"
                );

                registry.address.send_replace(AddressStatus::Assigned {
                    iface: iface.clone(),
                    ip,
                    gateway,
                });
                registry.notify();
                return Some(lease);
            }
            Err(e) => {
                warn!(iface = %iface, error = %e, "DhcpController: DHCP acquisition failed");
                registry.dhcp_dns.send_replace(None);
                registry.address.send_replace(AddressStatus::None);
                registry.notify();
                tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                if !link_is_still_up(&registry, &iface) {
                    return None;
                }
                info!(iface = %iface, "DhcpController: retrying DHCP on still-UP link");
            }
        }
    }
}

async fn clear_lease(lease: &katana_platform::dhcp::DhcpLease, send_release: bool) {
    if send_release {
        if let Err(e) = katana_platform::dhcp::dhcp_release(lease).await {
            warn!(error = %e, "DhcpController: DHCPRELEASE failed (best-effort)");
        }
    }
    if let Err(e) = netdev::clear_ipv4_lease(lease) {
        warn!(
            iface = %lease.interface,
            ip = %lease.ip,
            error = %e,
            "DhcpController: clear IPv4 lease failed"
        );
    }
}

/// Apply the DHCP lease to the interface without shelling out to `/bin/ip`.
async fn apply_lease(lease: &katana_platform::dhcp::DhcpLease) -> std::io::Result<()> {
    match netdev::apply_ipv4_lease(lease) {
        Ok(()) => {
            info!(
                iface = %lease.interface,
                ip = %format!("{}/{}", lease.ip, lease.prefix_len),
                gateway = ?lease.gateway,
                "DHCP lease applied via ioctl"
            );
            Ok(())
        }
        Err(e) => {
            warn!(
                iface = %lease.interface,
                ip = %lease.ip,
                gateway = ?lease.gateway,
                error = %e,
                "DHCP lease apply failed"
            );
            Err(e)
        }
    }
}

fn lease_dns(
    dns_servers: &[std::net::Ipv4Addr],
    gateway: Option<std::net::Ipv4Addr>,
) -> Vec<String> {
    // Never forward DHCP DNS back to the local cache.
    let mut effective: Vec<std::net::Ipv4Addr> = dns_servers
        .iter()
        .copied()
        .filter(|ip| !ip.is_loopback() && !ip.is_unspecified())
        .collect();

    // If Option 6 supplied no usable servers, fall back to the gateway.
    // Consumer and enterprise routers almost universally act as DNS forwarders.
    if effective.is_empty() {
        if let Some(gw) = gateway {
            if !gw.is_loopback() && !gw.is_unspecified() {
                info!(
                    gateway = %gw,
                    "DhcpController: DHCP Option 6 absent — falling back to gateway as DNS"
                );
                effective.push(gw);
            }
        }
    }

    effective.iter().map(ToString::to_string).collect()
}

/// Background task: renews the DHCP lease at 50% of its TTL.
/// Clears `registry.address` and exits if renewal fails (DhcpController will
/// retry when the link comes up again).
async fn renew_loop(registry: Arc<Registry>, mut lease: katana_platform::dhcp::DhcpLease) {
    let renew_secs = ((lease.lease_secs / 2) as u64).max(30);

    loop {
        tokio::time::sleep(std::time::Duration::from_secs(renew_secs)).await;

        match katana_platform::dhcp::dhcp_renew(&lease).await {
            Ok(new_lease) => {
                let ip = format!("{}/{}", new_lease.ip, new_lease.prefix_len);
                info!(iface = %new_lease.interface, ip = %ip, "DhcpController: lease renewed");

                // Re-apply in case gateway or DNS changed.
                if let Err(error) = apply_lease(&new_lease).await {
                    warn!(%error, "DhcpController: renewed lease apply failed — clearing address");
                    registry.dhcp_dns.send_replace(None);
                    registry.address.send_replace(AddressStatus::None);
                    registry.notify();
                    return;
                }
                registry.dhcp_dns.send_replace(Some((
                    new_lease.interface.clone(),
                    lease_dns(&new_lease.dns_servers, new_lease.gateway),
                )));

                if new_lease.ip != lease.ip
                    || new_lease.gateway != lease.gateway
                    || new_lease.prefix_len != lease.prefix_len
                {
                    let gateway = new_lease.gateway.map(|g| g.to_string());
                    registry.address.send_replace(AddressStatus::Assigned {
                        iface: new_lease.interface.clone(),
                        ip,
                        gateway,
                    });
                    registry.notify();
                }

                lease = new_lease;
            }
            Err(e) => {
                warn!(error = %e, "DhcpController: lease renewal failed — clearing address");
                registry.dhcp_dns.send_replace(None);
                registry.address.send_replace(AddressStatus::None);
                registry.notify();
                return;
            }
        }
    }
}
