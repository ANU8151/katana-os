#![allow(unsafe_code)] // raw netlink socket / sockaddr_nl + recv() / send()

use std::os::fd::FromRawFd;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;

use futures::FutureExt;
use tracing::{info, warn};

use crate::registry::{LinkStatus, Registry};

/// NetworkLinkController — runs forever, monitoring and managing physical NIC state.
///
/// Boot sequence:
///   1. `scan_and_bring_up()` — sends `RTM_NEWLINK + IFF_UP` for every physical
///      interface that is not already admin-UP (equivalent to `ip link set eth0 up`).
///      Runs in a blocking thread (synchronous netlink send/recv).
///   2. Fast-path sysfs check — link may already be operstate=up by the time the
///      kernel processes the flag change.
///   3. `AF_NETLINK / NETLINK_ROUTE` event loop bound to `RTMGRP_LINK` plus
///      IPv4/IPv6 address groups.
///      Wrapped in `AsyncFd` — zero CPU while waiting for kernel push events.
///      Parses `RTM_NEWLINK` / `RTM_DELLINK` for `IFLA_OPERSTATE` changes.
///      Also detects newly-appearing admin-DOWN physical NICs (hotplug) and brings them UP.
///   4. Outer retry loop: if the netlink socket fails (transient ENOMEM,
///      EMFILE, etc.) we run sysfs polling for one backoff window then
///      try to reopen — never permanently degrading to polling.
///
/// Called by `main.rs` as a detached tokio task.
pub async fn run(registry: Arc<Registry>) {
    // ── 0. Bring all physical NICs UP ─────────────────────────────────────────
    // send+recv are blocking syscalls; run on the blocking thread pool so we
    // don't stall the tokio executor.
    tokio::task::spawn_blocking(scan_and_bring_up).await.ok();

    // Give the kernel a moment to process the IFF_UP flag change and emit
    // RTM_NEWLINK notifications so the fast-path sysfs check sees operstate=up.
    tokio::time::sleep(std::time::Duration::from_millis(250)).await;

    // ── 1. Fast-path: link already UP (common on second/subsequent boots) ─────
    if let Some(iface) = sysfs_any_link_up() {
        info!(iface = %iface, "NetworkLinkController: physical NIC already UP");
        registry.link.send_replace(LinkStatus::Up { iface });
        registry.notify();
    }

    // Permanent sysfs safety net.  Some physical drivers emit incomplete or
    // coalesced RTM_NEWLINK transitions during aggressive cable flaps.  Netlink
    // remains the primary event source, but this low-frequency poll guarantees
    // that carrier restoration eventually reaches DhcpController even if the
    // kernel drops or merges an UP notification.
    let sysfs_registry = Arc::clone(&registry);
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(1));
        loop {
            interval.tick().await;
            sync_sysfs_link_state(&sysfs_registry);
        }
    });

    // ── 2. Netlink supervisor loop ────────────────────────────────────────────
    // This loop is intentionally permanent. A clean socket close, a normal I/O
    // error, or even a panic inside one session must only reset the netlink
    // socket; it must never terminate the controller task.
    loop {
        let session = AssertUnwindSafe(run_netlink_session(&registry)).catch_unwind();
        match session.await {
            Err(_) => {
                warn!(
                    "NetworkLinkController: netlink session panicked — \
                     syncing sysfs state and reopening socket"
                );
            }
            Ok(Ok(())) => {
                warn!(
                    "NetworkLinkController: netlink session ended cleanly — \
                     syncing sysfs state and reopening socket"
                );
            }
            Ok(Err(reason)) => {
                warn!(
                    reason,
                    "NetworkLinkController: netlink session ended — \
                     syncing sysfs state and reopening socket"
                );
            }
        }
        run_sysfs_poll_for(Arc::clone(&registry), std::time::Duration::from_secs(1)).await;
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    }
}

