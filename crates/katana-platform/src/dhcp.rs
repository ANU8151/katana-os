//! Native Rust DHCPv4 client.
//!
//! Replaces busybox `udhcpc`.  Uses raw UDP sockets (AF_INET, SOCK_DGRAM,
//! SO_BROADCAST, SO_BINDTODEVICE) and the `dhcproto` crate for
//! DISCOVER → OFFER → REQUEST → ACK exchange.
//!
//! Standard DHCP options handled:
//!   - 1  Subnet mask
//!   - 3  Router (gateway)
//!   - 6  DNS servers
//!   - 42 NTP servers
//!   - 51 Lease time
//!
//! After `dhcp_acquire` returns `Ok(DhcpLease)` the caller is responsible for
//! applying the address to the interface via `rtnetlink` and writing DNS via
//! the existing `set_dns` logic.

use std::net::{Ipv4Addr, SocketAddrV4};
use std::time::Duration;

use dhcproto::v4::{
    Decodable, Encodable, Message, MessageType, OptionCode, CLIENT_PORT, SERVER_PORT,
};
use tracing::{debug, info, warn};

/// A successfully acquired DHCP lease.
#[derive(Debug, Clone)]
pub struct DhcpLease {
    pub interface: String,
    pub ip: Ipv4Addr,
    pub prefix_len: u8,
    pub gateway: Option<Ipv4Addr>,
    pub dns_servers: Vec<Ipv4Addr>,
    pub ntp_servers: Vec<Ipv4Addr>,
    pub lease_secs: u32,
}

/// Acquire a DHCP lease on the given interface.
///
/// Sends DISCOVER, waits for OFFER, sends REQUEST, waits for ACK.
/// Times out after ~10 seconds.
pub async fn dhcp_acquire(iface: &str) -> anyhow::Result<DhcpLease> {
    let xid: u32 = {
        let mut buf = [0u8; 4];
        std::fs::File::open("/dev/urandom")
            .and_then(|mut f| {
                use std::io::Read;
                f.read_exact(&mut buf).map(|_| buf)
            })
            .unwrap_or([0xde, 0xad, 0xbe, 0xef]);
        u32::from_be_bytes(buf)
    };

    let mac = read_mac(iface)?;

    // ── DISCOVER ──────────────────────────────────────────────────────────────
    let discover = build_discover(xid, &mac);
    let sock = bind_udp_socket(iface)?;

    send_broadcast(&sock, &discover).await?;
    debug!(iface, xid, "DHCP DISCOVER sent");

    // ── OFFER ─────────────────────────────────────────────────────────────────
    let offer = recv_with_timeout(&sock, xid, MessageType::Offer, Duration::from_secs(5)).await?;
    let offered_ip = offer.yiaddr();
    let server_id = extract_server_id(&offer).unwrap_or(Ipv4Addr::BROADCAST);
    debug!(iface, ?offered_ip, ?server_id, "DHCP OFFER received");

    // ── REQUEST ───────────────────────────────────────────────────────────────
    let request = build_request(xid, &mac, offered_ip, server_id);
    send_broadcast(&sock, &request).await?;
    debug!(iface, xid, "DHCP REQUEST sent");

    // ── ACK ───────────────────────────────────────────────────────────────────
    let ack = recv_with_timeout(&sock, xid, MessageType::Ack, Duration::from_secs(5)).await?;
    let acked_ip = ack.yiaddr();

    let lease = parse_lease(iface, acked_ip, &ack);
    info!(
        iface,
        ip = %lease.ip,
        prefix = lease.prefix_len,
        gateway = ?lease.gateway,
        lease_secs = lease.lease_secs,
        "DHCP ACK — lease acquired"
    );

    Ok(lease)
}

