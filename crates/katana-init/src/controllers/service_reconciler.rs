use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use nix::sys::wait::{waitpid, WaitPidFlag, WaitStatus};
use nix::unistd::Pid;
use serde::Deserialize;
use tokio::io::AsyncBufReadExt;
use tokio::process::{Child, Command};
use tokio::sync::broadcast;
use tokio::task::JoinHandle;
use tracing::{error, info, warn};

use crate::event_log::{EventKind, EventRingBuffer, ServiceHistoryEvent};
use crate::health::HealthCheckKind;
use crate::reaper;
use crate::registry::Registry;
use crate::services::{NetworkDep, RestartPolicy, ServiceEntry, ServiceEvent, ServiceState};
use crate::{pki, runfs};

// ── Extension services ────────────────────────────────────────────────────────

#[derive(Debug, Clone, Deserialize)]
pub struct ExtensionServiceSpec {
    pub name: String,
    pub bin: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default = "default_restart")]
    pub restart_policy: String,
    #[serde(default)]
    pub depends_on: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct NetworkRuntimeState {
    address: NetworkAddressState,
}

#[derive(Debug, Deserialize)]
struct DeclarativeNetworkState {
    #[serde(default)]
    config_hash: String,
    #[serde(default)]
    hostname: Option<String>,
    #[serde(default)]
    interfaces: Vec<DeclarativeInterfaceState>,
    #[serde(default)]
    dns_servers: Vec<String>,
    #[serde(default)]
    search_domains: Vec<String>,
    #[serde(default)]
    warnings: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct DeclarativeInterfaceState {
    desired_name: String,
    resolved_name: Option<String>,
    mode: String,
    #[serde(default)]
    addresses: Vec<String>,
    #[serde(default)]
    routes: Vec<String>,
    status: String,
    #[serde(default)]
    warnings: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct NetworkAddressState {
    assigned: bool,
    ip: Option<String>,
    gateway: Option<String>,
}

fn default_restart() -> String {
    "always".to_string()
}

pub fn load_extension_services(dir: &str) -> Vec<ExtensionServiceSpec> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return vec![];
    };
    let mut specs = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("yaml") {
            continue;
        }
        let Ok(content) = std::fs::read_to_string(&path) else {
            continue;
        };
        match serde_yaml::from_str::<ExtensionServiceSpec>(&content) {
            Ok(spec) => {
                info!(name = %spec.name, bin = %spec.bin, "extension service loaded");
                specs.push(spec);
            }
            Err(e) => warn!(path = %path.display(), error = %e, "invalid extension service YAML"),
        }
    }
    specs
}

// ── Per-service runtime data ──────────────────────────────────────────────────

struct ManagedService {
    entry: ServiceEntry,
    state: ServiceState,
    child: Option<Child>,
    restart_attempt: u32,
    event_log: EventRingBuffer,
    /// Handle to the health-watcher task, if one was started.  Aborted when
    /// the service is permanently stopped (no further restarts) so the watcher
    /// does not keep probing a dead endpoint and writing stale entries to
    /// `registry.service_health`.
    health_handle: Option<JoinHandle<()>>,
}

impl ManagedService {
    fn new(entry: ServiceEntry) -> Self {
        Self {
            entry,
            state: ServiceState::Pending,
            child: None,
            restart_attempt: 0,
            event_log: EventRingBuffer::new(),
            health_handle: None,
        }
    }

    /// Cancel any running health-watcher task and clear its slot.
    fn abort_health(&mut self) {
        if let Some(h) = self.health_handle.take() {
            h.abort();
        }
    }
}

impl Drop for ManagedService {
    fn drop(&mut self) {
        self.abort_health();
    }
}

fn backoff_duration(attempt: u32) -> Duration {
    let secs = 1u64.checked_shl(attempt.min(4)).unwrap_or(30).min(30);
    Duration::from_secs(secs)
}

fn read_assigned_network_state() -> Option<(String, Option<String>)> {
    let state: NetworkRuntimeState =
        serde_json::from_slice(&std::fs::read("/run/katana/network-state.json").ok()?).ok()?;
    if !state.address.assigned {
        return None;
    }
    let ip = state.address.ip?.trim().to_string();
    if ip.is_empty() {
        return None;
    }
    Some((ip, state.address.gateway))
}

fn log_service_stderr(service: &'static str, line: &str) {
    let lowercase = line.to_ascii_lowercase();
    if lowercase.contains("level=info")
        || lowercase.contains("\"level\":\"info\"")
        || lowercase.contains("level=debug")
        || lowercase.contains("\"level\":\"debug\"")
    {
        info!(service, "{}", line);
    } else if lowercase.contains("level=error")
        || lowercase.contains("\"level\":\"error\"")
        || lowercase.contains("level=fatal")
        || lowercase.contains("\"level\":\"fatal\"")
    {
        error!(service, "{}", line);
    } else {
        warn!(service, "{}", line);
    }
}

// ── ServiceReconciler ─────────────────────────────────────────────────────────

/// Declarative service controller.  Replaces the legacy `ServiceManager`.
///
/// # Controller Architecture
///
/// The reconciler owns no private channels. All shared state lives in the
/// `Registry` (`registry.service_health`, `registry.health_gen`).
///
/// The `reconcile_loop()` wakes on ANY system-state change:
/// ```text
/// tokio::select! {
///   _ = registry.health_gen.subscribe().changed()  => {}  // service health changed
///   _ = tick (1s)                                   => {}  // reconcile pending / restart / reap
/// }
/// ```
///
/// # Dependency Model
///
/// Services declare two kinds of dependency:
///   - `depends_on: &[&'static str]` — other services that must be health-checked OK.
///   - `network_deps: &[NetworkDep]` — registry state that must be satisfied.
///
/// Both are checked in `check_service_deps()` — a pure, synchronous snapshot check
/// against the current registry state.  No sleep, no polling.
///
/// # Dep-Violation Recovery
///
/// `check_dep_violations()` runs on every reconcile tick.  If a RUNNING service has
/// a dependency that is now violated (e.g. address lost, health check failed), the
/// service is SIGTERMed and transitions to `Restarting` — it will not be respawned
/// until the dep is satisfied again.  This mirrors Talos `machined` behaviour.
pub struct ServiceReconciler {
    services: Vec<ManagedService>,
    deferred: Vec<ManagedService>,
    event_tx: broadcast::Sender<ServiceEvent>,
    _event_rx: broadcast::Receiver<ServiceEvent>,
    reaper_rx: reaper::Receiver,
    stop_requested: bool,
    registry: Arc<Registry>,
    dev_mode: bool,
    resource_store: crate::resources::ResourceStore,
    last_network_ip: String,
    /// Guard for `add_extension_services` — the call leaks strings to
    /// `'static`, so it must be one-shot.
    extensions_loaded: bool,
}

/// Promote a `String` to a `&'static str` (one-time leak).  Centralised so
/// every extension-related leak goes through this single audit point.
#[inline]
fn leak_str(s: String) -> &'static str {
    Box::leak(s.into_boxed_str())
}

/// Promote a `Vec<String>` to a `&'static [&'static str]`.
#[inline]
fn leak_str_slice(v: Vec<String>) -> &'static [&'static str] {
    let promoted: Vec<&'static str> = v.into_iter().map(leak_str).collect();
    Box::leak(promoted.into_boxed_slice())
}

impl ServiceReconciler {
    /// Create a new reconciler.
    ///
    /// `maintenance_mode` — when true, only the minimal control-plane services
    /// and the local workload runtime daemon start immediately; remaining
    /// services are deferred until
    /// `/run/katana/maintenance` is removed (operator exits maintenance mode via
    /// `katanactl machine maintenance --exit`).
    pub fn new(
        reaper_rx: reaper::Receiver,
        registry: Arc<Registry>,
        maintenance_mode: bool,
        dev_mode: bool,
    ) -> Self {
        use crate::services::SERVICE_TABLE;

        let (event_tx, _event_rx) = broadcast::channel::<ServiceEvent>(256);

        let (services, deferred): (Vec<_>, Vec<_>) = SERVICE_TABLE
            .iter()
            .copied()
            .map(|mut entry| {
                if maintenance_mode && entry.name == "katana-api" {
                    entry.depends_on = &[];
                    entry.network_deps = &[];
                    entry.health_check = Some(HealthCheckKind::Tcp {
                        addr: "[::1]:50001",
                    });
                }
                ManagedService::new(entry)
            })
            .partition(|s| {
                !maintenance_mode
                    || matches!(
                        s.entry.name,
                        "katana-network" | "containerd" | "katana-trustd" | "katana-api"
                    )
            });

        Self {
            services,
            deferred,
            event_tx,
            _event_rx,
            reaper_rx,
            stop_requested: false,
            registry,
            dev_mode,
            resource_store: crate::resources::ResourceStore::default(),
            last_network_ip: String::new(),
            extensions_loaded: false,
        }
    }

