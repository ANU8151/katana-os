use std::time::Duration;

use chrono::{DateTime, Utc};

use crate::health::HealthCheckKind;

// ── Network dependency type ───────────────────────────────────────────────────

/// A registry-level dependency that a service may declare.
///
/// The `ServiceReconciler` checks these against the katana-network readiness
/// markers before spawning or restarting a service. If a dep is lost while the service is running,
/// `check_dep_violations()` SIGTERMs the service and transitions it to
/// `Restarting` — it will not restart until the dep is satisfied again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)] // all variants matched in service_reconciler; not all used in SERVICE_TABLE yet
pub enum NetworkDep {
    /// Physical NIC link must be UP (`/run/katana/network/link-up` exists).
    LinkUp,
    /// A DHCP IP address must be assigned (`/run/katana/network/address-assigned` exists).
    AddressAssigned,
    /// External TCP connectivity must be confirmed (`/run/katana/network/connectivity-connected` exists).
    Connected,
}

// ── Service entry ─────────────────────────────────────────────────────────────

/// How the supervisor should handle a service that exits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)]
pub enum RestartPolicy {
    Always,
    OnFailure,
    Never,
}

/// Static, compile-time description of a supervised service.
#[derive(Debug, Clone, Copy)]
pub struct ServiceEntry {
    pub name: &'static str,
    pub bin_path: &'static str,
    pub args: &'static [&'static str],
    pub restart_policy: RestartPolicy,
    /// Names of other services that must be health-checked OK before this one starts.
    pub depends_on: &'static [&'static str],
    /// Registry-level network conditions that must be satisfied before this service starts.
    /// If any condition is violated while the service is Running, it is terminated and
    /// held in Restarting until the condition is restored.
    pub network_deps: &'static [NetworkDep],
    /// Optional health check polled every 5s after the service is spawned.
    pub health_check: Option<HealthCheckKind>,
    pub health_timeout: Duration,
}

// ── Runtime state ─────────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServiceState {
    Pending,
    Running {
        pid: u32,
    },
    Restarting {
        attempt: u32,
        next_restart_at: DateTime<Utc>,
    },
    Stopped {
        exit_code: Option<i32>,
    },
    Failed {
        reason: String,
    },
}

impl std::fmt::Display for ServiceState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Pending => write!(f, "Pending"),
            Self::Running { pid } => write!(f, "Running(pid={pid})"),
            Self::Restarting { attempt, .. } => write!(f, "Restarting(attempt={attempt})"),
            Self::Stopped { exit_code } => write!(f, "Stopped(code={exit_code:?})"),
            Self::Failed { reason } => write!(f, "Failed({reason})"),
        }
    }
}

/// Broadcast event emitted on every service state transition.
#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct ServiceEvent {
    pub name: String,
    pub old_state: ServiceState,
    pub new_state: ServiceState,
    pub timestamp: DateTime<Utc>,
}

// ── Service table ─────────────────────────────────────────────────────────────