/// Send a DHCPRELEASE for an existing lease (best-effort, fire-and-forget).
///
/// The server is told the lease is no longer needed so its address pool entry
/// is freed.  RFC 2131 §4.4.6: RELEASE is unicast to the server identifier.
/// We do not wait for an ACK — there is no DHCPRELEASE-ACK in the protocol.
///
/// Errors are returned but treated as informational by callers: a failed
/// release just means the server keeps the lease bound until natural expiry.
pub async fn dhcp_release(lease: &DhcpLease) -> anyhow::Result<()> {
    let xid: u32 = {
        let mut buf = [0u8; 4];
        std::fs::File::open("/dev/urandom")
            .and_then(|mut f| {
                use std::io::Read;
                f.read_exact(&mut buf).map(|_| buf)
            })
            .unwrap_or([0xfe, 0xed, 0xfa, 0xce]);
        u32::from_be_bytes(buf)
    };

    let mac = read_mac(&lease.interface)?;
    let server_id = lease.gateway.unwrap_or(Ipv4Addr::BROADCAST);
    let payload = build_release(xid, &mac, lease.ip, server_id);

    let sock = bind_udp_socket(&lease.interface)?;
    // RELEASE is normally unicast to the server, but on many networks the
    // gateway acts as the relay and broadcast still reaches it.  We have no
    // routing table entry for the server here, so broadcast is the safe path.
    send_broadcast(&sock, &payload).await?;

    info!(
        iface = %lease.interface,
        ip = %lease.ip,
        "DHCP RELEASE sent"
    );
    Ok(())
}

/// Renew an existing DHCP lease (unicast REQUEST to the server).
pub async fn dhcp_renew(lease: &DhcpLease) -> anyhow::Result<DhcpLease> {
    let xid: u32 = {
        let mut buf = [0u8; 4];
        std::fs::File::open("/dev/urandom")
            .and_then(|mut f| {
                use std::io::Read;
                f.read_exact(&mut buf).map(|_| buf)
            })
            .unwrap_or([0xca, 0xfe, 0xba, 0xbe]);
        u32::from_be_bytes(buf)
    };

    let mac = read_mac(&lease.interface)?;
    let server_id = lease.gateway.unwrap_or(Ipv4Addr::BROADCAST);
    let request = build_request(xid, &mac, lease.ip, server_id);

    let sock = bind_udp_socket(&lease.interface)?;
    send_broadcast(&sock, &request).await?;

    let ack = recv_with_timeout(&sock, xid, MessageType::Ack, Duration::from_secs(10)).await?;
    let acked_ip = ack.yiaddr();
    let renewed = parse_lease(&lease.interface, acked_ip, &ack);

    info!(
        iface = %lease.interface,
        ip = %renewed.ip,
        lease_secs = renewed.lease_secs,
        "DHCP lease renewed"
    );

    Ok(renewed)
}

// ── Internals ─────────────────────────────────────────────────────────────────

fn read_mac(iface: &str) -> anyhow::Result<[u8; 6]> {
    let hex = std::fs::read_to_string(format!("/sys/class/net/{iface}/address"))
        .map_err(|e| anyhow::anyhow!("read MAC for {iface}: {e}"))?;
    let hex = hex.trim();
    let parts: Vec<&str> = hex.split(':').collect();
    if parts.len() != 6 {
        anyhow::bail!("unexpected MAC format: {hex}");
    }
    let mut mac = [0u8; 6];
    for (i, p) in parts.iter().enumerate() {
        mac[i] =
            u8::from_str_radix(p, 16).map_err(|e| anyhow::anyhow!("parse MAC byte {p}: {e}"))?;
    }
    Ok(mac)
}

