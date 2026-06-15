//! Native Rust DHCPv4 client.
//!
//! Replaces busybox `udhcpc`. Uses AF_PACKET raw sockets wrapped in Tokio
//! `AsyncFd` so DISCOVER/REQUEST can be transmitted before the interface has
//! any IPv4 address and without relying on kernel L3 routing.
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

use std::net::Ipv4Addr;
use std::os::fd::{AsRawFd, RawFd};
use std::time::Duration;

use dhcproto::v4::{
    Decodable, Encodable, Message, MessageType, OptionCode, CLIENT_PORT, SERVER_PORT,
};
use tokio::io::unix::AsyncFd;
use tokio::io::Interest;
use tracing::{debug, info, warn};

const ETH_HEADER_LEN: usize = 14;
const IPV4_HEADER_LEN: usize = 20;
const UDP_HEADER_LEN: usize = 8;
const ETH_P_IP: u16 = libc::ETH_P_IP as u16;
const ETH_P_IP_BE: u16 = ETH_P_IP.to_be();
const IP_PROTO_UDP: u8 = 17;
const BROADCAST_MAC: [u8; 6] = [0xff; 6];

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
    let sock = RawDhcpSocket::bind(iface)?;

    send_broadcast(&sock, &mac, &discover, Ipv4Addr::UNSPECIFIED).await?;
    debug!(iface, xid, "DHCP DISCOVER sent");

    // ── OFFER ─────────────────────────────────────────────────────────────────
    let offer = recv_with_timeout(&sock, xid, MessageType::Offer, Duration::from_secs(5)).await?;
    let offered_ip = offer.yiaddr();
    let server_id = extract_server_id(&offer).unwrap_or(Ipv4Addr::BROADCAST);
    debug!(iface, ?offered_ip, ?server_id, "DHCP OFFER received");

    // ── REQUEST ───────────────────────────────────────────────────────────────
    let request = build_request(xid, &mac, offered_ip, server_id);
    send_broadcast(&sock, &mac, &request, Ipv4Addr::UNSPECIFIED).await?;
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

    let sock = RawDhcpSocket::bind(&lease.interface)?;
    // RELEASE is normally unicast to the server, but on many networks the
    // gateway acts as the relay and broadcast still reaches it.  We have no
    // routing table entry for the server here, so broadcast is the safe path.
    send_broadcast(&sock, &mac, &payload, lease.ip).await?;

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

    let sock = RawDhcpSocket::bind(&lease.interface)?;
    send_broadcast(&sock, &mac, &request, lease.ip).await?;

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

struct RawPacketFd {
    fd: RawFd,
    ifindex: i32,
}

impl RawPacketFd {
    fn open(iface: &str) -> anyhow::Result<Self> {
        let iface_c =
            std::ffi::CString::new(iface).map_err(|e| anyhow::anyhow!("interface name: {e}"))?;
        let ifindex = unsafe { libc::if_nametoindex(iface_c.as_ptr()) };
        if ifindex == 0 {
            return Err(anyhow::anyhow!(
                "if_nametoindex({iface}): {}",
                std::io::Error::last_os_error()
            ));
        }

        let fd = unsafe {
            libc::socket(
                libc::AF_PACKET,
                libc::SOCK_RAW | libc::SOCK_CLOEXEC,
                (libc::ETH_P_IP as u16).to_be() as i32,
            )
        };
        if fd < 0 {
            return Err(anyhow::anyhow!(
                "open AF_PACKET raw socket on {iface}: {}",
                std::io::Error::last_os_error()
            ));
        }

        let socket = Self {
            fd,
            ifindex: ifindex as i32,
        };
        if let Err(error) = socket.set_nonblocking().and_then(|_| socket.bind()) {
            drop(socket);
            return Err(error);
        }
        Ok(socket)
    }

