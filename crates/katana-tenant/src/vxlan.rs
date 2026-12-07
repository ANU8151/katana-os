#![allow(unsafe_code)]

use ipnet::Ipv4Net;
use nix::libc;
use std::os::fd::AsRawFd;
use tracing::{info, warn};

use crate::config::TenantEngineConfig;
use crate::error::{TenantError, TenantResult};

/// VXLAN overlay tunnel state for a tenant.
#[derive(Debug)]
#[allow(dead_code)]
pub struct VxlanTunnel {
    pub vni: u32,
    pub interface: String,
    pub subnet: Ipv4Net,
    pub netns: String,
    pub ifindex: u32,
}

/// Allocate the next available VNI from the pool.
pub fn allocate_vni(config: &TenantEngineConfig, used: &[u32]) -> TenantResult<u32> {
    let mut vni = config.vni_base;
    loop {
        if !used.contains(&vni) {
            return Ok(vni);
        }
        vni += 1;
        if vni > config.vni_base + config.max_tenants as u32 {
            return Err(TenantError::ResourceLimit {
                message: "VNI pool exhausted".into(),
            });
        }
    }
}

/// Allocate the next available subnet from the pool.
pub fn allocate_subnet(config: &TenantEngineConfig, used: &[Ipv4Net]) -> TenantResult<Ipv4Net> {
    let subnets = config
        .subnet_pool
        .subnets(config.tenant_prefix_len)
        .map_err(|e| TenantError::Network {
            message: format!("subnet iteration: {e}"),
        })?;

    for candidate in subnets {
        if !used
            .iter()
            .any(|used| crate::bridge::overlaps(candidate, *used))
        {
            return Ok(candidate);
        }
    }

    Err(TenantError::ResourceLimit {
        message: "subnet pool exhausted".into(),
    })
}

/// Create a VXLAN tunnel interface inside a tenant's network namespace.
///
/// Creates the VXLAN device in the host namespace via raw netlink, moves it
/// into the tenant netns, then configures an IP address and brings it up.
pub fn setup_vxlan(vni: u32, subnet: Ipv4Net, netns_name: &str) -> TenantResult<VxlanTunnel> {
    let iface = format!("vxlan{vni}");

    create_vxlan_netlink(&iface, vni)?;
    move_iface_to_netns(&iface, netns_name)?;
    configure_iface_in_netns(&iface, subnet, netns_name)?;
    let ifindex = crate::netns::run_in_netns(netns_name, || get_ifindex(&iface))?;

    info!(vni, %iface, ifindex, %subnet, netns = netns_name, "VXLAN tunnel created");

    Ok(VxlanTunnel {
        vni,
        interface: iface,
        subnet,
        netns: netns_name.to_string(),
        ifindex: ifindex as u32,
    })
}

/// Tear down a VXLAN tunnel by deleting the interface from the netns.
pub fn teardown_vxlan(vni: u32, netns_name: &str) -> TenantResult<()> {
    let iface = format!("vxlan{vni}");

    crate::netns::run_in_netns(netns_name, || {
        delete_iface_netlink(&iface)?;
        Ok(())
    })
    .unwrap_or_else(|e| {
        warn!(vni, %iface, netns = netns_name, error = %e, "VXLAN teardown failed (best-effort)");
    });

    info!(vni, %iface, "VXLAN tunnel torn down");
    Ok(())
}

// ── Netlink helpers ──────────────────────────────────────────────────────────

/// Open a netlink route socket.
fn netlink_socket() -> TenantResult<std::os::fd::OwnedFd> {
    use std::os::fd::FromRawFd;

    // SAFETY: socket(AF_NETLINK, SOCK_RAW|SOCK_CLOEXEC, NETLINK_ROUTE) creates
    // a netlink socket. All arguments are valid constants.
    let fd = unsafe {
        libc::socket(
            libc::AF_NETLINK,
            libc::SOCK_RAW | libc::SOCK_CLOEXEC,
            libc::NETLINK_ROUTE,
        )
    };

    if fd < 0 {
        return Err(TenantError::Network {
            message: format!("netlink socket: {}", std::io::Error::last_os_error()),
        });
    }

    // SAFETY: fd is a valid file descriptor just returned by socket().
    Ok(unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) })
}

