use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use nix::sys::wait::{waitpid, WaitPidFlag, WaitStatus};
use nix::unistd::Pid;
use serde::Deserialize;
use tokio::io::AsyncBufReadExt;
use tokio::process::{Child, Command};
use tokio::sync::broadcast;
use tracing::{error, info, warn};

use crate::event_log::{EventKind, EventRingBuffer, ServiceHistoryEvent};
use crate::health::HealthCheckKind;
use crate::reaper;
use crate::registry::{AddressStatus, ConnectivityStatus, LinkStatus, Registry};
use crate::services::{NetworkDep, RestartPolicy, ServiceEntry, ServiceEvent, ServiceState};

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
    #[allow(dead_code)]
    healthy: bool,
}

impl ManagedService {
    fn new(entry: ServiceEntry) -> Self {
        Self {
            entry,
            state: ServiceState::Pending,
            child: None,
            restart_attempt: 0,
            event_log: EventRingBuffer::new(),
            healthy: false,
        }
    }
}

fn backoff_duration(attempt: u32) -> Duration {
    let secs = 1u64.checked_shl(attempt.min(4)).unwrap_or(30).min(30);
    Duration::from_secs(secs)
}

// ── ServiceReconciler ─────────────────────────────────────────────────────────

/// Declarative service controller.  Replaces the legacy `ServiceManager`.
///
/// # Controller Architecture
///
/// The reconciler owns no private channels.  All shared state lives in the
/// `Registry` (`registry.service_health`, `registry.health_gen`).
///
/// The `reconcile_loop()` wakes on ANY system-state change:
/// ```text
/// tokio::select! {
///   _ = registry.health_gen.subscribe().changed()  => {}  // service health changed
///   _ = registry.link.subscribe().changed()         => {}  // NIC link changed
///   _ = registry.address.subscribe().changed()      => {}  // DHCP address changed
///   _ = registry.connectivity.subscribe().changed() => {}  // connectivity changed
///   _ = tick (1s)                                   => {}  // handle restarts / reaping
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
}

impl ServiceReconciler {
    /// Create a new reconciler.
    ///
    /// `maintenance_mode` — when true, only `katana-trustd` and `katana-api` start
    /// immediately; remaining services are deferred until `/run/katana/maintenance` is
    /// removed (operator exits maintenance mode via `katactl machine maintenance --exit`).
    pub fn new(
        reaper_rx: reaper::Receiver,
        registry: Arc<Registry>,
        maintenance_mode: bool,
    ) -> Self {
        use crate::services::SERVICE_TABLE;

        let (event_tx, _event_rx) = broadcast::channel::<ServiceEvent>(256);

        let (services, deferred): (Vec<_>, Vec<_>) = SERVICE_TABLE
            .iter()
            .copied()
            .map(ManagedService::new)
            .partition(|s| {
                !maintenance_mode || matches!(s.entry.name, "katana-trustd" | "katana-api")
            });

        Self {
            services,
            deferred,
            event_tx,
            _event_rx,
            reaper_rx,
            stop_requested: false,
            registry,
        }
    }