    /// Register extension services.
    ///
    /// **MUST be called at most once per process lifetime** — the strings
    /// loaded from each YAML file are promoted to `'static` to fit the
    /// `ServiceEntry` definition, so calling this twice would leak again.
    /// The guard panics rather than silently leaking on repeat calls; the
    /// boot path in `main.rs` calls it exactly once after the reconciler is
    /// constructed.
    pub fn add_extension_services(&mut self, specs: Vec<ExtensionServiceSpec>) {
        if self.extensions_loaded {
            panic!(
                "ServiceReconciler::add_extension_services called twice — \
                    extension entries leak strings to satisfy the &'static \
                    bound on ServiceEntry, so this must be a one-shot operation"
            );
        }
        self.extensions_loaded = true;

        for spec in specs {
            let policy = match spec.restart_policy.as_str() {
                "on-failure" => RestartPolicy::OnFailure,
                "never" => RestartPolicy::Never,
                _ => RestartPolicy::Always,
            };
            // Bounded one-time leak: the strings live for the rest of the
            // PID-1 process lifetime.  Centralised here so it's audit-able
            // and so future refactors (Cow<'static, str> on ServiceEntry)
            // have a single touchpoint.
            let name: &'static str = leak_str(spec.name);
            let bin: &'static str = leak_str(spec.bin);
            let args: &'static [&'static str] = leak_str_slice(spec.args);
            let depends: &'static [&'static str] = leak_str_slice(spec.depends_on);
            let entry = ServiceEntry {
                name,
                bin_path: bin,
                args,
                restart_policy: policy,
                depends_on: depends,
                network_deps: &[],
                health_check: None,
                health_timeout: Duration::from_secs(5),
            };
            self.services.push(ManagedService::new(entry));
            info!(name, bin_path = bin, "extension service registered");
        }
    }

    pub fn adopt_running_child(&mut self, name: &str, child: Child) {
        let pid = child.id().unwrap_or(0);
        for idx in 0..self.services.len() {
            if self.services[idx].entry.name != name {
                continue;
            }

            let old = self.services[idx].state.clone();
            self.services[idx].child = Some(child);
            self.services[idx].state = ServiceState::Running { pid };
            self.services[idx].restart_attempt = 0;
            self.services[idx]
                .event_log
                .push(ServiceHistoryEvent::new(EventKind::Started));
            self.emit_event(
                self.services[idx].entry.name,
                old,
                self.services[idx].state.clone(),
            );
            info!(service = name, pid, "adopted already-running service");
            self.ensure_health_watcher(idx);
            return;
        }

        warn!(
            service = name,
            pid, "adopt_running_child: service not found"
        );
    }

    #[allow(dead_code)]
    pub fn event_sender(&self) -> broadcast::Sender<ServiceEvent> {
        self.event_tx.clone()
    }

    /// Launch every currently-ready service, then enter the reactive reconcile loop.
    pub async fn run(&mut self) -> anyhow::Result<()> {
        info!("ServiceReconciler: initial concurrent ready-set launch");
        self.spawn_ready_pending().await;
        info!(
            count = self.services.len(),
            "ServiceReconciler: initial launch complete — entering reconcile loop"
        );
        self.reconcile_loop().await;
        Ok(())
    }

    pub fn stop_all(&mut self) {
        self.stop_requested = true;
        // Wake the reconcile loop immediately so shutdown doesn't wait up to
        // 1 s for the next ticker before checking `stop_requested`.
        self.registry.notify();
    }

    pub fn request_restart(&mut self, name: &str) {
        for svc in &mut self.services {
            if svc.entry.name == name {
                if let ServiceState::Running { pid } = svc.state {
                    info!(service = name, pid, "restart requested via control socket");
                    let _ = nix::sys::signal::kill(
                        Pid::from_raw(pid as i32),
                        nix::sys::signal::Signal::SIGTERM,
                    );
                }
                return;
            }
        }
        warn!(service = name, "request_restart: service not found");
    }

    pub fn request_stop(&mut self, name: &str) {
        let mut transition: Option<(ServiceState, ServiceState, u32)> = None;
        for svc in &mut self.services {
            if svc.entry.name == name {
                if let ServiceState::Running { pid } = svc.state {
                    let old = svc.state.clone();
                    svc.state = ServiceState::Stopped { exit_code: None };
                    transition = Some((old, svc.state.clone(), pid));
                    // Permanent stop — release the health-watcher so it
                    // doesn't keep probing a dead endpoint.
                    svc.abort_health();
                }
                break;
            }
        }
        if let Some((old, new, pid)) = transition {
            self.emit_event(name, old, new);
            let _ = nix::sys::signal::kill(
                Pid::from_raw(pid as i32),
                nix::sys::signal::Signal::SIGTERM,
            );
        }
    }

    pub fn request_start(&mut self, name: &str) {
        let mut transition: Option<(ServiceState, ServiceState)> = None;
        for svc in &mut self.services {
            if svc.entry.name == name {
                if matches!(
                    svc.state,
                    ServiceState::Stopped { .. } | ServiceState::Failed { .. }
                ) {
                    let old = svc.state.clone();
                    svc.state = ServiceState::Restarting {
                        attempt: 0,
                        next_restart_at: Utc::now(),
                    };
                    transition = Some((old, svc.state.clone()));
                }
                break;
            }
        }
        if let Some((old, new)) = transition {
            self.emit_event(name, old, new);
        }
    }

    pub fn sigterm_all(&mut self) {
        for svc in &mut self.services {
            if let ServiceState::Running { pid } = svc.state {
                info!(service = svc.entry.name, pid, "sending SIGTERM");
                let _ = nix::sys::signal::kill(
                    Pid::from_raw(pid as i32),
                    nix::sys::signal::Signal::SIGTERM,
                );
            }
            // Stop probing health endpoints during shutdown — services are
            // about to disappear and we don't want their last few cycles
            // overwriting the registry with stale "unhealthy" entries.
            svc.abort_health();
        }
    }

    pub fn sigkill_all(&mut self) {
        for svc in &mut self.services {
            if let ServiceState::Running { pid } = svc.state {
                warn!(service = svc.entry.name, pid, "sending SIGKILL");
                let _ = nix::sys::signal::kill(
                    Pid::from_raw(pid as i32),
                    nix::sys::signal::Signal::SIGKILL,
                );
            }
            svc.abort_health();
        }
    }

    pub fn all_stopped(&self) -> bool {
        self.services.iter().all(|s| {
            matches!(
                s.state,
                ServiceState::Stopped { .. } | ServiceState::Failed { .. } | ServiceState::Pending
            )
        })
    }

    pub fn poll_children(&mut self) {
        self.reaper_rx.try_recv();
        self.check_children();
    }

    // ── Internal ──────────────────────────────────────────────────────────────

    /// Launch every pending service whose dependencies are currently healthy.
    ///
    /// A network-dependent service must never stall unrelated local services.
    /// Remaining pending entries are reconsidered on every registry event/tick.
    async fn spawn_ready_pending(&mut self) {
        for i in 0..self.services.len() {
            if matches!(self.services[i].state, ServiceState::Running { .. }) {
                self.ensure_health_watcher(i);
                continue;
            }
            if !matches!(self.services[i].state, ServiceState::Pending) {
                continue;
            }
            if !self.check_service_deps(i).await {
                info!(
                    service = self.services[i].entry.name,
                    service_deps = ?self.services[i].entry.depends_on,
                    network_deps = ?self.services[i].entry.network_deps,
                    "holding pending service until dependencies are healthy"
                );
                continue;
            }

            self.spawn_service(i).await;
            self.ensure_health_watcher(i);
        }
    }

    /// Start a health-watcher for service `i` if one isn't already running.
    /// The handle is stored on the ManagedService and aborted when the service
    /// permanently stops.  Idempotent across restarts: a single watcher
    /// outlives child process restarts because it polls the network endpoint,
    /// not the PID.
    fn ensure_health_watcher(&mut self, i: usize) {
        if self.services[i].health_handle.is_some() {
            return;
        }
        let Some(hc) = self.services[i].entry.health_check else {
            return;
        };
        let timeout = self.services[i].entry.health_timeout;
        let name = self.services[i].entry.name;
        let handle = self.spawn_health_watcher(name, hc, timeout);
        self.services[i].health_handle = Some(handle);
    }

    /// Returns unmet network deps as debug strings, based on katana-network markers.
    fn unmet_network_deps(&self, network_deps: &[NetworkDep]) -> Vec<&'static str> {
        network_deps
            .iter()
            .filter_map(|dep| match dep {
                NetworkDep::LinkUp => {
                    if std::path::Path::new("/run/katana/network/link-up").exists() {
                        None
                    } else {
                        Some("link-up")
                    }
                }
                NetworkDep::AddressAssigned => {
                    if std::path::Path::new("/run/katana/network/address-assigned").exists() {
                        None
                    } else {
                        Some("address-assigned")
                    }
                }
                NetworkDep::Connected => {
                    if std::path::Path::new("/run/katana/network/connectivity-connected").exists() {
                        None
                    } else {
                        Some("connected")
                    }
                }
            })
            .collect()
    }

    /// Check if all deps for service `i` are currently satisfied (synchronous snapshot).
    async fn check_service_deps(&self, i: usize) -> bool {
        let svc = &self.services[i];
        let registered: std::collections::HashSet<&str> =
            self.services.iter().map(|s| s.entry.name).collect();

        let hs = self.registry.service_health.read().await;
        let svc_deps_ok = svc
            .entry
            .depends_on
            .iter()
            .all(|d| !registered.contains(*d) || *hs.get(*d).unwrap_or(&false));
        drop(hs);

        let net_deps_ok = self.unmet_network_deps(svc.entry.network_deps).is_empty();

        svc_deps_ok && net_deps_ok
    }

    /// Spawn a health-watcher task: polls `hc` every 5s, updates
    /// `registry.service_health`, and calls `registry.notify()` on any
    /// state transition.  Returns the `JoinHandle` so the caller can `abort()`
    /// it when the service is permanently stopped.
    fn spawn_health_watcher(
        &self,
        name: &'static str,
        hc: HealthCheckKind,
        timeout: Duration,
    ) -> JoinHandle<()> {
        let health = Arc::clone(&self.registry.service_health);
        let registry = Arc::clone(&self.registry);
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(5));
            loop {
                interval.tick().await;
                let is_healthy = hc.check(timeout).await.is_ok();
                let old = *health.read().await.get(name).unwrap_or(&false);
                health.write().await.insert(name, is_healthy);
                if is_healthy != old {
                    if is_healthy {
                        info!(service = name, "health check OK");
                    } else {
                        warn!(service = name, "health check FAILED");
                    }
                    registry.notify();
                }
            }
        })
    }

    async fn spawn_service(&mut self, idx: usize) {
        let svc = &self.services[idx];
        let name = svc.entry.name;
        let bin = svc.entry.bin_path;

        // Pre-check: if the binary does not exist on disk, skip the service
        // gracefully rather than letting Command::new() fail at spawn time.
        // This allows optional services (e.g. katana-ntpd) to be omitted from a
        // rootfs image without blocking the rest of the boot sequence or leaving
        // the service permanently in Failed state.
        if !std::path::Path::new(bin).exists() {
            warn!(
                service = name,
                bin_path = bin,
                "optional service binary not found on disk — skipping (not bundled in this image)"
            );
            let old = self.services[idx].state.clone();
            self.services[idx].state = ServiceState::Stopped { exit_code: None };
            self.services[idx].abort_health();
            // Mark healthy in the registry so any service that declares
            // `depends_on` this one is not permanently blocked waiting for a
            // health check that will never arrive.
            self.registry
                .service_health
                .write()
                .await
                .insert(name, true);
            self.registry.notify();
            self.emit_event(name, old, self.services[idx].state.clone());
            return;
        }

        if name == "containerd" {
            if let Err(e) = ensure_containerd_config() {
                let old = self.services[idx].state.clone();
                let reason = format!("containerd config failed: {e}");
                error!(error = %e, "failed to prepare containerd config");
                self.services[idx].state = ServiceState::Failed {
                    reason: reason.clone(),
                };
                self.emit_event(name, old, ServiceState::Failed { reason });
                return;
            }
        }

        info!("spawning service={name} bin={bin}");

        let result = Command::new(bin)
            .args(svc.entry.args)
            .env("PATH", "/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn();

        match result {
            Ok(mut child) => {
                // Preserve structured child severity even when a daemon logs on stderr.
                if let Some(stdout) = child.stdout.take() {
                    let svc_name = name;
                    tokio::spawn(async move {
                        let mut lines = tokio::io::BufReader::new(stdout).lines();
                        while let Ok(Some(line)) = lines.next_line().await {
                            info!(service = svc_name, "{}", line);
                        }
                    });
                }
                if let Some(stderr) = child.stderr.take() {
                    let svc_name = name;
                    tokio::spawn(async move {
                        let mut lines = tokio::io::BufReader::new(stderr).lines();
                        while let Ok(Some(line)) = lines.next_line().await {
                            log_service_stderr(svc_name, &line);
                        }
                    });
                }

                let pid = child.id().unwrap_or(0);
                let old = self.services[idx].state.clone();
                self.services[idx].child = Some(child);
                self.services[idx].state = ServiceState::Running { pid };
                self.services[idx].restart_attempt = 0;
                self.services[idx]
                    .event_log
                    .push(ServiceHistoryEvent::new(EventKind::Started));
                self.emit_event(name, old, self.services[idx].state.clone());
                info!("running service={name} pid={pid}");
                // Idempotent — re-attaches a watcher only if there isn't one yet.
                self.ensure_health_watcher(idx);
            }
            Err(e) => {
                let old = self.services[idx].state.clone();
                let reason = format!("spawn failed: {e}");
                error!("failed to spawn service={name} error={e}");
                self.services[idx].state = ServiceState::Failed {
                    reason: reason.clone(),
                };
                // Failed is terminal in the current state machine — release
                // the watcher.
                self.services[idx].abort_health();
                self.emit_event(name, old, ServiceState::Failed { reason });
            }
        }
    }

    // ── Reconcile loop ────────────────────────────────────────────────────────

    /// The main event-driven loop.
    ///
    /// Wakes on ANY registry state change or on a 1s ticker (for restart timers,
    /// child reaping, and katana-network readiness marker checks). No sleep
    /// inside the loop body — all waiting is done via `tokio::select!`.
    async fn reconcile_loop(&mut self) {
        let mut gen_rx = self.registry.health_gen.subscribe();
        let mut ticker = tokio::time::interval(Duration::from_secs(1));

        loop {
            tokio::select! {
                // Wake on ANY registry state change.
                _ = gen_rx.changed() => {}
                // 1-second tick for restart timers, marker checks, and periodic reaping.
                _ = ticker.tick() => {}
            }

            if self.stop_requested {
                info!("ServiceReconciler: stop requested — exiting reconcile loop");
                break;
            }

            self.reaper_rx.try_recv();
            self.check_children();
            self.reap_orphans();
            self.drain_control_cmds();
            self.check_network_state_promotion().await;
            self.check_maintenance_exit().await;
            self.spawn_ready_pending().await;
            self.check_dep_violations().await;
            self.handle_restarts().await;
        }
    }

    async fn check_network_state_promotion(&mut self) {
        let Some((ip, gateway)) = read_assigned_network_state() else {
            return;
        };
        if ip == self.last_network_ip {
            return;
        }
        self.last_network_ip = ip.clone();
        info!(
            ip = %ip,
            gateway = ?gateway,
            "ServiceReconciler: dynamic network address detected — refreshing PKI and promoting control plane"
        );

        if self.dev_mode {
            return;
        }

        match pki::refresh().await {
            Ok(()) => {
                self.request_restart("katana-trustd");
                self.request_restart("katana-api");
                let _ = std::fs::remove_file("/run/katana/network-degraded");
                self.registry.notify();
                info!("ServiceReconciler: PKI refreshed; trustd/api hot-restart queued");
            }
            Err(error) => {
                runfs::write_secure("network-degraded", "1");
                warn!(%error, "ServiceReconciler: PKI refresh after network recovery failed");
            }
        }
    }

    /// Detect when a RUNNING service has lost a dependency and transition it back
    /// to `Restarting`.  This is the key mechanism for graceful dep-violation recovery.
    ///
    /// Examples that trigger this:
    ///   - `katana-api` running, then `katana-trustd` health check starts failing.
    ///   - A service with `NetworkDep::AddressAssigned` running when katana-network
    ///     removes the DHCP readiness marker.
    async fn check_dep_violations(&mut self) {
        let now = Utc::now();
        let mut violations: Vec<(usize, Vec<String>)> = Vec::new();

        // Build violation list without holding the loop's borrow.
        for i in 0..self.services.len() {
            if !matches!(self.services[i].state, ServiceState::Running { .. }) {
                continue;
            }
            if !self.check_service_deps(i).await {
                // Collect the specific unmet deps for logging.
                let mut unmet = Vec::new();
                {
                    let hs = self.registry.service_health.read().await;
                    let registered: std::collections::HashSet<&str> =
                        self.services.iter().map(|s| s.entry.name).collect();
                    for d in self.services[i].entry.depends_on {
                        if registered.contains(d) && !*hs.get(*d).unwrap_or(&false) {
                            unmet.push(format!("service:{d}"));
                        }
                    }
                }
                for d in self.unmet_network_deps(self.services[i].entry.network_deps) {
                    unmet.push(format!("network:{d}"));
                }
                violations.push((i, unmet));
            }
        }

        for (i, unmet) in violations {
            let name = self.services[i].entry.name;
            let pid = match self.services[i].state {
                ServiceState::Running { pid } => pid,
                _ => continue,
            };

            warn!(
                service = name,
                pid,
                unmet = ?unmet,
                "ServiceReconciler: dependency violated — terminating service"
            );

            let _ = nix::sys::signal::kill(
                Pid::from_raw(pid as i32),
                nix::sys::signal::Signal::SIGTERM,
            );

            let old = self.services[i].state.clone();
            self.services[i].state = ServiceState::Restarting {
                attempt: self.services[i].restart_attempt,
                next_restart_at: now
                    + chrono::Duration::from_std(backoff_duration(
                        self.services[i].restart_attempt,
                    ))
                    .unwrap_or_default(),
            };
            self.emit_event(name, old, self.services[i].state.clone());
        }
    }

    /// If maintenance mode was exited (flag file removed), activate deferred services.
    async fn check_maintenance_exit(&mut self) {
        if self.deferred.is_empty() {
            return;
        }
        if std::path::Path::new("/run/katana/maintenance").exists() {
            return;
        }
        let count = self.deferred.len();
        info!(
            count,
            "maintenance mode exited — activating deferred services"
        );
        let _ = std::fs::remove_file("/run/katana/first-boot");
        let deferred = std::mem::take(&mut self.deferred);
        for mut svc in deferred {
            svc.state = ServiceState::Restarting {
                attempt: 0,
                next_restart_at: Utc::now(),
            };
            let name = svc.entry.name;
            info!(service = name, "activating deferred service");
            self.services.push(svc);
            // Watcher is attached to the new index; ensure_health_watcher is
            // idempotent so it's safe to call before the first spawn.
            let new_idx = self.services.len() - 1;
            self.ensure_health_watcher(new_idx);
        }
    }

    async fn handle_restarts(&mut self) {
        let now = Utc::now();

        for i in 0..self.services.len() {
            let ready = matches!(
                &self.services[i].state,
                ServiceState::Restarting { next_restart_at, .. } if *next_restart_at <= now
            );
            if !ready {
                continue;
            }

            let name = self.services[i].entry.name;
            let attempt = self.services[i].restart_attempt;
            let deps = self.services[i].entry.depends_on;
            let net_deps = self.services[i].entry.network_deps;

            // Snapshot dep check — never block the reconcile loop.
            let svc_deps_ok = {
                let registered: std::collections::HashSet<&str> =
                    self.services.iter().map(|s| s.entry.name).collect();
                let hs = self.registry.service_health.read().await;
                deps.iter()
                    .all(|d| !registered.contains(d) || *hs.get(*d).unwrap_or(&false))
            };
            let net_deps_ok = self.unmet_network_deps(net_deps).is_empty();

            if !svc_deps_ok || !net_deps_ok {
                warn!(
                    service = name,
                    "deferring restart — dependencies not yet healthy"
                );
                continue;
            }

            info!("restarting service={name} attempt={attempt}");
            self.spawn_service(i).await;
        }
    }

    /// Reap zombie processes that have been reparented to us (PID 1) but are
    /// **not** managed by the reconciler.
    ///
    /// This must NEVER call `waitpid(-1)` — that would race with tokio's
    /// `Child::try_wait()` for our managed services and leave them stuck in
    /// `Running` forever after the kernel hands the exit status to the orphan
    /// reaper instead of tokio.  Instead we walk `/proc/<pid>/stat`, find
    /// zombies whose parent PID is ours, exclude PIDs we own, and reap each
    /// individually via `waitpid(<pid>, WNOHANG)`.
    fn reap_orphans(&self) {
        let owned: std::collections::HashSet<i32> = self
            .services
            .iter()
            .filter_map(|s| match s.state {
                ServiceState::Running { pid } => Some(pid as i32),
                _ => None,
            })
            .collect();

        let self_pid = std::process::id() as i32;
        let Ok(entries) = std::fs::read_dir("/proc") else {
            return;
        };

        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name_str) = name.to_str() else {
                continue;
            };
            let Ok(pid) = name_str.parse::<i32>() else {
                continue;
            };
            if owned.contains(&pid) || pid == self_pid {
                continue;
            }

            // /proc/<pid>/stat format: "pid (comm) state ppid ...".  We only
            // care about state and ppid.  The comm field can contain spaces
            // and parens, so split on the LAST ')' to be safe.
            let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
                continue;
            };
            let Some(after_comm) = stat.rsplit_once(')').map(|x| x.1) else {
                continue;
            };
            let mut fields = after_comm.split_whitespace();
            let state = fields.next();
            let ppid: Option<i32> = fields.next().and_then(|s| s.parse().ok());

            if state != Some("Z") {
                continue;
            }
            if ppid != Some(self_pid) {
                continue;
            }

            // Reap exactly this PID — never wildcard, never racy.
            match waitpid(Pid::from_raw(pid), Some(WaitPidFlag::WNOHANG)) {
                Ok(WaitStatus::StillAlive) => {}
                Ok(status) => {
                    warn!(pid, status = ?status, "reaped orphaned process");
                }
                Err(_) => {} // ECHILD — already gone, nothing to do
            }
        }
    }

    fn check_children(&mut self) {
        for i in 0..self.services.len() {
            let svc = &mut self.services[i];
            let Some(child) = svc.child.as_mut() else {
                continue;
            };
            if !matches!(svc.state, ServiceState::Running { .. }) {
                continue;
            }

            match child.try_wait() {
                Ok(Some(status)) => {
                    let code = status.code();
                    let old = svc.state.clone();
                    let name = svc.entry.name;
                    svc.child = None;
                    info!("service exited service={name} exit_code={code:?}");

                    let should_restart = match svc.entry.restart_policy {
                        RestartPolicy::Always => !self.stop_requested,
                        RestartPolicy::OnFailure => code != Some(0) && !self.stop_requested,
                        RestartPolicy::Never => false,
                    };

                    if should_restart {
                        svc.restart_attempt += 1;
                        let delay = backoff_duration(svc.restart_attempt);
                        let next =
                            Utc::now() + chrono::Duration::from_std(delay).unwrap_or_default();
                        svc.event_log
                            .push(ServiceHistoryEvent::new(EventKind::Restarted {
                                attempt: svc.restart_attempt,
                            }));
                        svc.state = ServiceState::Restarting {
                            attempt: svc.restart_attempt,
                            next_restart_at: next,
                        };
                        warn!(
                            "scheduling restart service={name} attempt={} delay_secs={}",
                            svc.restart_attempt,
                            delay.as_secs(),
                        );
                    } else {
                        svc.event_log
                            .push(ServiceHistoryEvent::new(EventKind::Stopped {
                                exit_code: code,
                            }));
                        svc.state = ServiceState::Stopped { exit_code: code };
                        // Permanent stop — release the health-watcher.
                        svc.abort_health();
                    }

                    self.emit_event(name, old, self.services[i].state.clone());
                }
                Ok(None) => {}
                Err(e) => {
                    error!(service = self.services[i].entry.name, error = %e, "try_wait failed")
                }
            }
        }
    }

    fn emit_event(&self, name: &str, old_state: ServiceState, new_state: ServiceState) {
        let event = ServiceEvent {
            name: name.to_string(),
            old_state,
            new_state: new_state.clone(),
            timestamp: Utc::now(),
        };
        let _ = self.event_tx.send(event);
        self.write_status_snapshot();
    }

    fn write_status_snapshot(&self) {
        let mut resources = reconcile_typed_resources();
        let entries: Vec<serde_json::Value> = self
            .services
            .iter()
            .map(|s| {
                let (state_str, phase, pid) = match &s.state {
                    ServiceState::Pending => (
                        "pending".into(),
                        crate::resources::ResourcePhase::Pending,
                        0u32,
                    ),
                    ServiceState::Running { pid } => (
                        "running".into(),
                        crate::resources::ResourcePhase::Running,
                        *pid,
                    ),
                    ServiceState::Restarting { attempt, .. } => (
                        format!("restarting(attempt={attempt})"),
                        crate::resources::ResourcePhase::Reconciling,
                        0,
                    ),
                    ServiceState::Stopped { .. } => (
                        "stopped".into(),
                        crate::resources::ResourcePhase::Stopped,
                        0,
                    ),
                    ServiceState::Failed { reason } => (
                        format!("failed: {reason}"),
                        crate::resources::ResourcePhase::Failed,
                        0,
                    ),
                };
                let details = serde_json::json!({
                    "name": s.entry.name,
                    "state": state_str,
                    "pid": pid,
                    "restart_count": s.restart_attempt,
                    "health": "unknown"
                });
                resources.push(
                    crate::resources::MachineResource::service(
                        s.entry.name,
                        phase,
                        details.clone(),
                    )
                    .with_spec(service_spec(s.entry))
                    .with_dependencies(service_dependencies(s.entry)),
                );
                details
            })
            .collect();

        if let Ok(json) = serde_json::to_string(&entries) {
            let _ = std::fs::write("/run/katana/service-status.json", json);
        }
        let store = self.resource_store.clone();
        tokio::spawn(async move {
            store.upsert_many(resources).await;
            store.publish_snapshot().await;
        });
    }

    pub(crate) fn drain_control_cmds(&mut self) {
        let ctl_dir = std::path::Path::new("/run/katana/service-ctl");
        if !ctl_dir.exists() {
            return;
        }
        for cmd_name in &["restart", "stop", "start"] {
            let cmd_dir = ctl_dir.join(cmd_name);
            if !cmd_dir.exists() {
                continue;
            }
            let Ok(entries) = std::fs::read_dir(&cmd_dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let service_name = entry.file_name().to_string_lossy().to_string();
                match *cmd_name {
                    "restart" => self.request_restart(&service_name),
                    "stop" => self.request_stop(&service_name),
                    "start" => self.request_start(&service_name),
                    _ => {}
                }
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
}

struct MachineConfigController;
struct BootMetadataController;
struct BootMeasurementController;
struct NetworkLinkController;
struct NetworkLeaseController;
struct NetworkAddressController;
struct ConnectivityController;
struct StateDiskController;
struct PkiIdentityController;
struct FactoryArtifactController;
struct UpgradeHealthPolicyController;
struct RuntimeClassController;
struct RuntimeStatusController;

impl crate::resources::ResourceController for MachineConfigController {
    fn name(&self) -> &'static str {
        "machine-config"
    }

    fn reconcile(&self) -> Vec<crate::resources::MachineResource> {
        vec![machine_config_resource()]
    }
}

impl crate::resources::ResourceController for BootMetadataController {
    fn name(&self) -> &'static str {
        "boot-metadata"
    }

    fn reconcile(&self) -> Vec<crate::resources::MachineResource> {
        boot_meta_resource().into_iter().collect()
    }
}

