//! LinkController — enumerates and configures network interfaces.
//!
//! Scans `/sys/class/net/` and publishes `LinkStatus` resources.
//! Applies MTU from MachineConfig interface specs.

use async_trait::async_trait;
use std::sync::Arc;
use tracing::{debug, info, warn};

use katana_common::machine_config::MachineSpec;
use katana_controller::{
    Controller, ControllerError, ReconcileResult, ReconcileTrigger, ResourceKey, ResourceStore,
};

use super::{LinkStatusSpec, RES_LINK_STATUS};

pub struct LinkController {
    store: Arc<ResourceStore>,
}

impl LinkController {
    pub fn new(store: Arc<ResourceStore>) -> Self {
        Self { store }
    }
}

fn read_sysfs(path: &str) -> String {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .trim()
        .to_string()
}

fn scan_interfaces() -> Vec<LinkStatusSpec> {
    let mut links = Vec::new();
    let Ok(net_dir) = std::fs::read_dir("/sys/class/net") else {
        return links;
    };

    for entry in net_dir.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        // Skip loopback for resource publishing (but keep it managed).
        let sys = format!("/sys/class/net/{name}");

        let index: u32 = read_sysfs(&format!("{sys}/ifindex")).parse().unwrap_or(0);
        let mac = read_sysfs(&format!("{sys}/address"));
        let mtu: u32 = read_sysfs(&format!("{sys}/mtu")).parse().unwrap_or(1500);
        let operstate = read_sysfs(&format!("{sys}/operstate"));
        let driver = std::fs::read_link(format!("{sys}/device/driver"))
            .ok()
            .and_then(|p| p.file_name().map(|n| n.to_string_lossy().to_string()))
            .unwrap_or_default();

        // Read assigned IPv4 addresses from ip command.
        let addresses = get_addresses(&name);

        links.push(LinkStatusSpec {
            name,
            index,
            mac_address: mac,
            mtu,
            state: operstate,
            driver,
            addresses,
        });
    }

    links
}

fn get_addresses(iface: &str) -> Vec<String> {
    let output = std::process::Command::new("ip")
        .args(["-4", "-o", "addr", "show", iface])
        .output();

    match output {
        Ok(out) if out.status.success() => {
            let stdout = String::from_utf8_lossy(&out.stdout);
            stdout
                .lines()
                .filter_map(|line| {
                    // Format: "2: eth0    inet 10.0.2.15/24 brd ..."
                    let mut parts = line.split_whitespace();
                    parts
                        .find(|&s| s == "inet")
                        .and_then(|_| parts.next().map(String::from))
                })
                .collect()
        }
        _ => Vec::new(),
    }
}

/// Apply a DHCP lease: configure the IP address and default route.
///
/// Uses `ip addr add` and `ip route add default` — the same tools already
/// used elsewhere in the platform controllers.  Writing DNS to
/// `/etc/resolv.conf` is handled separately by `DnsController` when the
/// MachineConfig is updated with the lease's nameservers.
fn apply_dhcp_lease(iface: &str, lease: &crate::dhcp::DhcpLease) {
    let cidr = format!("{}/{}", lease.ip, lease.prefix_len);
    let _ = std::process::Command::new("ip")
        .args(["addr", "add", &cidr, "dev", iface])
        .output();
    info!(iface, addr = %cidr, "DHCP: address configured");

    if let Some(gw) = lease.gateway {
        let _ = std::process::Command::new("ip")
            .args([
                "route",
                "add",
                "default",
                "via",
                &gw.to_string(),
                "dev",
                iface,
            ])
            .output();
        info!(iface, gateway = %gw, "DHCP: default route configured");
    }

    // Write /etc/resolv.conf if DNS servers were provided.
    if !lease.dns_servers.is_empty() {
        let content = lease
            .dns_servers
            .iter()
            .map(|ip| format!("nameserver {ip}\n"))
            .collect::<String>();
        let tmp = "/etc/resolv.conf.dhcp.tmp";
        if std::fs::write(tmp, &content).is_ok() {
            let _ = std::fs::rename(tmp, "/etc/resolv.conf");
            info!(iface, servers = ?lease.dns_servers, "DHCP: /etc/resolv.conf written");
        }
    }
}

fn set_mtu(iface: &str, mtu: u32) {
    let _ = std::process::Command::new("ip")
        .args(["link", "set", iface, "mtu", &mtu.to_string()])
        .output();
}

fn set_link_up(iface: &str) {
    let _ = std::process::Command::new("ip")
        .args(["link", "set", iface, "up"])
        .output();
}

#[async_trait]
impl Controller for LinkController {
    fn name(&self) -> &'static str {
        "network.link"
    }

    fn inputs(&self) -> &'static [&'static str] {
        &["MachineConfig"]
    }

    fn outputs(&self) -> &'static [&'static str] {
        &[RES_LINK_STATUS]
    }

    async fn reconcile(
        &self,
        _trigger: ReconcileTrigger,
    ) -> Result<ReconcileResult, ControllerError> {
        let links = scan_interfaces();
        debug!(
            controller = "network.link",
            count = links.len(),
            "interface scan"
        );

        // Read desired interface config from MachineConfig.
        let key = ResourceKey::global("MachineConfig", "current");
        let machine_spec: Option<MachineSpec> = self.store.get_typed(&key).await;

        for link in &links {
            // Apply MachineConfig interface settings.
            if let Some(ref spec) = machine_spec {
                for iface_cfg in &spec.network.interfaces {
                    if iface_cfg.name == link.name {
                        // Ensure link is up.
                        if link.state != "up" && link.state != "unknown" {
                            info!(iface = %link.name, "bringing interface up");
                            set_link_up(&link.name);
                        }
                        // Apply MTU if configured and different.
                        if let Some(desired_mtu) = iface_cfg.mtu {
                            if desired_mtu != link.mtu {
                                info!(iface = %link.name, mtu = desired_mtu, "setting MTU");
                                set_mtu(&link.name, desired_mtu);
                            }
                        }
                        // Spawn DHCP acquisition task if requested.
                        if iface_cfg.dhcp {
                            let iface_name = link.name.clone();
                            tokio::spawn(async move {
                                match crate::dhcp::dhcp_acquire(&iface_name).await {
                                    Ok(lease) => {
                                        apply_dhcp_lease(&iface_name, &lease);
                                    }
                                    Err(e) => {
                                        warn!(iface = %iface_name, error = %e, "DHCP acquisition failed");
                                    }
                                }
                            });
                        }
                    }
                }
            }

            // Publish LinkStatus.
            let rkey = ResourceKey::global(RES_LINK_STATUS, &link.name);
            if let Err(e) = self.store.put_typed(rkey, &link.state, link).await {
                warn!(controller = "network.link", iface = %link.name, error = %e, "publish failed");
            }
        }

        Ok(ReconcileResult::Requeue(std::time::Duration::from_secs(30)))
    }
}
