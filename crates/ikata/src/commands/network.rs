use clap::Subcommand;
use serde::Serialize;

use crate::client::IkataClient;
use crate::error::{IkataError, Result};
use crate::output::{self, OutputFormat, Printable};

#[derive(Subcommand)]
pub enum NetworkCmd {
    /// List network interfaces
    List,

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

        let mut table = output::styled_table(&["PUBLIC KEY", "ENDPOINT", "ALLOWED IPS", "RX", "TX"]);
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

pub async fn handle(cmd: NetworkCmd, client: &mut IkataClient, fmt: OutputFormat) -> Result<()> {
    match cmd {
        NetworkCmd::List => {
            let resp = client
                .network
                .list_interfaces(ironkata_proto::network::ListInterfacesRequest {})
                .await
                .map_err(IkataError::from)?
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

        NetworkCmd::SetDns { servers } => {
            client
                .network
                .set_dns(ironkata_proto::network::SetDnsRequest {
                    nameservers: servers.clone(),
                    search_domains: Vec::new(),
                })
                .await
                .map_err(IkataError::from)?;

            println!("DNS servers set to: {}", servers.join(", "));
        }

        NetworkCmd::Wireguard(wg_cmd) => match wg_cmd {
            WireguardCmd::Status => {
                let resp = client
                    .network
                    .get_wireguard_status(ironkata_proto::network::WireguardStatusRequest {
                        interface: "wg0".to_string(),
                    })
                    .await
                    .map_err(IkataError::from)?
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
                    .add_wireguard_peer(ironkata_proto::network::AddWireguardPeerRequest {
                        interface: "wg0".to_string(),
                        public_key: pubkey.clone(),
                        endpoint: endpoint.unwrap_or_default(),
                        allowed_ips: vec![allowed_ips],
                        preshared_key: String::new(),
                    })
                    .await
                    .map_err(IkataError::from)?;

                println!("WireGuard peer added: {pubkey}");
            }

            WireguardCmd::RemovePeer { pubkey } => {
                client
                    .network
                    .remove_wireguard_peer(
                        ironkata_proto::network::RemoveWireguardPeerRequest {
                            interface: "wg0".to_string(),
                            public_key: pubkey.clone(),
                        },
                    )
                    .await
                    .map_err(IkataError::from)?;

                println!("WireGuard peer removed: {pubkey}");
            }
        },
    }

    Ok(())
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