impl crate::resources::ResourceController for BootMeasurementController {
    fn name(&self) -> &'static str {
        "boot-measurement"
    }

    fn reconcile(&self) -> Vec<crate::resources::MachineResource> {
        vec![boot_measurement_resource()]
    }
}

impl crate::resources::ResourceController for NetworkLinkController {
    fn name(&self) -> &'static str {
        "network-link"
    }

    fn reconcile(&self) -> Vec<crate::resources::MachineResource> {
        vec![network_link_resource()]
    }
}

impl crate::resources::ResourceController for NetworkLeaseController {
    fn name(&self) -> &'static str {
        "network-lease"
    }

    fn reconcile(&self) -> Vec<crate::resources::MachineResource> {
        vec![network_lease_resource()]
    }
}

impl crate::resources::ResourceController for NetworkAddressController {
    fn name(&self) -> &'static str {
        "network-address"
    }

    fn reconcile(&self) -> Vec<crate::resources::MachineResource> {
        vec![network_address_resource()]
    }
}

impl crate::resources::ResourceController for ConnectivityController {
    fn name(&self) -> &'static str {
        "connectivity"
    }

    fn reconcile(&self) -> Vec<crate::resources::MachineResource> {
        vec![connectivity_resource()]
    }
}

impl crate::resources::ResourceController for StateDiskController {
    fn name(&self) -> &'static str {
        "state-disk"
    }

    fn reconcile(&self) -> Vec<crate::resources::MachineResource> {
        vec![state_disk_resource()]
    }
}