/// One netlink monitoring session.  Returns `Err(reason)` when the session
/// should be restarted, `Ok(())` when the watcher should exit cleanly.
async fn run_netlink_session(registry: &Arc<Registry>) -> Result<(), &'static str> {
    let fd = unsafe {
        libc::socket(
            libc::AF_NETLINK,
            libc::SOCK_RAW | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC,
            libc::NETLINK_ROUTE,
        )
    };
    if fd < 0 {
        return Err("AF_NETLINK socket() failed");
    }

    let mut nl_addr: libc::sockaddr_nl = unsafe { std::mem::zeroed() };
    nl_addr.nl_family = libc::AF_NETLINK as libc::sa_family_t;
    nl_addr.nl_pid = 0;
    nl_addr.nl_groups = 1 | 0x10 | 0x100; // RTMGRP_LINK | RTMGRP_IPV4_IFADDR | RTMGRP_IPV6_IFADDR
    let bind_rc = unsafe {
        libc::bind(
            fd,
            &nl_addr as *const libc::sockaddr_nl as *const libc::sockaddr,
            std::mem::size_of::<libc::sockaddr_nl>() as libc::socklen_t,
        )
    };
    if bind_rc < 0 {
        unsafe { libc::close(fd) };
        return Err("bind RTMGRP_LINK failed");
    }

    let owned = unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) };
    let async_fd = tokio::io::unix::AsyncFd::new(owned).map_err(|_| "AsyncFd::new failed")?;

    info!("NetworkLinkController: monitoring RTMGRP_LINK/RTMGRP_*_IFADDR (event-driven, zero CPU)");
    let mut buf = vec![0u8; 8192];

    loop {
        match async_fd.readable().await {
            Err(_) => {
                return Err("AsyncFd readable error");
            }
            Ok(mut guard) => {
                let result = guard.try_io(|inner| {
                    use std::os::unix::io::AsRawFd;
                    let n = unsafe {
                        libc::recv(
                            inner.as_raw_fd(),
                            buf.as_mut_ptr().cast::<libc::c_void>(),
                            buf.len(),
                            0,
                        )
                    };
                    if n < 0 {
                        Err(std::io::Error::last_os_error())
                    } else {
                        Ok(n as usize)
                    }
                });
                match result {
                    Ok(Ok(0)) => {
                        return Err("netlink recv returned EOF");
                    }
                    Ok(Ok(n)) => {
                        // Returns any newly-discovered admin-DOWN physical NICs.
                        let to_bring_up = process_netlink_messages(registry, &buf[..n]);
                        if !to_bring_up.is_empty() {
                            tokio::task::spawn_blocking(move || {
                                for (name, ifindex) in to_bring_up {
                                    bring_up_via_netlink(&name, ifindex);
                                }
                            });
                        }
                    }
                    Ok(Err(e)) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                    Ok(Err(e)) => {
                        warn!(error = %e, "NetworkLinkController: recv error — reopening socket");
                        return Err("netlink recv error");
                    }
                    Err(_) => {} // try_io returned WouldBlock
                }
            }
        }
    }
}

// ── Startup scan and bring-up ─────────────────────────────────────────────────

/// Scan `/sys/class/net/` and send `RTM_NEWLINK + IFF_UP` for every physical
/// NIC that is not already admin-UP.
///
/// Called via `spawn_blocking`; may use synchronous blocking I/O.
fn scan_and_bring_up() {
    let Ok(entries) = std::fs::read_dir("/sys/class/net") else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if is_virtual_iface(&name) {
            continue;
        }

        // `/sys/class/net/<iface>/flags` is a hex string of the admin flags.
        // Bit 0x1 = IFF_UP (admin state, independent of carrier/operstate).
        let flags_hex =
            std::fs::read_to_string(format!("/sys/class/net/{name}/flags")).unwrap_or_default();
        let admin_flags =
            u32::from_str_radix(flags_hex.trim().trim_start_matches("0x"), 16).unwrap_or(0);
        if admin_flags & 0x1 != 0 {
            // Already admin-UP; the event loop will track operstate changes.
            continue;
        }

        let ifindex_str =
            std::fs::read_to_string(format!("/sys/class/net/{name}/ifindex")).unwrap_or_default();
        let Ok(ifindex) = ifindex_str.trim().parse::<u32>() else {
            continue;
        };

        bring_up_via_netlink(&name, ifindex);
    }
}