    fn set_nonblocking(&self) -> anyhow::Result<()> {
        let flags = unsafe { libc::fcntl(self.fd, libc::F_GETFL) };
        if flags < 0 {
            return Err(anyhow::anyhow!(
                "fcntl(F_GETFL) raw DHCP socket: {}",
                std::io::Error::last_os_error()
            ));
        }
        let rc = unsafe { libc::fcntl(self.fd, libc::F_SETFL, flags | libc::O_NONBLOCK) };
        if rc < 0 {
            return Err(anyhow::anyhow!(
                "fcntl(F_SETFL O_NONBLOCK) raw DHCP socket: {}",
                std::io::Error::last_os_error()
            ));
        }
        Ok(())
    }

    fn bind(&self) -> anyhow::Result<()> {
        let addr = libc::sockaddr_ll {
            sll_family: libc::AF_PACKET as libc::c_ushort,
            sll_protocol: ETH_P_IP_BE,
            sll_ifindex: self.ifindex,
            sll_hatype: 0,
            sll_pkttype: 0,
            sll_halen: 0,
            sll_addr: [0; 8],
        };
        let rc = unsafe {
            libc::bind(
                self.fd,
                &addr as *const libc::sockaddr_ll as *const libc::sockaddr,
                std::mem::size_of::<libc::sockaddr_ll>() as libc::socklen_t,
            )
        };
        if rc < 0 {
            return Err(anyhow::anyhow!(
                "bind AF_PACKET raw DHCP socket: {}",
                std::io::Error::last_os_error()
            ));
        }
        Ok(())
    }

    fn send_frame(&self, frame: &[u8]) -> std::io::Result<usize> {
        let mut addr = libc::sockaddr_ll {
            sll_family: libc::AF_PACKET as libc::c_ushort,
            sll_protocol: ETH_P_IP_BE,
            sll_ifindex: self.ifindex,
            sll_hatype: 0,
            sll_pkttype: 0,
            sll_halen: 6,
            sll_addr: [0; 8],
        };
        addr.sll_addr[..6].copy_from_slice(&BROADCAST_MAC);
        let rc = unsafe {
            libc::sendto(
                self.fd,
                frame.as_ptr() as *const libc::c_void,
                frame.len(),
                0,
                &addr as *const libc::sockaddr_ll as *const libc::sockaddr,
                std::mem::size_of::<libc::sockaddr_ll>() as libc::socklen_t,
            )
        };
        if rc < 0 {
            Err(std::io::Error::last_os_error())
        } else {
            Ok(rc as usize)
        }
    }

