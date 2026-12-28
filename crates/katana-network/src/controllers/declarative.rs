mod identity;
use katana_common::network_control::Request;
use std::collections::HashSet;
use std::hash::{Hash, Hasher};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::AsyncWriteExt;

use katana_common::machine_config::{InterfaceSpec, LinkMatchSpec, MachineConfig, RoutingRuleSpec};
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use crate::controllers::netdev::{self, Ipv4Cidr, Ipv6Cidr};
use crate::registry::{AddressStatus, LinkStatus, Registry};

const DECLARATIVE_STATE: &str = "/run/katana/declarative-network-state.json";

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct DeclarativeNetworkState {
    schema_version: String,
    config_hash: String,
    hostname: Option<String>,
    interfaces: Vec<AppliedInterfaceState>,
    dns_servers: Vec<String>,
    search_domains: Vec<String>,
    warnings: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct AppliedInterfaceState {
    desired_name: String,
    resolved_name: Option<String>,
    mode: String,
    addresses: Vec<String>,
    routes: Vec<String>,
    vip_ipv4: Option<String>,
    status: String,
    warnings: Vec<String>,
}

pub async fn run(registry: Arc<Registry>) {
    let mut link_rx = registry.link.subscribe();
    let mut leases = registry.dhcp_dns.subscribe();
    let mut listener = identity::listen()
        .map_err(|error| warn!(%error, "network control socket unavailable"))
        .ok();
    let mut interval = tokio::time::interval(Duration::from_secs(10));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    let mut previous_state = read_previous_state();

    loop {
        let mut client = tokio::select! {
            _ = interval.tick() => None,
            _ = link_rx.changed() => None,
            _ = leases.changed() => None,
            accepted = async { match &listener {
                Some(socket) => socket.accept().await,
                None => std::future::pending().await,
            }} => match accepted {
                Ok((stream, _)) => Some(stream),
                Err(error) => {
                    warn!(%error, "network control accept failed");
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    continue;
                }
            }
        };
        // A transient bind failure during boot must not disable SetDns forever.
        if listener.is_none() {
            listener = identity::listen().ok();
        }
        let request = if let Some(stream) = &mut client {
            match identity::receive(stream).await {
                Ok(request) => Some(request),
                Err(error) => {
                    warn!(%error, "invalid network control request");
                    continue;
                }
            }
        } else {
            None
        };
        let success = reconcile_once(&registry, &mut previous_state, request).await;
        if let Some(mut stream) = client {
            let _ = stream.write_u8(u8::from(success)).await;
        }
    }
}

async fn reconcile_once(
    registry: &Registry,
    previous_state: &mut Option<DeclarativeNetworkState>,
    request: Option<Request>,
) -> bool {
    let loaded = match katana_common::machine_config::load_canonical_machine_config_or_default() {
        Ok(loaded) => loaded,
        Err(error) => {
            warn!(%error, "DeclarativeNetworkController: MachineConfig load failed");
            return false;
        }
    };

    let config_hash = config_hash(&loaded.config);
    let mut state = DeclarativeNetworkState {
        schema_version: "katana.io/declarative-network-state/v1alpha1".into(),
        config_hash: config_hash.clone(),
        hostname: loaded.config.machine.hostname.clone(),
        dns_servers: loaded.config.machine.network.nameservers.clone(),
        search_domains: loaded.config.machine.network.search_domains.clone(),
        ..Default::default()
    };

    let only_dns = matches!(request, Some(Request::SetDns(_)));
    if !only_dns
        && previous_state
            .as_ref()
            .is_some_and(|previous| previous.config_hash != config_hash)
    {
        revert_removed_static_addresses(
            registry,
            previous_state.as_ref(),
            &loaded.config,
            &mut state,
        );
    }

    let lease = usable_lease(
        &loaded.config,
        &registry.link.borrow(),
        registry.dhcp_dns.borrow().as_ref(),
    );
    let success = match identity::apply(
        Path::new("/run"),
        Path::new("/proc/sys/kernel/hostname"),
        &identity::revision(&loaded.path, &loaded.sha256),
        &mut state,
        &lease,
        request,
    ) {
        Ok(()) => {
            if registry.publish_dns(&state.dns_servers) {
                registry.notify();
            }
            // Hostname and resolver state can converge independently.
            state.warnings.is_empty()
        }
        Err(error) => {
            warn!(%error, "failed to reconcile DNS");
            if only_dns {
                return false;
            }
            state.dns_servers = registry.effective_dns.borrow().clone();
            state.warnings.push(error.to_string());
            false
        }
    };

    if only_dns {
        if let Some(previous) = previous_state {
            previous.dns_servers = state.dns_servers;
            previous.search_domains = state.search_domains;
            write_state(previous);
        } else {
            write_state(&state);
        }
        return success;
    }

    for iface in &loaded.config.machine.network.interfaces {
        reconcile_interface(registry, iface, &mut state).await;
    }
    revert_removed_vips(previous_state.as_ref(), &state);

    apply_policy_routing(&loaded.config.machine.network.routing_rules, &mut state);

    write_state(&state);
    *previous_state = Some(state);
    success
}

// Reconciliation can run before DHCP handles a link transition or cancels a
// renewal after a live switch to static addresses. Ignore the old lease now.
fn usable_lease(
    config: &MachineConfig,
    link: &LinkStatus,
    lease: Option<&(String, Vec<String>)>,
) -> Vec<String> {
    match (link, lease) {
        (LinkStatus::Up { iface }, Some((owner, servers)))
            if iface == owner && super::dhcp::allows_dhcp(config, iface) =>
        {
            servers.clone()
        }
        _ => Vec::new(),
    }
}

async fn reconcile_interface(
    registry: &Registry,
    iface: &InterfaceSpec,
    state: &mut DeclarativeNetworkState,
) {
    let resolved = resolve_interface(iface).or_else(|| {
        iface
            .bond
            .is_some()
            .then(|| iface.name.clone())
            .filter(|name| !name.trim().is_empty())
    });
    let mut applied = AppliedInterfaceState {
        desired_name: iface.name.clone(),
        resolved_name: resolved.clone(),
        mode: if iface.dhcp { "dhcp" } else { "static" }.into(),
        addresses: iface.addresses.clone(),
        routes: iface
            .routes
            .iter()
            .map(|route| format!("{} via {}", route.network, route.gateway))
            .collect(),
        vip_ipv4: iface.vip.as_ref().map(|vip| vip.ip.clone()),
        status: "pending".into(),
        ..Default::default()
    };

    let Some(real_iface) = resolved else {
        applied.status = "waiting_for_matching_link".into();
        state.interfaces.push(applied);
        return;
    };

    if let Some(bond) = &iface.bond {
        match apply_bond(&real_iface, bond.mode.as_deref(), &bond.interfaces) {
            Ok(()) => applied
                .warnings
                .push("bond master/member state reconciled through sysfs bonding API".into()),
            Err(error) => applied.warnings.push(format!(
                "bond apply failed or unsupported by kernel: {error}"
            )),
        }
    }

    if let Some(mtu) = iface.mtu {
        if let Err(error) = netdev::set_mtu(&real_iface, mtu) {
            applied
                .warnings
                .push(format!("MTU {mtu} apply failed on {real_iface}: {error}"));
        }
    }

    if let Some(vip) = &iface.vip {
        match vip.ip.parse::<Ipv4Addr>() {
            Ok(ip) => match netdev::apply_vip_ipv4(&real_iface, ip) {
                Ok(()) => info!(
                    iface = %real_iface,
                    vip = %vip.ip,
                    "DeclarativeNetworkController: VIP IPv4 applied"
                ),
                Err(error) => applied
                    .warnings
                    .push(format!("VIP {} apply failed: {error}", vip.ip)),
            },
            Err(_) => applied
                .warnings
                .push(format!("VIP {} is not IPv4 and was not applied", vip.ip)),
        }
    }

    for vlan in &iface.vlans {
        let vlan_iface = format!("{real_iface}.{}", vlan.id);
        match netdev::create_vlan(&real_iface, &vlan_iface, vlan.id) {
            Ok(()) => {
                for address in &vlan.addresses {
                    match Ipv4Cidr::parse(address) {
                        Ok(cidr) => {
                            if let Err(error) = netdev::apply_static_ipv4(&vlan_iface, cidr, None) {
                                applied.warnings.push(format!(
                                    "VLAN {} address {} apply failed: {error}",
                                    vlan.id, address
                                ));
                            }
                        }
                        Err(ipv4_error) => match Ipv6Cidr::parse(address) {
                            Ok(cidr) => {
                                if let Err(error) = netdev::apply_static_ipv6(&vlan_iface, cidr) {
                                    applied.warnings.push(format!(
                                        "VLAN {} IPv6 address {} apply failed: {error}",
                                        vlan.id, address
                                    ));
                                }
                            }
                            Err(_) => applied.warnings.push(format!(
                                "VLAN {} address {} is invalid: {ipv4_error}",
                                vlan.id, address
                            )),
                        },
                    }
                }
            }
            Err(error) => applied.warnings.push(format!(
                "VLAN {} creation failed or unsupported by kernel: {error}",
                vlan.id
            )),
        }
    }

    if iface.dhcp {
        applied.status = "dhcp_delegated".into();
        state.interfaces.push(applied);
        return;
    }

    if iface.addresses.is_empty() {
        applied.status = "link_matched_no_addresses".into();
        state.interfaces.push(applied);
        return;
    }

    let Some(primary) = iface.addresses.first() else {
        applied.status = "link_matched_no_addresses".into();
        state.interfaces.push(applied);
        return;
    };

    let default_gateway = iface
        .routes
        .iter()
        .find(|route| route.network == "0.0.0.0/0")
        .and_then(|route| route.gateway.parse::<Ipv4Addr>().ok());

    match Ipv4Cidr::parse(primary) {
        Ok(cidr) => match netdev::apply_static_ipv4(&real_iface, cidr, default_gateway) {
            Ok(()) => {
                applied.status = "applied".into();
                info!(
                    iface = %real_iface,
                    address = %primary,
                    gateway = ?default_gateway,
                    "DeclarativeNetworkController: static IPv4 applied"
                );
            }
            Err(error) => {
                applied.status = "apply_failed".into();
                applied.warnings.push(error.to_string());
                state.interfaces.push(applied);
                return;
            }
        },
        Err(ipv4_error) => match Ipv6Cidr::parse(primary) {
            Ok(cidr) => {
                if let Err(error) = netdev::apply_static_ipv6(&real_iface, cidr) {
                    applied.status = "apply_failed".into();
                    applied
                        .warnings
                        .push(format!("primary IPv6 address apply failed: {error}"));
                    state.interfaces.push(applied);
                    return;
                }
                applied.status = "applied".into();
                info!(
                    iface = %real_iface,
                    address = %primary,
                    "DeclarativeNetworkController: static IPv6 applied"
                );
            }
            Err(_) => {
                applied.status = "invalid_static_address".into();
                applied.warnings.push(ipv4_error.to_string());
                state.interfaces.push(applied);
                return;
            }
        },
    }

    for address in iface.addresses.iter().skip(1) {
        apply_additional_address(&real_iface, address, &mut applied);
    }

    for route in &iface.routes {
        if route.network == "0.0.0.0/0" {
            continue;
        }
        match route.gateway.parse::<Ipv4Addr>() {
            Ok(gateway) => {
                if let Err(error) =
                    netdev::apply_ipv4_route(&real_iface, &route.network, gateway, route.metric)
                {
                    applied
                        .warnings
                        .push(format!("route {} apply failed: {error}", route.network));
                }
            }
            Err(_) => match route.gateway.parse::<Ipv6Addr>() {
                Ok(gateway) => {
                    if let Err(error) =
                        netdev::apply_ipv6_route(&real_iface, &route.network, gateway, route.metric)
                    {
                        applied.warnings.push(format!(
                            "IPv6 route {} apply failed: {error}",
                            route.network
                        ));
                    }
                }
                Err(_) => applied.warnings.push(format!(
                    "route {} gateway is not a valid IPv4 or IPv6 address",
                    route.network
                )),
            },
        }
    }

    let gateway = default_gateway.map(|gateway| gateway.to_string());
    registry.address.send_replace(AddressStatus::Assigned {
        iface: real_iface,
        ip: primary.clone(),
        gateway,
    });
    registry.notify();

    state.interfaces.push(applied);
}

fn apply_additional_address(iface: &str, address: &str, applied: &mut AppliedInterfaceState) {
    match Ipv4Cidr::parse(address) {
        Ok(cidr) => {
            if let Err(error) = netdev::apply_ipv4_alias(iface, cidr) {
                applied.warnings.push(format!(
                    "additional IPv4 address {address} apply failed: {error}"
                ));
            }
        }
        Err(_) => match Ipv6Cidr::parse(address) {
            Ok(cidr) => {
                if let Err(error) = netdev::apply_static_ipv6(iface, cidr) {
                    applied
                        .warnings
                        .push(format!("IPv6 address {address} apply failed: {error}"));
                }
            }
            Err(error) => applied
                .warnings
                .push(format!("address {address} is invalid: {error}")),
        },
    }
}

fn apply_policy_routing(rules: &[RoutingRuleSpec], state: &mut DeclarativeNetworkState) {
    for rule in rules {
        if let Err(error) = netdev::apply_policy_rule(&rule.from, rule.table, rule.priority) {
            state.warnings.push(format!(
                "policy routing rule from {} table {} apply failed: {error}",
                rule.from, rule.table
            ));
        }
    }
}

fn revert_removed_vips(
    previous: Option<&DeclarativeNetworkState>,
    current: &DeclarativeNetworkState,
) {
    let Some(previous) = previous else {
        return;
    };
    let desired: HashSet<(String, String)> = current
        .interfaces
        .iter()
        .filter_map(|iface| {
            Some((
                iface.resolved_name.clone()?,
                iface.vip_ipv4.as_ref()?.clone(),
            ))
        })
        .collect();

    for iface in &previous.interfaces {
        let Some(real_iface) = iface.resolved_name.as_deref() else {
            continue;
        };
        let Some(vip) = iface.vip_ipv4.as_deref() else {
            continue;
        };
        if desired.contains(&(real_iface.to_string(), vip.to_string())) {
            continue;
        }
        if let Ok(ip) = vip.parse::<Ipv4Addr>() {
            if let Err(error) = netdev::clear_vip_ipv4(real_iface, ip) {
                warn!(
                    iface = real_iface,
                    vip,
                    error = %error,
                    "DeclarativeNetworkController: failed to clear removed VIP"
                );
            }
        }
    }
}

fn apply_bond(master: &str, mode: Option<&str>, members: &[String]) -> std::io::Result<()> {
    let masters = Path::new("/sys/class/net/bonding_masters");
    if !masters.exists() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "bonding_masters sysfs control is absent",
        ));
    }
    if !Path::new("/sys/class/net").join(master).exists() {
        std::fs::write(masters, format!("+{master}"))?;
    }

    if let Some(mode) = mode {
        let mode_path = Path::new("/sys/class/net")
            .join(master)
            .join("bonding/mode");
        let _ = std::fs::write(mode_path, mode);
    }

    let slaves = Path::new("/sys/class/net")
        .join(master)
        .join("bonding/slaves");
    for member in members {
        let current = std::fs::read_to_string(&slaves).unwrap_or_default();
        if current
            .split_whitespace()
            .any(|existing| existing == member)
        {
            continue;
        }
        std::fs::write(&slaves, format!("+{member}"))?;
    }
    Ok(())
}