/// Bind a `SOCK_DGRAM` socket on port 68, bound to the given interface.
fn bind_udp_socket(iface: &str) -> anyhow::Result<tokio::net::UdpSocket> {
    use std::net::UdpSocket;

    let sock = UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, CLIENT_PORT))
        .map_err(|e| anyhow::anyhow!("bind UDP: {e}"))?;

    // SO_BROADCAST
    sock.set_broadcast(true)
        .map_err(|e| anyhow::anyhow!("SO_BROADCAST: {e}"))?;

    // SO_BINDTODEVICE — requires root
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::io::AsRawFd;
        let iface_c =
            std::ffi::CString::new(iface).map_err(|e| anyhow::anyhow!("interface name: {e}"))?;
        let rc = unsafe {
            libc::setsockopt(
                sock.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_BINDTODEVICE,
                iface_c.as_ptr() as *const libc::c_void,
                iface_c.as_bytes_with_nul().len() as libc::socklen_t,
            )
        };
        if rc != 0 {
            return Err(anyhow::anyhow!(
                "SO_BINDTODEVICE on {iface}: {}",
                std::io::Error::last_os_error()
            ));
        }
    }

    sock.set_nonblocking(true)
        .map_err(|e| anyhow::anyhow!("set_nonblocking: {e}"))?;

    tokio::net::UdpSocket::from_std(sock).map_err(|e| anyhow::anyhow!("tokio UDP socket: {e}"))
}

fn build_discover(xid: u32, mac: &[u8; 6]) -> Vec<u8> {
    let mut msg = Message::default();
    msg.set_xid(xid)
        .set_chaddr(mac)
        .set_flags(dhcproto::v4::Flags::default().set_broadcast());
    msg.opts_mut()
        .insert(dhcproto::v4::DhcpOption::MessageType(MessageType::Discover));
    msg.opts_mut()
        .insert(dhcproto::v4::DhcpOption::ParameterRequestList(vec![
            OptionCode::SubnetMask,
            OptionCode::Router,
            OptionCode::DomainNameServer,
            OptionCode::TimeServer, // NTP
            OptionCode::AddressLeaseTime,
        ]));
    encode_msg(&msg)
}

fn build_release(xid: u32, mac: &[u8; 6], client_ip: Ipv4Addr, server_id: Ipv4Addr) -> Vec<u8> {
    let mut msg = Message::default();
    msg.set_xid(xid).set_chaddr(mac).set_ciaddr(client_ip);
    msg.opts_mut()
        .insert(dhcproto::v4::DhcpOption::MessageType(MessageType::Release));
    msg.opts_mut()
        .insert(dhcproto::v4::DhcpOption::ServerIdentifier(server_id));
    encode_msg(&msg)
}

fn build_request(xid: u32, mac: &[u8; 6], requested_ip: Ipv4Addr, server_id: Ipv4Addr) -> Vec<u8> {
    let mut msg = Message::default();
    msg.set_xid(xid)
        .set_chaddr(mac)
        .set_flags(dhcproto::v4::Flags::default().set_broadcast());
    msg.opts_mut()
        .insert(dhcproto::v4::DhcpOption::MessageType(MessageType::Request));
    msg.opts_mut()
        .insert(dhcproto::v4::DhcpOption::RequestedIpAddress(requested_ip));
    msg.opts_mut()
        .insert(dhcproto::v4::DhcpOption::ServerIdentifier(server_id));
    msg.opts_mut()
        .insert(dhcproto::v4::DhcpOption::ParameterRequestList(vec![
            OptionCode::SubnetMask,
            OptionCode::Router,
            OptionCode::DomainNameServer,
            OptionCode::TimeServer,
            OptionCode::AddressLeaseTime,
        ]));
    encode_msg(&msg)
}

fn encode_msg(msg: &Message) -> Vec<u8> {
    let mut buf = Vec::new();
    msg.encode(&mut dhcproto::encoder::Encoder::new(&mut buf))
        .unwrap_or_else(|e| warn!("DHCP encode error: {e}"));
    buf
}

async fn send_broadcast(sock: &tokio::net::UdpSocket, payload: &[u8]) -> anyhow::Result<()> {
    let dst = SocketAddrV4::new(Ipv4Addr::BROADCAST, SERVER_PORT);
    sock.send_to(payload, dst)
        .await
        .map_err(|e| anyhow::anyhow!("send DHCP: {e}"))?;
    Ok(())
}