impl crate::resources::ResourceController for PkiIdentityController {
    fn name(&self) -> &'static str {
        "pki-identity"
    }

    fn reconcile(&self) -> Vec<crate::resources::MachineResource> {
        vec![pki_identity_resource()]
    }
}

impl crate::resources::ResourceController for FactoryArtifactController {
    fn name(&self) -> &'static str {
        "factory-artifact"
    }

    fn reconcile(&self) -> Vec<crate::resources::MachineResource> {
        vec![factory_artifact_resource()]
    }
}

impl crate::resources::ResourceController for UpgradeHealthPolicyController {
    fn name(&self) -> &'static str {
        "upgrade-health-policy"
    }

    fn reconcile(&self) -> Vec<crate::resources::MachineResource> {
        vec![upgrade_health_policy_resource()]
    }
}

impl crate::resources::ResourceController for RuntimeClassController {
    fn name(&self) -> &'static str {
        "runtime-class"
    }

    fn reconcile(&self) -> Vec<crate::resources::MachineResource> {
        vec![runtime_class_resource()]
    }
}

impl crate::resources::ResourceController for RuntimeStatusController {
    fn name(&self) -> &'static str {
        "runtime-status"
    }

    fn reconcile(&self) -> Vec<crate::resources::MachineResource> {
        vec![runtime_status_resource()]
    }
}