/// Send an `RTM_NEWLINK` request to the kernel that sets `IFF_UP` on the
/// given interface (equivalent to `ip link set <iface> up`).
///
/// Wire layout (little-endian, x86_64):
/// ```text
/// [0..16)  nlmsghdr  { len=32, type=RTM_NEWLINK, flags=REQUEST|ACK, seq=1, pid=0 }
/// [16..32) ifinfomsg { family=0, pad=0, type=0, index=<ifindex>,
///                      flags=IFF_UP, change=IFF_UP }
/// ```
/// `ifi_change = IFF_UP` limits the kernel to only modifying that single bit.
///
/// Opens a dedicated blocking `AF_NETLINK` socket, sends the request, and
/// waits for the `NLMSG_ERROR` ACK. Must be called from a blocking context
/// (e.g., `tokio::task::spawn_blocking`).
fn bring_up_via_netlink(name: &str, ifindex: u32) {
    info!(
        iface = %name,
        ifindex,
        "NetworkLinkController: RTM_NEWLINK IFF_UP — bringing physical NIC UP"
    );

    const RTM_NEWLINK: u16 = 16;
    const NLM_F_REQUEST: u16 = 0x0001;
    const NLM_F_ACK: u16 = 0x0004;
    const NLMSG_ERROR: u16 = 2;
    const IFF_UP: u32 = 0x0001;

    // Build the 32-byte request.
    let mut req = [0u8; 32];
    req[0..4].copy_from_slice(&32u32.to_ne_bytes()); // nlmsg_len
    req[4..6].copy_from_slice(&RTM_NEWLINK.to_ne_bytes()); // nlmsg_type
    req[6..8].copy_from_slice(&(NLM_F_REQUEST | NLM_F_ACK).to_ne_bytes()); // nlmsg_flags
    req[8..12].copy_from_slice(&1u32.to_ne_bytes()); // nlmsg_seq
                                                     // nlmsghdr(16) + ifi_family(1) + ifi_pad(1) + ifi_type(2) = offset 20 for ifi_index
    req[20..24].copy_from_slice(&ifindex.to_ne_bytes()); // ifi_index
                                                         // offset 24: ifi_flags, offset 28: ifi_change
    req[24..28].copy_from_slice(&IFF_UP.to_ne_bytes()); // ifi_flags
    req[28..32].copy_from_slice(&IFF_UP.to_ne_bytes()); // ifi_change

    // Dedicated blocking NETLINK_ROUTE socket for this one request.
    let fd = unsafe {
        libc::socket(
            libc::AF_NETLINK,
            libc::SOCK_RAW | libc::SOCK_CLOEXEC, // blocking — needed for recv ACK
            libc::NETLINK_ROUTE,
        )
    };
    if fd < 0 {
        warn!(
            iface = %name,
            error = %std::io::Error::last_os_error(),
            "NetworkLinkController: netlink socket for bring-up failed"
        );
        return;
    }

    let sent = unsafe { libc::send(fd, req.as_ptr().cast(), req.len(), 0) };
    if sent < 0 {
        warn!(
            iface = %name,
            error = %std::io::Error::last_os_error(),
            "NetworkLinkController: RTM_NEWLINK send failed"
        );
        unsafe { libc::close(fd) };
        return;
    }

    // Wait for NLMSG_ERROR ACK (kernel processes this in < 1 ms).
    let mut resp = [0u8; 64];
    let n = unsafe { libc::recv(fd, resp.as_mut_ptr().cast(), resp.len(), 0) };
    unsafe { libc::close(fd) };

    if n < 0 {
        warn!(
            iface = %name,
            error = %std::io::Error::last_os_error(),
            "NetworkLinkController: ACK recv failed"
        );
        return;
    }

    // NLMSG_ERROR layout: nlmsghdr(16) + err_code(i32 at offset 16).
    // err_code = 0 → success; err_code < 0 → negated errno.
    if (n as usize) >= 20 {
        let msg_type = u16::from_ne_bytes(resp[4..6].try_into().unwrap_or([0; 2]));
        if msg_type == NLMSG_ERROR {
            let err_code = i32::from_ne_bytes(resp[16..20].try_into().unwrap_or([0; 4]));
            if err_code < 0 {
                warn!(
                    iface = %name,
                    os_error = -err_code,
                    "NetworkLinkController: bring-up rejected by kernel"
                );
                return;
            }
        }
    }

    info!(iface = %name, "NetworkLinkController: IFF_UP set — waiting for carrier");
}

