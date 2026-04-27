use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use nix::sys::wait::{waitpid, WaitPidFlag, WaitStatus};
use nix::unistd::Pid;
use serde::Deserialize;
use tokio::process::{Child, Command};
use tokio::sync::{broadcast, RwLock};
use tracing::{error, info, warn};

use crate::event_log::{EventKind, EventRingBuffer, ServiceHistoryEvent};
use crate::health::HealthCheckKind;
use crate::reaper;

// ── Extension services ────────────────────────────────────────────────────────

/// YAML format for extension service specs in extensions_dir.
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

/// Scan `dir` for `*.yaml` extension service specs and spawn each one.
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

// ── Types ────────────────────────────────────────────────────────────────────

/// How the supervisor should handle a service that exits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)]
pub enum RestartPolicy {
    Always,
    OnFailure,
    Never,
}

/// Static description of a supervised service.
#[derive(Debug, Clone, Copy)]
pub struct ServiceEntry {
    pub name: &'static str,
    pub bin_path: &'static str,
    pub args: &'static [&'static str],
    pub restart_policy: RestartPolicy,
    /// Names of services that must be healthy before this one is spawned.
    pub depends_on: &'static [&'static str],
    /// Optional health check polled every 5 s after the service is spawned.
    pub health_check: Option<HealthCheckKind>,
    /// Timeout passed to each individual health check attempt.
    pub health_timeout: Duration,
}

/// Runtime state of a single service.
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

/// A broadcast event emitted whenever a service changes state.
#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct ServiceEvent {
    pub name: String,
    pub old_state: ServiceState,
    pub new_state: ServiceState,
    pub timestamp: DateTime<Utc>,
}

// ── Service table ────────────────────────────────────────────────────────────

/// The ordered list of services that PID 1 supervises.
pub const SERVICE_TABLE: &[ServiceEntry] = &[
    // ntpd: NTP time sync via busybox.  Starts first for accurate timestamps.
    // OnFailure: if the busybox ntpd applet is absent (exits 127) or ntpd exits
    // cleanly after synchronising, we do not restart — avoids crash-loop noise.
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
        health_check: None,
        health_timeout: Duration::from_secs(5),
    },
    // containerd: OCI runtime for Kata/Dragonball microVMs.
    ServiceEntry {
        name: "containerd",
        bin_path: "/usr/local/bin/containerd",
        args: &[],
        restart_policy: RestartPolicy::Always,
        depends_on: &[],
        health_check: Some(HealthCheckKind::UnixSocket {
            path: "/run/containerd/containerd.sock",
        }),
        health_timeout: Duration::from_secs(5),
    },
    // katana-trustd: PKI daemon — holds the CA key in memory, issues leaf certs
    // over a Unix socket.  Must start before katana-api.
    ServiceEntry {
        name: "katana-trustd",
        bin_path: "/usr/local/bin/katana-trustd",
        args: &[],
        restart_policy: RestartPolicy::Always,
        depends_on: &[],
        health_check: Some(HealthCheckKind::UnixSocket {
            path: "/run/katana/trustd.sock",
        }),
        health_timeout: Duration::from_secs(5),
    },
    // katana-api: gRPC control plane (embeds scheduler, storage, tenant managers).
    ServiceEntry {
        name: "katana-api",
        bin_path: "/usr/local/bin/katana-api",
        args: &[],
        restart_policy: RestartPolicy::Always,
        depends_on: &["containerd", "katana-trustd"],
        health_check: Some(HealthCheckKind::Tcp {
            addr: "[::1]:50051",
        }),
        health_timeout: Duration::from_secs(5),
    },
    // katana-gateway: eBPF/XDP network gateway and L7 proxy.
    ServiceEntry {
        name: "katana-gateway",
        bin_path: "/usr/local/bin/katana-gateway",
        args: &[],
        restart_policy: RestartPolicy::Always,
        depends_on: &[],
        health_check: None,
        health_timeout: Duration::from_secs(5),
    },
];