    fn recv_frame(&self, buf: &mut [u8]) -> std::io::Result<usize> {
        let rc = unsafe {
            libc::recvfrom(
                self.fd,
                buf.as_mut_ptr() as *mut libc::c_void,
                buf.len(),
                0,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        if rc < 0 {
            Err(std::io::Error::last_os_error())
        } else {
            Ok(rc as usize)
        }
    }
}

impl AsRawFd for RawPacketFd {
    fn as_raw_fd(&self) -> RawFd {
        self.fd
    }
}

impl Drop for RawPacketFd {
    fn drop(&mut self) {
        unsafe {
            libc::close(self.fd);
        }
    }
}

struct RawDhcpSocket {
    fd: AsyncFd<RawPacketFd>,
}

impl RawDhcpSocket {
    fn bind(iface: &str) -> anyhow::Result<Self> {
        let fd = RawPacketFd::open(iface)?;
        Ok(Self {
            fd: AsyncFd::new(fd).map_err(|e| anyhow::anyhow!("AsyncFd raw DHCP socket: {e}"))?,
        })
    }

    async fn send_frame(&self, frame: &[u8]) -> anyhow::Result<usize> {
        self.fd
            .async_io(Interest::WRITABLE, |inner| inner.send_frame(frame))
            .await
            .map_err(|e| anyhow::anyhow!("send raw DHCP frame: {e}"))
    }

    async fn recv_frame(&self, buf: &mut [u8]) -> anyhow::Result<usize> {
        loop {
            let mut guard = self
                .fd
                .readable()
                .await
                .map_err(|e| anyhow::anyhow!("raw DHCP socket readable: {e}"))?;
            match guard.try_io(|inner| inner.get_ref().recv_frame(buf)) {
                Ok(Ok(n)) => return Ok(n),
                Ok(Err(e)) => return Err(anyhow::anyhow!("recv raw DHCP frame: {e}")),
                Err(_would_block) => continue,
            }
        }
    }
}

async fn send_broadcast(
    sock: &RawDhcpSocket,
    mac: &[u8; 6],
    payload: &[u8],
    src_ip: Ipv4Addr,
) -> anyhow::Result<()> {
    let frame = build_dhcp_frame(mac, payload, src_ip)?;
    let sent = sock.send_frame(&frame).await?;
    if sent != frame.len() {
        anyhow::bail!("short raw DHCP send: sent {sent} of {}", frame.len());
    }
    Ok(())
}

/// Wait up to `timeout` for a DHCP reply matching `xid` and `msg_type`.
async fn recv_with_timeout(
    sock: &RawDhcpSocket,
    xid: u32,
    msg_type: MessageType,
    timeout: Duration,
) -> anyhow::Result<Message> {
    let deadline = tokio::time::Instant::now() + timeout;
    let mut buf = vec![0u8; 2048];

    loop {
        let now = tokio::time::Instant::now();
        if now >= deadline {
            anyhow::bail!("DHCP timeout waiting for {msg_type:?}");
        }
        let remaining = deadline.saturating_duration_since(now);
        match tokio::time::timeout(
            remaining.min(Duration::from_secs(1)),
            sock.recv_frame(&mut buf),
        )
        .await
        {
            Ok(Ok(n)) => {
                if let Some(payload) = extract_dhcp_payload(&buf[..n]) {
                    let Ok(msg) = Message::decode(&mut dhcproto::decoder::Decoder::new(payload))
                    else {
                        continue;
                    };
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
            Ok(Err(e)) => {
                warn!("DHCP recv error: {e}");
                continue;
            }
            Err(_) => continue,
        }
    }
}

fn build_dhcp_frame(mac: &[u8; 6], payload: &[u8], src_ip: Ipv4Addr) -> anyhow::Result<Vec<u8>> {
    let ip_total_len = IPV4_HEADER_LEN
        .checked_add(UDP_HEADER_LEN)
        .and_then(|len| len.checked_add(payload.len()))
        .ok_or_else(|| anyhow::anyhow!("DHCP frame length overflow"))?;
    if ip_total_len > u16::MAX as usize {
        anyhow::bail!("DHCP frame too large: {ip_total_len} bytes");
    }
    let udp_len = UDP_HEADER_LEN + payload.len();
    if udp_len > u16::MAX as usize {
        anyhow::bail!("DHCP UDP payload too large: {udp_len} bytes");
    }

    let mut frame = vec![0u8; ETH_HEADER_LEN + ip_total_len];

    // Ethernet II header.
    frame[0..6].copy_from_slice(&BROADCAST_MAC);
    frame[6..12].copy_from_slice(mac);
    frame[12..14].copy_from_slice(&ETH_P_IP.to_be_bytes());

    let ip_start = ETH_HEADER_LEN;
    let udp_start = ip_start + IPV4_HEADER_LEN;
    let payload_start = udp_start + UDP_HEADER_LEN;

    // IPv4 header.
    frame[ip_start] = 0x45; // version=4, IHL=5
    frame[ip_start + 1] = 0; // DSCP/ECN
    frame[ip_start + 2..ip_start + 4].copy_from_slice(&(ip_total_len as u16).to_be_bytes());
    frame[ip_start + 4..ip_start + 6].copy_from_slice(&0u16.to_be_bytes()); // identification
    frame[ip_start + 6..ip_start + 8].copy_from_slice(&0u16.to_be_bytes()); // flags/fragment
    frame[ip_start + 8] = 64; // TTL
    frame[ip_start + 9] = IP_PROTO_UDP;
    frame[ip_start + 10..ip_start + 12].copy_from_slice(&0u16.to_be_bytes());
    frame[ip_start + 12..ip_start + 16].copy_from_slice(&src_ip.octets());
    frame[ip_start + 16..ip_start + 20].copy_from_slice(&Ipv4Addr::BROADCAST.octets());
    let ip_checksum = ones_complement_checksum(&frame[ip_start..udp_start]);
    frame[ip_start + 10..ip_start + 12].copy_from_slice(&ip_checksum.to_be_bytes());

    // UDP header.
    frame[udp_start..udp_start + 2].copy_from_slice(&CLIENT_PORT.to_be_bytes());
    frame[udp_start + 2..udp_start + 4].copy_from_slice(&SERVER_PORT.to_be_bytes());
    frame[udp_start + 4..udp_start + 6].copy_from_slice(&(udp_len as u16).to_be_bytes());
    frame[udp_start + 6..udp_start + 8].copy_from_slice(&0u16.to_be_bytes());
    frame[payload_start..].copy_from_slice(payload);
    let udp_checksum = udp_ipv4_checksum(
        src_ip,
        Ipv4Addr::BROADCAST,
        &frame[udp_start..payload_start + payload.len()],
    );
    frame[udp_start + 6..udp_start + 8].copy_from_slice(&udp_checksum.to_be_bytes());

    Ok(frame)
}

fn extract_dhcp_payload(frame: &[u8]) -> Option<&[u8]> {
    if frame.len() < ETH_HEADER_LEN + IPV4_HEADER_LEN + UDP_HEADER_LEN {
        return None;
    }
    if frame[12..14] != ETH_P_IP.to_be_bytes() {
        return None;
    }

    let ip_start = ETH_HEADER_LEN;
    let version = frame[ip_start] >> 4;
    let ihl = ((frame[ip_start] & 0x0f) as usize) * 4;
    if version != 4 || ihl < IPV4_HEADER_LEN {
        return None;
    }
    let udp_start = ip_start.checked_add(ihl)?;
    if frame.len() < udp_start + UDP_HEADER_LEN {
        return None;
    }
    if frame[ip_start + 9] != IP_PROTO_UDP {
        return None;
    }
    let total_len = u16::from_be_bytes([frame[ip_start + 2], frame[ip_start + 3]]) as usize;
    if total_len < ihl + UDP_HEADER_LEN {
        return None;
    }
    let ip_end = ip_start.checked_add(total_len)?;
    if frame.len() < ip_end {
        return None;
    }

    let src_port = u16::from_be_bytes([frame[udp_start], frame[udp_start + 1]]);
    let dst_port = u16::from_be_bytes([frame[udp_start + 2], frame[udp_start + 3]]);
    if src_port != SERVER_PORT || dst_port != CLIENT_PORT {
        return None;
    }
    let udp_len = u16::from_be_bytes([frame[udp_start + 4], frame[udp_start + 5]]) as usize;
    if udp_len < UDP_HEADER_LEN || udp_start.checked_add(udp_len)? > ip_end {
        return None;
    }
    Some(&frame[udp_start + UDP_HEADER_LEN..udp_start + udp_len])
}

fn udp_ipv4_checksum(src: Ipv4Addr, dst: Ipv4Addr, udp_segment: &[u8]) -> u16 {
    let mut pseudo = Vec::with_capacity(12 + udp_segment.len() + 1);
    pseudo.extend_from_slice(&src.octets());
    pseudo.extend_from_slice(&dst.octets());
    pseudo.push(0);
    pseudo.push(IP_PROTO_UDP);
    pseudo.extend_from_slice(&(udp_segment.len() as u16).to_be_bytes());
    pseudo.extend_from_slice(udp_segment);
    if pseudo.len() % 2 != 0 {
        pseudo.push(0);
    }
    let checksum = ones_complement_checksum(&pseudo);
    if checksum == 0 {
        0xffff
    } else {
        checksum
    }
}

fn ones_complement_checksum(bytes: &[u8]) -> u16 {
    let mut sum = 0u32;
    for chunk in bytes.chunks(2) {
        let word = if chunk.len() == 2 {
            u16::from_be_bytes([chunk[0], chunk[1]]) as u32
        } else {
            u16::from_be_bytes([chunk[0], 0]) as u32
        };
        sum = sum.wrapping_add(word);
        while sum > 0xffff {
            sum = (sum & 0xffff) + (sum >> 16);
        }
    }
    !(sum as u16)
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
