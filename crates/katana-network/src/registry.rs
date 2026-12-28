use serde::Serialize;
use std::path::Path;
use std::sync::Arc;
use tokio::sync::watch;

const RUN_DIR: &str = "/run/katana";
const LINK_MARKER: &str = "network/link-up";
const ADDRESS_MARKER: &str = "network/address-assigned";
const CONNECTIVITY_MARKER: &str = "network/connectivity-connected";
const NETWORK_STATE: &str = "network-state.json";

// ── Resource types ────────────────────────────────────────────────────────────

/// Physical NIC link state — driven by the NetworkLinkController.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub enum LinkStatus {
    #[default]
    Unknown,
    Down {
        iface: String,
    },
    Up {
        iface: String,
    },
}

/// DHCP address state — driven by the DhcpController.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub enum AddressStatus {
    #[default]
    None,
    Assigned {
        iface: String,
        ip: String,
        gateway: Option<String>,
    },
}

/// External connectivity state — driven by the ConnectivityController.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub enum ConnectivityStatus {
    #[default]
    Unknown,
    Connected,
    Degraded {
        reason: String,
    },
}

#[derive(Debug, Serialize)]
struct NetworkState<'a> {
    schema_version: &'static str,
    link: LinkState<'a>,
    address: AddressState<'a>,
    connectivity: ConnectivityState<'a>,
}

#[derive(Debug, Serialize)]
struct LinkState<'a> {
    status: &'static str,
    iface: Option<&'a str>,
}

#[derive(Debug, Serialize)]
struct AddressState<'a> {
    assigned: bool,
    iface: Option<&'a str>,
    ip: Option<&'a str>,
    gateway: Option<&'a str>,
    dns_servers: &'a [String],
}

#[derive(Debug, Serialize)]
struct ConnectivityState<'a> {
    status: &'static str,
    reason: Option<&'a str>,
}

// ── Registry ──────────────────────────────────────────────────────────────────

/// Shared system state.  All controllers read and write through this struct.
///
/// Each field is a `watch::Sender`; subscribers call `.subscribe()` and then
/// `.changed().await` for zero-CPU event-driven updates — no polling, no sleep.
///
/// `health_gen` is the universal wake-up counter.  Any controller that changes
/// meaningful state MUST call `registry.health_gen.send_modify(|v| *v =
/// v.wrapping_add(1))` after updating its channel.  This lets `wait_for_deps()`
/// in the `ServiceReconciler` wake without subscribing to every individual channel.
pub struct Registry {
    /// Physical NIC link state.
    pub link: watch::Sender<LinkStatus>,
    /// DHCP-assigned address and gateway.
    pub address: watch::Sender<AddressStatus>,
    /// Usable resolvers from the current lease, independent of static addresses.
    pub dhcp_dns: watch::Sender<Option<(String, Vec<String>)>>,
    /// Servers actually published in resolv.conf, including boot overrides.
    pub effective_dns: watch::Sender<Vec<String>>,
    /// External network reachability.
    pub connectivity: watch::Sender<ConnectivityStatus>,
    /// Universal wake-up counter.  Incremented on every meaningful state change
    /// (health, link, address, connectivity).  Subscribe once; never sleep.
    pub health_gen: watch::Sender<u64>,
    publish_lock: std::sync::Mutex<()>,
}

impl Registry {
    pub fn new() -> Arc<Self> {
        let (link_tx, _) = watch::channel(LinkStatus::default());
        let (address_tx, _) = watch::channel(AddressStatus::default());
        let (connectivity_tx, _) = watch::channel(ConnectivityStatus::default());
        let (health_gen_tx, _) = watch::channel(0u64);
        Arc::new(Self {
            link: link_tx,
            address: address_tx,
            dhcp_dns: watch::channel(None).0,
            effective_dns: watch::channel(Vec::new()).0,
            connectivity: connectivity_tx,
            health_gen: health_gen_tx,
            publish_lock: std::sync::Mutex::new(()),
        })
    }

    /// Publish the actual resolver list only when it changes. The DHCP
    /// controller can update the lease independently of the effective servers.
    pub fn publish_dns(&self, servers: &[String]) -> bool {
        self.effective_dns.send_if_modified(|current| {
            if current == servers {
                return false;
            }
            *current = servers.to_vec();
            true
        })
    }