// ── Netlink event parser ──────────────────────────────────────────────────────

/// Parse one or more netlink messages from `buf`.
///
/// Returns a list of `(name, ifindex)` for physical NICs that appeared via
/// `RTM_NEWLINK` but are still admin-DOWN — the caller schedules a bring-up
/// for each.
fn process_netlink_messages(registry: &Registry, buf: &[u8]) -> Vec<(String, u32)> {
    // Wire layout (little-endian on x86):
    //   [0..16)  nlmsghdr  { len:u32, type:u16, flags:u16, seq:u32, pid:u32 }
    //   [16..32) ifinfomsg { family:u8, pad:u8, type:u16, index:i32,
    //                        flags:u32, change:u32 }
    //   [32..)   rtattr chain { len:u16, type:u16, data:[u8] } (4-byte aligned)
    const RTM_NEWLINK: u16 = 16;
    const RTM_DELLINK: u16 = 17;
    const RTM_NEWADDR: u16 = 20;
    const RTM_DELADDR: u16 = 21;
    const IFLA_IFNAME: u16 = 3;
    const IFLA_OPERSTATE: u16 = 16;
    const IFF_RUNNING: u32 = 0x40;
    const IFF_LOWER_UP: u32 = 0x10000;
    const NLMSG_HDRLEN: usize = 16;
    const IFINFOMSG_LEN: usize = 16;

    let mut msg_start = 0usize;
    let mut to_bring_up: Vec<(String, u32)> = Vec::new();

    while msg_start + NLMSG_HDRLEN <= buf.len() {
        let msg = &buf[msg_start..];

        let Some(nlmsg_len) = msg
            .get(0..4)
            .and_then(|b| b.try_into().ok())
            .map(u32::from_ne_bytes)
        else {
            break;
        };
        let nlmsg_len = nlmsg_len as usize;

        let Some(nlmsg_type) = msg
            .get(4..6)
            .and_then(|b| b.try_into().ok())
            .map(u16::from_ne_bytes)
        else {
            break;
        };

        if nlmsg_len < NLMSG_HDRLEN || msg_start + nlmsg_len > buf.len() {
            break;
        }

        if matches!(nlmsg_type, RTM_NEWADDR | RTM_DELADDR) {
            registry.notify();
        } else if matches!(nlmsg_type, RTM_NEWLINK | RTM_DELLINK) {
            // ifinfomsg.ifi_index at NLMSG_HDRLEN + 4
            let ifi_index = msg
                .get(NLMSG_HDRLEN + 4..NLMSG_HDRLEN + 8)
                .and_then(|b| b.try_into().ok())
                .map(u32::from_ne_bytes)
                .unwrap_or(0);

            // ifinfomsg.ifi_flags at NLMSG_HDRLEN + 8
            let ifi_flags = msg
                .get(NLMSG_HDRLEN + 8..NLMSG_HDRLEN + 12)
                .and_then(|b| b.try_into().ok())
                .map(u32::from_ne_bytes)
                .unwrap_or(0);
            let is_admin_up = (ifi_flags & 0x1) != 0; // IFF_UP
            let running = (ifi_flags & IFF_RUNNING) != 0;
            let lower_up = (ifi_flags & IFF_LOWER_UP) != 0;

            let (mut iface_name, mut operstate) = (String::new(), 0u8);

            let attrs_start = NLMSG_HDRLEN + IFINFOMSG_LEN;
            if nlmsg_len > attrs_start {
                let attrs = &msg[attrs_start..nlmsg_len];
                let mut pos = 0usize;
                while pos + 4 <= attrs.len() {
                    let rta_len =
                        u16::from_ne_bytes(attrs[pos..pos + 2].try_into().unwrap_or([0; 2]))
                            as usize;
                    let rta_type =
                        u16::from_ne_bytes(attrs[pos + 2..pos + 4].try_into().unwrap_or([0; 2]));
                    if rta_len < 4 || pos + rta_len > attrs.len() {
                        break;
                    }
                    let data = &attrs[pos + 4..pos + rta_len];
                    match rta_type {
                        IFLA_IFNAME => {
                            iface_name = std::str::from_utf8(data)
                                .unwrap_or("")
                                .trim_end_matches('\0')
                                .to_string();
                        }
                        IFLA_OPERSTATE if !data.is_empty() => {
                            operstate = data[0];
                        }
                        _ => {}
                    }
                    let aligned = ((rta_len + 3) & !3).max(4);
                    pos += aligned;
                }
            }

            if !iface_name.is_empty() && !is_virtual_iface(&iface_name) {
                let current_up = matches!(
                    *registry.link.borrow(),
                    LinkStatus::Up { ref iface } if iface == &iface_name
                );

                let sysfs_carrier = sysfs_iface_carrier_up(&iface_name);
                let carrier_up =
                    is_admin_up && ((running && lower_up) || sysfs_carrier == Some(true));
                info!(
                    iface = %iface_name,
                    admin_up = is_admin_up,
                    iff_running = running,
                    iff_lower_up = lower_up,
                    operstate,
                    sysfs_carrier = ?sysfs_carrier,
                    carrier_up,
                    "NetworkLinkController: RTM_NEWLINK carrier flags mapped"
                );

                if nlmsg_type == RTM_DELLINK || !carrier_up {
                    let current_down = matches!(
                        *registry.link.borrow(),
                        LinkStatus::Down { ref iface } if iface == &iface_name
                    );
                    if current_up || !current_down {
                        warn!(
                            iface = %iface_name,
                            admin_up = is_admin_up,
                            iff_running = running,
                            iff_lower_up = lower_up,
                            operstate,
                            sysfs_carrier = ?sysfs_carrier,
                            "NetworkLinkController: physical NIC carrier DOWN"
                        );
                        registry.link.send_replace(LinkStatus::Down {
                            iface: iface_name.clone(),
                        });
                        registry.notify();
                    }
                    // RTM_NEWLINK for a physical NIC that is still admin-DOWN
                    // (e.g. USB NIC plugged in while running) — schedule bring-up.
                    if nlmsg_type == RTM_NEWLINK && !is_admin_up && ifi_index > 0 {
                        to_bring_up.push((iface_name.clone(), ifi_index));
                    }
                } else if carrier_up && !current_up {
                    info!(
                        iface = %iface_name,
                        admin_up = is_admin_up,
                        iff_running = running,
                        iff_lower_up = lower_up,
                        operstate,
                        sysfs_carrier = ?sysfs_carrier,
                        "NetworkLinkController: physical NIC carrier UP"
                    );
                    registry
                        .link
                        .send_replace(LinkStatus::Up { iface: iface_name });
                    registry.notify();
                }
            }
        }

        let next = msg_start + ((nlmsg_len + 3) & !3);
        if next <= msg_start {
            break;
        }
        msg_start = next;
    }

    to_bring_up
}