fn revert_removed_static_addresses(
    registry: &Registry,
    previous: Option<&DeclarativeNetworkState>,
    config: &MachineConfig,
    state: &mut DeclarativeNetworkState,
) {
    let Some(previous) = previous else {
        return;
    };
    let desired: HashSet<&str> = config
        .machine
        .network
        .interfaces
        .iter()
        .filter(|iface| !iface.dhcp && !iface.addresses.is_empty())
        .map(|iface| iface.name.as_str())
        .collect();

    for previous_iface in &previous.interfaces {
        if previous_iface.mode != "static" || desired.contains(previous_iface.desired_name.as_str())
        {
            continue;
        }
        if let Some(real_iface) = &previous_iface.resolved_name {
            match netdev::clear_static_ipv4(real_iface) {
                Ok(()) => {
                    // The DHCP rescue loop must see an unassigned interface when
                    // an ApplyConfig removes a static address without a link flap.
                    if registry.address.send_if_modified(|current| {
                        if matches!(current, AddressStatus::Assigned { iface, ip, .. }
                            if iface == real_iface && previous_iface.addresses.contains(ip))
                        {
                            *current = AddressStatus::None;
                            return true;
                        }
                        false
                    }) {
                        registry.notify();
                    }
                    info!(iface = %real_iface, "cleared removed static address");
                }
                Err(error) => state.warnings.push(format!(
                    "failed to clear removed static address from {real_iface}: {error}"
                )),
            }
        }
    }
}