fn reconcile_typed_resources() -> Vec<crate::resources::MachineResource> {
    let controllers: [&dyn crate::resources::ResourceController; 13] = [
        &MachineConfigController,
        &BootMetadataController,
        &BootMeasurementController,
        &NetworkLinkController,
        &NetworkLeaseController,
        &NetworkAddressController,
        &ConnectivityController,
        &StateDiskController,
        &PkiIdentityController,
        &FactoryArtifactController,
        &UpgradeHealthPolicyController,
        &RuntimeClassController,
        &RuntimeStatusController,
    ];

    let mut resources = Vec::new();
    for controller in controllers {
        for mut resource in controller.reconcile() {
            let controller_name = controller.name();
            resource.details = Some(match resource.details.take() {
                Some(mut details) => {
                    if let Some(object) = details.as_object_mut() {
                        object.insert("controller".into(), serde_json::json!(controller_name));
                    }
                    details
                }
                None => serde_json::json!({ "controller": controller_name }),
            });
            resources.push(resource);
        }
    }
    resources
}

fn service_spec(entry: ServiceEntry) -> serde_json::Value {
    serde_json::json!({
        "binary": entry.bin_path,
        "args": entry.args,
        "restart_policy": restart_policy_label(entry.restart_policy),
        "depends_on": entry.depends_on,
        "network_deps": entry.network_deps.iter().map(|dep| network_dep_label(*dep)).collect::<Vec<_>>(),
        "health_check": health_check_spec(entry.health_check),
        "health_timeout_ms": entry.health_timeout.as_millis(),
    })
}

