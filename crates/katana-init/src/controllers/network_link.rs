use std::os::fd::FromRawFd;
use std::sync::Arc;

use tracing::{info, warn};

use crate::registry::{LinkStatus, Registry};

/// NetworkLinkController — runs forever, updating the Registry on every link event.
///
/// Architecture:
///   1. Fast-path sysfs check (already-UP NICs on second boot).
///   2. Open `AF_NETLINK / NETLINK_ROUTE` socket, bind to `RTMGRP_LINK` (group 1).
///   3. Wrap fd in `AsyncFd` — zero CPU while waiting for kernel push events.
///   4. Parse `RTM_NEWLINK` / `RTM_DELLINK` messages and update `registry.link`.
///   5. On UP: `registry.notify()` wakes all `wait_for_deps()` callers.
///   6. Falls back to 500ms sysfs polling if the Netlink socket cannot be opened.
///
/// Called by `main.rs` as a detached tokio task; runs for the lifetime of the process.
pub async fn run(registry: Arc<Registry>) {
    // Fast path: link may already be UP (common on reboot, post-apply-config boot).
    if let Some(iface) = sysfs_any_link_up() {
        info!(iface = %iface, "NetworkLinkController: physical NIC link already UP");
        let _ = registry.link.send(LinkStatus::Up { iface });
        registry.notify();
    }

    // Open AF_NETLINK socket for ongoing event-driven monitoring.
    let fd = unsafe {
        libc::socket(
            libc::AF_NETLINK,
            libc::SOCK_RAW | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC,
            libc::NETLINK_ROUTE,
        )
    };
    if fd < 0 {
        warn!("NetworkLinkController: AF_NETLINK socket failed — falling back to sysfs poll");
        run_sysfs_poll(registry).await;
        return;
    }

    // Bind to RTMGRP_LINK (nl_groups bit 0 = group 1).
    // Zero-initialize the struct; nl_pad is Padding<u16> in libc — cannot use literal.
    let mut nl_addr: libc::sockaddr_nl = unsafe { std::mem::zeroed() };
    nl_addr.nl_family = libc::AF_NETLINK as libc::sa_family_t;
    nl_addr.nl_pid = 0;
    nl_addr.nl_groups = 1; // RTMGRP_LINK
    let bind_rc = unsafe {
        libc::bind(
            fd,
            &nl_addr as *const libc::sockaddr_nl as *const libc::sockaddr,
            std::mem::size_of::<libc::sockaddr_nl>() as libc::socklen_t,
        )
    };
    if bind_rc < 0 {
        unsafe { libc::close(fd) };
        warn!("NetworkLinkController: bind RTMGRP_LINK failed — falling back to sysfs poll");
        run_sysfs_poll(registry).await;
        return;
    }

    let owned = unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) };
    let async_fd = match tokio::io::unix::AsyncFd::new(owned) {
        Ok(f) => f,
        Err(e) => {
            warn!(error = %e, "NetworkLinkController: AsyncFd::new failed — falling back to sysfs poll");
            run_sysfs_poll(registry).await;
            return;
        }
    };

    info!("NetworkLinkController: listening on RTMGRP_LINK (event-driven, zero CPU)");
    let mut buf = vec![0u8; 8192];

    loop {
        match async_fd.readable().await {
            Err(e) => {
                warn!(error = %e, "NetworkLinkController: AsyncFd error — restarting as sysfs poll");
                break;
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
                    Ok(Ok(n)) => process_netlink_messages(&registry, &buf[..n]),
                    Ok(Err(e)) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                    Ok(Err(e)) => warn!(error = %e, "NetworkLinkController: recv error"),
                    Err(_) => {} // try_io WouldBlock
                }
            }
        }
    }

    // If the event loop breaks, degrade to sysfs polling.
    run_sysfs_poll(registry).await;
}

// ── Netlink message parser ────────────────────────────────────────────────────

