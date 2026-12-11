//! ServiceController decision layer.
//!
//! The current PID1 still drives the reconcile loop from `ServiceReconciler`,
//! but process handles, health watcher handles, restart/backoff policy, and
//! service process construction are centralized here so service supervision can
//! move behind a typed reconcile queue without changing service semantics.

use std::collections::HashSet;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use nix::unistd::Pid;
use std::process::ExitStatus;
use tokio::io::AsyncBufReadExt;
use tokio::process::{Child, Command};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tracing::{error, info, warn};

use crate::event_log::{EventKind, EventRingBuffer, ServiceHistoryEvent};
use crate::health::HealthCheckKind;
use crate::registry::Registry;
use crate::resources::{self, MachineResource, ResourceDependency, ResourceKind, ResourcePhase};
use crate::services::{NetworkDep, RestartPolicy, ServiceEntry, ServiceState};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ExitDecision {
    Restart { delay: Duration },
    Stop,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum DependencyDecision {
    KeepAlive,
    Restart {
        next_state: ServiceState,
        delay: Duration,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ServiceSignal {
    Terminate,
    Kill,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum ControlDecision {
    Noop,
    Transition {
        next_state: ServiceState,
        signal: Option<ServiceSignal>,
        abort_health: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RestartDecision {
    NotRestarting,
    WaitingForTimer,
    WaitingForDependencies,
    Spawn,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ReconcileAction {
    None,
    WaitForTimer,
    WaitForDependencies,
    Spawn,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ServiceQueuedAction {
    Start { index: usize },
}

#[derive(Debug, Clone)]
pub(super) struct ServiceStateTransition {
    pub name: &'static str,
    pub old_state: ServiceState,
    pub new_state: ServiceState,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum ServiceExitKind {
    Restart { attempt: u32, delay: Duration },
    Stop { exit_code: Option<i32> },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ServiceExitTransition {
    pub exit_code: Option<i32>,
    pub next_state: ServiceState,
    pub restart_attempt: u32,
    pub kind: ServiceExitKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum DependencyViolationOutcome {
    KeepAlive,
    Restarting { next_state: ServiceState },
}

#[derive(Debug, Clone)]
pub(super) struct ReconcileRequest {
    pub state: ServiceState,
    pub deps_healthy: bool,
    pub now: DateTime<Utc>,
}

#[derive(Debug, Clone, Copy)]
pub(super) struct ServiceSpawnPlan {
    pub name: &'static str,
    pub bin_path: &'static str,
    pub args: &'static [&'static str],
    pub prepare_containerd_config: bool,
}

#[derive(Debug, Clone, Copy)]
pub(super) struct HealthWatchPlan {
    pub name: &'static str,
    pub check: HealthCheckKind,
    pub timeout: Duration,
}

#[derive(Debug)]
pub(super) struct SpawnedService {
    pub child: Child,
    pub pid: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum ServiceStartOutcome {
    Started { pid: u32 },
    Disabled,
    SkippedMissingBinary { bin_path: &'static str },
}

#[derive(Debug)]
pub(super) enum ServiceStartError {
    PrepareConfig(std::io::Error),
    Spawn(std::io::Error),
}

impl std::fmt::Display for ServiceStartError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::PrepareConfig(error) => write!(f, "service config failed: {error}"),
            Self::Spawn(error) => write!(f, "spawn failed: {error}"),
        }
    }
}

impl std::error::Error for ServiceStartError {}

#[derive(Debug, Default)]
pub(super) struct ServiceRuntime {
    child: Option<Child>,
    health_handle: Option<JoinHandle<()>>,
}

impl ServiceRuntime {
    fn adopt_child(&mut self, child: Child) -> u32 {
        let pid = child.id().unwrap_or(0);
        self.child = Some(child);
        pid
    }

    fn install_spawned(&mut self, spawned: SpawnedService) -> u32 {
        let pid = spawned.pid;
        self.child = Some(spawned.child);
        pid
    }

    pub(super) fn has_health_watcher(&self) -> bool {
        self.health_handle.is_some()
    }

    fn install_health_watcher(&mut self, handle: JoinHandle<()>) {
        self.health_handle = Some(handle);
    }

    /// Cancel any running health-watcher task and clear its slot.
    fn abort_health(&mut self) {
        if let Some(handle) = self.health_handle.take() {
            handle.abort();
        }
    }

    fn try_wait(&mut self) -> std::io::Result<Option<ExitStatus>> {
        let Some(child) = self.child.as_mut() else {
            return Ok(None);
        };

        match child.try_wait()? {
            Some(status) => {
                self.child = None;
                Ok(Some(status))
            }
            None => Ok(None),
        }
    }
}

impl Drop for ServiceRuntime {
    fn drop(&mut self) {
        self.abort_health();
    }
}

pub(super) struct ServiceInstance {
    pub entry: ServiceEntry,
    pub state: ServiceState,
    pub restart_attempt: u32,
    pub event_log: EventRingBuffer,
    pub runtime: ServiceRuntime,
}

impl ServiceInstance {
    pub(super) fn new(entry: ServiceEntry) -> Self {
        Self {
            entry,
            state: ServiceState::Pending,
            restart_attempt: 0,
            event_log: EventRingBuffer::new(),
            runtime: ServiceRuntime::default(),
        }
    }
}

#[derive(Debug, Default)]
pub(super) struct ServiceController;

#[derive(Default)]
pub(super) struct ServiceControllerRunner {
    queue_tx: Option<mpsc::Sender<ServiceQueuedAction>>,
    queued_starts: HashSet<usize>,
    queue_rx: Option<mpsc::Receiver<ServiceQueuedAction>>,
    pub(super) services: Vec<ServiceInstance>,
    pub(super) deferred: Vec<ServiceInstance>,
}

impl ServiceControllerRunner {
    pub(super) fn new(services: Vec<ServiceInstance>, deferred: Vec<ServiceInstance>) -> Self {
        let (queue_tx, queue_rx) = mpsc::channel(256);
        Self {
            queue_tx: Some(queue_tx),
            queued_starts: HashSet::new(),
            queue_rx: Some(queue_rx),
            services,
            deferred,
        }
    }

    pub(super) fn reconcile(&self, request: ReconcileRequest) -> ReconcileAction {
        ServiceController::reconcile_action(&request.state, request.deps_healthy, request.now)
    }

    pub(super) fn enqueue_start(&mut self, index: usize) {
        if !self.queued_starts.insert(index) {
            return;
        }
        let Some(tx) = self.queue_tx.as_ref() else {
            self.queued_starts.remove(&index);
            warn!(index, "ServiceControllerRunner queue sender is unavailable");
            return;
        };
        if let Err(error) = tx.try_send(ServiceQueuedAction::Start { index }) {
            self.queued_starts.remove(&index);
            warn!(index, %error, "ServiceControllerRunner failed to enqueue service action");
        }
    }

    pub(super) fn take_queue_receiver(&mut self) -> Option<mpsc::Receiver<ServiceQueuedAction>> {
        self.queue_rx.take()
    }

    fn transition(
        name: &'static str,
        old_state: ServiceState,
        new_state: ServiceState,
    ) -> ServiceStateTransition {
        ServiceStateTransition {
            name,
            old_state,
            new_state,
        }
    }

    pub(super) fn ensure_health_watcher_for(&mut self, index: usize, registry: Arc<Registry>) {
        let Some(service) = self.services.get_mut(index) else {
            return;
        };
        let Some(plan) = ServiceController::health_watch_plan(service.entry) else {
            return;
        };
        Self::ensure_health_watcher(&mut service.runtime, plan, registry);
    }

    /// Queue all currently-pending services whose dependencies are satisfied.
    ///
    /// This keeps service readiness policy in the controller runner; the PID1
    /// reconciler only decides when the runner gets a reconcile tick.
    pub(super) async fn enqueue_ready_pending(&mut self, registry: Arc<Registry>) {
        for i in 0..self.services.len() {
            if matches!(self.services[i].state, ServiceState::Running { .. }) {
                self.ensure_health_watcher_for(i, Arc::clone(&registry));
                continue;
            }
            if !matches!(self.services[i].state, ServiceState::Pending) {
                continue;
            }
            if !self.check_service_deps(i, Arc::clone(&registry)).await {
                info!(
                    service = self.services[i].entry.name,
                    service_deps = ?self.services[i].entry.depends_on,
                    network_deps = ?self.services[i].entry.network_deps,
                    "holding pending service until dependencies are healthy"
                );
                continue;
            }

            self.enqueue_start(i);
            self.ensure_health_watcher_for(i, Arc::clone(&registry));
        }
    }

    pub(super) async fn handle_queued_action(
        &mut self,
        action: ServiceQueuedAction,
        registry: Arc<Registry>,
    ) -> Option<ServiceStateTransition> {
        match action {
            ServiceQueuedAction::Start { index } if index < self.services.len() => {
                self.queued_starts.remove(&index);
                self.start_service(index, registry).await
            }
            ServiceQueuedAction::Start { index } => {
                self.queued_starts.remove(&index);
                warn!(index, "ServiceControllerRunner dropped stale queued action");
                None
            }
        }
    }

    async fn start_service(
        &mut self,
        index: usize,
        registry: Arc<Registry>,
    ) -> Option<ServiceStateTransition> {
        let service = self.services.get_mut(index)?;
        let entry = service.entry;
        let name = entry.name;

        match Self::start_entry(&mut service.runtime, entry).await {
            Ok(ServiceStartOutcome::Disabled) => {
                let old = service.state.clone();
                service.state = ServiceState::Disabled;
                info!(service = name, "service disabled by MachineConfig");
                Some(Self::transition(name, old, service.state.clone()))
            }
            Ok(ServiceStartOutcome::SkippedMissingBinary { bin_path }) => {
                let old = service.state.clone();
                service.state = ServiceState::Stopped { exit_code: None };
                Self::abort_health(&mut service.runtime);
                registry.service_health.write().await.insert(name, true);
                registry.notify();
                warn!(
                    service = name,
                    bin_path,
                    "optional service binary not found on disk — skipping (not bundled in this image)"
                );
                Some(Self::transition(name, old, service.state.clone()))
            }
            Ok(ServiceStartOutcome::Started { pid }) => {
                let old = service.state.clone();
                service.state = ServiceState::Running { pid };
                service.restart_attempt = 0;
                service
                    .event_log
                    .push(ServiceHistoryEvent::new(EventKind::Started));
                info!("running service={name} pid={pid}");
                self.ensure_health_watcher_for(index, registry);
                Some(Self::transition(name, old, ServiceState::Running { pid }))
            }
            Err(error) => {
                let old = service.state.clone();
                let reason = error.to_string();
                match &error {
                    ServiceStartError::PrepareConfig(inner) => {
                        error!(service = name, error = %inner, "failed to prepare service config");
                    }
                    ServiceStartError::Spawn(inner) => {
                        error!(service = name, error = %inner, "failed to spawn service");
                    }
                }
                service.state = ServiceState::Failed {
                    reason: reason.clone(),
                };
                Self::abort_health(&mut service.runtime);
                Some(Self::transition(name, old, ServiceState::Failed { reason }))
            }
        }
    }

    pub(super) async fn handle_restarts(&mut self, registry: Arc<Registry>) {
        let now = Utc::now();

        for i in 0..self.services.len() {
            let name = self.services[i].entry.name;
            let attempt = self.services[i].restart_attempt;
            let deps_healthy = self.check_service_deps(i, Arc::clone(&registry)).await;
            let request = ReconcileRequest {
                state: self.services[i].state.clone(),
                deps_healthy,
                now,
            };
            match self.reconcile(request) {
                ReconcileAction::Spawn => {}
                ReconcileAction::WaitForDependencies => {
                    warn!(
                        service = name,
                        "deferring restart — dependencies not yet healthy"
                    );
                    continue;
                }
                ReconcileAction::None | ReconcileAction::WaitForTimer => continue,
            }

            info!("restarting service={name} attempt={attempt}");
            self.enqueue_start(i);
        }
    }

    pub(super) async fn check_dependency_violations(
        &mut self,
        registry: Arc<Registry>,
    ) -> Vec<ServiceStateTransition> {
        let now = Utc::now();
        let mut violations: Vec<(usize, Vec<String>)> = Vec::new();

        for i in 0..self.services.len() {
            if !matches!(self.services[i].state, ServiceState::Running { .. }) {
                continue;
            }
            if self.check_service_deps(i, Arc::clone(&registry)).await {
                continue;
            }

            let mut unmet = Vec::new();
            {
                let hs = registry.service_health.read().await;
                let registered = self.registered_services();
                for dep in self.services[i].entry.depends_on {
                    if registered.contains(dep) && !*hs.get(*dep).unwrap_or(&false) {
                        unmet.push(format!("service:{dep}"));
                    }
                }
            }
            for dep in Self::unmet_network_deps(self.services[i].entry.network_deps) {
                unmet.push(format!("network:{dep}"));
            }
            violations.push((i, unmet));
        }

        let mut transitions = Vec::new();
        for (i, unmet) in violations {
            let Some(service) = self.services.get_mut(i) else {
                continue;
            };
            let name = service.entry.name;
            let pid = match service.state {
                ServiceState::Running { pid } => pid,
                _ => continue,
            };
            let outcome = Self::handle_dependency_violation(
                &mut service.runtime,
                service.entry,
                &service.state,
                service.restart_attempt,
                &unmet,
                now,
            );
            let DependencyViolationOutcome::Restarting { next_state } = outcome else {
                warn!(
                    service = name,
                    pid,
                    unmet = ?unmet,
                    "ServiceController: dependency changed; keeping service alive"
                );
                continue;
            };

            warn!(
                service = name,
                pid,
                unmet = ?unmet,
                "ServiceControllerRunner: dependency violated — terminating service"
            );
            let old = service.state.clone();
            service.state = next_state;
            transitions.push(Self::transition(name, old, service.state.clone()));
        }

        transitions
    }

    pub(super) fn check_children(&mut self, stop_requested: bool) -> Vec<ServiceStateTransition> {
        let mut transitions = Vec::new();
        for service in &mut self.services {
            match Self::poll_exit_transition(
                &mut service.runtime,
                service.entry,
                &service.state,
                service.restart_attempt,
                stop_requested,
            ) {
                Ok(Some(transition)) => {
                    let old = service.state.clone();
                    let name = service.entry.name;
                    info!(
                        "service exited service={name} exit_code={:?}",
                        transition.exit_code
                    );

                    match &transition.kind {
                        ServiceExitKind::Restart { attempt, delay } => {
                            service.event_log.push(ServiceHistoryEvent::new(
                                EventKind::Restarted { attempt: *attempt },
                            ));
                            service.restart_attempt = transition.restart_attempt;
                            warn!(
                                "scheduling restart service={name} attempt={} delay_secs={}",
                                attempt,
                                delay.as_secs(),
                            );
                        }
                        ServiceExitKind::Stop { exit_code } => {
                            service
                                .event_log
                                .push(ServiceHistoryEvent::new(EventKind::Stopped {
                                    exit_code: *exit_code,
                                }));
                            Self::abort_health(&mut service.runtime);
                        }
                    }
                    service.state = transition.next_state;
                    transitions.push(Self::transition(name, old, service.state.clone()));
                }
                Ok(None) => {}
                Err(error) => {
                    error!(service = service.entry.name, %error, "try_wait failed");
                }
            }
        }
        transitions
    }

    pub(super) fn activate_deferred_if_ready(&mut self, registry: Arc<Registry>) -> usize {
        if self.deferred.is_empty() {
            return 0;
        }
        if std::path::Path::new("/run/katana/maintenance").exists() {
            return 0;
        }

        let count = self.deferred.len();
        info!(
            count,
            "maintenance mode exited — activating deferred services"
        );
        let _ = std::fs::remove_file("/run/katana/first-boot");
        let deferred = std::mem::take(&mut self.deferred);
        for mut service in deferred {
            service.state = ServiceState::Restarting {
                attempt: 0,
                next_restart_at: Utc::now(),
            };
            let name = service.entry.name;
            info!(service = name, "activating deferred service");
            self.services.push(service);
            let new_idx = self.services.len() - 1;
            self.ensure_health_watcher_for(new_idx, Arc::clone(&registry));
        }
        count
    }

    pub(super) fn all_stopped(&self) -> bool {
        self.services.iter().all(|service| {
            matches!(
                service.state,
                ServiceState::Stopped { .. } | ServiceState::Failed { .. } | ServiceState::Pending
            )
        })
    }

    fn registered_services(&self) -> std::collections::HashSet<&'static str> {
        self.services
            .iter()
            .map(|service| service.entry.name)
            .collect()
    }

    fn unmet_network_deps(network_deps: &[NetworkDep]) -> Vec<&'static str> {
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

    async fn check_service_deps(&self, index: usize, registry: Arc<Registry>) -> bool {
        let Some(service) = self.services.get(index) else {
            return false;
        };
        let registered = self.registered_services();
        let hs = registry.service_health.read().await;
        let service_deps_ok = service
            .entry
            .depends_on
            .iter()
            .all(|dep| !registered.contains(*dep) || *hs.get(*dep).unwrap_or(&false));
        drop(hs);

        let network_deps_ok = Self::unmet_network_deps(service.entry.network_deps).is_empty();
        service_deps_ok && network_deps_ok
    }

    pub(super) fn spawn_process(plan: ServiceSpawnPlan) -> std::io::Result<SpawnedService> {
        info!(
            service = plan.name,
            bin_path = plan.bin_path,
            "spawning service process"
        );

        let mut command = Command::new(plan.bin_path);
        if plan.name == "containerd" {
            command.env(
                "KATA_CONF_FILE",
                "/etc/kata-containers/runtime-rs/configuration.toml",
            );
        }
        let mut child = command
            .args(plan.args)
            .env("PATH", "/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;

        attach_output_pipes(plan.name, &mut child);
        let pid = child.id().unwrap_or(0);
        Ok(SpawnedService { child, pid })
    }

    pub(super) fn adopt_child(
        runtime: &mut ServiceRuntime,
        name: &'static str,
        mut child: Child,
    ) -> u32 {
        attach_output_pipes(name, &mut child);
        runtime.adopt_child(child)
    }

    pub(super) fn start_process(
        runtime: &mut ServiceRuntime,
        plan: ServiceSpawnPlan,
    ) -> std::io::Result<u32> {
        let spawned = Self::spawn_process(plan)?;
        Ok(runtime.install_spawned(spawned))
    }

    pub(super) async fn start_entry(
        runtime: &mut ServiceRuntime,
        entry: ServiceEntry,
    ) -> Result<ServiceStartOutcome, ServiceStartError> {
        if entry.name == "ntpd" {
            let config = katana_common::machine_config::load_canonical_machine_config_or_default()
                .map_err(|error| ServiceStartError::PrepareConfig(std::io::Error::other(error)))?;
            let config = render_ntpd_config(&config.config.machine.time)
                .map_err(ServiceStartError::PrepareConfig)?;
            let Some(config) = config else {
                return Ok(ServiceStartOutcome::Disabled);
            };
            tokio::fs::write("/run/katana/ntpd.conf", config)
                .await
                .map_err(ServiceStartError::PrepareConfig)?;
        }

        let plan = ServiceController::spawn_plan(entry);
        let exists = tokio::fs::try_exists(plan.bin_path)
            .await
            .map_err(ServiceStartError::Spawn)?;
        if !exists {
            return Ok(ServiceStartOutcome::SkippedMissingBinary {
                bin_path: plan.bin_path,
            });
        }

        if plan.prepare_containerd_config {
            ensure_containerd_config()
                .await
                .map_err(ServiceStartError::PrepareConfig)?;
        }

        let pid = Self::start_process(runtime, plan).map_err(ServiceStartError::Spawn)?;
        Ok(ServiceStartOutcome::Started { pid })
    }

    pub(super) fn poll_exit(runtime: &mut ServiceRuntime) -> std::io::Result<Option<ExitStatus>> {
        runtime.try_wait()
    }

    pub(super) fn poll_exit_transition(
        runtime: &mut ServiceRuntime,
        entry: ServiceEntry,
        state: &ServiceState,
        restart_attempt: u32,
        stop_requested: bool,
    ) -> std::io::Result<Option<ServiceExitTransition>> {
        if !matches!(state, ServiceState::Running { .. }) {
            return Ok(None);
        }

        let Some(status) = Self::poll_exit(runtime)? else {
            return Ok(None);
        };
        let exit_code = status.code();
        let next_attempt = restart_attempt + 1;
        let transition = match ServiceController::exit_decision(
            entry.restart_policy,
            exit_code,
            stop_requested,
            next_attempt,
        ) {
            ExitDecision::Restart { delay } => {
                let next_state = ServiceState::Restarting {
                    attempt: next_attempt,
                    next_restart_at: Utc::now()
                        + chrono::Duration::from_std(delay).unwrap_or_default(),
                };
                ServiceExitTransition {
                    exit_code,
                    next_state,
                    restart_attempt: next_attempt,
                    kind: ServiceExitKind::Restart {
                        attempt: next_attempt,
                        delay,
                    },
                }
            }
            ExitDecision::Stop => ServiceExitTransition {
                exit_code,
                next_state: ServiceState::Stopped { exit_code },
                restart_attempt,
                kind: ServiceExitKind::Stop { exit_code },
            },
        };
        Ok(Some(transition))
    }

    pub(super) fn handle_dependency_violation(
        runtime: &mut ServiceRuntime,
        entry: ServiceEntry,
        state: &ServiceState,
        restart_attempt: u32,
        unmet: &[String],
        now: DateTime<Utc>,
    ) -> DependencyViolationOutcome {
        let ServiceState::Running { pid } = state else {
            return DependencyViolationOutcome::KeepAlive;
        };

        match ServiceController::dependency_decision(entry, unmet, restart_attempt, now) {
            DependencyDecision::KeepAlive => DependencyViolationOutcome::KeepAlive,
            DependencyDecision::Restart { next_state, .. } => {
                let _ = Self::send_signal(*pid, ServiceSignal::Terminate);
                runtime.abort_health();
                DependencyViolationOutcome::Restarting { next_state }
            }
        }
    }

    pub(super) fn abort_health(runtime: &mut ServiceRuntime) {
        runtime.abort_health();
    }

    pub(super) fn spawn_health_watcher(
        plan: HealthWatchPlan,
        registry: Arc<Registry>,
    ) -> JoinHandle<()> {
        let health = Arc::clone(&registry.service_health);
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(5));
            loop {
                interval.tick().await;
                let is_healthy = plan.check.check(plan.timeout).await.is_ok();
                let old = *health.read().await.get(plan.name).unwrap_or(&false);
                health.write().await.insert(plan.name, is_healthy);
                if is_healthy != old {
                    if is_healthy {
                        info!("service {} health check OK", plan.name);
                    } else {
                        warn!(service = plan.name, "health check FAILED");
                    }
                    registry.notify();
                }
            }
        })
    }

    pub(super) fn ensure_health_watcher(
        runtime: &mut ServiceRuntime,
        plan: HealthWatchPlan,
        registry: Arc<Registry>,
    ) {
        if runtime.has_health_watcher() {
            return;
        }
        let handle = Self::spawn_health_watcher(plan, registry);
        runtime.install_health_watcher(handle);
    }

    pub(super) fn send_signal(pid: u32, signal: ServiceSignal) -> nix::Result<()> {
        let signal = match signal {
            ServiceSignal::Terminate => nix::sys::signal::Signal::SIGTERM,
            ServiceSignal::Kill => nix::sys::signal::Signal::SIGKILL,
        };
        nix::sys::signal::kill(Pid::from_raw(pid as i32), signal)
    }
}

impl ServiceController {
    pub(super) fn exit_decision(
        restart_policy: RestartPolicy,
        exit_code: Option<i32>,
        stop_requested: bool,
        next_attempt: u32,
    ) -> ExitDecision {
        let should_restart = match restart_policy {
            RestartPolicy::Always => !stop_requested,
            RestartPolicy::OnFailure => exit_code != Some(0) && !stop_requested,
            RestartPolicy::Never => false,
        };

        if should_restart {
            ExitDecision::Restart {
                delay: restart_backoff(next_attempt),
            }
        } else {
            ExitDecision::Stop
        }
    }

    pub(super) fn dependency_decision(
        entry: ServiceEntry,
        unmet: &[String],
        restart_attempt: u32,
        now: DateTime<Utc>,
    ) -> DependencyDecision {
        if is_tls_hot_reload_service(entry.name)
            && unmet.iter().any(|dep| dep.starts_with("network:"))
        {
            return DependencyDecision::KeepAlive;
        }

        let delay = restart_backoff(restart_attempt);
        DependencyDecision::Restart {
            next_state: ServiceState::Restarting {
                attempt: restart_attempt,
                next_restart_at: now + chrono::Duration::from_std(delay).unwrap_or_default(),
            },
            delay,
        }
    }

    pub(super) fn restart_request(state: &ServiceState) -> ControlDecision {
        if matches!(state, ServiceState::Running { .. }) {
            return ControlDecision::Transition {
                next_state: state.clone(),
                signal: Some(ServiceSignal::Terminate),
                abort_health: false,
            };
        }
        ControlDecision::Noop
    }

    pub(super) fn stop_request(state: &ServiceState) -> ControlDecision {
        if matches!(state, ServiceState::Running { .. }) {
            return ControlDecision::Transition {
                next_state: ServiceState::Stopped { exit_code: None },
                signal: Some(ServiceSignal::Terminate),
                abort_health: true,
            };
        }
        ControlDecision::Noop
    }

    pub(super) fn start_request(state: &ServiceState, now: DateTime<Utc>) -> ControlDecision {
        if matches!(
            state,
            ServiceState::Stopped { .. } | ServiceState::Failed { .. } | ServiceState::Disabled
        ) {
            return ControlDecision::Transition {
                next_state: ServiceState::Restarting {
                    attempt: 0,
                    next_restart_at: now,
                },
                signal: None,
                abort_health: false,
            };
        }
        ControlDecision::Noop
    }

    pub(super) fn restart_decision(
        state: &ServiceState,
        deps_healthy: bool,
        now: DateTime<Utc>,
    ) -> RestartDecision {
        let ServiceState::Restarting {
            next_restart_at, ..
        } = state
        else {
            return RestartDecision::NotRestarting;
        };

        if *next_restart_at > now {
            return RestartDecision::WaitingForTimer;
        }
        if !deps_healthy {
            return RestartDecision::WaitingForDependencies;
        }
        RestartDecision::Spawn
    }

    pub(super) fn reconcile_action(
        state: &ServiceState,
        deps_healthy: bool,
        now: DateTime<Utc>,
    ) -> ReconcileAction {
        Self::reconcile(ReconcileRequest {
            state: state.clone(),
            deps_healthy,
            now,
        })
    }

    pub(super) fn reconcile(request: ReconcileRequest) -> ReconcileAction {
        match Self::restart_decision(&request.state, request.deps_healthy, request.now) {
            RestartDecision::NotRestarting => ReconcileAction::None,
            RestartDecision::WaitingForTimer => ReconcileAction::WaitForTimer,
            RestartDecision::WaitingForDependencies => ReconcileAction::WaitForDependencies,
            RestartDecision::Spawn => ReconcileAction::Spawn,
        }
    }

    pub(super) fn spawn_plan(entry: ServiceEntry) -> ServiceSpawnPlan {
        ServiceSpawnPlan {
            name: entry.name,
            bin_path: entry.bin_path,
            args: entry.args,
            prepare_containerd_config: entry.name == "containerd",
        }
    }

    pub(super) fn health_watch_plan(entry: ServiceEntry) -> Option<HealthWatchPlan> {
        entry.health_check.map(|check| HealthWatchPlan {
            name: entry.name,
            check,
            timeout: entry.health_timeout,
        })
    }

    pub(super) fn resource(
        entry: ServiceEntry,
        state: &ServiceState,
        restart_count: u32,
    ) -> MachineResource {
        let (state_str, phase, pid) = match state {
            ServiceState::Pending => ("pending".into(), ResourcePhase::Pending, 0u32),
            ServiceState::Disabled => ("disabled".into(), ResourcePhase::Stopped, 0),
            ServiceState::Running { pid } => ("running".into(), ResourcePhase::Running, *pid),
            ServiceState::Restarting { attempt, .. } => (
                format!("restarting(attempt={attempt})"),
                ResourcePhase::Reconciling,
                0,
            ),
            ServiceState::Stopped { exit_code } => (
                format!("stopped(code={exit_code:?})"),
                ResourcePhase::Stopped,
                0,
            ),
            ServiceState::Failed { reason } => {
                (format!("failed: {reason}"), ResourcePhase::Failed, 0)
            }
        };

        let details = serde_json::json!({
            "name": entry.name,
            "state": state_str,
            "pid": pid,
            "restart_count": restart_count,
            "health": "unknown"
        });

        MachineResource::service(entry.name, phase, details)
            .with_controller_owner("ServiceController")
            .with_spec(service_spec(entry))
            .with_dependencies(service_dependencies(entry))
    }
}

fn is_tls_hot_reload_service(name: &str) -> bool {
    matches!(name, "katana-api" | "katana-trustd")
}

pub(super) fn restart_backoff(attempt: u32) -> Duration {
    let secs = 1u64.checked_shl(attempt.min(4)).unwrap_or(30).min(30);
    Duration::from_secs(secs)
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

fn service_dependencies(entry: ServiceEntry) -> Vec<ResourceDependency> {
    let mut deps = entry
        .depends_on
        .iter()
        .map(|service| {
            resources::dependency(ResourceKind::Service, *service, ResourcePhase::Running)
        })
        .collect::<Vec<_>>();

    for dep in entry.network_deps {
        match dep {
            NetworkDep::LinkUp => deps.push(resources::dependency(
                ResourceKind::RuntimeStatus,
                "network-link",
                ResourcePhase::Running,
            )),
            NetworkDep::AddressAssigned => deps.push(resources::dependency(
                ResourceKind::NetworkAddress,
                "primary",
                ResourcePhase::Running,
            )),
            NetworkDep::Connected => deps.push(resources::dependency(
                ResourceKind::RuntimeStatus,
                "connectivity",
                ResourcePhase::Running,
            )),
        }
    }

    deps
}

fn attach_output_pipes(service: &'static str, child: &mut Child) {
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    tokio::spawn(async move {
        let log = crate::log_rotate::ServiceLog::new(service);
        let mut stdout = stdout.map(|pipe| tokio::io::BufReader::new(pipe).lines());
        let mut stderr = stderr.map(|pipe| tokio::io::BufReader::new(pipe).lines());
        while stdout.is_some() || stderr.is_some() {
            tokio::select! {
                line = async { stdout.as_mut()?.next_line().await.ok().flatten() }, if stdout.is_some() => {
                    match line {
                        Some(line) => {
                            info!(service, "{}", line);
                            log.append(&line, "info").await;
                        }
                        None => stdout = None,
                    }
                }
                line = async { stderr.as_mut()?.next_line().await.ok().flatten() }, if stderr.is_some() => {
                    match line {
                        Some(line) => {
                            let level = log_service_stderr(service, &line);
                            log.append(&line, level).await;
                        }
                        None => stderr = None,
                    }
                }
            }
        }
    });
}

fn log_service_stderr(service: &'static str, line: &str) -> &'static str {
    let lowercase = line.to_ascii_lowercase();
    if lowercase.contains("level=info")
        || lowercase.contains("\"level\":\"info\"")
        || lowercase.contains("level=debug")
        || lowercase.contains("\"level\":\"debug\"")
    {
        info!(service, "{}", line);
        "info"
    } else if lowercase.contains("level=error")
        || lowercase.contains("\"level\":\"error\"")
        || lowercase.contains("level=fatal")
        || lowercase.contains("\"level\":\"fatal\"")
    {
        error!(service, "{}", line);
        "error"
    } else {
        warn!(service, "{}", line);
        "warn"
    }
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
        Some(HealthCheckKind::Paths { paths }) => {
            serde_json::json!({ "kind": "paths", "paths": paths })
        }
        None => serde_json::json!({ "kind": "none" }),
    }
}

fn render_ntpd_config(
    time: &katana_common::machine_config::TimeSpec,
) -> std::io::Result<Option<String>> {
    if time.disabled || time.servers.is_empty() {
        return Ok(None);
    }
    let mut config = String::from(
        "port 0\ncmdport 0\nbindcmdaddress /\npidfile /run/katana/ntpd.pid\nmakestep 1 3\n",
    );
    for server in &time.servers {
        // Keep each configured hostname/IP confined to one directive.
        if server.is_empty()
            || !server.bytes().all(|byte| {
                byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b':' | b'%' | b'_')
            })
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "invalid NTP server hostname or address",
            ));
        }
        config.push_str(&format!("server {server} iburst\n"));
    }
    Ok(Some(config))
}

async fn ensure_containerd_config() -> std::io::Result<()> {
    const CONFIG_PATH: &str = "/etc/containerd/config.toml";

    if tokio::fs::try_exists(CONFIG_PATH).await? {
        return Ok(());
    }

    tokio::fs::create_dir_all("/etc/containerd").await?;
    tokio::fs::write(CONFIG_PATH, CONTAINERD_CONFIG).await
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

[timeouts]
  "io.containerd.timeout.shim.load" = "60s"

[plugins."io.containerd.grpc.v1.cri".containerd]
  snapshotter = "overlayfs"
  default_runtime_name = "kata"

[plugins."io.containerd.grpc.v1.cri".containerd.runtimes.kata]
  runtime_type = "io.containerd.kata.v2"

[plugins."io.containerd.grpc.v1.cri".containerd.runtimes.kata.options]
  ConfigPath = "/etc/kata-containers/runtime-rs/configuration.toml"
"#;

#[cfg(test)]
mod tests;