pub(super) fn resolve_interface(iface: &InterfaceSpec) -> Option<String> {
    let Some(link_match) = iface.match_.as_ref() else {
        return link_exists(&iface.name).then(|| iface.name.clone());
    };

    for candidate in list_links() {
        if link_matches(&candidate, link_match) {
            return Some(candidate);
        }
    }

    link_exists(&iface.name).then(|| iface.name.clone())
}

fn link_matches(iface: &str, link_match: &LinkMatchSpec) -> bool {
    if let Some(pattern) = link_match.name.as_deref() {
        if !glob_match(pattern, iface) {
            return false;
        }
    }
    if let Some(mac) = link_match.mac.as_deref() {
        let path = Path::new("/sys/class/net").join(iface).join("address");
        let Ok(actual) = std::fs::read_to_string(path) else {
            return false;
        };
        if !actual.trim().eq_ignore_ascii_case(mac.trim()) {
            return false;
        }
    }
    if let Some(driver) = link_match.driver.as_deref() {
        let path = Path::new("/sys/class/net")
            .join(iface)
            .join("device/driver");
        let Ok(actual) = std::fs::read_link(path) else {
            return false;
        };
        if actual.file_name().and_then(|name| name.to_str()) != Some(driver) {
            return false;
        }
    }
    if let Some(bus_path) = link_match.bus_path.as_deref() {
        let path = Path::new("/sys/class/net").join(iface).join("device");
        let Ok(actual) = std::fs::canonicalize(path) else {
            return false;
        };
        if !actual.to_string_lossy().contains(bus_path) {
            return false;
        }
    }
    true
}

