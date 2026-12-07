use clap::Subcommand;
use serde::Serialize;

use crate::client::KatanaClient;
use crate::error::{KatanaError, Result};
use crate::output::{self, OutputFormat, Printable};

#[derive(Subcommand)]
pub enum NetworkCmd {
    /// List network interfaces
    List,

    /// Show eBPF flight recorder connection events
    FlightRecorder,

    /// Set DNS nameservers
    SetDns {
        /// DNS server IP addresses
        #[arg(required = true)]
        servers: Vec<String>,
    },

    /// WireGuard management
    #[command(subcommand)]
    Wireguard(WireguardCmd),
}

#[derive(Subcommand)]
pub enum WireguardCmd {
    /// Show WireGuard status
    Status,

    /// Add a WireGuard peer
    AddPeer {
        /// Peer public key
        pubkey: String,

        /// Allowed IPs (CIDR)
        allowed_ips: String,

        /// Remote endpoint
        #[arg(long)]
        endpoint: Option<String>,
    },

    /// Remove a WireGuard peer
    RemovePeer {
        /// Peer public key
        pubkey: String,
    },
}

#[derive(Debug, Serialize)]
pub struct InterfaceListEntry {
    pub name: String,
    pub mac: String,
    pub mtu: u32,
    pub state: String,
    pub addresses: String,
}

#[derive(Debug, Serialize)]
pub struct InterfaceList(pub Vec<InterfaceListEntry>);

impl Printable for InterfaceList {
    fn print_table(&self) {
        let mut table = output::styled_table(&["NAME", "MAC", "MTU", "STATE", "ADDRESSES"]);
        for iface in &self.0 {
            table.add_row(vec![
                comfy_table::Cell::new(&iface.name),
                comfy_table::Cell::new(&iface.mac),
                comfy_table::Cell::new(iface.mtu),
                output::state_cell(&iface.state),
                output::ip_cell(&iface.addresses),
            ]);
        }
        println!("{table}");
    }
}

#[derive(Debug, Serialize)]
pub struct FlightRecorderEntry {
    pub timestamp_ns: u64,
    pub pid: u32,
    pub tgid: u32,
    pub protocol: String,
    pub destination: String,
    pub event_type: String,
    pub payload_len: u32,
}

#[derive(Debug, Serialize)]
pub struct FlightRecorderSnapshot(pub Vec<FlightRecorderEntry>);

impl Printable for FlightRecorderSnapshot {
    fn print_table(&self) {
        if self.0.is_empty() {
            println!("No flight recorder events.");
            return;
        }

        let mut table = output::styled_table(&[
            "TIMESTAMP_NS",
            "PID",
            "TGID",
            "PROTO",
            "DESTINATION",
            "EVENT",
            "BYTES",
        ]);
        for event in &self.0 {
            table.add_row(vec![
                comfy_table::Cell::new(event.timestamp_ns),
                comfy_table::Cell::new(event.pid),
                comfy_table::Cell::new(event.tgid),
                comfy_table::Cell::new(&event.protocol),
                output::ip_cell(&event.destination),
                comfy_table::Cell::new(&event.event_type),
                comfy_table::Cell::new(event.payload_len),
            ]);
        }
        println!("{table}");
    }
}

#[derive(Debug, Serialize)]
pub struct WireguardStatus {
    pub interface: String,
    pub public_key: String,
    pub listen_port: u32,
    pub peers: Vec<WgPeerInfo>,
}

#[derive(Debug, Serialize)]
pub struct WgPeerInfo {
    pub public_key: String,
    pub endpoint: String,
    pub allowed_ips: String,
    pub rx_bytes: u64,
    pub tx_bytes: u64,
}

impl Printable for WireguardStatus {
    fn print_table(&self) {
        println!("Interface:  {}", self.interface);
        println!("Public Key: {}", self.public_key);
        println!("Listen Port: {}", self.listen_port);
        println!();

        if self.peers.is_empty() {
            println!("No peers configured.");
            return;
        }

        let mut table =
            output::styled_table(&["PUBLIC KEY", "ENDPOINT", "ALLOWED IPS", "RX", "TX"]);
        for p in &self.peers {
            table.add_row(vec![
                comfy_table::Cell::new(&p.public_key),
                output::ip_cell(&p.endpoint),
                output::ip_cell(&p.allowed_ips),
                comfy_table::Cell::new(format_bytes(p.rx_bytes)),
                comfy_table::Cell::new(format_bytes(p.tx_bytes)),
            ]);
        }
        println!("{table}");
    }
}