// ── Sysfs poll fallback ───────────────────────────────────────────────────────

/// Bounded sysfs polling.  Used as a transient backstop while we wait to retry
/// the netlink socket — never as a permanent degradation path.
async fn run_sysfs_poll_for(registry: Arc<Registry>, duration: std::time::Duration) {
    let deadline = tokio::time::Instant::now() + duration;
    let mut interval = tokio::time::interval(std::time::Duration::from_millis(500));
    loop {
        interval.tick().await;
        sync_sysfs_link_state(&registry);
        if tokio::time::Instant::now() >= deadline {
            return;
        }
    }
}

fn sync_sysfs_link_state(registry: &Registry) {
    match sysfs_any_link_up() {
        Some(iface) => {
            let already_up = matches!(
                *registry.link.borrow(),
                LinkStatus::Up { iface: ref current } if current == &iface
            );
            if !already_up {
                info!(iface = %iface, "NetworkLinkController: link UP (sysfs poll)");
                registry.link.send_replace(LinkStatus::Up { iface });
                registry.notify();
            }
        }
        None => {
            let current_iface = match &*registry.link.borrow() {
                LinkStatus::Down { .. } => return,
                LinkStatus::Up { iface } => iface.clone(),
                LinkStatus::Unknown => "unknown".to_string(),
            };
            warn!(iface = %current_iface, "NetworkLinkController: link DOWN (sysfs poll)");
            registry.link.send_replace(LinkStatus::Down {
                iface: current_iface,
            });
            registry.notify();
        }
    }
}

