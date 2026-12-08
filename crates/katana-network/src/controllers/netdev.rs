#![allow(unsafe_code)]

use std::ffi::CString;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::os::fd::RawFd;
use std::path::Path;

use katana_platform::dhcp::DhcpLease;

const RTF_UP: libc::c_ushort = 0x0001;
const RTF_GATEWAY: libc::c_ushort = 0x0002;

#[cfg(target_env = "musl")]
type IoctlRequest = libc::c_int;
#[cfg(not(target_env = "musl"))]
type IoctlRequest = libc::c_ulong;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ipv4Cidr {
    pub address: Ipv4Addr,
    pub prefix: u8,
}

impl Ipv4Cidr {
    pub fn parse(input: &str) -> std::io::Result<Self> {
        let (addr, prefix) = input
            .split_once('/')
            .ok_or_else(|| invalid_input("missing CIDR prefix"))?;
        let address = addr.parse::<Ipv4Addr>().map_err(invalid_input)?;
        let prefix = prefix.parse::<u8>().map_err(invalid_input)?;
        if prefix > 32 {
            return Err(invalid_input("IPv4 prefix length must be <= 32"));
        }
        Ok(Self { address, prefix })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ipv6Cidr {
    pub address: Ipv6Addr,
    pub prefix: u8,
}

impl Ipv6Cidr {
    pub fn parse(input: &str) -> std::io::Result<Self> {
        let (addr, prefix) = input
            .split_once('/')
            .ok_or_else(|| invalid_input("missing CIDR prefix"))?;
        let address = addr.parse::<Ipv6Addr>().map_err(invalid_input)?;
        let prefix = prefix.parse::<u8>().map_err(invalid_input)?;
        if prefix > 128 {
            return Err(invalid_input("IPv6 prefix length must be <= 128"));
        }
        Ok(Self { address, prefix })
    }
}

pub fn apply_ipv4_lease(lease: &DhcpLease) -> std::io::Result<()> {
    apply_static_ipv4(
        &lease.interface,
        Ipv4Cidr {
            address: lease.ip,
            prefix: lease.prefix_len,
        },
        lease.gateway,
    )
}

pub fn clear_ipv4_lease(lease: &DhcpLease) -> std::io::Result<()> {
    let fd = inet_ioctl_socket()?;
    let result = (|| {
        if lease.gateway.is_some() {
            let _ = delete_ipv4_route(
                fd,
                &lease.interface,
                &Ipv4Cidr::parse("0.0.0.0/0")?,
                None,
                None,
            );
        }
        set_ipv4_addr(fd, &lease.interface, Ipv4Addr::UNSPECIFIED)?;
        Ok(())
    })();
    close_fd(fd);
    result
}

pub fn apply_static_ipv4(
    iface: &str,
    cidr: Ipv4Cidr,
    gateway: Option<Ipv4Addr>,
) -> std::io::Result<()> {
    let fd = inet_ioctl_socket()?;
    let result = (|| {
        set_ipv4_addr(fd, iface, cidr.address)?;
        set_ipv4_netmask(fd, iface, prefix_to_netmask(cidr.prefix))?;
        set_link_up(fd, iface)?;
        if let Some(gateway) = gateway {
            let default = Ipv4Cidr::parse("0.0.0.0/0")?;
            let _ = delete_ipv4_route(fd, iface, &default, None, None);
            add_ipv4_route(fd, iface, &default, Some(gateway), None)?;
        }
        Ok(())
    })();
    close_fd(fd);
    result
}

pub fn apply_ipv4_alias(iface: &str, cidr: Ipv4Cidr) -> std::io::Result<()> {
    let fd = inet_ioctl_socket()?;
    let _ = set_link_up(fd, iface);
    close_fd(fd);
    send_ip_addr_message(true, iface, IpAddr::V4(cidr.address), cidr.prefix)
}

pub fn set_mtu(iface: &str, mtu: u32) -> std::io::Result<()> {
    let fd = inet_ioctl_socket()?;
    let result = (|| {
        let mut ifr = named_ifreq(iface)?;
        ifr.ifr_ifru.ifru_mtu = mtu as libc::c_int;
        ioctl_ifreq(fd, ioctl_request(libc::SIOCSIFMTU), &mut ifr)
    })();
    close_fd(fd);
    result
}

pub fn clear_static_ipv4(iface: &str) -> std::io::Result<()> {
    let fd = inet_ioctl_socket()?;
    let result = set_ipv4_addr(fd, iface, Ipv4Addr::UNSPECIFIED);
    close_fd(fd);
    result
}

pub fn create_vlan(parent: &str, vlan_name: &str, vlan_id: u16) -> std::io::Result<()> {
    if Path::new("/sys/class/net").join(vlan_name).exists() {
        return Ok(());
    }
    let parent_ifindex = interface_index(parent)?;
    send_create_vlan(parent_ifindex, vlan_name, vlan_id)
}

pub fn apply_vip_ipv4(iface: &str, ip: Ipv4Addr) -> std::io::Result<()> {
    send_ip_addr_message(true, iface, IpAddr::V4(ip), 32)
}

pub fn clear_vip_ipv4(iface: &str, ip: Ipv4Addr) -> std::io::Result<()> {
    send_ip_addr_message(false, iface, IpAddr::V4(ip), 32)
}

pub fn apply_static_ipv6(iface: &str, cidr: Ipv6Cidr) -> std::io::Result<()> {
    let fd = inet_ioctl_socket()?;
    let _ = set_link_up(fd, iface);
    close_fd(fd);
    send_ip_addr_message(true, iface, IpAddr::V6(cidr.address), cidr.prefix)
}

pub fn apply_ipv4_route(
    iface: &str,
    network: &str,
    gateway: Ipv4Addr,
    metric: Option<u32>,
) -> std::io::Result<()> {
    let route = Ipv4Cidr::parse(network)?;
    let fd = inet_ioctl_socket()?;
    let result = {
        let _ = delete_ipv4_route(fd, iface, &route, Some(gateway), metric);
        add_ipv4_route(fd, iface, &route, Some(gateway), metric)
    };
    close_fd(fd);
    result
}

pub fn apply_ipv6_route(
    iface: &str,
    network: &str,
    gateway: Ipv6Addr,
    metric: Option<u32>,
) -> std::io::Result<()> {
    let route = Ipv6Cidr::parse(network)?;
    send_route_message(
        libc::AF_INET6 as u8,
        iface,
        Some(IpAddr::V6(route.address)),
        route.prefix,
        Some(IpAddr::V6(gateway)),
        metric,
        true,
    )
}

pub fn apply_policy_rule(from: &str, table: u32, priority: Option<u32>) -> std::io::Result<()> {
    let (source, prefix) = parse_ip_cidr(from)?;
    send_policy_rule_message(source, prefix, table, priority)
}

fn interface_index(iface: &str) -> std::io::Result<u32> {
    let raw = std::fs::read_to_string(Path::new("/sys/class/net").join(iface).join("ifindex"))?;
    raw.trim().parse::<u32>().map_err(invalid_input)
}

fn send_create_vlan(parent_ifindex: u32, vlan_name: &str, vlan_id: u16) -> std::io::Result<()> {
    const RTM_NEWLINK: u16 = 16;
    const NLMSG_ERROR: u16 = 2;
    const NLM_F_REQUEST: u16 = 0x0001;
    const NLM_F_ACK: u16 = 0x0004;
    const NLM_F_EXCL: u16 = 0x0200;
    const NLM_F_CREATE: u16 = 0x0400;
    const IFLA_IFNAME: u16 = 3;
    const IFLA_LINK: u16 = 5;
    const IFLA_LINKINFO: u16 = 18;
    const IFLA_INFO_KIND: u16 = 1;
    const IFLA_INFO_DATA: u16 = 2;
    const IFLA_VLAN_ID: u16 = 1;

    if vlan_name.len() >= libc::IFNAMSIZ {
        return Err(invalid_input("VLAN interface name too long"));
    }

    let mut attrs = Vec::new();
    push_attr_string(&mut attrs, IFLA_IFNAME, vlan_name);
    push_attr_u32(&mut attrs, IFLA_LINK, parent_ifindex);

    let mut linkinfo = Vec::new();
    push_attr_string(&mut linkinfo, IFLA_INFO_KIND, "vlan");
    let mut vlan_data = Vec::new();
    push_attr_u16(&mut vlan_data, IFLA_VLAN_ID, vlan_id);
    push_attr_nested(&mut linkinfo, IFLA_INFO_DATA, &vlan_data);
    push_attr_nested(&mut attrs, IFLA_LINKINFO, &linkinfo);

    let nlmsg_len = 16 + 16 + attrs.len();
    let mut req = Vec::with_capacity(nlmsg_len);
    req.extend_from_slice(&(nlmsg_len as u32).to_ne_bytes());
    req.extend_from_slice(&RTM_NEWLINK.to_ne_bytes());
    req.extend_from_slice(&(NLM_F_REQUEST | NLM_F_ACK | NLM_F_CREATE | NLM_F_EXCL).to_ne_bytes());
    req.extend_from_slice(&1u32.to_ne_bytes());
    req.extend_from_slice(&0u32.to_ne_bytes());
    req.push(libc::AF_UNSPEC as u8);
    req.push(0);
    req.extend_from_slice(&0u16.to_ne_bytes());
    req.extend_from_slice(&0i32.to_ne_bytes());
    req.extend_from_slice(&0u32.to_ne_bytes());
    req.extend_from_slice(&0u32.to_ne_bytes());
    req.extend_from_slice(&attrs);

    let fd = netlink_route_socket()?;
    let result = (|| {
        // SAFETY: request buffer is valid for the duration of send(2).
        let sent = unsafe { libc::send(fd, req.as_ptr().cast(), req.len(), 0) };
        if sent < 0 {
            return Err(std::io::Error::last_os_error());
        }
        let mut ack = [0u8; 256];
        // SAFETY: ack buffer is valid and fd is an owned NETLINK_ROUTE socket.
        let n = unsafe { libc::recv(fd, ack.as_mut_ptr().cast(), ack.len(), 0) };
        if n < 0 {
            return Err(std::io::Error::last_os_error());
        }
        if n as usize >= 20 {
            let msg_type = u16::from_ne_bytes([ack[4], ack[5]]);
            if msg_type == NLMSG_ERROR {
                let error = i32::from_ne_bytes([ack[16], ack[17], ack[18], ack[19]]);
                if error == 0 || error == -libc::EEXIST {
                    return Ok(());
                }
                return Err(std::io::Error::from_raw_os_error(-error));
            }
        }
        Ok(())
    })();
    close_fd(fd);
    result
}

fn netlink_route_socket() -> std::io::Result<RawFd> {
    // SAFETY: socket arguments are constants. The returned fd is checked.
    let fd = unsafe {
        libc::socket(
            libc::AF_NETLINK,
            libc::SOCK_RAW | libc::SOCK_CLOEXEC,
            libc::NETLINK_ROUTE,
        )
    };
    if fd < 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(fd)
    }
}

fn push_attr_string(out: &mut Vec<u8>, attr_type: u16, value: &str) {
    let mut payload = value.as_bytes().to_vec();
    payload.push(0);
    push_attr(out, attr_type, &payload);
}

fn push_attr_u16(out: &mut Vec<u8>, attr_type: u16, value: u16) {
    push_attr(out, attr_type, &value.to_ne_bytes());
}

fn push_attr_u32(out: &mut Vec<u8>, attr_type: u16, value: u32) {
    push_attr(out, attr_type, &value.to_ne_bytes());
}

fn push_attr_nested(out: &mut Vec<u8>, attr_type: u16, payload: &[u8]) {
    push_attr(out, attr_type, payload);
}

fn push_attr(out: &mut Vec<u8>, attr_type: u16, payload: &[u8]) {
    let len = 4 + payload.len();
    out.extend_from_slice(&(len as u16).to_ne_bytes());
    out.extend_from_slice(&attr_type.to_ne_bytes());
    out.extend_from_slice(payload);
    while !out.len().is_multiple_of(4) {
        out.push(0);
    }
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

fn close_fd(fd: RawFd) {
    // SAFETY: fd is owned by the caller and was returned by socket(2).
    unsafe {
        libc::close(fd);
    }
}

fn send_ip_addr_message(add: bool, iface: &str, ip: IpAddr, prefix: u8) -> std::io::Result<()> {
    const RTM_NEWADDR: u16 = 20;
    const RTM_DELADDR: u16 = 21;
    const NLMSG_ERROR: u16 = 2;
    const NLM_F_REQUEST: u16 = 0x0001;
    const NLM_F_ACK: u16 = 0x0004;
    const NLM_F_CREATE: u16 = 0x0400;
    const NLM_F_REPLACE: u16 = 0x0100;
    const IFA_ADDRESS: u16 = 1;
    const IFA_LOCAL: u16 = 2;
    const IFA_LABEL: u16 = 3;

    let (family, max_prefix, octets): (u8, u8, Vec<u8>) = match ip {
        IpAddr::V4(ip) => (libc::AF_INET as u8, 32, ip.octets().to_vec()),
        IpAddr::V6(ip) => (libc::AF_INET6 as u8, 128, ip.octets().to_vec()),
    };
    if prefix > max_prefix {
        return Err(invalid_input("IP prefix length is out of range"));
    }
    if iface.len() >= libc::IFNAMSIZ {
        return Err(invalid_input("interface name too long"));
    }

    let ifindex = interface_index(iface)?;
    let mut attrs = Vec::new();
    push_attr(&mut attrs, IFA_ADDRESS, &octets);
    push_attr(&mut attrs, IFA_LOCAL, &octets);
    push_attr_string(&mut attrs, IFA_LABEL, iface);

    let nlmsg_len = 16 + 8 + attrs.len();
    let mut req = Vec::with_capacity(nlmsg_len);
    req.extend_from_slice(&(nlmsg_len as u32).to_ne_bytes());
    req.extend_from_slice(&(if add { RTM_NEWADDR } else { RTM_DELADDR }).to_ne_bytes());
    let flags = if add {
        NLM_F_REQUEST | NLM_F_ACK | NLM_F_CREATE | NLM_F_REPLACE
    } else {
        NLM_F_REQUEST | NLM_F_ACK
    };
    req.extend_from_slice(&flags.to_ne_bytes());
    req.extend_from_slice(&1u32.to_ne_bytes());
    req.extend_from_slice(&0u32.to_ne_bytes());
    req.push(family);
    req.push(prefix);
    req.push(0);
    req.push(0);
    req.extend_from_slice(&ifindex.to_ne_bytes());
    req.extend_from_slice(&attrs);

    let fd = netlink_route_socket()?;
    let result = (|| {
        // SAFETY: request buffer is valid for the duration of send(2).
        let sent = unsafe { libc::send(fd, req.as_ptr().cast(), req.len(), 0) };
        if sent < 0 {
            return Err(std::io::Error::last_os_error());
        }
        let mut ack = [0u8; 256];
        // SAFETY: ack buffer is valid and fd is an owned NETLINK_ROUTE socket.
        let n = unsafe { libc::recv(fd, ack.as_mut_ptr().cast(), ack.len(), 0) };
        if n < 0 {
            return Err(std::io::Error::last_os_error());
        }
        if n as usize >= 20 {
            let msg_type = u16::from_ne_bytes([ack[4], ack[5]]);
            if msg_type == NLMSG_ERROR {
                let error = i32::from_ne_bytes([ack[16], ack[17], ack[18], ack[19]]);
                if error == 0
                    || (add && error == -libc::EEXIST)
                    || (!add && error == -libc::EADDRNOTAVAIL)
                {
                    return Ok(());
                }
                return Err(std::io::Error::from_raw_os_error(-error));
            }
        }
        Ok(())
    })();
    close_fd(fd);
    result
}

fn send_route_message(
    family: u8,
    iface: &str,
    destination: Option<IpAddr>,
    prefix: u8,
    gateway: Option<IpAddr>,
    metric: Option<u32>,
    replace: bool,
) -> std::io::Result<()> {
    const RTM_NEWROUTE: u16 = 24;
    const NLMSG_ERROR: u16 = 2;
    const NLM_F_REQUEST: u16 = 0x0001;
    const NLM_F_ACK: u16 = 0x0004;
    const NLM_F_CREATE: u16 = 0x0400;
    const NLM_F_REPLACE: u16 = 0x0100;
    const RTPROT_STATIC: u8 = 4;
    const RT_SCOPE_UNIVERSE: u8 = 0;
    const RTN_UNICAST: u8 = 1;
    const RT_TABLE_MAIN: u8 = 254;
    const RTA_DST: u16 = 1;
    const RTA_OIF: u16 = 4;
    const RTA_GATEWAY: u16 = 5;
    const RTA_PRIORITY: u16 = 6;

    let ifindex = interface_index(iface)?;
    let mut attrs = Vec::new();
    if let Some(destination) = destination {
        push_attr(&mut attrs, RTA_DST, &ip_octets(destination, family)?);
    }
    if let Some(gateway) = gateway {
        push_attr(&mut attrs, RTA_GATEWAY, &ip_octets(gateway, family)?);
    }
    push_attr_u32(&mut attrs, RTA_OIF, ifindex);
    if let Some(metric) = metric {
        push_attr_u32(&mut attrs, RTA_PRIORITY, metric);
    }

    let nlmsg_len = 16 + 12 + attrs.len();
    let mut req = Vec::with_capacity(nlmsg_len);
    req.extend_from_slice(&(nlmsg_len as u32).to_ne_bytes());
    req.extend_from_slice(&RTM_NEWROUTE.to_ne_bytes());
    let mut flags = NLM_F_REQUEST | NLM_F_ACK | NLM_F_CREATE;
    if replace {
        flags |= NLM_F_REPLACE;
    }
    req.extend_from_slice(&flags.to_ne_bytes());
    req.extend_from_slice(&1u32.to_ne_bytes());
    req.extend_from_slice(&0u32.to_ne_bytes());
    req.push(family);
    req.push(prefix);
    req.push(0);
    req.push(0);
    req.push(RT_TABLE_MAIN);
    req.push(RTPROT_STATIC);
    req.push(RT_SCOPE_UNIVERSE);
    req.push(RTN_UNICAST);
    req.extend_from_slice(&0u32.to_ne_bytes());
    req.extend_from_slice(&attrs);

    let fd = netlink_route_socket()?;
    let result = send_netlink_ack(fd, &req, NLMSG_ERROR, &[libc::EEXIST]);
    close_fd(fd);
    result
}

fn send_policy_rule_message(
    source: IpAddr,
    prefix: u8,
    table: u32,
    priority: Option<u32>,
) -> std::io::Result<()> {
    const RTM_NEWRULE: u16 = 32;
    const NLMSG_ERROR: u16 = 2;
    const NLM_F_REQUEST: u16 = 0x0001;
    const NLM_F_ACK: u16 = 0x0004;
    const NLM_F_CREATE: u16 = 0x0400;
    const NLM_F_REPLACE: u16 = 0x0100;
    const FR_ACT_TO_TBL: u8 = 1;
    const FRA_SRC: u16 = 2;
    const FRA_PRIORITY: u16 = 6;
    const FRA_TABLE: u16 = 15;

    let family = match source {
        IpAddr::V4(_) => libc::AF_INET as u8,
        IpAddr::V6(_) => libc::AF_INET6 as u8,
    };
    let mut attrs = Vec::new();
    push_attr(&mut attrs, FRA_SRC, &ip_octets(source, family)?);
    push_attr_u32(&mut attrs, FRA_TABLE, table);
    if let Some(priority) = priority {
        push_attr_u32(&mut attrs, FRA_PRIORITY, priority);
    }

    let nlmsg_len = 16 + 12 + attrs.len();
    let mut req = Vec::with_capacity(nlmsg_len);
    req.extend_from_slice(&(nlmsg_len as u32).to_ne_bytes());
    req.extend_from_slice(&RTM_NEWRULE.to_ne_bytes());
    req.extend_from_slice(
        &(NLM_F_REQUEST | NLM_F_ACK | NLM_F_CREATE | NLM_F_REPLACE).to_ne_bytes(),
    );
    req.extend_from_slice(&1u32.to_ne_bytes());
    req.extend_from_slice(&0u32.to_ne_bytes());
    req.push(family);
    req.push(0);
    req.push(prefix);
    req.push(0);
    req.push((table.min(u8::MAX as u32)) as u8);
    req.push(0);
    req.push(0);
    req.push(FR_ACT_TO_TBL);
    req.extend_from_slice(&0u32.to_ne_bytes());
    req.extend_from_slice(&attrs);

    let fd = netlink_route_socket()?;
    let result = send_netlink_ack(fd, &req, NLMSG_ERROR, &[libc::EEXIST]);
    close_fd(fd);
    result
}

fn set_ipv4_addr(fd: RawFd, iface: &str, ip: Ipv4Addr) -> std::io::Result<()> {
    let mut ifr = named_ifreq(iface)?;
    ifr.ifr_ifru.ifru_addr = sockaddr_for(ip);
    ioctl_ifreq(fd, ioctl_request(libc::SIOCSIFADDR), &mut ifr)
}

fn send_netlink_ack(
    fd: RawFd,
    req: &[u8],
    error_msg_type: u16,
    ok_errno: &[i32],
) -> std::io::Result<()> {
    // SAFETY: request buffer is valid for the duration of send(2).
    let sent = unsafe { libc::send(fd, req.as_ptr().cast(), req.len(), 0) };
    if sent < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let mut ack = [0u8; 512];
    // SAFETY: ack buffer is valid and fd is an owned NETLINK_ROUTE socket.
    let n = unsafe { libc::recv(fd, ack.as_mut_ptr().cast(), ack.len(), 0) };
    if n < 0 {
        return Err(std::io::Error::last_os_error());
    }
    if n as usize >= 20 {
        let msg_type = u16::from_ne_bytes([ack[4], ack[5]]);
        if msg_type == error_msg_type {
            let error = i32::from_ne_bytes([ack[16], ack[17], ack[18], ack[19]]);
            if error == 0 || ok_errno.iter().any(|errno| error == -*errno) {
                return Ok(());
            }
            return Err(std::io::Error::from_raw_os_error(-error));
        }
    }
    Ok(())
}

fn ip_octets(ip: IpAddr, expected_family: u8) -> std::io::Result<Vec<u8>> {
    match (ip, expected_family as i32) {
        (IpAddr::V4(ip), libc::AF_INET) => Ok(ip.octets().to_vec()),
        (IpAddr::V6(ip), libc::AF_INET6) => Ok(ip.octets().to_vec()),
        _ => Err(invalid_input("IP address family mismatch")),
    }
}

fn parse_ip_cidr(input: &str) -> std::io::Result<(IpAddr, u8)> {
    let (addr, prefix) = input
        .split_once('/')
        .ok_or_else(|| invalid_input("missing CIDR prefix"))?;
    let ip = addr.parse::<IpAddr>().map_err(invalid_input)?;
    let prefix = prefix.parse::<u8>().map_err(invalid_input)?;
    let max_prefix = match ip {
        IpAddr::V4(_) => 32,
        IpAddr::V6(_) => 128,
    };
    if prefix > max_prefix {
        return Err(invalid_input("IP prefix length is out of range"));
    }
    Ok((ip, prefix))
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

fn add_ipv4_route(
    fd: RawFd,
    iface: &str,
    network: &Ipv4Cidr,
    gateway: Option<Ipv4Addr>,
    metric: Option<u32>,
) -> std::io::Result<()> {
    let mut dev = CString::new(iface).map_err(invalid_input)?;
    let mut route = route_entry(iface, &mut dev, network, gateway, metric)?;
    ioctl_route(fd, ioctl_request(libc::SIOCADDRT), &mut route).or_else(|error| {
        if error.raw_os_error() == Some(libc::EEXIST) {
            Ok(())
        } else {
            Err(error)
        }
    })
}

fn delete_ipv4_route(
    fd: RawFd,
    iface: &str,
    network: &Ipv4Cidr,
    gateway: Option<Ipv4Addr>,
    metric: Option<u32>,
) -> std::io::Result<()> {
    let mut dev = CString::new(iface).map_err(invalid_input)?;
    let mut route = route_entry(iface, &mut dev, network, gateway, metric)?;
    ioctl_route(fd, ioctl_request(libc::SIOCDELRT), &mut route)
}

fn route_entry(
    iface: &str,
    dev: &mut CString,
    network: &Ipv4Cidr,
    gateway: Option<Ipv4Addr>,
    metric: Option<u32>,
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
    route.rt_dst = sockaddr_for(network.address);
    route.rt_genmask = sockaddr_for(prefix_to_netmask(network.prefix));
    route.rt_gateway = sockaddr_for(gateway.unwrap_or(Ipv4Addr::UNSPECIFIED));
    route.rt_flags = if gateway.is_some() {
        RTF_UP | RTF_GATEWAY
    } else {
        RTF_UP
    };
    route.rt_dev = dev.as_ptr() as *mut libc::c_char;
    if let Some(metric) = metric {
        route.rt_metric = metric as libc::c_short;
    }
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

fn ioctl_route(fd: RawFd, request: IoctlRequest, route: &mut libc::rtentry) -> std::io::Result<()> {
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