#[allow(dead_code)]
const MAX_BACKOFF: Duration = Duration::from_secs(30);

fn backoff_duration(attempt: u32) -> Duration {
    let secs = 1u64.checked_shl(attempt.min(4)).unwrap_or(30).min(30);
    Duration::from_secs(secs)
}

// ── Per-service runtime data ─────────────────────────────────────────────────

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

// ── ServiceManager ───────────────────────────────────────────────────────────

/// Supervises all Katana services: spawns, monitors, restarts, and stops them.
pub struct ServiceManager {
    services: Vec<ManagedService>,
    /// Services deferred during maintenance mode; activated when the
    /// `/run/katana/maintenance` file is removed (operator exits maintenance).
    deferred: Vec<ManagedService>,
    event_tx: broadcast::Sender<ServiceEvent>,
    _event_rx: broadcast::Receiver<ServiceEvent>,
    reaper_rx: reaper::Receiver,
    stop_requested: bool,
    /// Shared health state updated by background health-watcher tasks.
    health_state: Arc<RwLock<HashMap<&'static str, bool>>>,
    /// Overall boot deadline — services that fail to start before this instant
    /// log an error but do not block the boot sequence.
    pub boot_deadline: Option<tokio::time::Instant>,
}

impl ServiceManager {
    /// Create a new ServiceManager.
    ///
    /// `reaper_rx` is the notification channel from the SIGCHLD handler.
    /// `maintenance_mode` — when true, only `katana-trustd` and `katana-api` are started
    ///   immediately; remaining services are deferred and spawned automatically when
    ///   `/run/katana/maintenance` is removed (e.g. after `katactl machine maintenance --exit`).
    pub fn new(reaper_rx: reaper::Receiver, maintenance_mode: bool) -> Self {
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
            health_state: Arc::new(RwLock::new(HashMap::new())),
            boot_deadline: Some(tokio::time::Instant::now() + Duration::from_secs(300)),
        }
    }

    /// Register extension services loaded from the extensions directory.
    /// Must be called before `run()`.
    pub fn add_extension_services(&mut self, specs: Vec<ExtensionServiceSpec>) {
        for spec in specs {
            let policy = match spec.restart_policy.as_str() {
                "on-failure" => RestartPolicy::OnFailure,
                "never" => RestartPolicy::Never,
                _ => RestartPolicy::Always,
            };
            // Leak strings to get 'static references (only happens at boot, bounded count).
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
                health_check: None,
                health_timeout: Duration::from_secs(5),
            };
            self.services.push(ManagedService::new(entry));
            info!(name, bin_path = bin, "extension service registered");
        }
    }

    /// Get an `Arc` clone of the event sender (to hand off to other tasks).
    #[allow(dead_code)]
    pub fn event_sender(&self) -> broadcast::Sender<ServiceEvent> {
        self.event_tx.clone()
    }

    /// Launch all services respecting dependency order, then enter the supervision loop.
    pub async fn run(&mut self) -> anyhow::Result<()> {
        info!("starting all supervised services (dependency-ordered)");
        self.spawn_all_ordered().await;
        info!(
            count = self.services.len(),
            "initial launch complete, entering supervision loop"
        );
        self.supervision_loop().await;
        Ok(())
    }

    /// Signal all services to stop (used by shutdown).
    pub fn stop_all(&mut self) {
        self.stop_requested = true;
    }

    /// Request a named service to restart (sends SIGTERM, then supervisor respawns).
    pub fn request_restart(&mut self, name: &str) {
        for svc in &mut self.services {
            if svc.entry.name == name {
                if let ServiceState::Running { pid } = svc.state {
                    info!(service = name, pid, "restart requested via control socket");
                    let _ = nix::sys::signal::kill(
                        nix::unistd::Pid::from_raw(pid as i32),
                        nix::sys::signal::Signal::SIGTERM,
                    );
                }
                return;
            }
        }
        warn!(service = name, "request_restart: service not found");
    }

    /// Request a named running service to stop (sends SIGTERM; won't restart).
    pub fn request_stop(&mut self, name: &str) {
        let mut transition: Option<(ServiceState, ServiceState, u32)> = None;
        for svc in &mut self.services {
            if svc.entry.name == name {
                if let ServiceState::Running { pid } = svc.state {
                    info!(service = name, pid, "stop requested via control socket");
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
                nix::unistd::Pid::from_raw(pid as i32),
                nix::sys::signal::Signal::SIGTERM,
            );
        } else if self.services.iter().all(|s| s.entry.name != name) {
            warn!(service = name, "request_stop: service not found");
        }
    }

    /// Request a stopped/failed service to start immediately.
    pub fn request_start(&mut self, name: &str) {
        let mut transition: Option<(ServiceState, ServiceState)> = None;
        for svc in &mut self.services {
            if svc.entry.name == name {
                if matches!(
                    svc.state,
                    ServiceState::Stopped { .. } | ServiceState::Failed { .. }
                ) {
                    info!(service = name, "start requested via control socket");
                    let old = svc.state.clone();
                    svc.state = ServiceState::Restarting {
                        attempt: 0,
                        next_restart_at: chrono::Utc::now(),
                    };
                    transition = Some((old, svc.state.clone()));
                }
                break;
            }
        }
        if let Some((old, new)) = transition {
            self.emit_event(name, old, new);
        } else if self.services.iter().all(|s| s.entry.name != name) {
            warn!(service = name, "request_start: service not found");
        }
    }

    /// Send SIGTERM to all running services.
    pub fn sigterm_all(&self) {
        for svc in &self.services {
            if let ServiceState::Running { pid } = svc.state {
                info!(service = svc.entry.name, pid, "sending SIGTERM");
                let _ = nix::sys::signal::kill(
                    nix::unistd::Pid::from_raw(pid as i32),
                    nix::sys::signal::Signal::SIGTERM,
                );
            }
        }
    }

    /// Send SIGKILL to all running services.
    pub fn sigkill_all(&self) {
        for svc in &self.services {
            if let ServiceState::Running { pid } = svc.state {
                warn!(service = svc.entry.name, pid, "sending SIGKILL");
                let _ = nix::sys::signal::kill(
                    nix::unistd::Pid::from_raw(pid as i32),
                    nix::sys::signal::Signal::SIGKILL,
                );
            }
        }
    }

    /// Returns true when all services are stopped.
    pub fn all_stopped(&self) -> bool {
        self.services.iter().all(|s| {
            matches!(
                s.state,
                ServiceState::Stopped { .. } | ServiceState::Failed { .. } | ServiceState::Pending
            )
        })
    }

    /// Poll children via try_wait and handle exits. Called externally during shutdown.
    pub fn poll_children(&mut self) {
        self.reaper_rx.try_recv();
        self.check_children();
    }

    // ── Internal ─────────────────────────────────────────────────────────────

    /// Spawn services one by one, waiting for each service's deps to become healthy first.
    async fn spawn_all_ordered(&mut self) {
        for i in 0..self.services.len() {
            let deps = self.services[i].entry.depends_on;
            let name = self.services[i].entry.name;

            // Check if the global boot deadline has passed before spawning.
            if let Some(deadline) = self.boot_deadline {
                if tokio::time::Instant::now() >= deadline {
                    error!(
                        service = name,
                        "boot deadline exceeded (5 min) — service will not be started in \
                         initial launch; supervisor will retry via restart policy"
                    );
                    continue;
                }
            }

            if !deps.is_empty() {
                info!(service = name, deps = ?deps, "waiting for dependencies to become healthy");
                self.wait_for_deps(deps).await;
            }

            self.spawn_service(i).await;

            // Start background health-watcher task if configured.
            if let Some(hc) = self.services[i].entry.health_check {
                let timeout = self.services[i].entry.health_timeout;
                self.start_health_watcher(name, hc, timeout);
            }
        }
    }

    /// Block until all named dependencies report healthy (or `timeout_secs` seconds).
    ///
    /// Only waits for deps that are registered as active services in this boot mode.
    /// Deps absent from the active service list (e.g. containerd during maintenance mode)
    /// are silently skipped so services don't stall waiting for something that won't start.
    ///
    /// If the global boot deadline is set, the effective timeout is the earlier of
    /// `timeout_secs` and the remaining time until the deadline.
    async fn wait_for_deps(&self, deps: &[&'static str]) {
        let registered: std::collections::HashSet<&str> =
            self.services.iter().map(|s| s.entry.name).collect();
        let effective: Vec<&str> = deps
            .iter()
            .filter(|d| {
                let present = registered.contains(*d);
                if !present {
                    info!(dep = *d, "skipping unregistered dependency (deferred/absent in this mode)");
                }
                present
            })
            .copied()
            .collect();

        if effective.is_empty() {
            return;
        }

        let mut timeout = Duration::from_secs(60);
        if let Some(deadline) = self.boot_deadline {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining < timeout {
                timeout = remaining;
            }
        }
        let start = tokio::time::Instant::now();

        loop {
            {
                let hs = self.health_state.read().await;
                if effective.iter().all(|d| *hs.get(d).unwrap_or(&false)) {
                    return;
                }
            }

            if start.elapsed() >= timeout {
                warn!("dependency wait timed out after 60s — spawning service anyway");
                return;
            }

            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }

    /// Spawn a background task that polls `hc` every 5 s and updates `health_state`.
    fn start_health_watcher(&self, name: &'static str, hc: HealthCheckKind, timeout: Duration) {
        let health_state = Arc::clone(&self.health_state);
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(5));
            loop {
                interval.tick().await;
                let is_healthy = hc.check(timeout).await.is_ok();
                let old = *health_state.read().await.get(name).unwrap_or(&false);
                if is_healthy != old {
                    if is_healthy {
                        info!(service = name, "health check OK");
                    } else {
                        warn!(service = name, "health check FAILED");
                    }
                }
                health_state.write().await.insert(name, is_healthy);
            }
        });
    }

    async fn spawn_service(&mut self, idx: usize) {
        let svc = &self.services[idx];
        let name = svc.entry.name;
        let bin = svc.entry.bin_path;

        info!("spawning service={name} bin={bin}");

        // Redirect service stdout+stderr to the rotating log file.
        // crate::log_rotate::open_log() tries /var/log/katana first (persistent
        // STATE partition), falls back to /run/katana (ephemeral tmpfs).
        //
        // In dev mode (katana.dev=1 on kernel cmdline) also redirect to the
        // serial console (/dev/ttyS0) so logs are visible without log access.
        let is_dev = std::fs::read_to_string("/proc/cmdline")
            .unwrap_or_default()
            .split_whitespace()
            .any(|t| t == "katana.dev=1");
        // Also redirect to serial during first-boot / operator-CA-install boot so that
        // any startup errors (e.g. PKI failures, cert not found) are visible in the
        // serial log without needing to mount the STATE partition.
        let is_first_boot = std::path::Path::new("/run/katana/first-boot").exists();
        let stdout_file = if is_dev || is_first_boot {
            std::fs::OpenOptions::new()
                .write(true)
                .open("/dev/ttyS0")
                .unwrap_or_else(|_| crate::log_rotate::open_log(name))
        } else {
            crate::log_rotate::open_log(name)
        };
        let stderr_file = match stdout_file.try_clone() {
            Ok(f) => f,
            Err(_) => crate::log_rotate::open_log(name),
        };

        let result = Command::new(bin)
            .args(svc.entry.args)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::from(stdout_file))
            .stderr(std::process::Stdio::from(stderr_file))
            .spawn();

        match result {
            Ok(child) => {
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

    async fn supervision_loop(&mut self) {
        let mut interval = tokio::time::interval(Duration::from_secs(1));

        loop {
            interval.tick().await;

            if self.stop_requested {
                info!("supervision loop exiting — stop requested");
                break;
            }

            // Drain reaper pipe notifications (non-blocking).
            self.reaper_rx.try_recv();

            // Check every tracked child via tokio's try_wait (calls waitpid(specific_pid)).
            self.check_children();

            // Reap orphaned zombies reparented to PID 1 (processes not tracked by us).
            // Must run AFTER check_children() to minimize the race window.
            self.reap_orphans();

            // Drain any start/stop/restart commands written by the control socket.
            self.drain_control_cmds();

            // If maintenance mode was exited (flag file removed), move deferred
            // services into the active list so handle_restarts() spawns them.
            self.check_maintenance_exit().await;

            // Handle pending restarts.
            self.handle_restarts().await;
        }
    }

    /// Detect when the operator has exited maintenance mode and activate deferred services.
    async fn check_maintenance_exit(&mut self) {
        if self.deferred.is_empty() {
            return;
        }
        if std::path::Path::new("/run/katana/maintenance").exists() {
            return;
        }
        // Maintenance flag removed — promote deferred services to active list.
        let count = self.deferred.len();
        info!(
            count,
            "maintenance mode exited — activating deferred services"
        );
        // Remove the first-boot marker so subsequent reboots skip auto-maintenance.
        let _ = std::fs::remove_file("/run/katana/first-boot");
        let deferred = std::mem::take(&mut self.deferred);
        for mut svc in deferred {
            // Set to Pending so handle_restarts() picks it up immediately.
            svc.state = ServiceState::Pending;
            info!(service = svc.entry.name, "activating deferred service");
            self.services.push(svc);
        }
    }

    /// Reap zombie children that were reparented to PID 1 but are not tracked services.
    fn reap_orphans(&self) {
        loop {
            match waitpid(Pid::from_raw(-1), Some(WaitPidFlag::WNOHANG)) {
                Ok(WaitStatus::StillAlive) | Err(_) => break,
                Ok(status) => {
                    warn!(status = ?status, "reaped orphaned process");
                }
            }
        }
    }

    fn check_children(&mut self) {
        for i in 0..self.services.len() {
            let svc = &mut self.services[i];

            // Only check Running services that have a child handle.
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
                    }

                    self.emit_event(name, old, self.services[i].state.clone());
                }
                Ok(None) => { /* still running */ }
                Err(e) => {
                    error!(service = svc.entry.name, error = %e, "try_wait failed");
                }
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

            if ready {
                let svc_name = self.services[i].entry.name;
                let svc_attempt = self.services[i].restart_attempt;
                info!("restarting service={svc_name} attempt={svc_attempt}");
                self.spawn_service(i).await;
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
        // Also persist current status snapshot so the control socket can read it.
        self.write_status_snapshot();
    }

    /// Write current service states to /run/katana/service-status.json.
    /// Called after every state transition so the control socket sees live data.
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
                let restart_count = match &s.state {
                    ServiceState::Restarting { attempt, .. } => *attempt,
                    _ => 0,
                };
                serde_json::json!({
                    "name": s.entry.name,
                    "state": state_str,
                    "pid": pid,
                    "restart_count": restart_count,
                    "health": "unknown"
                })
            })
            .collect();

        if let Ok(json) = serde_json::to_string(&entries) {
            let _ = std::fs::write("/run/katana/service-status.json", json);
        }
    }

    /// Drain and execute any pending control commands written by the control socket.
    ///
    /// Each command is a file `/run/katana/service-ctl/<cmd>/<service-name>`.
    /// The file is removed after execution to acknowledge the command.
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