// ── Helpers ───────────────────────────────────────────────────────────────────

/// Return the name of the first physical NIC with carrier, or `None`.
pub(crate) fn sysfs_any_link_up() -> Option<String> {
    let entries = std::fs::read_dir("/sys/class/net").ok()?;
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if is_virtual_iface(&name) {
            continue;
        }
        let oper_up = sysfs_iface_operstate_up(&name);
        let carrier_up = sysfs_iface_carrier_up(&name).unwrap_or(false);
        if oper_up && carrier_up {
            return Some(name);
        }
    }
    None
}

fn sysfs_iface_operstate_up(iface: &str) -> bool {
    std::fs::read_to_string(format!("/sys/class/net/{iface}/operstate"))
        .map(|s| s.trim() == "up")
        .unwrap_or(false)
}

fn sysfs_iface_carrier_up(iface: &str) -> Option<bool> {
    std::fs::read_to_string(format!("/sys/class/net/{iface}/carrier"))
        .ok()
        .map(|s| s.trim() == "1")
}

/// Return `true` for loopback and well-known virtual interface types that
/// should never be passed to `DhcpController`.
pub(crate) fn is_virtual_iface(name: &str) -> bool {
    matches!(name, "lo" | "sit0" | "ip6tnl0")
        || name.starts_with("dummy")
        || name.starts_with("docker")
        || name.starts_with("erspan")
        || name.starts_with("gre")
        || name.starts_with("ip6gre")
        || name.starts_with("veth")
        || name.starts_with("virbr")
        || name.starts_with("tun")
        || name.starts_with("tap")
        || name.starts_with("bond")
        || name.starts_with("br-")
        || name.starts_with("vlan")
        || name.starts_with("vxlan")
        || name
            .strip_prefix("ktb")
            .or_else(|| name.strip_prefix("ktw"))
            .is_some_and(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_hexdigit()))
}

#[cfg(test)]
mod tests {
    use super::is_virtual_iface;

    #[test]
    fn workload_links_cannot_replace_the_dhcp_uplink() {
        for iface in ["ktb3e8", "ktw012345abcdef", "vxlan1000"] {
            assert!(is_virtual_iface(iface), "{iface}");
        }
        for iface in ["eth0", "enp0s3", "ktbridge"] {
            assert!(!is_virtual_iface(iface), "{iface}");
        }
    }
}
