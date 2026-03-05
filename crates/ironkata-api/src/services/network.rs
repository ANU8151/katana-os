use tonic::{Request, Response, Status};

use ironkata_proto::network::network_service_server::NetworkService;
use ironkata_proto::network::*;

pub struct NetworkServiceImpl;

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
        _req: Request<SetDnsRequest>,
    ) -> Result<Response<SetDnsResponse>, Status> {
        Err(Status::unimplemented("set_dns coming in part 6"))
    }

    async fn get_wireguard_status(
        &self,
        _req: Request<WireguardStatusRequest>,
    ) -> Result<Response<WireguardStatusResponse>, Status> {
        Err(Status::unimplemented("wireguard coming in part 8"))
    }

    async fn add_wireguard_peer(
        &self,
        _req: Request<AddWireguardPeerRequest>,
    ) -> Result<Response<AddWireguardPeerResponse>, Status> {
        Err(Status::unimplemented("wireguard coming in part 8"))
    }

    async fn remove_wireguard_peer(
        &self,
        _req: Request<RemoveWireguardPeerRequest>,
    ) -> Result<Response<RemoveWireguardPeerResponse>, Status> {
        Err(Status::unimplemented("wireguard coming in part 8"))
    }
}

/// Read network interfaces from /proc/net/dev and /sys/class/net/.
async fn read_interfaces() -> Vec<NetworkInterface> {
    let content = tokio::fs::read_to_string("/proc/net/dev")
        .await
        .unwrap_or_default();

    let mut interfaces = Vec::new();

    for line in content.lines().skip(2) {
        let Some(name) = line.split(':').next().map(|s| s.trim().to_string()) else {
            continue;
        };

        let mac = read_sysfs(&name, "address").await;
        let mtu: u32 = read_sysfs(&name, "mtu")
            .await
            .parse()
            .unwrap_or(0);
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

        interfaces.push(NetworkInterface {
            name,
            mac,
            mtu,
            flags,
            addresses: Vec::new(), // Populated from /proc/net/if_inet6 in part 6
            state,
        });
    }

    interfaces
}

async fn read_sysfs(iface: &str, attr: &str) -> String {
    tokio::fs::read_to_string(format!("/sys/class/net/{iface}/{attr}"))
        .await
        .map(|s| s.trim().to_string())
        .unwrap_or_default()
}
