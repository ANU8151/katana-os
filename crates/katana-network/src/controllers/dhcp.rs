use std::sync::Arc;

use tokio::task::JoinHandle;
use tracing::{info, warn};

use crate::registry::{AddressStatus, ConnectivityStatus, LinkStatus, Registry};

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

    loop {
        tokio::select! {
            changed = link_rx.changed() => {
                if changed.is_err() {
                    break;
                }
                let status = link_rx.borrow().clone();
                match status {
                    LinkStatus::Up { iface } => {
                        // Link-UP events after a flap must always start a clean
                        // DHCP instance. Abort stale acquire/renew tasks even
                        // when the interface name is unchanged.
                        abort_task(&mut acquire_handle, "DHCP acquisition");
                        abort_task(&mut renew_handle, "DHCP renewal");
                        if let Some(lease) = active_lease.take() {
                            clear_lease(&lease, false).await;
                        }

                        info!(iface = %iface, "DhcpController: link UP — starting fresh DHCP acquisition");
                        let _ = registry.address.send(AddressStatus::None);
                        let _ = registry.connectivity.send(ConnectivityStatus::Unknown);
                        registry.notify();

                        let registry2 = Arc::clone(&registry);
                        acquire_handle = Some(tokio::spawn(async move {
                            acquire_loop(registry2, iface).await
                        }));
                    }
                    LinkStatus::Down { iface } => {
                        warn!(iface = %iface, "DhcpController: link DOWN — cancelling DHCP and clearing address");
                        abort_task(&mut acquire_handle, "DHCP acquisition");
                        abort_task(&mut renew_handle, "DHCP renewal");
                        if let Some(lease) = active_lease.take() {
                            clear_lease(&lease, true).await;
                        }
                        let _ = registry.address.send(AddressStatus::None);
                        let _ = registry.connectivity.send(ConnectivityStatus::Degraded {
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
                        let _ = registry.address.send(AddressStatus::None);
                        let _ = registry.connectivity.send(ConnectivityStatus::Unknown);
                        registry.notify();
                    }
                }
            }
            result = async { acquire_handle.as_mut().expect("guarded acquire handle").await }, if acquire_handle.is_some() => {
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
                        let _ = registry.address.send(AddressStatus::None);
                        registry.notify();
                    }
                }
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
                    let _ = registry.address.send(AddressStatus::None);
                    registry.notify();
                    tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                    continue;
                }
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
                registry.notify();
                return Some(lease);
            }
            Err(e) => {
                warn!(iface = %iface, error = %e, "DhcpController: DHCP acquisition failed");
                let _ = registry.address.send(AddressStatus::None);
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

#[allow(unsafe_code)]
mod netdev {
    use std::ffi::CString;
    use std::net::Ipv4Addr;
    use std::os::fd::RawFd;

    use katana_platform::dhcp::DhcpLease;

    const RTF_UP: libc::c_ushort = 0x0001;
    const RTF_GATEWAY: libc::c_ushort = 0x0002;
    #[cfg(target_env = "musl")]
    type IoctlRequest = libc::c_int;
    #[cfg(not(target_env = "musl"))]
    type IoctlRequest = libc::c_ulong;

    pub fn apply_ipv4_lease(lease: &DhcpLease) -> std::io::Result<()> {
        let fd = inet_ioctl_socket()?;
        let result = (|| {
            set_ipv4_addr(fd, &lease.interface, lease.ip)?;
            set_ipv4_netmask(fd, &lease.interface, prefix_to_netmask(lease.prefix_len))?;
            set_link_up(fd, &lease.interface)?;
            if let Some(gateway) = lease.gateway {
                let _ = delete_default_route(fd, &lease.interface);
                if let Err(error) = add_default_route(fd, &lease.interface, gateway) {
                    if error.raw_os_error() != Some(libc::EEXIST) {
                        return Err(error);
                    }
                }
            }
            Ok(())
        })();
        // SAFETY: fd was returned by socket(2) and is owned by this function.
        unsafe {
            libc::close(fd);
        }
        result
    }

    pub fn clear_ipv4_lease(lease: &DhcpLease) -> std::io::Result<()> {
        let fd = inet_ioctl_socket()?;
        let result = (|| {
            if lease.gateway.is_some() {
                let _ = delete_default_route(fd, &lease.interface);
            }
            set_ipv4_addr(fd, &lease.interface, Ipv4Addr::UNSPECIFIED)?;
            Ok(())
        })();
        // SAFETY: fd was returned by socket(2) and is owned by this function.
        unsafe {
            libc::close(fd);
        }
        result
    }

    fn inet_ioctl_socket() -> std::io::Result<RawFd> {
        // SAFETY: socket arguments are constants. The returned fd is checked.
        let fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0) };
        if fd < 0 {
            Err(std::io::Error::last_os_error())
        } else {
            Ok(fd)
        }
    }

    fn set_ipv4_addr(fd: RawFd, iface: &str, ip: Ipv4Addr) -> std::io::Result<()> {
        let mut ifr = named_ifreq(iface)?;
        ifr.ifr_ifru.ifru_addr = sockaddr_for(ip);
        ioctl_ifreq(fd, ioctl_request(libc::SIOCSIFADDR), &mut ifr)
    }

    fn set_ipv4_netmask(fd: RawFd, iface: &str, mask: Ipv4Addr) -> std::io::Result<()> {
        let mut ifr = named_ifreq(iface)?;
        ifr.ifr_ifru.ifru_netmask = sockaddr_for(mask);
        ioctl_ifreq(fd, ioctl_request(libc::SIOCSIFNETMASK), &mut ifr)
    }

    fn set_link_up(fd: RawFd, iface: &str) -> std::io::Result<()> {
        let mut ifr = named_ifreq(iface)?;
        ioctl_ifreq(fd, ioctl_request(libc::SIOCGIFFLAGS), &mut ifr)?;
        // SAFETY: SIOCGIFFLAGS initialized the flags union member.
        let current = unsafe { ifr.ifr_ifru.ifru_flags };
        ifr.ifr_ifru.ifru_flags = current | (libc::IFF_UP as libc::c_short);
        ioctl_ifreq(fd, ioctl_request(libc::SIOCSIFFLAGS), &mut ifr)
    }

    fn add_default_route(fd: RawFd, iface: &str, gateway: Ipv4Addr) -> std::io::Result<()> {
        let mut dev = CString::new(iface).map_err(invalid_input)?;
        let mut route = default_route(iface, &mut dev, gateway)?;
        ioctl_route(fd, ioctl_request(libc::SIOCADDRT), &mut route)
    }

    fn delete_default_route(fd: RawFd, iface: &str) -> std::io::Result<()> {
        let mut dev = CString::new(iface).map_err(invalid_input)?;
        let mut route = default_route(iface, &mut dev, Ipv4Addr::UNSPECIFIED)?;
        ioctl_route(fd, ioctl_request(libc::SIOCDELRT), &mut route)
    }

    fn default_route(
        iface: &str,
        dev: &mut CString,
        gateway: Ipv4Addr,
    ) -> std::io::Result<libc::rtentry> {
        if iface.len() >= libc::IFNAMSIZ {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "interface name too long",
            ));
        }

        // SAFETY: rtentry is a plain C struct; zero is the kernel API's default
        // for all padding and optional route fields.
        let mut route: libc::rtentry = unsafe { std::mem::zeroed() };
        route.rt_dst = sockaddr_for(Ipv4Addr::UNSPECIFIED);
        route.rt_genmask = sockaddr_for(Ipv4Addr::UNSPECIFIED);
        route.rt_gateway = sockaddr_for(gateway);
        route.rt_flags = if gateway.is_unspecified() {
            RTF_UP
        } else {
            RTF_UP | RTF_GATEWAY
        };
        route.rt_dev = dev.as_ptr() as *mut libc::c_char;
        Ok(route)
    }

    fn named_ifreq(iface: &str) -> std::io::Result<libc::ifreq> {
        if iface.len() >= libc::IFNAMSIZ {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "interface name too long",
            ));
        }

        // SAFETY: ifreq is a plain C struct; all fields are set before ioctl use.
        let mut ifr: libc::ifreq = unsafe { std::mem::zeroed() };
        for (dst, src) in ifr.ifr_name.iter_mut().zip(iface.as_bytes()) {
            *dst = *src as libc::c_char;
        }
        Ok(ifr)
    }

    fn sockaddr_for(ip: Ipv4Addr) -> libc::sockaddr {
        let inaddr = libc::in_addr {
            s_addr: u32::from(ip).to_be(),
        };
        let sockaddr = libc::sockaddr_in {
            sin_family: libc::AF_INET as libc::sa_family_t,
            sin_port: 0,
            sin_addr: inaddr,
            sin_zero: [0; 8],
        };

        // SAFETY: sockaddr_in and sockaddr have compatible initial layout for
        // AF_INET kernel ioctls. The destination is zeroed first so padding is
        // deterministic.
        unsafe {
            let mut out: libc::sockaddr = std::mem::zeroed();
            std::ptr::copy_nonoverlapping(
                &sockaddr as *const libc::sockaddr_in as *const u8,
                &mut out as *mut libc::sockaddr as *mut u8,
                std::mem::size_of::<libc::sockaddr_in>(),
            );
            out
        }
    }

    fn prefix_to_netmask(prefix: u8) -> Ipv4Addr {
        let prefix = prefix.min(32);
        let mask = if prefix == 0 {
            0
        } else {
            u32::MAX << (32 - prefix)
        };
        Ipv4Addr::from(mask)
    }

    fn ioctl_ifreq(fd: RawFd, request: IoctlRequest, ifr: &mut libc::ifreq) -> std::io::Result<()> {
        // SAFETY: fd is an AF_INET SOCK_DGRAM socket and ifr points to a valid
        // mutable ifreq for the duration of the syscall.
        let rc = unsafe { libc::ioctl(fd, request, ifr as *mut libc::ifreq) };
        if rc < 0 {
            Err(std::io::Error::last_os_error())
        } else {
            Ok(())
        }
    }

    fn ioctl_route(
        fd: RawFd,
        request: IoctlRequest,
        route: &mut libc::rtentry,
    ) -> std::io::Result<()> {
        // SAFETY: fd is an AF_INET SOCK_DGRAM socket and route points to a valid
        // mutable rtentry for the duration of the syscall.
        let rc = unsafe { libc::ioctl(fd, request, route as *mut libc::rtentry) };
        if rc < 0 {
            Err(std::io::Error::last_os_error())
        } else {
            Ok(())
        }
    }

    fn invalid_input(error: impl std::fmt::Display) -> std::io::Error {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, error.to_string())
    }

    #[cfg(target_env = "musl")]
    fn ioctl_request(request: libc::c_ulong) -> IoctlRequest {
        request as IoctlRequest
    }

    #[cfg(not(target_env = "musl"))]
    fn ioctl_request(request: libc::c_ulong) -> IoctlRequest {
        request
    }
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
                    let _ = registry.address.send(AddressStatus::None);
                    registry.notify();
                    return;
                }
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