/// Send a netlink message and check the ACK for errors.
fn netlink_send_and_ack(sock: &std::os::fd::OwnedFd, buf: &[u8]) -> TenantResult<()> {
    // SAFETY: send() on a valid netlink socket fd with a properly constructed buffer.
    let sent = unsafe { libc::send(sock.as_raw_fd(), buf.as_ptr().cast(), buf.len(), 0) };
    if sent < 0 {
        return Err(TenantError::Network {
            message: format!("netlink send: {}", std::io::Error::last_os_error()),
        });
    }

    let mut resp = [0u8; 1024];
    // SAFETY: recv() into a stack buffer from a valid socket fd.
    let n = unsafe { libc::recv(sock.as_raw_fd(), resp.as_mut_ptr().cast(), resp.len(), 0) };
    if n < 0 {
        return Err(TenantError::Network {
            message: format!("netlink recv: {}", std::io::Error::last_os_error()),
        });
    }

    // Check for netlink error in response (nlmsgerr at offset 16).
    if n >= 20 {
        let err_code = i32::from_ne_bytes([resp[16], resp[17], resp[18], resp[19]]);
        if err_code < 0 && err_code != -17 {
            // -17 = EEXIST, acceptable
            return Err(TenantError::Network {
                message: format!("netlink error: errno {}", -err_code),
            });
        }
    }

    Ok(())
}

/// NLA (netlink attribute) helper: append a u16-length-prefixed TLV.
fn nla_put(buf: &mut Vec<u8>, attr_type: u16, data: &[u8]) {
    let nla_len = (4 + data.len()) as u16;
    buf.extend_from_slice(&nla_len.to_ne_bytes());
    buf.extend_from_slice(&attr_type.to_ne_bytes());
    buf.extend_from_slice(data);
    // Pad to 4-byte alignment.
    while !buf.len().is_multiple_of(4) {
        buf.push(0);
    }
}

/// NLA helper for nested attributes: returns start offset, caller must fill length later.
fn nla_nest_start(buf: &mut Vec<u8>, attr_type: u16) -> usize {
    let start = buf.len();
    buf.extend_from_slice(&0u16.to_ne_bytes()); // length placeholder
    buf.extend_from_slice(&attr_type.to_ne_bytes());
    start
}

/// Fill the length of a nested NLA.
fn nla_nest_end(buf: &mut [u8], start: usize) {
    let len = (buf.len() - start) as u16;
    buf[start..start + 2].copy_from_slice(&len.to_ne_bytes());
}

const RTM_NEWLINK: u16 = 16;
const RTM_DELLINK: u16 = 17;
const RTM_NEWADDR: u16 = 20;
const NLM_F_REQUEST: u16 = 0x0001;
const NLM_F_CREATE: u16 = 0x0200;
const NLM_F_EXCL: u16 = 0x0400;
const NLM_F_ACK: u16 = 0x0004;
const IFLA_IFNAME: u16 = 3;
const IFLA_LINKINFO: u16 = 18;
const IFLA_INFO_KIND: u16 = 1;
const IFLA_INFO_DATA: u16 = 2;
const IFLA_NET_NS_FD: u16 = 28;
const IFLA_VXLAN_ID: u16 = 1;
const IFLA_VXLAN_PORT: u16 = 15;
const IFA_LOCAL: u16 = 2;
const IFA_ADDRESS: u16 = 1;

/// Write nlmsghdr + ifinfomsg header.
fn write_ifinfo_header(
    buf: &mut Vec<u8>,
    msg_type: u16,
    flags: u16,
    ifindex: i32,
    ifi_flags: u32,
    ifi_change: u32,
) {
    // nlmsghdr (16 bytes) — length filled later
    let hdr_pos = buf.len();
    buf.extend_from_slice(&0u32.to_ne_bytes()); // nlmsg_len placeholder
    buf.extend_from_slice(&msg_type.to_ne_bytes());
    buf.extend_from_slice(&(flags | NLM_F_ACK).to_ne_bytes());
    buf.extend_from_slice(&1u32.to_ne_bytes()); // seq
    buf.extend_from_slice(&0u32.to_ne_bytes()); // pid

    // ifinfomsg (16 bytes)
    buf.push(0); // ifi_family = AF_UNSPEC
    buf.push(0); // padding
    buf.extend_from_slice(&0u16.to_ne_bytes()); // ifi_type
    buf.extend_from_slice(&ifindex.to_ne_bytes()); // ifi_index
    buf.extend_from_slice(&ifi_flags.to_ne_bytes()); // ifi_flags
    buf.extend_from_slice(&ifi_change.to_ne_bytes()); // ifi_change

    let _ = hdr_pos; // used by caller to fill length
}

