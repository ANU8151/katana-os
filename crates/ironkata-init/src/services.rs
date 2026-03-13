use std::time::Duration;

use chrono::{DateTime, Utc};
use nix::sys::wait::{waitpid, WaitPidFlag, WaitStatus};
use nix::unistd::Pid;
use tokio::process::{Child, Command};
use tokio::sync::broadcast;
use tracing::{error, info, warn};

use crate::reaper;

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
#[derive(Debug, Clone)]
pub struct ServiceEntry {
    pub name: &'static str,
    pub bin_path: &'static str,
    pub args: &'static [&'static str],
    pub restart_policy: RestartPolicy,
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
pub struct ServiceEvent {
    pub name: String,
    pub old_state: ServiceState,
    pub new_state: ServiceState,
    pub timestamp: DateTime<Utc>,
}

// ── Service table ────────────────────────────────────────────────────────────

/// The ordered list of services that PID 1 supervises.
pub const SERVICE_TABLE: &[ServiceEntry] = &[
    // containerd: OCI runtime for Kata/Dragonball microVMs.
    ServiceEntry {
        name: "containerd",
        bin_path: "/usr/local/bin/containerd",
        args: &[],
        restart_policy: RestartPolicy::Always,
    },
    // ironkata-api: gRPC control plane (embeds scheduler, storage, tenant managers).
    ServiceEntry {
        name: "ironkata-api",
        bin_path: "/usr/local/bin/ironkata-api",
        args: &[],
        restart_policy: RestartPolicy::Always,
    },
    // ironkata-gateway: eBPF/XDP network gateway and L7 proxy.
    ServiceEntry {
        name: "ironkata-gateway",
        bin_path: "/usr/local/bin/ironkata-gateway",
        args: &[],
        restart_policy: RestartPolicy::Always,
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
}

impl ManagedService {
    fn new(entry: ServiceEntry) -> Self {
        Self {
            entry,
            state: ServiceState::Pending,
            child: None,
            restart_attempt: 0,
        }
    }
}

// ── ServiceManager ───────────────────────────────────────────────────────────

/// Supervises all IronKata services: spawns, monitors, restarts, and stops them.
pub struct ServiceManager {
    services: Vec<ManagedService>,
    event_tx: broadcast::Sender<ServiceEvent>,
    _event_rx: broadcast::Receiver<ServiceEvent>,
    reaper_rx: reaper::Receiver,
    stop_requested: bool,
}

impl ServiceManager {
    /// Create a new ServiceManager with the built-in service table.
    ///
    /// `reaper_rx` is the notification channel from the SIGCHLD handler.
    pub fn new(reaper_rx: reaper::Receiver) -> Self {
        let (event_tx, _event_rx) = broadcast::channel::<ServiceEvent>(256);
        let services = SERVICE_TABLE
            .iter()
            .cloned()
            .map(ManagedService::new)
            .collect();

        Self {
            services,
            event_tx,
            _event_rx,
            reaper_rx,
            stop_requested: false,
        }
    }

    /// Subscribe to service state-change events (used by the TUI dashboard).
    pub fn subscribe(&self) -> broadcast::Receiver<ServiceEvent> {
        self.event_tx.subscribe()
    }

    /// Get an `Arc` clone of the event sender (to hand off to other tasks).
    #[allow(dead_code)]
    pub fn event_sender(&self) -> broadcast::Sender<ServiceEvent> {
        self.event_tx.clone()
    }

    /// Get a snapshot of all service states (name, state).
    pub fn snapshot(&self) -> Vec<(String, ServiceState)> {
        self.services
            .iter()
            .map(|s| (s.entry.name.to_string(), s.state.clone()))
            .collect()
    }

    /// Launch all services in order, then enter the supervision loop.
    pub async fn run(&mut self) -> anyhow::Result<()> {
        info!("starting all supervised services");

        for i in 0..self.services.len() {
            self.spawn_service(i).await;
        }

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

    async fn spawn_service(&mut self, idx: usize) {
        let svc = &self.services[idx];
        let name = svc.entry.name;
        let bin = svc.entry.bin_path;

        info!(service = name, bin, "spawning");

        let result = Command::new(bin)
            .args(svc.entry.args)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::inherit())
            .stderr(std::process::Stdio::inherit())
            .spawn();

        match result {
            Ok(child) => {
                let pid = child.id().unwrap_or(0);
                let old = self.services[idx].state.clone();
                self.services[idx].child = Some(child);
                self.services[idx].state = ServiceState::Running { pid };
                self.services[idx].restart_attempt = 0;
                self.emit_event(name, old, self.services[idx].state.clone());
                info!(service = name, pid, "running");
            }
            Err(e) => {
                let old = self.services[idx].state.clone();
                let reason = format!("spawn failed: {e}");
                error!(service = name, error = %e, "failed to spawn");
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

            // Handle pending restarts.
            self.handle_restarts().await;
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

                    info!(service = name, exit_code = ?code, "service exited");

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
                        svc.state = ServiceState::Restarting {
                            attempt: svc.restart_attempt,
                            next_restart_at: next,
                        };
                        warn!(
                            service = name,
                            attempt = svc.restart_attempt,
                            delay_secs = delay.as_secs(),
                            "scheduling restart"
                        );
                    } else {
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
                info!(
                    service = self.services[i].entry.name,
                    attempt = self.services[i].restart_attempt,
                    "restarting service"
                );
                self.spawn_service(i).await;
            }
        }
    }

    fn emit_event(&self, name: &str, old_state: ServiceState, new_state: ServiceState) {
        let event = ServiceEvent {
            name: name.to_string(),
            old_state,
            new_state,
            timestamp: Utc::now(),
        };
        // Ignore send errors — no receivers is fine during early boot.
        let _ = self.event_tx.send(event);
    }
}
