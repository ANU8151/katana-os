use std::net::IpAddr;

use serde::Deserialize;
use tokio::io::AsyncReadExt;
use tokio::net::UnixStream;
use tonic::{Request, Response, Status};
use tracing::{info, warn};

use katana_proto::network::network_service_server::NetworkService;
use katana_proto::network::*;

pub struct NetworkServiceImpl;

const FLIGHT_RECORDER_SOCKET: &str = "/run/katana/network-flight-recorder.sock";

#[tonic::async_trait]
impl NetworkService for NetworkServiceImpl {
    async fn list_interfaces(
        &self,
        _req: Request<ListInterfacesRequest>,
    ) -> Result<Response<ListInterfacesResponse>, Status> {
        let interfaces = read_interfaces().await;
        Ok(Response::new(ListInterfacesResponse { interfaces }))
    }

    async fn set_dns(
        &self,
        req: Request<SetDnsRequest>,
    ) -> Result<Response<SetDnsResponse>, Status> {
        use crate::interceptor::CallerIdentity;
        use crate::rbac::{require_role, Role};
        use katana_common::network_control::{Dns, Request as Control};
        let role = req
            .extensions()
            .get::<CallerIdentity>()
            .and_then(|id| id.role);
        require_role(role, Role::Admin)?;
        let r = req.into_inner();
        let dns = Dns {
            nameservers: r.nameservers,
            search_domains: r.search_domains,
        };
        dns.validate().map_err(Status::invalid_argument)?;
        reconcile_network(Control::SetDns(dns))
            .await
            .map_err(|error| match error.kind() {
                std::io::ErrorKind::InvalidInput => {
                    Status::invalid_argument("DNS request too large")
                }
                _ => Status::unavailable(format!("katana-network: {error}")),
            })?;
        info!("DNS configuration updated");
        Ok(Response::new(SetDnsResponse {}))
    }

    async fn get_flight_recorder_snapshot(
        &self,
        _req: Request<GetFlightRecorderSnapshotRequest>,
    ) -> Result<Response<GetFlightRecorderSnapshotResponse>, Status> {
        let events = read_flight_recorder_snapshot().await.map_err(|e| {
            warn!(error = %e, "failed to read network flight recorder snapshot");
            Status::unavailable(format!("flight recorder unavailable: {e}"))
        })?;
        Ok(Response::new(GetFlightRecorderSnapshotResponse { events }))
    }

    async fn get_wireguard_status(
        &self,
        req: Request<WireguardStatusRequest>,
    ) -> Result<Response<WireguardStatusResponse>, Status> {
        let iface = req.into_inner().interface;
        if iface.is_empty() {
            return Err(Status::invalid_argument("interface name is required"));
        }
        let resp = wg_get_device(&iface).await.map_err(|e| {
            warn!(iface, error = %e, "WireGuard get_device failed");
            Status::internal(format!("wireguard get {iface}: {e}"))
        })?;
        Ok(Response::new(resp))
    }

    async fn add_wireguard_peer(
        &self,
        req: Request<AddWireguardPeerRequest>,
    ) -> Result<Response<AddWireguardPeerResponse>, Status> {
        let r = req.into_inner();
        if r.interface.is_empty() {
            return Err(Status::invalid_argument("interface name is required"));
        }
        if r.public_key.is_empty() {
            return Err(Status::invalid_argument("public_key is required"));
        }
        wg_set_peer(&r.interface, &r.public_key, &r.endpoint, &r.allowed_ips, &r.preshared_key)
            .await
            .map_err(|e| {
                warn!(iface = r.interface, peer = r.public_key, error = %e, "WireGuard add_peer failed");
                Status::internal(format!("wireguard set peer on {}: {e}", r.interface))
            })?;
        info!(
            iface = r.interface,
            peer = r.public_key,
            "WireGuard peer added"
        );
        Ok(Response::new(AddWireguardPeerResponse {}))
    }

