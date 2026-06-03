use std::sync::Arc;

use tokio::task::JoinHandle;
use tracing::{info, warn};

use crate::registry::{AddressStatus, LinkStatus, Registry};

/// DhcpController — watches `registry.link` and acquires/renews DHCP leases.
///
/// Architecture:
///   - Subscribes to `registry.link` via `watch::Receiver::changed()` — zero CPU wait.
///   - On `LinkStatus::Up`: calls the native Rust DHCP client (`katana_platform::dhcp`),
///     applies the lease to the interface, writes `/etc/resolv.conf`, and updates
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
    let mut active_iface: Option<String> = None;
    // Tracks the in-flight renew task so we can cancel it on link-down /
    // re-acquisition.  Without this, a flapping NIC accumulates parallel
    // renew loops which fight over `registry.address`.
    let mut renew_handle: Option<JoinHandle<()>> = None;
    // Most recent lease — used to send DHCPRELEASE when the link drops.
    let mut active_lease: Option<katana_platform::dhcp::DhcpLease> = None;

    loop {
        // Wait for a link state change — zero CPU (watch channel, not a sleep loop).
        if link_rx.changed().await.is_err() {
            break;
        }
        let status = link_rx.borrow().clone();

        match &status {
            LinkStatus::Up { iface } => {
                let iface = iface.clone();
                // Deduplicate: link UP events can repeat if operstate is re-announced.
                if active_iface.as_deref() == Some(&iface) {
                    continue;
                }

                // Cancel any leftover renew task from a previous iface (e.g. NIC switch).
                abort_renew(&mut renew_handle);

                info!(iface = %iface, "DhcpController: link UP — starting DHCP acquisition");
                active_iface = Some(iface.clone());

                // Use the native Rust DHCP client (no udhcpc subprocess).
                // Keep retrying while carrier stays up; late DHCP servers,
                // slow switches, and cable hot-plug races must not require a reboot.
                let lease = loop {
                    match katana_platform::dhcp::dhcp_acquire(&iface).await {
                        Ok(lease) => break Some(lease),
                        Err(e) => {
                            warn!(iface = %iface, error = %e, "DhcpController: DHCP acquisition failed");
                            active_iface = None;
                            active_lease = None;
                            let _ = registry.address.send(AddressStatus::None);
                            registry.notify();
                            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                            if !link_is_still_up(&registry, &iface) {
                                break None;
                            }
                            info!(iface = %iface, "DhcpController: retrying DHCP on still-UP link");
                        }
                    }
                };

                let Some(lease) = lease else {
                    continue;
                };
                if link_is_still_up(&registry, &iface) {
                    active_iface = Some(iface.clone());
                    // Apply IP and default route to the interface.
                    apply_lease(&lease).await;

                    // Write DNS to /etc/resolv.conf (gateway fallback if Option 6 absent).
                    write_resolv_conf(&lease.dns_servers, lease.gateway);

                    let gateway = lease.gateway.map(|g| g.to_string());
                    let ip = format!("{}/{}", lease.ip, lease.prefix_len);
                    let dns_servers: Vec<String> =
                        lease.dns_servers.iter().map(|a| a.to_string()).collect();
                    info!(
                        iface = %iface,
                        ip = %ip,
                        gateway = ?gateway,
                        dns = ?dns_servers,
                        lease_secs = lease.lease_secs,
                        "DhcpController: DHCP lease acquired"
                    );

                    let _ = registry.address.send(AddressStatus::Assigned {
                        iface: iface.clone(),
                        ip,
                        gateway,
                        dns_servers,
                    });
                    // Wake wait_for_deps() in ServiceReconciler.
                    registry.notify();

                    // Stash the lease and spawn the renew task.  The handle
                    // is retained so we can abort on link-down.
                    active_lease = Some(lease.clone());
                    let registry2 = Arc::clone(&registry);
                    renew_handle = Some(tokio::spawn(async move {
                        renew_loop(registry2, lease).await;
                    }));
                }
            }

            LinkStatus::Down { .. } | LinkStatus::Unknown => {
                if active_iface.is_some() {
                    warn!("DhcpController: link DOWN — releasing lease and clearing address");

                    // Cancel the in-flight renew loop before doing anything else
                    // so it cannot race us writing to registry.address.
                    abort_renew(&mut renew_handle);

                    // Best-effort RELEASE so the server frees the pool entry.
                    if let Some(lease) = active_lease.take() {
                        if let Err(e) = katana_platform::dhcp::dhcp_release(&lease).await {
                            warn!(error = %e, "DhcpController: DHCPRELEASE failed (best-effort)");
                        }
                        // Drop the address from the interface so a stale IP
                        // doesn't linger and confuse upper-layer protocols.
                        let ip_arg = format!("{}/{}", lease.ip, lease.prefix_len);
                        let _ = tokio::process::Command::new("ip")
                            .args(["addr", "del", &ip_arg, "dev", &lease.interface])
                            .status()
                            .await;
                    }

                    active_iface = None;
                    let _ = registry.address.send(AddressStatus::None);
                    registry.notify();
                }
            }
        }
    }

    // Channel closed (shutdown) — clean up any lingering tasks.
    abort_renew(&mut renew_handle);
}