    /// Bump the universal wake-up counter, waking all `wait_for_deps()` callers.
    pub fn notify(&self) {
        self.sync_network_markers(Path::new(RUN_DIR));
        self.health_gen.send_modify(|v| *v = v.wrapping_add(1));
    }

    pub fn clear_network_markers(&self) {
        for marker in [
            LINK_MARKER,
            ADDRESS_MARKER,
            CONNECTIVITY_MARKER,
            NETWORK_STATE,
        ] {
            let _ = std::fs::remove_file(Path::new(RUN_DIR).join(marker));
        }
    }

    fn sync_network_markers(&self, run_dir: &Path) {
        let _guard = self
            .publish_lock
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        if let Err(error) = std::fs::create_dir_all(run_dir.join("network")) {
            tracing::warn!(%error, "could not create network marker directory");
            return;
        }

        match &*self.link.borrow() {
            LinkStatus::Up { iface } => write_marker(&run_dir.join(LINK_MARKER), iface),
            LinkStatus::Down { .. } | LinkStatus::Unknown => {
                let _ = std::fs::remove_file(run_dir.join(LINK_MARKER));
            }
        }

        match &*self.address.borrow() {
            AddressStatus::Assigned { iface, ip, gateway } => {
                let content = format!(
                    "iface={iface}\nip={ip}\ngateway={}\ndns={}\n",
                    gateway.clone().unwrap_or_default(),
                    self.effective_dns.borrow().join(",")
                );
                write_marker(&run_dir.join(ADDRESS_MARKER), &content);
            }
            AddressStatus::None => {
                let _ = std::fs::remove_file(run_dir.join(ADDRESS_MARKER));
            }
        }

        match &*self.connectivity.borrow() {
            ConnectivityStatus::Connected => {
                write_marker(&run_dir.join(CONNECTIVITY_MARKER), "connected")
            }
            ConnectivityStatus::Unknown | ConnectivityStatus::Degraded { .. } => {
                let _ = std::fs::remove_file(run_dir.join(CONNECTIVITY_MARKER));
            }
        }

        self.write_network_state(run_dir);
    }

    fn write_network_state(&self, run_dir: &Path) {
        let dns = self.effective_dns.borrow();
        let link_guard = self.link.borrow();
        let (link_status, link_iface) = match &*link_guard {
            LinkStatus::Unknown => ("unknown", None),
            LinkStatus::Down { iface } => ("down", Some(iface.as_str())),
            LinkStatus::Up { iface } => ("up", Some(iface.as_str())),
        };
        let address_guard = self.address.borrow();
        let address = match &*address_guard {
            AddressStatus::Assigned { iface, ip, gateway } => AddressState {
                assigned: true,
                iface: Some(iface.as_str()),
                ip: Some(ip.as_str()),
                gateway: gateway.as_deref(),
                dns_servers: &dns,
            },
            AddressStatus::None => AddressState {
                assigned: false,
                iface: None,
                ip: None,
                gateway: None,
                dns_servers: &dns,
            },
        };
        let connectivity_guard = self.connectivity.borrow();
        let (connectivity_status, connectivity_reason) = match &*connectivity_guard {
            ConnectivityStatus::Unknown => ("unknown", None),
            ConnectivityStatus::Connected => ("connected", None),
            ConnectivityStatus::Degraded { reason } => ("degraded", Some(reason.as_str())),
        };
        let state = NetworkState {
            schema_version: "katana.io/network-state/v1alpha1",
            link: LinkState {
                status: link_status,
                iface: link_iface,
            },
            address,
            connectivity: ConnectivityState {
                status: connectivity_status,
                reason: connectivity_reason,
            },
        };
        if let Ok(bytes) = serde_json::to_vec_pretty(&state) {
            write_marker(
                &run_dir.join(NETWORK_STATE),
                std::str::from_utf8(&bytes).unwrap_or("{}"),
            );
        }
    }
}

fn write_marker(path: &Path, value: &str) {
    let tmp = path.with_extension("tmp");
    if let Err(error) = std::fs::write(&tmp, value).and_then(|()| std::fs::rename(tmp, path)) {
        tracing::warn!(path = %path.display(), %error, "could not publish network state");
    }
}

#[cfg(test)]
mod tests;