    async fn remove_wireguard_peer(
        &self,
        req: Request<RemoveWireguardPeerRequest>,
    ) -> Result<Response<RemoveWireguardPeerResponse>, Status> {
        let r = req.into_inner();
        if r.interface.is_empty() {
            return Err(Status::invalid_argument("interface name is required"));
        }
        if r.public_key.is_empty() {
            return Err(Status::invalid_argument("public_key is required"));
        }
        wg_remove_peer(&r.interface, &r.public_key).await.map_err(|e| {
            warn!(iface = r.interface, peer = r.public_key, error = %e, "WireGuard remove_peer failed");
            Status::internal(format!("wireguard remove peer on {}: {e}", r.interface))
        })?;
        info!(
            iface = r.interface,
            peer = r.public_key,
            "WireGuard peer removed"
        );
        Ok(Response::new(RemoveWireguardPeerResponse {}))
    }
}

// ── Flight Recorder ─────────────────────────────────────────────────────────

#[derive(Debug, Deserialize)]
struct FlightRecorderSocketEvent {
    timestamp_ns: u64,
    pid: u32,
    tgid: u32,
    event_type: String,
    protocol: String,
    dst_addr: String,
    dst_port: u32,
    payload_len: u32,
}

async fn read_flight_recorder_snapshot() -> std::io::Result<Vec<FlightRecorderEvent>> {
    let mut stream = UnixStream::connect(FLIGHT_RECORDER_SOCKET).await?;
    let mut payload = Vec::new();
    stream.read_to_end(&mut payload).await?;

    let raw_events: Vec<FlightRecorderSocketEvent> = serde_json::from_slice(&payload)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;

    Ok(raw_events
        .into_iter()
        .map(|event| FlightRecorderEvent {
            timestamp_ns: event.timestamp_ns,
            pid: event.pid,
            tgid: event.tgid,
            protocol: flight_recorder_protocol(&event.protocol) as i32,
            destination_ip: event.dst_addr,
            destination_port: event.dst_port,
            event_type: flight_recorder_event_type(&event.event_type) as i32,
            payload_len: event.payload_len,
        })
        .collect())
}

fn flight_recorder_event_type(value: &str) -> FlightRecorderEventType {
    match value {
        "connect" => FlightRecorderEventType::Connect,
        "udp_send_to" | "udp_sendto" => FlightRecorderEventType::UdpSendto,
        "dns_query" => FlightRecorderEventType::DnsQuery,
        _ => FlightRecorderEventType::Unspecified,
    }
}

fn flight_recorder_protocol(value: &str) -> FlightRecorderProtocol {
    match value {
        "TCP" | "tcp" => FlightRecorderProtocol::Tcp,
        "UDP" | "udp" => FlightRecorderProtocol::Udp,
        _ => FlightRecorderProtocol::Unspecified,
    }
}

// ── DNS ───────────────────────────────────────────────────────────────────────

pub(super) async fn reconcile_network(
    request: katana_common::network_control::Request,
) -> std::io::Result<()> {
    use tokio::io::AsyncWriteExt;
    let body = serde_json::to_vec(&request)?;
    if body.len() > katana_common::network_control::MAX_REQUEST {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "DNS request too large",
        ));
    }
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        let mut socket = UnixStream::connect(katana_common::network_control::SOCKET).await?;
        socket.write_all(&body).await?;
        socket.shutdown().await?;
        if socket.read_u8().await? != 1 {
            return Err(std::io::Error::other("network reconciliation failed"));
        }
        Ok(())
    })
    .await?
}

// ── WireGuard UAPI ────────────────────────────────────────────────────────────
//
// WireGuard exposes a userspace API (UAPI) via a Unix stream socket at
// `/var/run/wireguard/<iface>.sock`.  The protocol is a simple line-oriented
// key=value format.  This is the same protocol used by `wg show` and `wg set`
// — no kernel netlink required.
//
// GET: send "get=1\n\n", read back key=value lines until blank line.
// SET: send "set=1\n<key=value>\n...\n\n", check errno=0 in response.
//
// Reference: https://www.wireguard.com/xplatform/#configuration-protocol

const WG_UAPI_DIR: &str = "/var/run/wireguard";

async fn wg_uapi_path(iface: &str) -> String {
    format!("{WG_UAPI_DIR}/{iface}.sock")
}