fn process_netlink_messages(registry: &Registry, buf: &[u8]) {
    // Wire layout (little-endian on x86):
    //   [0..16)  nlmsghdr  { len:u32, type:u16, flags:u16, seq:u32, pid:u32 }
    //   [16..32) ifinfomsg { family:u8, pad:u8, type:u16, index:i32, flags:u32, change:u32 }
    //   [32..)   rtattr chain { len:u16, type:u16, data:[u8] } (4-byte aligned)
    const RTM_NEWLINK: u16 = 16;
    const RTM_DELLINK: u16 = 17;
    const IFLA_IFNAME: u16 = 3;
    const IFLA_OPERSTATE: u16 = 16;
    const IF_OPER_UP: u8 = 6;
    const NLMSG_HDRLEN: usize = 16;
    const IFINFOMSG_LEN: usize = 16;

    let mut msg_start = 0usize;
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

        if matches!(nlmsg_type, RTM_NEWLINK | RTM_DELLINK) {
            let (mut iface_name, mut operstate) = (String::new(), 0u8);

            let attrs_start = NLMSG_HDRLEN + IFINFOMSG_LEN;
            if nlmsg_len > attrs_start {
                let attrs = &msg[attrs_start..nlmsg_len];
                let mut pos = 0usize;
                while pos + 4 <= attrs.len() {
                    let rta_len = u16::from_ne_bytes(
                        attrs[pos..pos + 2].try_into().unwrap_or([0; 2]),
                    ) as usize;
                    let rta_type = u16::from_ne_bytes(
                        attrs[pos + 2..pos + 4].try_into().unwrap_or([0; 2]),
                    );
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

                if nlmsg_type == RTM_DELLINK || operstate != IF_OPER_UP {
                    if current_up {
                        warn!(iface = %iface_name, "NetworkLinkController: physical NIC link DOWN");
                        let _ = registry.link.send(LinkStatus::Down {
                            iface: iface_name,
                        });
                        registry.notify();
                    }
                } else if operstate == IF_OPER_UP && !current_up {
                    info!(iface = %iface_name, "NetworkLinkController: physical NIC link UP");
                    let _ = registry.link.send(LinkStatus::Up { iface: iface_name });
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
}

// ── Sysfs poll fallback ───────────────────────────────────────────────────────

async fn run_sysfs_poll(registry: Arc<Registry>) {
    let mut interval = tokio::time::interval(std::time::Duration::from_millis(500));
    loop {
        interval.tick().await;
        let up = sysfs_any_link_up();
        let was_up = matches!(*registry.link.borrow(), LinkStatus::Up { .. });
        match (was_up, up) {
            (false, Some(iface)) => {
                info!(iface = %iface, "NetworkLinkController: link UP (sysfs poll)");
                let _ = registry.link.send(LinkStatus::Up { iface });
                registry.notify();
            }
            (true, None) => {
                warn!("NetworkLinkController: link DOWN (sysfs poll)");
                let _ = registry.link.send(LinkStatus::Down {
                    iface: "unknown".into(),
                });
                registry.notify();
            }
            _ => {}
        }
    }
}

// ── Helpers ───────────────────────────────────────────────────────────────────

pub(crate) fn sysfs_any_link_up() -> Option<String> {
    let entries = std::fs::read_dir("/sys/class/net").ok()?;
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if is_virtual_iface(&name) {
            continue;
        }
        let up = std::fs::read_to_string(entry.path().join("operstate"))
            .map(|s| s.trim() == "up")
            .unwrap_or(false);
        if up {
            return Some(name);
        }
    }
    None
}

pub(crate) fn is_virtual_iface(name: &str) -> bool {
    matches!(name, "lo" | "sit0" | "ip6tnl0")
        || name.starts_with("dummy")
        || name.starts_with("docker")
        || name.starts_with("veth")
        || name.starts_with("virbr")
}
