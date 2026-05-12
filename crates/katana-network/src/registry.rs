use std::path::Path;
use std::sync::Arc;
use tokio::sync::watch;

const NETWORK_DIR: &str = "/run/katana/network";
const LINK_MARKER: &str = "/run/katana/network/link-up";
const ADDRESS_MARKER: &str = "/run/katana/network/address-assigned";
const CONNECTIVITY_MARKER: &str = "/run/katana/network/connectivity-connected";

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
        /// DNS servers from DHCP Option 6 — used by ConnectivityController for
        /// probing so it never depends on hardcoded external addresses.
        dns_servers: Vec<String>,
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
    /// External network reachability.
    pub connectivity: watch::Sender<ConnectivityStatus>,
    /// Universal wake-up counter.  Incremented on every meaningful state change
    /// (health, link, address, connectivity).  Subscribe once; never sleep.
    pub health_gen: watch::Sender<u64>,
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
            connectivity: connectivity_tx,
            health_gen: health_gen_tx,
        })
    }

    /// Bump the universal wake-up counter, waking all `wait_for_deps()` callers.
    pub fn notify(&self) {
        self.sync_network_markers();
        self.health_gen.send_modify(|v| *v = v.wrapping_add(1));
    }

    pub fn clear_network_markers(&self) {
        let _ = std::fs::remove_file(LINK_MARKER);
        let _ = std::fs::remove_file(ADDRESS_MARKER);
        let _ = std::fs::remove_file(CONNECTIVITY_MARKER);
    }

    fn sync_network_markers(&self) {
        let _ = std::fs::create_dir_all(NETWORK_DIR);

        match &*self.link.borrow() {
            LinkStatus::Up { iface } => write_marker(LINK_MARKER, iface),
            LinkStatus::Down { .. } | LinkStatus::Unknown => {
                let _ = std::fs::remove_file(LINK_MARKER);
            }
        }

        match &*self.address.borrow() {
            AddressStatus::Assigned {
                iface,
                ip,
                gateway,
                dns_servers,
            } => {
                let content = format!(
                    "iface={iface}\nip={ip}\ngateway={}\ndns={}\n",
                    gateway.clone().unwrap_or_default(),
                    dns_servers.join(",")
                );
                write_marker(ADDRESS_MARKER, &content);
            }
            AddressStatus::None => {
                let _ = std::fs::remove_file(ADDRESS_MARKER);
            }
        }

        match &*self.connectivity.borrow() {
            ConnectivityStatus::Connected => write_marker(CONNECTIVITY_MARKER, "connected"),
            ConnectivityStatus::Unknown | ConnectivityStatus::Degraded { .. } => {
                let _ = std::fs::remove_file(CONNECTIVITY_MARKER);
            }
        }
    }
}

fn write_marker(path: &str, value: &str) {
    let path = Path::new(path);
    let tmp = path.with_extension("tmp");
    if std::fs::write(&tmp, value.as_bytes()).is_ok() {
        let _ = std::fs::rename(tmp, path);
    }
}