/// Send a UAPI command and collect the full response.
async fn wg_uapi_exchange(iface: &str, cmd: &str) -> std::io::Result<String> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::UnixStream;

    let path = wg_uapi_path(iface).await;
    let mut stream = UnixStream::connect(&path).await.map_err(|e| {
        std::io::Error::new(
            e.kind(),
            format!("connect {path}: {e} (is {iface} a WireGuard interface?)"),
        )
    })?;

    stream.write_all(cmd.as_bytes()).await?;

    let mut response = String::new();
    let mut buf = vec![0u8; 4096];
    // WireGuard UAPI terminates the response with a blank line ("errno=0\n\n").
    loop {
        let n = stream.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        response.push_str(&String::from_utf8_lossy(&buf[..n]));
        // Two consecutive newlines signal end-of-message.
        if response.ends_with("\n\n") {
            break;
        }
    }
    Ok(response)
}

/// Parse the UAPI response for errno and return Err if non-zero.
fn check_errno(response: &str) -> std::io::Result<()> {
    for line in response.lines() {
        if let Some(val) = line.strip_prefix("errno=") {
            let code: i32 = val.trim().parse().unwrap_or(-1);
            if code != 0 {
                return Err(std::io::Error::from_raw_os_error(code));
            }
            return Ok(());
        }
    }
    Ok(())
}

/// Parse UAPI GET response into a `WireguardStatusResponse`.
fn parse_wg_get(iface: &str, response: &str) -> WireguardStatusResponse {
    let mut public_key = String::new();
    let mut listen_port: u32 = 0;
    let mut peers: Vec<WireguardPeer> = Vec::new();
    let mut current: Option<WireguardPeer> = None;

    for line in response.lines() {
        if line.is_empty() {
            continue;
        }
        let (key, val) = match line.split_once('=') {
            Some(pair) => pair,
            None => continue,
        };
        match key {
            "public_key" => {
                // A new peer block begins when we see public_key after the device header.
                if current.is_none() && !public_key.is_empty() {
                    // This is a peer key — save previous peer if any.
                    current = Some(WireguardPeer {
                        public_key: hex_to_base64(val),
                        ..Default::default()
                    });
                } else if let Some(prev) = current.take() {
                    peers.push(prev);
                    current = Some(WireguardPeer {
                        public_key: hex_to_base64(val),
                        ..Default::default()
                    });
                } else {
                    // Still in device section — this must be the device's own public key.
                    public_key = hex_to_base64(val);
                }
            }
            "listen_port" => {
                listen_port = val.trim().parse().unwrap_or(0);
            }
            "endpoint" => {
                if let Some(p) = current.as_mut() {
                    p.endpoint = val.trim().to_string();
                }
            }
            "allowed_ip" => {
                if let Some(p) = current.as_mut() {
                    p.allowed_ips.push(val.trim().to_string());
                }
            }
            "last_handshake_time_sec" => {
                if let Some(p) = current.as_mut() {
                    let secs: u64 = val.trim().parse().unwrap_or(0);
                    p.last_handshake_ns =
                        secs.saturating_mul(1_000_000_000) + p.last_handshake_ns % 1_000_000_000;
                }
            }
            "last_handshake_time_nsec" => {
                if let Some(p) = current.as_mut() {
                    let nsec: u64 = val.trim().parse().unwrap_or(0);
                    p.last_handshake_ns =
                        p.last_handshake_ns / 1_000_000_000 * 1_000_000_000 + nsec;
                }
            }
            "rx_bytes" => {
                if let Some(p) = current.as_mut() {
                    p.rx_bytes = val.trim().parse().unwrap_or(0);
                }
            }
            "tx_bytes" => {
                if let Some(p) = current.as_mut() {
                    p.tx_bytes = val.trim().parse().unwrap_or(0);
                }
            }
            _ => {}
        }
    }
    if let Some(last) = current {
        peers.push(last);
    }

    WireguardStatusResponse {
        interface: iface.to_string(),
        public_key,
        listen_port,
        peers,
    }
}

/// Fetch WireGuard device status via UAPI GET.
async fn wg_get_device(iface: &str) -> std::io::Result<WireguardStatusResponse> {
    let response = wg_uapi_exchange(iface, "get=1\n\n").await?;
    check_errno(&response)?;
    Ok(parse_wg_get(iface, &response))
}