/// Abort and clear an in-flight renew task, if any.
fn abort_renew(handle: &mut Option<JoinHandle<()>>) {
    if let Some(h) = handle.take() {
        h.abort();
    }
}

fn link_is_still_up(registry: &Registry, expected_iface: &str) -> bool {
    matches!(
        &*registry.link.borrow(),
        LinkStatus::Up { iface } if iface == expected_iface
    )
}

// ── Helpers ───────────────────────────────────────────────────────────────────

/// Apply the DHCP lease to the interface using `ip` commands.
///
/// Uses busybox `ip` (symlinked in the rootfs).  Errors are warnings — the
/// address may already be set (e.g. second DHCP on same lease).
async fn apply_lease(lease: &katana_platform::dhcp::DhcpLease) {
    let ip_arg = format!("{}/{}", lease.ip, lease.prefix_len);
    let iface = &lease.interface;

    let addr_status = tokio::process::Command::new("ip")
        .args(["addr", "add", &ip_arg, "dev", iface])
        .output()
        .await;
    match addr_status {
        Ok(output) if output.status.success() => info!(iface, ip = %ip_arg, "ip addr add OK"),
        Ok(_) => {} // non-zero is usually EEXIST — ignore
        Err(e) => warn!(iface, error = %e, "ip addr add error"),
    }

    // Bring the interface UP if it is not already (the link controller confirmed
    // operstate=UP but the interface flag may still need setting).
    let _ = tokio::process::Command::new("ip")
        .args(["link", "set", iface, "up"])
        .output()
        .await;

    if let Some(gw) = lease.gateway {
        let gw_str = gw.to_string();
        // Delete any existing default route before adding the new one.
        let _ = tokio::process::Command::new("ip")
            .args(["route", "del", "default"])
            .output()
            .await;
        let route_status = tokio::process::Command::new("ip")
            .args(["route", "add", "default", "via", &gw_str, "dev", iface])
            .output()
            .await;
        match route_status {
            Ok(output) if output.status.success() => {
                info!(iface, gateway = %gw_str, "default route set")
            }
            Ok(_) => {}
            Err(e) => warn!(iface, error = %e, "ip route add error"),
        }
    }
}

fn write_resolv_conf(dns_servers: &[std::net::Ipv4Addr], gateway: Option<std::net::Ipv4Addr>) {
    // Strip loopback — katana-init does not run a local DNS resolver, so
    // 127.x / ::1 in a DHCP Option 6 response would be a router misconfiguration
    // that would break resolution entirely.
    let mut effective: Vec<std::net::Ipv4Addr> = dns_servers
        .iter()
        .copied()
        .filter(|ip| !ip.is_loopback())
        .collect();

    // If Option 6 supplied no usable servers, fall back to the gateway.
    // Consumer and enterprise routers almost universally act as DNS forwarders.
    if effective.is_empty() {
        if let Some(gw) = gateway {
            if !gw.is_loopback() {
                info!(
                    gateway = %gw,
                    "DhcpController: DHCP Option 6 absent — falling back to gateway as DNS"
                );
                effective.push(gw);
            }
        }
    }

    let content: String = effective
        .iter()
        .map(|ip| format!("nameserver {ip}\n"))
        .collect();

    // /run/resolv.conf lives on tmpfs — always writable, every boot.
    // Write here unconditionally; the dashboard and dns_cache both check this
    // path.  /etc/resolv.conf on a squashfs rootfs is read-only (no overlay),
    // so a write attempt there returns EROFS; we try it as a best-effort
    // convenience but never rely on it succeeding.
    let _ = std::fs::create_dir_all("/run");
    match std::fs::write("/run/resolv.conf", &content) {
        Ok(()) => {
            if effective.is_empty() {
                warn!("DhcpController: no DNS servers from DHCP and no gateway — /run/resolv.conf written empty");
            } else {
                info!(
                    servers = ?effective,
                    "DhcpController: wrote {} nameserver(s) to /run/resolv.conf",
                    effective.len()
                );
            }
        }
        Err(e) => warn!(error = %e, "DhcpController: failed to write /run/resolv.conf"),
    }
    // Best-effort: also write /etc/resolv.conf so tools that don't know about
    // /run/resolv.conf find the correct servers.  Silently ignored on EROFS.
    let _ = std::fs::write("/etc/resolv.conf", &content);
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
                apply_lease(&new_lease).await;
                write_resolv_conf(&new_lease.dns_servers, new_lease.gateway);

                if new_lease.ip != lease.ip || new_lease.dns_servers != lease.dns_servers {
                    let gateway = new_lease.gateway.map(|g| g.to_string());
                    let dns_servers: Vec<String> = new_lease
                        .dns_servers
                        .iter()
                        .map(|a| a.to_string())
                        .collect();
                    let _ = registry.address.send(AddressStatus::Assigned {
                        iface: new_lease.interface.clone(),
                        ip,
                        gateway,
                        dns_servers,
                    });
                    registry.notify();
                }

                lease = new_lease;
            }
            Err(e) => {
                warn!(error = %e, "DhcpController: lease renewal failed — clearing address");
                let _ = registry.address.send(AddressStatus::None);
                registry.notify();
                return;
            }
        }
    }
}
