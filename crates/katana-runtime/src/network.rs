use std::collections::HashSet;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};

use ipnet::Ipv4Net;
use katana_common::workload_ports::PublishedPort;
use katana_gateway::published_ports;
use katana_tenant::{bridge, netns};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::error::{KatanaRuntimeError, Result};

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub(crate) struct WorkloadNetwork {
    pub vni: u32,
    pub subnet: Ipv4Net,
    pub ip: Ipv4Addr,
}

impl WorkloadNetwork {
    pub fn allocate(vni: u32, subnet: Ipv4Net, used: &HashSet<Ipv4Addr>) -> Result<Self> {
        let ip = subnet
            .hosts()
            .skip(1)
            .find(|ip| !used.contains(ip))
            .filter(|_| subnet.prefix_len() <= 30)
            .ok_or_else(|| {
                KatanaRuntimeError::Network(format!("no workload IP available in {subnet}"))
            })?;
        Ok(Self { vni, subnet, ip })
    }

    pub fn prepare(self, id: Uuid, ports: &[PublishedPort]) -> Result<()> {
        bridge::ensure(self.vni, self.subnet)?;
        published_ports::prepare()?;
        let namespace = namespace_name(id);
        netns::create_netns(&namespace)?;
        let host = host_interface(id);
        let bridge_name = bridge::name(self.vni);
        let path = netns::path(&namespace);
        let path = path
            .to_str()
            .ok_or_else(|| KatanaRuntimeError::Network("non-UTF-8 netns path".into()))?;

        bridge::ip(&[
            "link", "add", &host, "type", "veth", "peer", "name", "eth0", "netns", path,
        ])?;
        bridge::ip(&["link", "set", "dev", &host, "master", &bridge_name, "up"])?;

        let address = format!("{}/{}", self.ip, self.subnet.prefix_len());
        let gateway = bridge::gateway(self.subnet).to_string();
        netns::run_in_netns(&namespace, || {
            bridge::ip(&["link", "set", "dev", "lo", "up"])?;
            bridge::ip(&["link", "set", "dev", "eth0", "up"])?;
            bridge::ip(&["address", "replace", &address, "dev", "eth0"])?;
            bridge::ip(&[
                "route", "replace", "default", "via", &gateway, "dev", "eth0",
            ])
        })?;

        self.restore_rules(id, ports)
    }

    pub fn restore_rules(self, id: Uuid, ports: &[PublishedPort]) -> Result<()> {
        published_ports::install(id, self.vni, self.ip, ports)?;
        Ok(())
    }
}

pub(crate) fn exists(id: Uuid) -> bool {
    netns_path(id).exists() && interface_path(id).exists()
}

pub(crate) fn clean_up(id: Uuid) -> Result<()> {
    // Remove both endpoints and any host port rule, even after partial setup.
    let rules = published_ports::remove(id);
    let link = if interface_path(id).exists() {
        bridge::ip(&["link", "delete", "dev", &host_interface(id)])
    } else {
        Ok(())
    };
    let namespace = netns::delete_netns(&namespace_name(id));
    rules?;
    link?;
    namespace?;
    Ok(())
}

pub(crate) fn netns_path(id: Uuid) -> PathBuf {
    netns::path(&namespace_name(id))
}

fn namespace_name(id: Uuid) -> String {
    format!("ktw-{}", id.simple())
}

fn host_interface(id: Uuid) -> String {
    format!("ktw{}", &id.simple().to_string()[..12])
}

pub(crate) fn interface_path(id: Uuid) -> PathBuf {
    Path::new("/sys/class/net").join(host_interface(id))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allocation_skips_gateway_and_assigned_ips_and_detects_exhaustion() {
        let subnet = "10.100.0.0/29".parse().unwrap();
        let used = (2..=5).map(|n| Ipv4Addr::new(10, 100, 0, n)).collect();
        let network = WorkloadNetwork::allocate(42, subnet, &used).unwrap();
        assert_eq!(network.ip, Ipv4Addr::new(10, 100, 0, 6));
        assert!(WorkloadNetwork::allocate(42, "10.100.0.0/30".parse().unwrap(), &used).is_err());
    }
}