/// The ordered list of services that the `ServiceReconciler` supervises.
///
/// Order matters for `spawn_all_ordered()`: each entry waits for its `depends_on`
/// and `network_deps` before spawning.  The ordering here is also the restart
/// priority order — earlier entries restart first.
pub const SERVICE_TABLE: &[ServiceEntry] = &[
    // katana-dashboard: owns all VGA TUI setup/rendering. It exits cleanly on
    // headless nodes, so only restart it after failures.
    ServiceEntry {
        name: "katana-dashboard",
        bin_path: "/usr/local/bin/katana-dashboard",
        args: &[],
        restart_policy: RestartPolicy::OnFailure,
        depends_on: &[],
        network_deps: &[],
        health_check: None,
        health_timeout: Duration::from_secs(5),
    },
    // katana-network: owns link monitoring, DHCP, DNS, and connectivity probes.
    // PID 1 supervises it like any other daemon and observes readiness via
    // /run/katana/network markers.
    ServiceEntry {
        name: "katana-network",
        bin_path: "/usr/local/bin/katana-network",
        args: &[],
        restart_policy: RestartPolicy::Always,
        depends_on: &[],
        network_deps: &[],
        health_check: None,
        health_timeout: Duration::from_secs(5),
    },
    // ntpd: NTP time sync via busybox.  Starts first for accurate timestamps.
    // OnFailure: if the busybox ntpd applet is absent (exits 127) we don't retry.
    // AddressAssigned: ntpd is useless without an IP — wait for DHCP before starting
    // so it doesn't spin-fail trying to reach 0.pool.ntp.org with no route.
    ServiceEntry {
        name: "ntpd",
        bin_path: "/bin/ntpd",
        args: &[
            "-n",
            "-N",
            "-p",
            "0.pool.ntp.org",
            "-p",
            "1.pool.ntp.org",
            "-p",
            "2.pool.ntp.org",
            "-p",
            "3.pool.ntp.org",
        ],
        restart_policy: RestartPolicy::OnFailure,
        depends_on: &[],
        network_deps: &[NetworkDep::AddressAssigned],
        health_check: None,
        health_timeout: Duration::from_secs(5),
    },
    // containerd: OCI runtime for Kata/Dragonball microVMs.  No network dep —
    // containerd talks over local Unix sockets only.
    ServiceEntry {
        name: "containerd",
        bin_path: "/usr/local/bin/containerd",
        args: &["--config", "/etc/containerd/config.toml"],
        restart_policy: RestartPolicy::Always,
        depends_on: &[],
        network_deps: &[],
        health_check: Some(HealthCheckKind::UnixSocket {
            path: "/run/containerd/containerd.sock",
        }),
        health_timeout: Duration::from_secs(5),
    },
    // katana-trustd: PKI daemon — holds CA key in memory, issues leaf certs
    // over a Unix socket. Must start before katana-api, but under QEMU the
    // low-level crypto path can lag after bind, so readiness is the socket path.
    ServiceEntry {
        name: "katana-trustd",
        bin_path: "/usr/local/bin/katana-trustd",
        args: &[],
        restart_policy: RestartPolicy::Always,
        depends_on: &[],
        network_deps: &[],
        health_check: Some(HealthCheckKind::Paths {
            paths: &["/run/katana/trustd.sock"],
        }),
        health_timeout: Duration::from_secs(5),
    },
    // katana-gateway: eBPF/XDP network gateway.  Needs an assigned address so
    // it can install per-tenant forwarding rules using the node's IP. It is
    // health-checked on pinned BPF maps because katana-api accepts tenant
    // creation requests that immediately write tenant metadata into those maps.
    ServiceEntry {
        name: "katana-gateway",
        bin_path: "/usr/local/bin/katana-gateway",
        args: &[],
        restart_policy: RestartPolicy::Always,
        depends_on: &[],
        network_deps: &[NetworkDep::AddressAssigned],
        health_check: Some(HealthCheckKind::Paths {
            paths: &[
                "/sys/fs/bpf/katana/tenant_vni_map",
                "/sys/fs/bpf/katana/tenant_ifindex_map",
                "/sys/fs/bpf/katana/tenant_vni_ifindex_map",
            ],
        }),
        health_timeout: Duration::from_secs(5),
    },
    // katana-api: gRPC control plane. Waits for katana-trustd (PKI / leaf certs)
    // containerd, and katana-gateway so RuntimeManager initializes against a
    // live workload runtime and tenant orchestration cannot race BPF map pinning.
    ServiceEntry {
        name: "katana-api",
        bin_path: "/usr/local/bin/katana-api",
        args: &[],
        restart_policy: RestartPolicy::Always,
        depends_on: &["containerd", "katana-trustd", "katana-gateway"],
        network_deps: &[],
        health_check: Some(HealthCheckKind::Tcp {
            addr: "[::1]:50051",
        }),
        health_timeout: Duration::from_secs(5),
    },
];