/// Add or update a WireGuard peer via UAPI SET.
async fn wg_set_peer(
    iface: &str,
    public_key: &str,
    endpoint: &str,
    allowed_ips: &[String],
    preshared_key: &str,
) -> std::io::Result<()> {
    let pubkey_hex = base64_to_hex(public_key).map_err(|e| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, format!("public_key: {e}"))
    })?;

    let mut cmd = format!("set=1\npeer={pubkey_hex}\n");

    if !endpoint.is_empty() {
        cmd.push_str(&format!("endpoint={endpoint}\n"));
    }

    if !preshared_key.is_empty() {
        let psk_hex = base64_to_hex(preshared_key).map_err(|e| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("preshared_key: {e}"),
            )
        })?;
        cmd.push_str(&format!("preshared_key={psk_hex}\n"));
    }

    // Replace the full allowed-IP set.
    cmd.push_str("replace_allowed_ips=true\n");
    for ip in allowed_ips {
        cmd.push_str(&format!("allowed_ip={ip}\n"));
    }

    cmd.push('\n');

    let response = wg_uapi_exchange(iface, &cmd).await?;
    check_errno(&response)
}

/// Remove a WireGuard peer via UAPI SET with `remove=true`.
async fn wg_remove_peer(iface: &str, public_key: &str) -> std::io::Result<()> {
    let pubkey_hex = base64_to_hex(public_key).map_err(|e| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, format!("public_key: {e}"))
    })?;
    let cmd = format!("set=1\npeer={pubkey_hex}\nremove=true\n\n");
    let response = wg_uapi_exchange(iface, &cmd).await?;
    check_errno(&response)
}

// ── Key encoding helpers ───────────────────────────────────────────────────────
//
// WireGuard UAPI uses lowercase hex for all 32-byte keys.
// The gRPC API uses base64 (standard encoding) for human-friendliness.

fn hex_to_base64(hex: &str) -> String {
    let bytes: Vec<u8> = (0..hex.len().min(64))
        .step_by(2)
        .filter_map(|i| u8::from_str_radix(&hex[i..i + 2], 16).ok())
        .collect();
    base64_encode(&bytes)
}

fn base64_to_hex(b64: &str) -> Result<String, String> {
    let bytes = base64_decode(b64)?;
    if bytes.len() != 32 {
        return Err(format!("expected 32-byte key, got {} bytes", bytes.len()));
    }
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

fn base64_encode(bytes: &[u8]) -> String {
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0] as usize;
        let b1 = chunk.get(1).copied().unwrap_or(0) as usize;
        let b2 = chunk.get(2).copied().unwrap_or(0) as usize;
        out.push(ALPHABET[b0 >> 2] as char);
        out.push(ALPHABET[((b0 & 3) << 4) | (b1 >> 4)] as char);
        if chunk.len() > 1 {
            out.push(ALPHABET[((b1 & 0xf) << 2) | (b2 >> 6)] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(ALPHABET[b2 & 0x3f] as char);
        } else {
            out.push('=');
        }
    }
    out
}

fn base64_decode(s: &str) -> Result<Vec<u8>, String> {
    let mut table = [0u8; 256];
    for (i, &c) in b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/"
        .iter()
        .enumerate()
    {
        table[c as usize] = i as u8;
    }
    let s = s.trim_end_matches('=');
    let bytes: Vec<u8> = s.bytes().collect();
    let mut out = Vec::with_capacity(bytes.len() * 3 / 4);
    for chunk in bytes.chunks(4) {
        let v: Vec<u8> = chunk.iter().map(|&b| table[b as usize]).collect();
        match chunk.len() {
            4 => {
                out.push((v[0] << 2) | (v[1] >> 4));
                out.push((v[1] << 4) | (v[2] >> 2));
                out.push((v[2] << 6) | v[3]);
            }
            3 => {
                out.push((v[0] << 2) | (v[1] >> 4));
                out.push((v[1] << 4) | (v[2] >> 2));
            }
            2 => {
                out.push((v[0] << 2) | (v[1] >> 4));
            }
            _ => {}
        }
    }
    Ok(out)
}

// ── Interface listing ─────────────────────────────────────────────────────────