fn glob_match(pattern: &str, value: &str) -> bool {
    if pattern == "*" || pattern == value {
        return true;
    }
    match pattern.split_once('*') {
        Some((prefix, suffix)) => value.starts_with(prefix) && value.ends_with(suffix),
        None => false,
    }
}

fn list_links() -> Vec<String> {
    let Ok(entries) = std::fs::read_dir("/sys/class/net") else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| name != "lo")
        .collect()
}

fn link_exists(iface: &str) -> bool {
    Path::new("/sys/class/net").join(iface).exists()
}

fn read_previous_state() -> Option<DeclarativeNetworkState> {
    let bytes = std::fs::read(DECLARATIVE_STATE).ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn write_state(state: &DeclarativeNetworkState) {
    if let Some(parent) = PathBuf::from(DECLARATIVE_STATE).parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let Ok(bytes) = serde_json::to_vec_pretty(state) else {
        return;
    };
    let tmp = format!("{DECLARATIVE_STATE}.tmp");
    if std::fs::write(&tmp, bytes).is_ok() {
        let _ = std::fs::rename(tmp, DECLARATIVE_STATE);
    }
}

fn config_hash(config: &MachineConfig) -> String {
    let bytes = serde_json::to_vec(config).unwrap_or_default();
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    bytes.hash(&mut hasher);
    format!("{:016x}", hasher.finish())
}

#[allow(dead_code)]
fn _is_ipv4_address(value: &str) -> bool {
    value.parse::<IpAddr>().is_ok_and(|ip| ip.is_ipv4())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lease_dns_requires_the_live_dhcp_interface() {
        let mut config = MachineConfig::default();
        let up = LinkStatus::Up {
            iface: "eth0".into(),
        };
        let lease = ("eth0".to_string(), vec!["192.0.2.1".into()]);
        assert_eq!(usable_lease(&config, &up, Some(&lease)), lease.1);
        assert!(usable_lease(&config, &LinkStatus::Unknown, Some(&lease)).is_empty());
        let other = LinkStatus::Up {
            iface: "eth1".into(),
        };
        assert!(usable_lease(&config, &other, Some(&lease)).is_empty());
        config.machine.network.interfaces.push(InterfaceSpec {
            name: "eth0".into(),
            addresses: vec!["192.0.2.4/24".into()],
            dhcp: false,
            match_: None,
            routes: vec![],
            mtu: None,
            bond: None,
            vlans: vec![],
            vip: None,
        });
        assert!(usable_lease(&config, &up, Some(&lease)).is_empty());
        config.machine.network.interfaces[0].dhcp = true;
        assert_eq!(usable_lease(&config, &up, Some(&lease)), lease.1);
    }
}