/// Fill the nlmsghdr length at the start of the buffer.
fn fill_nlmsg_len(buf: &mut [u8]) {
    let len = buf.len() as u32;
    buf[0..4].copy_from_slice(&len.to_ne_bytes());
}

/// Create a VXLAN interface via netlink RTM_NEWLINK.
fn create_vxlan_netlink(iface: &str, vni: u32) -> TenantResult<()> {
    let sock = netlink_socket()?;
    let mut buf = Vec::with_capacity(128);

    write_ifinfo_header(
        &mut buf,
        RTM_NEWLINK,
        NLM_F_REQUEST | NLM_F_CREATE | NLM_F_EXCL,
        0,
        0,
        0,
    );

    // IFLA_IFNAME
    let mut name_bytes = iface.as_bytes().to_vec();
    name_bytes.push(0); // null terminator
    nla_put(&mut buf, IFLA_IFNAME, &name_bytes);

    // IFLA_LINKINFO (nested)
    let linkinfo = nla_nest_start(&mut buf, IFLA_LINKINFO);
    {
        // IFLA_INFO_KIND = "vxlan"
        let mut kind = b"vxlan".to_vec();
        kind.push(0);
        nla_put(&mut buf, IFLA_INFO_KIND, &kind);

        // IFLA_INFO_DATA (nested)
        let infodata = nla_nest_start(&mut buf, IFLA_INFO_DATA);
        {
            // IFLA_VXLAN_ID
            nla_put(&mut buf, IFLA_VXLAN_ID, &vni.to_ne_bytes());
            // IFLA_VXLAN_PORT (4789 in network byte order)
            nla_put(&mut buf, IFLA_VXLAN_PORT, &4789u16.to_be_bytes());
        }
        nla_nest_end(&mut buf, infodata);
    }
    nla_nest_end(&mut buf, linkinfo);

    fill_nlmsg_len(&mut buf);
    netlink_send_and_ack(&sock, &buf)
}

/// Move an interface into a named network namespace via RTM_NEWLINK + IFLA_NET_NS_FD.
fn move_iface_to_netns(iface: &str, netns_name: &str) -> TenantResult<()> {
    let ifindex = get_ifindex(iface)?;
    let netns_path = crate::netns::path(netns_name);
    let ns_file = std::fs::File::open(&netns_path).map_err(|e| TenantError::Namespace {
        message: format!("open netns {netns_name}: {e}"),
    })?;

    let sock = netlink_socket()?;
    let mut buf = Vec::with_capacity(64);

    write_ifinfo_header(&mut buf, RTM_NEWLINK, NLM_F_REQUEST, ifindex, 0, 0);

    // IFLA_NET_NS_FD
    let ns_fd = ns_file.as_raw_fd() as u32;
    nla_put(&mut buf, IFLA_NET_NS_FD, &ns_fd.to_ne_bytes());

    fill_nlmsg_len(&mut buf);
    netlink_send_and_ack(&sock, &buf)
}

/// Configure IP address and bring up the interface inside a namespace.
fn configure_iface_in_netns(iface: &str, subnet: Ipv4Net, netns_name: &str) -> TenantResult<()> {
    crate::netns::run_in_netns(netns_name, || {
        let gateway_ip = subnet.hosts().next().ok_or_else(|| TenantError::Network {
            message: format!("no hosts in subnet {subnet}"),
        })?;

        assign_address(iface, gateway_ip, subnet.prefix_len())?;
        set_iface_up(iface)?;
        Ok(())
    })
}