pub async fn handle(cmd: NetworkCmd, client: &mut KatanaClient, fmt: OutputFormat) -> Result<()> {
    match cmd {
        NetworkCmd::List => {
            let resp = client
                .network
                .list_interfaces(katana_proto::network::ListInterfacesRequest {})
                .await
                .map_err(KatanaError::from)?
                .into_inner();

            let entries: Vec<InterfaceListEntry> = resp
                .interfaces
                .iter()
                .map(|iface| {
                    let state_str = match iface.state {
                        1 => "UP",
                        2 => "DOWN",
                        _ => "UNKNOWN",
                    };
                    InterfaceListEntry {
                        name: iface.name.clone(),
                        mac: iface.mac.clone(),
                        mtu: iface.mtu,
                        state: state_str.to_string(),
                        addresses: iface.addresses.join(", "),
                    }
                })
                .collect();

            output::print(&InterfaceList(entries), fmt);
        }

        NetworkCmd::FlightRecorder => {
            let resp = client
                .network
                .get_flight_recorder_snapshot(
                    katana_proto::network::GetFlightRecorderSnapshotRequest {},
                )
                .await
                .map_err(KatanaError::from)?
                .into_inner();

            let entries = resp
                .events
                .into_iter()
                .map(|event| FlightRecorderEntry {
                    timestamp_ns: event.timestamp_ns,
                    pid: event.pid,
                    tgid: event.tgid,
                    protocol: flight_recorder_protocol(event.protocol).to_string(),
                    destination: format!("{}:{}", event.destination_ip, event.destination_port),
                    event_type: flight_recorder_event_type(event.event_type).to_string(),
                    payload_len: event.payload_len,
                })
                .collect();

            output::print(&FlightRecorderSnapshot(entries), fmt);
        }

        NetworkCmd::SetDns { servers } => {
            client
                .network
                .set_dns(katana_proto::network::SetDnsRequest {
                    nameservers: servers.clone(),
                    search_domains: Vec::new(),
                })
                .await
                .map_err(KatanaError::from)?;

            println!("DNS servers set to: {}", servers.join(", "));
        }

        NetworkCmd::Wireguard(wg_cmd) => match wg_cmd {
            WireguardCmd::Status => {
                let resp = client
                    .network
                    .get_wireguard_status(katana_proto::network::WireguardStatusRequest {
                        interface: "wg0".to_string(),
                    })
                    .await
                    .map_err(KatanaError::from)?
                    .into_inner();

                let peers: Vec<WgPeerInfo> = resp
                    .peers
                    .iter()
                    .map(|p| WgPeerInfo {
                        public_key: p.public_key.clone(),
                        endpoint: p.endpoint.clone(),
                        allowed_ips: p.allowed_ips.join(", "),
                        rx_bytes: p.rx_bytes,
                        tx_bytes: p.tx_bytes,
                    })
                    .collect();

                let status = WireguardStatus {
                    interface: resp.interface,
                    public_key: resp.public_key,
                    listen_port: resp.listen_port,
                    peers,
                };

                output::print(&status, fmt);
            }

            WireguardCmd::AddPeer {
                pubkey,
                allowed_ips,
                endpoint,
            } => {
                client
                    .network
                    .add_wireguard_peer(katana_proto::network::AddWireguardPeerRequest {
                        interface: "wg0".to_string(),
                        public_key: pubkey.clone(),
                        endpoint: endpoint.unwrap_or_default(),
                        allowed_ips: vec![allowed_ips],
                        preshared_key: String::new(),
                    })
                    .await
                    .map_err(KatanaError::from)?;

                println!("WireGuard peer added: {pubkey}");
            }

            WireguardCmd::RemovePeer { pubkey } => {
                client
                    .network
                    .remove_wireguard_peer(katana_proto::network::RemoveWireguardPeerRequest {
                        interface: "wg0".to_string(),
                        public_key: pubkey.clone(),
                    })
                    .await
                    .map_err(KatanaError::from)?;

                println!("WireGuard peer removed: {pubkey}");
            }
        },
    }

    Ok(())
}

fn flight_recorder_protocol(protocol: i32) -> &'static str {
    match katana_proto::network::FlightRecorderProtocol::try_from(protocol) {
        Ok(katana_proto::network::FlightRecorderProtocol::Tcp) => "TCP",
        Ok(katana_proto::network::FlightRecorderProtocol::Udp) => "UDP",
        _ => "UNKNOWN",
    }
}

fn flight_recorder_event_type(event_type: i32) -> &'static str {
    match katana_proto::network::FlightRecorderEventType::try_from(event_type) {
        Ok(katana_proto::network::FlightRecorderEventType::Connect) => "connect",
        Ok(katana_proto::network::FlightRecorderEventType::UdpSendto) => "udp_sendto",
        Ok(katana_proto::network::FlightRecorderEventType::DnsQuery) => "dns_query",
        _ => "unknown",
    }
}

fn format_bytes(bytes: u64) -> String {
    if bytes < 1024 {
        format!("{bytes} B")
    } else if bytes < 1024 * 1024 {
        format!("{:.1} KiB", bytes as f64 / 1024.0)
    } else if bytes < 1024 * 1024 * 1024 {
        format!("{:.1} MiB", bytes as f64 / (1024.0 * 1024.0))
    } else {
        format!("{:.1} GiB", bytes as f64 / (1024.0 * 1024.0 * 1024.0))
    }
}