fn service_dependencies(entry: ServiceEntry) -> Vec<crate::resources::ResourceDependency> {
    let mut deps = entry
        .depends_on
        .iter()
        .map(|service| {
            crate::resources::dependency(
                crate::resources::ResourceKind::Service,
                *service,
                crate::resources::ResourcePhase::Running,
            )
        })
        .collect::<Vec<_>>();

    for dep in entry.network_deps {
        match dep {
            NetworkDep::LinkUp => deps.push(crate::resources::dependency(
                crate::resources::ResourceKind::RuntimeStatus,
                "network-link",
                crate::resources::ResourcePhase::Running,
            )),
            NetworkDep::AddressAssigned => deps.push(crate::resources::dependency(
                crate::resources::ResourceKind::NetworkAddress,
                "primary",
                crate::resources::ResourcePhase::Running,
            )),
            NetworkDep::Connected => deps.push(crate::resources::dependency(
                crate::resources::ResourceKind::RuntimeStatus,
                "connectivity",
                crate::resources::ResourcePhase::Running,
            )),
        }
    }

    deps
}

fn restart_policy_label(policy: RestartPolicy) -> &'static str {
    match policy {
        RestartPolicy::Always => "always",
        RestartPolicy::OnFailure => "on_failure",
        RestartPolicy::Never => "never",
    }
}

fn network_dep_label(dep: NetworkDep) -> &'static str {
    match dep {
        NetworkDep::LinkUp => "link_up",
        NetworkDep::AddressAssigned => "address_assigned",
        NetworkDep::Connected => "connected",
    }
}

fn health_check_spec(health_check: Option<HealthCheckKind>) -> serde_json::Value {
    match health_check {
        Some(HealthCheckKind::UnixSocket { path }) => {
            serde_json::json!({ "kind": "unix_socket", "path": path })
        }
        Some(HealthCheckKind::Tcp { addr }) => {
            serde_json::json!({ "kind": "tcp", "addr": addr })
        }
        Some(HealthCheckKind::Paths { paths }) => {
            serde_json::json!({ "kind": "paths", "paths": paths })
        }
        None => serde_json::json!({ "kind": "none" }),
    }
}

fn machine_config_resource() -> crate::resources::MachineResource {
    match katana_common::machine_config::load_canonical_machine_config_or_default() {
        Ok(loaded) => crate::resources::MachineResource::new(
            crate::resources::ResourceKind::MachineConfig,
            "current",
            crate::resources::ResourcePhase::Running,
            serde_json::json!({
                "path": loaded.path,
                "sha256": loaded.sha256,
                "configured": !loaded.raw_yaml.is_empty(),
                "api_version": loaded.config.api_version,
                "kind": loaded.config.kind,
                "warnings": loaded.warnings,
                "migration": loaded.migration,
                "hostname": loaded.config.machine.hostname,
                "api_listen": loaded.config.machine.api.listen,
                "install_configured": loaded.config.machine.install.is_some(),
            }),
        ),
        Err(e) => crate::resources::MachineResource::new(
            crate::resources::ResourceKind::MachineConfig,
            "current",
            crate::resources::ResourcePhase::Failed,
            serde_json::json!({
                "path": katana_common::machine_config::MACHINE_CONFIG_PATH,
                "error": e.to_string(),
            }),
        ),
    }
}

fn boot_meta_resource() -> Option<crate::resources::MachineResource> {
    let meta = katana_common::boot_meta::BootMetaPartition::canonical();
    match meta.read() {
        Ok(record) => Some(crate::resources::MachineResource::new(
            crate::resources::ResourceKind::BootMetadata,
            "current",
            crate::resources::ResourcePhase::Running,
            serde_json::json!({
                "path": katana_common::boot_meta::META_PARTITION_PATH,
                "active_slot": record.active_slot,
                "next_slot": record.next_slot,
                "sequence": record.sequence,
                "boot_attempts": record.boot_attempts,
                "last_boot_slot": record.last_boot_slot,
                "schematic_id": record.schematic_id,
                "installed_version": record.installed_version,
                "architecture": record.architecture,
                "platform": record.platform,
                "installer_image": record.installer_image,
                "rootfs_sha256": record.rootfs_sha256,
                "verity_root_hash": record.verity_root_hash,
                "last_successful_boot_unix": record.last_successful_boot_unix,
                "boot_confirmed_at_unix": record.boot_confirmed_at_unix,
            }),
        )),
        Err(e) if std::path::Path::new(katana_common::boot_meta::META_PARTITION_PATH).exists() => {
            Some(crate::resources::MachineResource::new(
                crate::resources::ResourceKind::BootMetadata,
                "current",
                crate::resources::ResourcePhase::Failed,
                serde_json::json!({
                    "path": katana_common::boot_meta::META_PARTITION_PATH,
                    "error": e.to_string(),
                }),
            ))
        }
        Err(_) => None,
    }
}

fn boot_measurement_resource() -> crate::resources::MachineResource {
    let build_info: Option<serde_json::Value> = std::fs::read("/etc/katana/build-info.json")
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok());
    let meta = katana_common::boot_meta::BootMetaPartition::canonical()
        .read()
        .ok();
    let config = katana_common::machine_config::load_canonical_machine_config_or_default().ok();

    let rootfs_sha256 = meta
        .as_ref()
        .and_then(|record| record.rootfs_sha256.clone())
        .or_else(|| {
            build_info
                .as_ref()
                .and_then(|value| value.get("rootfs_sha256"))
                .and_then(serde_json::Value::as_str)
                .map(str::to_string)
        });
    let verity_root_hash = meta
        .as_ref()
        .and_then(|record| record.verity_root_hash.clone())
        .or_else(|| {
            build_info
                .as_ref()
                .and_then(|value| value.get("verity_roothash"))
                .and_then(serde_json::Value::as_str)
                .map(str::to_string)
        });
    let schematic_id = meta
        .as_ref()
        .and_then(|record| record.schematic_id.clone())
        .or_else(|| {
            config
                .as_ref()
                .and_then(|loaded| loaded.config.machine.factory.schematic.as_ref())
                .and_then(|schematic| schematic.id.clone())
        });
    let complete = rootfs_sha256
        .as_deref()
        .is_some_and(|value| !value.starts_with("computed-"))
        && verity_root_hash
            .as_deref()
            .is_some_and(|value| !value.starts_with("computed-"));
    let tpm_pcrs = read_tpm_pcrs();

    crate::resources::MachineResource::new(
        crate::resources::ResourceKind::BootMeasurement,
        "current",
        if complete {
            crate::resources::ResourcePhase::Running
        } else {
            crate::resources::ResourcePhase::Reconciling
        },
        serde_json::json!({
            "measurement_source": "build-info+META+MachineConfig+TPM_PCR",
            "tpm_quote": "not_configured",
            "tpm_pcrs": tpm_pcrs,
            "build_info": build_info,
            "meta_present": meta.is_some(),
            "machine_config_sha256": config.as_ref().map(|loaded| loaded.sha256.clone()),
            "schematic_id": schematic_id,
            "rootfs_sha256": rootfs_sha256,
            "verity_root_hash": verity_root_hash,
        }),
    )
    .with_dependencies(vec![
        crate::resources::dependency(
            crate::resources::ResourceKind::MachineConfig,
            "current",
            crate::resources::ResourcePhase::Running,
        ),
        crate::resources::dependency(
            crate::resources::ResourceKind::BootMetadata,
            "current",
            crate::resources::ResourcePhase::Running,
        ),
    ])
}

fn read_tpm_pcrs() -> serde_json::Value {
    let tpm_present =
        std::path::Path::new("/dev/tpm0").exists() || std::path::Path::new("/dev/tpmrm0").exists();
    if !tpm_present {
        return serde_json::json!({
            "present": false,
            "status": "no_tpm_device",
        });
    }

    let output = std::process::Command::new("tpm2_pcrread")
        .args(["sha256:0,2,4,7,9,10"])
        .output();
    match output {
        Ok(output) if output.status.success() => serde_json::json!({
            "present": true,
            "status": "read",
            "bank": "sha256",
            "indices": [0, 2, 4, 7, 9, 10],
            "raw": String::from_utf8_lossy(&output.stdout).trim(),
        }),
        Ok(output) => serde_json::json!({
            "present": true,
            "status": "read_failed",
            "error": String::from_utf8_lossy(&output.stderr).trim(),
        }),
        Err(error) => serde_json::json!({
            "present": true,
            "status": "tool_unavailable",
            "error": error.to_string(),
        }),
    }
}