/// Get the interface index by name via ioctl(SIOCGIFINDEX).
fn get_ifindex(iface: &str) -> TenantResult<i32> {
    // SAFETY: socket(AF_INET, SOCK_DGRAM, 0) creates a UDP socket for ioctl.
    let sock = unsafe { libc::socket(libc::AF_INET, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0) };
    if sock < 0 {
        return Err(TenantError::Network {
            message: format!("socket for ioctl: {}", std::io::Error::last_os_error()),
        });
    }

    #[repr(C)]
    struct Ifreq {
        ifr_name: [u8; 16],
        ifr_ifindex: i32,
        _pad: [u8; 20],
    }

    let mut req = Ifreq {
        ifr_name: [0u8; 16],
        ifr_ifindex: 0,
        _pad: [0u8; 20],
    };

    let name_bytes = iface.as_bytes();
    let copy_len = name_bytes.len().min(15);
    req.ifr_name[..copy_len].copy_from_slice(&name_bytes[..copy_len]);

    // SAFETY: SIOCGIFINDEX ioctl reads the interface index. The ifreq struct is
    // properly initialized and the socket fd is valid.
    let ret = unsafe { libc::ioctl(sock, libc::SIOCGIFINDEX as libc::Ioctl, &mut req) };
    // SAFETY: Close the temporary socket.
    unsafe { libc::close(sock) };

    if ret < 0 {
        return Err(TenantError::Network {
            message: format!(
                "ioctl SIOCGIFINDEX {iface}: {}",
                std::io::Error::last_os_error()
            ),
        });
    }

    Ok(req.ifr_ifindex)
}

/// Assign an IPv4 address to an interface via netlink RTM_NEWADDR.
fn assign_address(iface: &str, addr: std::net::Ipv4Addr, prefix_len: u8) -> TenantResult<()> {
    let ifindex = get_ifindex(iface)?;
    let sock = netlink_socket()?;
    let mut buf = Vec::with_capacity(64);

    // nlmsghdr
    buf.extend_from_slice(&0u32.to_ne_bytes()); // len placeholder
    buf.extend_from_slice(&RTM_NEWADDR.to_ne_bytes());
    buf.extend_from_slice(&(NLM_F_REQUEST | NLM_F_CREATE | NLM_F_EXCL | NLM_F_ACK).to_ne_bytes());
    buf.extend_from_slice(&2u32.to_ne_bytes()); // seq
    buf.extend_from_slice(&0u32.to_ne_bytes()); // pid

    // ifaddrmsg (8 bytes)
    buf.push(libc::AF_INET as u8); // family
    buf.push(prefix_len); // prefixlen
    buf.push(0); // flags
    buf.push(0); // scope
    buf.extend_from_slice(&ifindex.to_ne_bytes()); // index

    let octets = addr.octets();
    nla_put(&mut buf, IFA_LOCAL, &octets);
    nla_put(&mut buf, IFA_ADDRESS, &octets);

    fill_nlmsg_len(&mut buf);
    netlink_send_and_ack(&sock, &buf)
}

/// Bring an interface up via netlink RTM_NEWLINK with IFF_UP.
fn set_iface_up(iface: &str) -> TenantResult<()> {
    let ifindex = get_ifindex(iface)?;
    let sock = netlink_socket()?;
    let mut buf = Vec::with_capacity(48);

    let iff_up = libc::IFF_UP as u32;
    write_ifinfo_header(
        &mut buf,
        RTM_NEWLINK,
        NLM_F_REQUEST,
        ifindex,
        iff_up,
        iff_up,
    );

    fill_nlmsg_len(&mut buf);
    netlink_send_and_ack(&sock, &buf)
}

/// Delete an interface by name (used during teardown).
fn delete_iface_netlink(iface: &str) -> TenantResult<()> {
    let ifindex = match get_ifindex(iface) {
        Ok(idx) => idx,
        Err(_) => return Ok(()), // already gone
    };

    let sock = netlink_socket()?;
    let mut buf = Vec::with_capacity(48);

    write_ifinfo_header(&mut buf, RTM_DELLINK, NLM_F_REQUEST, ifindex, 0, 0);

    fill_nlmsg_len(&mut buf);
    // Best-effort: ignore errors on deletion.
    let _ = netlink_send_and_ack(&sock, &buf);

    Ok(())
}