    /// Register extension services.  Must be called before `run()`.
    pub fn add_extension_services(&mut self, specs: Vec<ExtensionServiceSpec>) {
        for spec in specs {
            let policy = match spec.restart_policy.as_str() {
                "on-failure" => RestartPolicy::OnFailure,
                "never" => RestartPolicy::Never,
                _ => RestartPolicy::Always,
            };
            let name: &'static str = Box::leak(spec.name.into_boxed_str());
            let bin: &'static str = Box::leak(spec.bin.into_boxed_str());
            let args: &'static [&'static str] = Box::leak(
                spec.args
                    .into_iter()
                    .map(|a| -> &'static str { Box::leak(a.into_boxed_str()) })
                    .collect::<Vec<_>>()
                    .into_boxed_slice(),
            );
            let depends: &'static [&'static str] = Box::leak(
                spec.depends_on
                    .into_iter()
                    .map(|d| -> &'static str { Box::leak(d.into_boxed_str()) })
                    .collect::<Vec<_>>()
                    .into_boxed_slice(),
            );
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

    #[allow(dead_code)]
    pub fn event_sender(&self) -> broadcast::Sender<ServiceEvent> {
        self.event_tx.clone()
    }

    /// Launch all services (dep-ordered), then enter the reactive reconcile loop.
    pub async fn run(&mut self) -> anyhow::Result<()> {
        info!("ServiceReconciler: initial launch (dependency-ordered)");
        self.spawn_all_ordered().await;
        info!(
            count = self.services.len(),
            "ServiceReconciler: initial launch complete — entering reconcile loop"
        );
        self.reconcile_loop().await;
        Ok(())
    }

    pub fn stop_all(&mut self) {
        self.stop_requested = true;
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

    pub fn sigterm_all(&self) {
        for svc in &self.services {
            if let ServiceState::Running { pid } = svc.state {
                info!(service = svc.entry.name, pid, "sending SIGTERM");
                let _ = nix::sys::signal::kill(
                    Pid::from_raw(pid as i32),
                    nix::sys::signal::Signal::SIGTERM,
                );
            }
        }
    }

    pub fn sigkill_all(&self) {
        for svc in &self.services {
            if let ServiceState::Running { pid } = svc.state {
                warn!(service = svc.entry.name, pid, "sending SIGKILL");
                let _ = nix::sys::signal::kill(
                    Pid::from_raw(pid as i32),
                    nix::sys::signal::Signal::SIGKILL,
                );
            }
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

    /// Initial ordered launch: wait for each service's deps, then spawn.
    async fn spawn_all_ordered(&mut self) {
        for i in 0..self.services.len() {
            let name = self.services[i].entry.name;
            let service_deps = self.services[i].entry.depends_on;
            let network_deps = self.services[i].entry.network_deps;

            if !service_deps.is_empty() || !network_deps.is_empty() {
                info!(
                    service = name,
                    service_deps = ?service_deps,
                    network_deps = ?network_deps,
                    "waiting for dependencies"
                );
                self.wait_for_deps(service_deps, network_deps).await;
            }

            self.spawn_service(i).await;

            if let Some(hc) = self.services[i].entry.health_check {
                let timeout = self.services[i].entry.health_timeout;
                self.start_health_watcher(name, hc, timeout);
            }
        }
    }

    /// Block until ALL named dependencies are satisfied — indefinitely.
    ///
    /// Subscribes to `registry.health_gen` before the first check.  The `watch`
    /// channel guarantees no missed wakeups even if health changes between check
    /// and `.await`.  Zero CPU: the task is parked by the tokio scheduler until
    /// `registry.notify()` is called by any controller.
    async fn wait_for_deps(&self, service_deps: &[&'static str], network_deps: &[NetworkDep]) {
        let registered: std::collections::HashSet<&str> =
            self.services.iter().map(|s| s.entry.name).collect();

        let effective_svc: Vec<&str> = service_deps
            .iter()
            .filter(|d| {
                let present = registered.contains(*d);
                if !present {
                    info!(dep = *d, "skipping unregistered service dep (deferred/absent)");
                }
                present
            })
            .copied()
            .collect();

        if effective_svc.is_empty() && network_deps.is_empty() {
            return;
        }

        let mut gen_rx = self.registry.health_gen.subscribe();
        let start = tokio::time::Instant::now();
        let mut last_log_secs: u64 = 0;

        loop {
            // Snapshot-check all deps atomically.
            let unmet_svc = {
                let hs = self.registry.service_health.read().await;
                effective_svc
                    .iter()
                    .filter(|d| !*hs.get(*d).unwrap_or(&false))
                    .copied()
                    .collect::<Vec<_>>()
            };
            let unmet_net = self.unmet_network_deps(network_deps);

            if unmet_svc.is_empty() && unmet_net.is_empty() {
                return;
            }

            let elapsed = start.elapsed().as_secs();
            if elapsed >= last_log_secs + 30 {
                warn!(
                    waiting_secs = elapsed,
                    unmet_services = ?unmet_svc,
                    unmet_network = ?unmet_net,
                    "holding in Pending state (Talos: no force-spawn)"
                );
                last_log_secs = elapsed;
            }

            // Park until any controller calls registry.notify() — zero CPU.
            let _ = gen_rx.changed().await;
        }
    }

    /// Returns unmet network deps as debug strings, based on current registry state.
    fn unmet_network_deps(&self, network_deps: &[NetworkDep]) -> Vec<&'static str> {
        network_deps
            .iter()
            .filter_map(|dep| match dep {
                NetworkDep::LinkUp => {
                    if matches!(*self.registry.link.borrow(), LinkStatus::Up { .. }) {
                        None
                    } else {
                        Some("link-up")
                    }
                }
                NetworkDep::AddressAssigned => {
                    if matches!(*self.registry.address.borrow(), AddressStatus::Assigned { .. }) {
                        None
                    } else {
                        Some("address-assigned")
                    }
                }
                NetworkDep::Connected => {
                    if matches!(
                        *self.registry.connectivity.borrow(),
                        ConnectivityStatus::Connected
                    ) {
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
        let svc_deps_ok = svc.entry.depends_on.iter().all(|d| {
            !registered.contains(*d) || *hs.get(*d).unwrap_or(&false)
        });
        drop(hs);

        let net_deps_ok = self.unmet_network_deps(svc.entry.network_deps).is_empty();

        svc_deps_ok && net_deps_ok
    }

    /// Health-watcher task: polls `hc` every 5s, updates `registry.service_health`,
    /// and calls `registry.notify()` on any state transition.
    fn start_health_watcher(&self, name: &'static str, hc: HealthCheckKind, timeout: Duration) {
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
        });
    }

    async fn spawn_service(&mut self, idx: usize) {
        let svc = &self.services[idx];
        let name = svc.entry.name;
        let bin = svc.entry.bin_path;

        info!("spawning service={name} bin={bin}");

        let result = Command::new(bin)
            .args(svc.entry.args)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn();

        match result {
            Ok(mut child) => {
                // Stream stdout → info!, stderr → warn! via KmsgLayer → /dev/kmsg.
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
                            warn!(service = svc_name, "{}", line);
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
            }
            Err(e) => {
                let old = self.services[idx].state.clone();
                let reason = format!("spawn failed: {e}");
                error!("failed to spawn service={name} error={e}");
                self.services[idx].state = ServiceState::Failed {
                    reason: reason.clone(),
                };
                self.emit_event(name, old, ServiceState::Failed { reason });
            }
        }
    }

    // ── Reconcile loop ────────────────────────────────────────────────────────

    /// The main event-driven loop.
    ///
    /// Wakes on ANY registry state change (health, link, address, connectivity) OR
    /// on a 1s ticker (for restart timers and child reaping).  No sleep inside the
    /// loop body — all waiting is done via `tokio::select!` on watch channels.
    async fn reconcile_loop(&mut self) {
        let mut gen_rx = self.registry.health_gen.subscribe();
        let mut link_rx = self.registry.link.subscribe();
        let mut addr_rx = self.registry.address.subscribe();
        let mut conn_rx = self.registry.connectivity.subscribe();
        let mut ticker = tokio::time::interval(Duration::from_secs(1));

        loop {
            tokio::select! {
                // Wake on ANY registry state change.
                _ = gen_rx.changed() => {}
                _ = link_rx.changed() => {}
                _ = addr_rx.changed() => {}
                _ = conn_rx.changed() => {}
                // 1-second tick for restart timers and periodic reaping.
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
            self.check_maintenance_exit().await;
            self.check_dep_violations().await;
            self.handle_restarts().await;
        }
    }

    /// Detect when a RUNNING service has lost a dependency and transition it back
    /// to `Restarting`.  This is the key mechanism for graceful dep-violation recovery.
    ///
    /// Examples that trigger this:
    ///   - `katana-api` running, then `katana-trustd` health check starts failing.
    ///   - A service with `NetworkDep::AddressAssigned` running when the DHCP lease
    ///     expires and the address is cleared by the DhcpController.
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
        info!(count, "maintenance mode exited — activating deferred services");
        let _ = std::fs::remove_file("/run/katana/first-boot");
        let deferred = std::mem::take(&mut self.deferred);
        for mut svc in deferred {
            svc.state = ServiceState::Restarting {
                attempt: 0,
                next_restart_at: Utc::now(),
            };
            let name = svc.entry.name;
            let hc = svc.entry.health_check;
            let hc_timeout = svc.entry.health_timeout;
            info!(service = name, "activating deferred service");
            self.services.push(svc);
            if let Some(kind) = hc {
                self.start_health_watcher(name, kind, hc_timeout);
            }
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
                deps.iter().all(|d| !registered.contains(d) || *hs.get(*d).unwrap_or(&false))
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

    fn reap_orphans(&self) {
        loop {
            match waitpid(Pid::from_raw(-1), Some(WaitPidFlag::WNOHANG)) {
                Ok(WaitStatus::StillAlive) | Err(_) => break,
                Ok(status) => warn!(status = ?status, "reaped orphaned process"),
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
                        let next = Utc::now()
                            + chrono::Duration::from_std(delay).unwrap_or_default();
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
                    }

                    self.emit_event(name, old, self.services[i].state.clone());
                }
                Ok(None) => {}
                Err(e) => error!(service = self.services[i].entry.name, error = %e, "try_wait failed"),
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
        let entries: Vec<serde_json::Value> = self
            .services
            .iter()
            .map(|s| {
                let (state_str, pid) = match &s.state {
                    ServiceState::Pending => ("pending".into(), 0u32),
                    ServiceState::Running { pid } => ("running".into(), *pid),
                    ServiceState::Restarting { attempt, .. } => {
                        (format!("restarting(attempt={attempt})"), 0)
                    }
                    ServiceState::Stopped { .. } => ("stopped".into(), 0),
                    ServiceState::Failed { reason } => (format!("failed: {reason}"), 0),
                };
                serde_json::json!({
                    "name": s.entry.name,
                    "state": state_str,
                    "pid": pid,
                    "restart_count": s.restart_attempt,
                    "health": "unknown"
                })
            })
            .collect();

        if let Ok(json) = serde_json::to_string(&entries) {
            let _ = std::fs::write("/run/katana/service-status.json", json);
        }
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