fn network_address_resource() -> crate::resources::MachineResource {
    let state: Option<NetworkRuntimeState> = std::fs::read("/run/katana/network-state.json")
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok());
    let declarative = read_declarative_network_state();
    let assigned = state.as_ref().is_some_and(|state| state.address.assigned);
    let link_up = std::path::Path::new("/run/katana/network/link-up").exists();
    let declarative_degraded = declarative.as_ref().is_some_and(|state| {
        !state.warnings.is_empty()
            || state.interfaces.iter().any(|iface| {
                matches!(
                    iface.status.as_str(),
                    "apply_failed" | "invalid_static_address" | "waiting_for_matching_link"
                ) || !iface.warnings.is_empty()
            })
    });
    let phase = if declarative_degraded {
        crate::resources::ResourcePhase::Degraded
    } else if assigned {
        crate::resources::ResourcePhase::Running
    } else if link_up {
        crate::resources::ResourcePhase::Reconciling
    } else {
        crate::resources::ResourcePhase::Pending
    };
    crate::resources::MachineResource::new(
        crate::resources::ResourceKind::NetworkAddress,
        "primary",
        phase,
        serde_json::json!({
            "assigned": assigned,
            "ip": state.as_ref().and_then(|state| state.address.ip.clone()),
            "gateway": state.as_ref().and_then(|state| state.address.gateway.clone()),
            "state_file": "/run/katana/network-state.json",
            "declarative_state_file": "/run/katana/declarative-network-state.json",
            "declarative": declarative.as_ref().map(|state| serde_json::json!({
                "config_hash": state.config_hash,
                "hostname": state.hostname,
                "dns_servers": state.dns_servers,
                "search_domains": state.search_domains,
                "warnings": state.warnings,
                "interfaces": state.interfaces.iter().map(|iface| serde_json::json!({
                    "desired_name": iface.desired_name,
                    "resolved_name": iface.resolved_name,
                    "mode": iface.mode,
                    "addresses": iface.addresses,
                    "routes": iface.routes,
                    "status": iface.status,
                    "warnings": iface.warnings,
                })).collect::<Vec<_>>(),
            })),
        }),
    )
    .with_spec(serde_json::json!({
        "source": "katana-network",
        "mode": if declarative.is_some() { "declarative_or_dhcp" } else { "dynamic_dhcp" },
    }))
}

fn read_declarative_network_state() -> Option<DeclarativeNetworkState> {
    std::fs::read("/run/katana/declarative-network-state.json")
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
}

fn network_link_resource() -> crate::resources::MachineResource {
    let link_up = std::path::Path::new("/run/katana/network/link-up").exists();
    crate::resources::MachineResource::new(
        crate::resources::ResourceKind::NetworkLink,
        "primary",
        if link_up {
            crate::resources::ResourcePhase::Running
        } else {
            crate::resources::ResourcePhase::Pending
        },
        serde_json::json!({
            "link_up": link_up,
            "marker": "/run/katana/network/link-up",
        }),
    )
}

fn network_lease_resource() -> crate::resources::MachineResource {
    let state: Option<NetworkRuntimeState> = std::fs::read("/run/katana/network-state.json")
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok());
    let declarative = read_declarative_network_state();
    let dhcp_delegated = declarative.as_ref().is_some_and(|state| {
        state
            .interfaces
            .iter()
            .any(|iface| iface.mode == "dhcp" || iface.status == "dhcp_delegated")
    });
    let assigned = state.as_ref().is_some_and(|state| state.address.assigned);
    crate::resources::MachineResource::new(
        crate::resources::ResourceKind::NetworkLease,
        "primary",
        if assigned && dhcp_delegated {
            crate::resources::ResourcePhase::Running
        } else if dhcp_delegated {
            crate::resources::ResourcePhase::Reconciling
        } else {
            crate::resources::ResourcePhase::Pending
        },
        serde_json::json!({
            "assigned": assigned,
            "ip": state.as_ref().and_then(|state| state.address.ip.clone()),
            "gateway": state.as_ref().and_then(|state| state.address.gateway.clone()),
            "state_file": "/run/katana/network-state.json",
            "dhcp_delegated": dhcp_delegated,
        }),
    )
    .with_spec(serde_json::json!({
        "source": "dhcp",
        "owner": "katana-network",
    }))
    .with_dependencies(vec![crate::resources::dependency(
        crate::resources::ResourceKind::NetworkLink,
        "primary",
        crate::resources::ResourcePhase::Running,
    )])
}

fn connectivity_resource() -> crate::resources::MachineResource {
    let connected = std::path::Path::new("/run/katana/network/connectivity-connected").exists();
    crate::resources::MachineResource::new(
        crate::resources::ResourceKind::RuntimeStatus,
        "connectivity",
        if connected {
            crate::resources::ResourcePhase::Running
        } else {
            crate::resources::ResourcePhase::Pending
        },
        serde_json::json!({
            "connected": connected,
            "marker": "/run/katana/network/connectivity-connected",
        }),
    )
    .with_dependencies(vec![crate::resources::dependency(
        crate::resources::ResourceKind::NetworkAddress,
        "primary",
        crate::resources::ResourcePhase::Running,
    )])
}

fn state_disk_resource() -> crate::resources::MachineResource {
    let mount = proc_mount_entry("/var/lib/katana");
    let mounted = mount.is_some();
    let persistent = mount
        .as_ref()
        .is_some_and(|mount| mount.is_persistent_state());
    let ephemeral = !persistent;
    crate::resources::MachineResource::new(
        crate::resources::ResourceKind::StateDisk,
        "state",
        if persistent {
            crate::resources::ResourcePhase::Running
        } else {
            crate::resources::ResourcePhase::Degraded
        },
        serde_json::json!({
            "mount_point": "/var/lib/katana",
            "mounted": mounted,
            "persistent": persistent,
            "ephemeral": ephemeral,
            "source": mount.as_ref().map(|mount| mount.source.clone()),
            "fs_type": mount.as_ref().map(|mount| mount.fs_type.clone()),
            "options": mount.as_ref().map(|mount| mount.options.clone()),
        }),
    )
    .with_spec(serde_json::json!({
        "label": "KATANA_STATE",
        "identity_state": true,
    }))
}

fn pki_identity_resource() -> crate::resources::MachineResource {
    let pki_dir = std::fs::read_to_string("/run/katana/pki-dir")
        .ok()
        .map(|dir| dir.trim().to_string())
        .filter(|dir| !dir.is_empty())
        .unwrap_or_else(|| "/var/lib/katana/pki".to_string());
    let ca_exists = std::path::Path::new(&pki_dir).join("ca.crt").exists();
    let transient = pki_dir.starts_with("/run/");
    crate::resources::MachineResource::new(
        crate::resources::ResourceKind::PkiIdentity,
        "node",
        if ca_exists {
            crate::resources::ResourcePhase::Running
        } else {
            crate::resources::ResourcePhase::Pending
        },
        serde_json::json!({
            "pki_dir": pki_dir,
            "ca_present": ca_exists,
            "transient": transient,
            "maintenance": std::path::Path::new("/run/katana/maintenance").exists(),
        }),
    )
    .with_dependencies(vec![crate::resources::dependency(
        crate::resources::ResourceKind::MachineConfig,
        "current",
        crate::resources::ResourcePhase::Running,
    )])
}