/// Wait up to `timeout` for a DHCP reply matching `xid` and `msg_type`.
async fn recv_with_timeout(
    sock: &tokio::net::UdpSocket,
    xid: u32,
    msg_type: MessageType,
    timeout: Duration,
) -> anyhow::Result<Message> {
    let deadline = tokio::time::Instant::now() + timeout;
    let mut buf = vec![0u8; 576];

    loop {
        let now = tokio::time::Instant::now();
        if now >= deadline {
            anyhow::bail!("DHCP timeout waiting for {msg_type:?}");
        }
        let remaining = deadline.saturating_duration_since(now);
        match tokio::time::timeout(
            remaining.min(Duration::from_secs(1)),
            sock.recv_from(&mut buf),
        )
        .await
        {
            Ok(Ok((n, _))) => {
                if let Ok(msg) = Message::decode(&mut dhcproto::decoder::Decoder::new(&buf[..n])) {
                    if msg.xid() != xid {
                        continue;
                    }
                    if let Some(dhcproto::v4::DhcpOption::MessageType(t)) =
                        msg.opts().get(OptionCode::MessageType)
                    {
                        if *t == msg_type {
                            return Ok(msg);
                        }
                    }
                }
            }
            Ok(Err(ref e))
                if e.kind() == std::io::ErrorKind::WouldBlock
                    || e.kind() == std::io::ErrorKind::TimedOut =>
            {
                continue;
            }
            Ok(Err(e)) => {
                warn!("DHCP recv error: {e}");
                continue;
            }
            Err(_) => continue,
        }
    }
}

fn extract_server_id(msg: &Message) -> Option<Ipv4Addr> {
    if let Some(dhcproto::v4::DhcpOption::ServerIdentifier(ip)) =
        msg.opts().get(OptionCode::ServerIdentifier)
    {
        Some(*ip)
    } else {
        None
    }
}

fn parse_lease(iface: &str, ip: Ipv4Addr, msg: &Message) -> DhcpLease {
    let opts = msg.opts();

    let prefix_len = opts
        .get(OptionCode::SubnetMask)
        .and_then(|o| {
            if let dhcproto::v4::DhcpOption::SubnetMask(mask) = o {
                Some(mask_to_prefix(*mask))
            } else {
                None
            }
        })
        .unwrap_or(24);

    let gateway = opts.get(OptionCode::Router).and_then(|o| {
        if let dhcproto::v4::DhcpOption::Router(routers) = o {
            routers.first().copied()
        } else {
            None
        }
    });

    let dns_servers = opts
        .get(OptionCode::DomainNameServer)
        .and_then(|o| {
            if let dhcproto::v4::DhcpOption::DomainNameServer(servers) = o {
                Some(servers.clone())
            } else {
                None
            }
        })
        .unwrap_or_default();

    let ntp_servers = opts
        .get(OptionCode::TimeServer)
        .and_then(|o| {
            if let dhcproto::v4::DhcpOption::TimeServer(servers) = o {
                Some(servers.clone())
            } else {
                None
            }
        })
        .unwrap_or_default();

    let lease_secs = opts
        .get(OptionCode::AddressLeaseTime)
        .and_then(|o| {
            if let dhcproto::v4::DhcpOption::AddressLeaseTime(secs) = o {
                Some(*secs)
            } else {
                None
            }
        })
        .unwrap_or(3600);

    DhcpLease {
        interface: iface.to_string(),
        ip,
        prefix_len,
        gateway,
        dns_servers,
        ntp_servers,
        lease_secs,
    }
}

fn mask_to_prefix(mask: Ipv4Addr) -> u8 {
    u32::from(mask).leading_ones() as u8
}

// libc is available transitively through nix but we need it directly.
extern crate libc;