/// Read network interfaces from /proc/net/dev and /sys/class/net/.
/// IP addresses are populated via nix::ifaddrs.
async fn read_interfaces() -> Vec<NetworkInterface> {
    let content = tokio::fs::read_to_string("/proc/net/dev")
        .await
        .unwrap_or_default();

    // Collect addresses per interface from the kernel via ifaddrs.
    let addrs_map = collect_interface_addrs();

    let mut interfaces = Vec::new();

    for line in content.lines().skip(2) {
        let Some(name) = line.split(':').next().map(|s| s.trim().to_string()) else {
            continue;
        };

        let mac = read_sysfs(&name, "address").await;
        let mtu: u32 = read_sysfs(&name, "mtu").await.parse().unwrap_or(0);
        let flags: u32 = read_sysfs(&name, "flags")
            .await
            .trim_start_matches("0x")
            .parse()
            .unwrap_or(0);
        let operstate = read_sysfs(&name, "operstate").await;
        let state = match operstate.as_str() {
            "up" => InterfaceState::Up as i32,
            "down" => InterfaceState::Down as i32,
            _ => InterfaceState::Unknown as i32,
        };
        let addresses = addrs_map.get(&name).cloned().unwrap_or_default();

        interfaces.push(NetworkInterface {
            name,
            mac,
            mtu,
            flags,
            addresses,
            state,
        });
    }

    interfaces
}

/// Collect IP addresses for each interface using nix::ifaddrs.
/// Returns a map of interface name → list of CIDR strings.
fn collect_interface_addrs() -> std::collections::HashMap<String, Vec<String>> {
    use nix::sys::socket::SockaddrLike;
    let mut map: std::collections::HashMap<String, Vec<String>> = std::collections::HashMap::new();

    let Ok(addrs) = nix::ifaddrs::getifaddrs() else {
        return map;
    };

    for ifaddr in addrs {
        let Some(addr) = ifaddr.address else { continue };
        let cidr: Option<String> = match addr.family() {
            Some(nix::sys::socket::AddressFamily::Inet) => addr.as_sockaddr_in().map(|s| {
                let prefix = netmask_to_prefix_v4(ifaddr.netmask);
                format!("{}/{prefix}", IpAddr::V4(s.ip()))
            }),
            Some(nix::sys::socket::AddressFamily::Inet6) => addr.as_sockaddr_in6().map(|s| {
                let prefix = netmask_to_prefix_v6(ifaddr.netmask);
                format!("{}/{prefix}", IpAddr::V6(s.ip()))
            }),
            _ => None,
        };
        if let Some(c) = cidr {
            map.entry(ifaddr.interface_name).or_default().push(c);
        }
    }
    map
}

fn netmask_to_prefix_v4(netmask: Option<nix::sys::socket::SockaddrStorage>) -> u8 {
    netmask
        .as_ref()
        .and_then(|m| m.as_sockaddr_in())
        .map(|m| {
            let bits = u32::from(m.ip());
            bits.count_ones() as u8
        })
        .unwrap_or(32)
}

fn netmask_to_prefix_v6(netmask: Option<nix::sys::socket::SockaddrStorage>) -> u8 {
    netmask
        .as_ref()
        .and_then(|m| m.as_sockaddr_in6())
        .map(|m| m.ip().octets().iter().map(|b| b.count_ones() as u8).sum())
        .unwrap_or(128)
}

async fn read_sysfs(iface: &str, attr: &str) -> String {
    tokio::fs::read_to_string(format!("/sys/class/net/{iface}/{attr}"))
        .await
        .map(|s| s.trim().to_string())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::interceptor::CallerIdentity;
    use crate::rbac::Role;

    #[tokio::test]
    async fn set_dns_rejects_non_admin_and_invalid_requests_before_contacting_network() {
        for (role, expected) in [
            (None, tonic::Code::Unauthenticated),
            (Some(Role::Reader), tonic::Code::PermissionDenied),
            (Some(Role::Operator), tonic::Code::PermissionDenied),
            (Some(Role::Admin), tonic::Code::InvalidArgument),
        ] {
            let mut request = Request::new(SetDnsRequest {
                nameservers: vec!["192.0.2.1".into()],
                search_domains: vec!["example.org\noptions rotate".into()],
            });
            request.extensions_mut().insert(CallerIdentity {
                identity: "test".into(),
                role,
            });
            let status = NetworkServiceImpl.set_dns(request).await.unwrap_err();
            assert_eq!(status.code(), expected);
        }
    }
}