fn factory_artifact_resource() -> crate::resources::MachineResource {
    let loaded = katana_common::machine_config::load_canonical_machine_config_or_default().ok();
    let config = loaded.as_ref().map(|loaded| &loaded.config.machine.factory);
    let meta = katana_common::boot_meta::BootMetaPartition::canonical()
        .read()
        .ok();
    let schematic_id = config
        .and_then(|factory| factory.schematic.as_ref())
        .and_then(|schematic| schematic.id.clone())
        .or_else(|| meta.as_ref().and_then(|record| record.schematic_id.clone()));
    let installed_version = config
        .and_then(|factory| factory.version.clone())
        .or_else(|| {
            meta.as_ref()
                .and_then(|record| record.installed_version.clone())
        });
    crate::resources::MachineResource::new(
        crate::resources::ResourceKind::FactoryArtifact,
        "current",
        if schematic_id.is_some() {
            crate::resources::ResourcePhase::Running
        } else {
            crate::resources::ResourcePhase::Pending
        },
        serde_json::json!({
            "schematic_id": schematic_id,
            "version": installed_version,
            "architecture": meta.as_ref().and_then(|record| record.architecture.clone()),
            "platform": meta.as_ref().and_then(|record| record.platform.clone()),
            "installer_image": config
                .and_then(|factory| factory.installer_image.clone())
                .or_else(|| meta.as_ref().and_then(|record| record.installer_image.clone())),
            "variant": config
                .and_then(|factory| factory.variant.clone())
                .unwrap_or_else(|| "production".to_string()),
            "boot_assets_url": config.and_then(|factory| factory.boot_assets_url.clone()),
            "lock": config.and_then(|factory| factory.lock.clone()),
            "rootfs_sha256": meta.as_ref().and_then(|record| record.rootfs_sha256.clone()),
            "verity_root_hash": meta.as_ref().and_then(|record| record.verity_root_hash.clone()),
        }),
    )
    .with_spec(serde_json::json!({
        "contract": "same schematic must produce live boot and installer OCI artifacts",
    }))
    .with_dependencies(vec![crate::resources::dependency(
        crate::resources::ResourceKind::MachineConfig,
        "current",
        crate::resources::ResourcePhase::Running,
    )])
}

fn upgrade_health_policy_resource() -> crate::resources::MachineResource {
    let policy = katana_common::machine_config::load_canonical_machine_config_or_default()
        .ok()
        .map(|loaded| loaded.config.machine.upgrade.health_policy)
        .unwrap_or_default();
    crate::resources::MachineResource::new(
        crate::resources::ResourceKind::UpgradeHealthPolicy,
        "current",
        crate::resources::ResourcePhase::Running,
        serde_json::json!({
            "require_api": policy.require_api,
            "require_runtime": policy.require_runtime,
            "require_network": policy.require_network,
            "require_workloads": policy.require_workloads,
            "min_uptime_secs": policy.min_uptime_secs,
            "timeout_secs": policy.timeout_secs,
            "workload_reconcile_ok": std::path::Path::new("/run/katana/workload-reconcile-ok").exists(),
        }),
    )
    .with_spec(serde_json::json!({
        "purpose": "A/B boot confirmation gates",
    }))
    .with_dependencies(vec![crate::resources::dependency(
        crate::resources::ResourceKind::MachineConfig,
        "current",
        crate::resources::ResourcePhase::Running,
    )])
}

fn runtime_class_resource() -> crate::resources::MachineResource {
    let runtime = katana_common::machine_config::load_canonical_machine_config_or_default()
        .ok()
        .map(|loaded| loaded.config.machine.runtime)
        .unwrap_or_default();
    crate::resources::MachineResource::new(
        crate::resources::ResourceKind::RuntimeClass,
        runtime.default_runtime.clone(),
        crate::resources::ResourcePhase::Running,
        serde_json::json!({
            "default_runtime": runtime.default_runtime,
            "nested_compatibility": runtime.nested_compatibility,
            "reserved_cpu": runtime.reserved_cpu,
            "reserved_memory_mib": runtime.reserved_memory_mib,
            "overcommit": runtime.overcommit,
            "allow_privileged_workloads": runtime.allow_privileged_workloads,
        }),
    )
    .with_spec(serde_json::json!({
        "isolation": "kata/microvm",
    }))
}

fn runtime_status_resource() -> crate::resources::MachineResource {
    let degraded = std::path::Path::new("/run/katana/network-degraded").exists();
    let maintenance = std::path::Path::new("/run/katana/maintenance").exists();
    crate::resources::MachineResource::new(
        crate::resources::ResourceKind::RuntimeStatus,
        "machine",
        if degraded {
            crate::resources::ResourcePhase::Degraded
        } else {
            crate::resources::ResourcePhase::Running
        },
        serde_json::json!({
            "maintenance": maintenance,
            "network_degraded": degraded,
            "first_boot": std::path::Path::new("/run/katana/first-boot").exists(),
        }),
    )
    .with_dependencies(vec![
        crate::resources::dependency(
            crate::resources::ResourceKind::MachineConfig,
            "current",
            crate::resources::ResourcePhase::Running,
        ),
        crate::resources::dependency(
            crate::resources::ResourceKind::PkiIdentity,
            "node",
            crate::resources::ResourcePhase::Running,
        ),
    ])
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ProcMountEntry {
    source: String,
    mount_point: String,
    fs_type: String,
    options: String,
}

impl ProcMountEntry {
    fn is_persistent_state(&self) -> bool {
        !matches!(
            self.fs_type.as_str(),
            "tmpfs" | "devtmpfs" | "ramfs" | "overlay"
        ) && self.source != "tmpfs"
            && !self.source.starts_with("/run/")
    }
}

fn proc_mount_entry(mount_point: &str) -> Option<ProcMountEntry> {
    let Ok(mounts) = std::fs::read_to_string("/proc/mounts") else {
        return None;
    };
    parse_proc_mounts(&mounts, mount_point)
}

fn parse_proc_mounts(mounts: &str, mount_point: &str) -> Option<ProcMountEntry> {
    mounts.lines().find_map(|line| {
        let mut fields = line.split_whitespace();
        let source = fields.next()?;
        let mounted_at = fields.next()?;
        let fs_type = fields.next()?;
        let options = fields.next()?;
        (mounted_at == mount_point).then(|| ProcMountEntry {
            source: unescape_proc_mount_field(source),
            mount_point: unescape_proc_mount_field(mounted_at),
            fs_type: fs_type.to_string(),
            options: options.to_string(),
        })
    })
}

fn unescape_proc_mount_field(field: &str) -> String {
    field
        .replace("\\040", " ")
        .replace("\\011", "\t")
        .replace("\\012", "\n")
        .replace("\\134", "\\")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proc_mount_parser_marks_real_block_state_as_persistent() {
        let mounts = "\
/dev/sda3 /var/lib/katana ext4 rw,relatime 0 0\n\
tmpfs /run tmpfs rw,nosuid,nodev 0 0\n";
        let entry = parse_proc_mounts(mounts, "/var/lib/katana").expect("state mount");

        assert_eq!(entry.source, "/dev/sda3");
        assert_eq!(entry.fs_type, "ext4");
        assert!(entry.is_persistent_state());
    }

    #[test]
    fn proc_mount_parser_marks_tmpfs_state_as_ephemeral() {
        let mounts = "tmpfs /var/lib/katana tmpfs rw,nosuid,nodev,size=262144k 0 0\n";
        let entry = parse_proc_mounts(mounts, "/var/lib/katana").expect("state mount");

        assert_eq!(entry.source, "tmpfs");
        assert_eq!(entry.fs_type, "tmpfs");
        assert!(!entry.is_persistent_state());
    }
}

fn ensure_containerd_config() -> std::io::Result<()> {
    const CONFIG_PATH: &str = "/etc/containerd/config.toml";

    if std::path::Path::new(CONFIG_PATH).exists() {
        return Ok(());
    }

    std::fs::create_dir_all("/etc/containerd")?;
    std::fs::write(CONFIG_PATH, CONTAINERD_CONFIG)
}

const CONTAINERD_CONFIG: &str = r#"version = 2
disabled_plugins = [
  "io.containerd.grpc.v1.cri",
  "io.containerd.internal.v1.opt",
  "io.containerd.snapshotter.v1.aufs",
  "io.containerd.snapshotter.v1.blockfile",
  "io.containerd.snapshotter.v1.btrfs",
  "io.containerd.snapshotter.v1.devmapper",
  "io.containerd.snapshotter.v1.zfs",
]

[grpc]
  address = "/run/containerd/containerd.sock"

[plugins."io.containerd.grpc.v1.cri".containerd]
  snapshotter = "overlayfs"
  default_runtime_name = "kata"

[plugins."io.containerd.grpc.v1.cri".containerd.runtimes.kata]
  runtime_type = "io.containerd.kata.v2"

[plugins."io.containerd.grpc.v1.cri".containerd.runtimes.kata.options]
  ConfigPath = "/etc/kata-containers/runtime-rs/configuration.toml"
"#;
