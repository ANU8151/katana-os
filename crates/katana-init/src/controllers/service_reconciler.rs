use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use nix::sys::wait::{waitpid, WaitPidFlag, WaitStatus};
use nix::unistd::Pid;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use tokio::process::Child;
use tokio::sync::{broadcast, mpsc};
use tracing::{info, warn};

use crate::controllers::machine_resource_controllers::reconcile_typed_resources;
use crate::controllers::service_controller::{
    ControlDecision, ServiceController, ServiceControllerRunner, ServiceInstance,
    ServiceQueuedAction, ServiceSignal, ServiceStateTransition,
};
use crate::event_log::{EventKind, ServiceHistoryEvent};
use crate::health::HealthCheckKind;
use crate::reaper;
use crate::registry::Registry;
use crate::services::{RestartPolicy, ServiceEntry, ServiceEvent, ServiceState};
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

fn apply_control_decision(
    svc: &mut ServiceInstance,
    decision: ControlDecision,
    service_name: &str,
    message: &'static str,
) {
    let ControlDecision::Transition {
        next_state,
        signal,
        abort_health,
    } = decision
    else {
        return;
    };

    let pid = match svc.state {
        ServiceState::Running { pid } => Some(pid),
        _ => None,
    };
    svc.state = next_state;
    if abort_health {
        ServiceControllerRunner::abort_health(&mut svc.runtime);
    }

    if let (Some(ServiceSignal::Terminate), Some(pid)) = (signal, pid) {
        info!(service = service_name, pid, "{message}");
        let _ = ServiceControllerRunner::send_signal(pid, ServiceSignal::Terminate);
    } else {
        info!(service = service_name, "{message}");
    }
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

struct NetworkPkiPromotionController {
    last_network_ip: String,
    dev_mode: bool,
}

impl NetworkPkiPromotionController {
    fn new(dev_mode: bool) -> Self {
        Self {
            last_network_ip: String::new(),
            dev_mode,
        }
    }

    async fn reconcile(&mut self, registry: &Registry) {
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
            "NetworkPkiPromotionController: dynamic network address detected — refreshing PKI and promoting control plane"
        );

        if self.dev_mode {
            return;
        }

        match pki::refresh().await {
            Ok(()) => {
                if let Err(error) = std::fs::write(
                    "/run/katana/tls-reload",
                    format!("{}\n", chrono::Utc::now().to_rfc3339()),
                ) {
                    warn!(%error, "NetworkPkiPromotionController: failed to write TLS reload marker");
                }
                let _ = std::fs::remove_file("/run/katana/network-degraded");
                registry.notify();
                info!("NetworkPkiPromotionController: PKI refreshed; trustd/api will hot-reload TLS in memory");
            }
            Err(error) => {
                runfs::write_secure("network-degraded", "1");
                warn!(%error, "NetworkPkiPromotionController: PKI refresh after network recovery failed");
            }
        }
    }

    fn spawn(dev_mode: bool, registry: Arc<Registry>) {
        tokio::spawn(async move {
            let mut controller = Self::new(dev_mode);
            let mut gen_rx = registry.health_gen.subscribe();
            let mut ticker = tokio::time::interval(Duration::from_secs(1));
            loop {
                tokio::select! {
                    _ = gen_rx.changed() => {}
                    _ = ticker.tick() => {}
                }
                controller.reconcile(registry.as_ref()).await;
            }
        });
    }
}

struct ControlSocketController;

enum ServiceControlCommand {
    Restart(String),
    Stop(String),
    Start(String),
}

enum Pid1ControllerEvent {
    RegistryChanged,
    ServiceLifecycleTick,
    OrphanReapTick,
    ServiceQueueAction(ServiceQueuedAction),
    Control(ServiceControlCommand),
}

struct Pid1FacadeControllerRuntime;

impl Pid1FacadeControllerRuntime {
    fn spawn(
        registry: Arc<Registry>,
        service_queue_rx: Option<mpsc::Receiver<ServiceQueuedAction>>,
    ) -> mpsc::Receiver<Pid1ControllerEvent> {
        let (tx, rx) = mpsc::channel(256);
        RegistryWatchController::spawn(Arc::clone(&registry), tx.clone());
        ServiceLifecycleController::spawn(tx.clone());
        OrphanReaperController::spawn(tx.clone());
        if let Some(service_queue_rx) = service_queue_rx {
            ServiceQueueController::spawn(service_queue_rx, tx.clone());
        } else {
            warn!(
                "ServiceQueueController: queue receiver unavailable; service starts will not run"
            );
        }
        ControlSocketController::spawn(tx);
        rx
    }
}

struct RegistryWatchController;

impl RegistryWatchController {
    fn spawn(registry: Arc<Registry>, tx: mpsc::Sender<Pid1ControllerEvent>) {
        tokio::spawn(async move {
            let mut gen_rx = registry.health_gen.subscribe();
            while gen_rx.changed().await.is_ok() {
                if tx.send(Pid1ControllerEvent::RegistryChanged).await.is_err() {
                    return;
                }
            }
        });
    }
}

struct ServiceLifecycleController;

impl ServiceLifecycleController {
    fn spawn(tx: mpsc::Sender<Pid1ControllerEvent>) {
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(Duration::from_secs(1));
            ticker.tick().await;
            loop {
                ticker.tick().await;
                if tx
                    .send(Pid1ControllerEvent::ServiceLifecycleTick)
                    .await
                    .is_err()
                {
                    return;
                }
            }
        });
    }
}

struct ServiceQueueController;

impl ServiceQueueController {
    fn spawn(mut rx: mpsc::Receiver<ServiceQueuedAction>, tx: mpsc::Sender<Pid1ControllerEvent>) {
        tokio::spawn(async move {
            while let Some(action) = rx.recv().await {
                if tx
                    .send(Pid1ControllerEvent::ServiceQueueAction(action))
                    .await
                    .is_err()
                {
                    return;
                }
            }
        });
    }
}

impl ControlSocketController {
    fn spawn(tx: mpsc::Sender<Pid1ControllerEvent>) {
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(Duration::from_millis(250));
            ticker.tick().await;
            loop {
                ticker.tick().await;
                for command in Self::read_commands() {
                    if tx
                        .send(Pid1ControllerEvent::Control(command))
                        .await
                        .is_err()
                    {
                        return;
                    }
                }
            }
        });
    }

    fn request_restart(
        runner: &mut ServiceControllerRunner,
        name: &str,
    ) -> Option<ServiceStateTransition> {
        Self::apply_request(
            runner,
            name,
            ServiceController::restart_request,
            "restart requested via control socket",
            "request_restart",
        )
    }

    fn request_stop(
        runner: &mut ServiceControllerRunner,
        name: &str,
    ) -> Option<ServiceStateTransition> {
        Self::apply_request(
            runner,
            name,
            ServiceController::stop_request,
            "stop requested via control socket",
            "request_stop",
        )
    }

    fn request_start(
        runner: &mut ServiceControllerRunner,
        name: &str,
    ) -> Option<ServiceStateTransition> {
        Self::apply_request(
            runner,
            name,
            |state| ServiceController::start_request(state, Utc::now()),
            "start requested via control socket",
            "request_start",
        )
    }

    fn apply(
        runner: &mut ServiceControllerRunner,
        command: ServiceControlCommand,
    ) -> Option<ServiceStateTransition> {
        match command {
            ServiceControlCommand::Restart(name) => Self::request_restart(runner, &name),
            ServiceControlCommand::Stop(name) => Self::request_stop(runner, &name),
            ServiceControlCommand::Start(name) => Self::request_start(runner, &name),
        }
    }

    fn read_commands() -> Vec<ServiceControlCommand> {
        let ctl_dir = std::path::Path::new("/run/katana/service-ctl");
        if !ctl_dir.exists() {
            return Vec::new();
        }

        let mut commands = Vec::new();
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
                let command = match *cmd_name {
                    "restart" => Some(ServiceControlCommand::Restart(service_name)),
                    "stop" => Some(ServiceControlCommand::Stop(service_name)),
                    "start" => Some(ServiceControlCommand::Start(service_name)),
                    _ => None,
                };
                if let Some(command) = command {
                    commands.push(command);
                }
                let _ = std::fs::remove_file(entry.path());
            }
        }
        commands
    }

    fn apply_request(
        runner: &mut ServiceControllerRunner,
        name: &str,
        decision_fn: impl FnOnce(&ServiceState) -> ControlDecision + Copy,
        message: &'static str,
        missing_log: &'static str,
    ) -> Option<ServiceStateTransition> {
        for service in &mut runner.services {
            if service.entry.name != name {
                continue;
            }
            let old_state = service.state.clone();
            let decision = decision_fn(&old_state);
            apply_control_decision(service, decision, name, message);
            if service.state == old_state {
                return None;
            }
            return Some(ServiceStateTransition {
                name: service.entry.name,
                old_state,
                new_state: service.state.clone(),
            });
        }
        warn!(service = name, "{missing_log}: service not found");
        None
    }
}

struct ResourcePublisherController {
    store: crate::resources::ResourceStore,
}

impl ResourcePublisherController {
    fn new() -> Self {
        Self {
            store: crate::resources::ResourceStore::default(),
        }
    }

    fn spawn_typed_resource_controller_runtime(&self) {
        let store = self.store.clone();
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(5));
            interval.tick().await;
            loop {
                let resources = reconcile_typed_resources();
                store.upsert_many(resources).await;
                store.publish_snapshot().await;
                interval.tick().await;
            }
        });
    }

    fn publish_service_snapshot(&self, services: &[ServiceInstance]) {
        let mut resources = reconcile_typed_resources();
        let entries: Vec<serde_json::Value> = services
            .iter()
            .map(|service| {
                let details = service_status_entry(service);
                resources.push(ServiceController::resource(
                    service.entry,
                    &service.state,
                    service.restart_attempt,
                ));
                details
            })
            .collect();

        if let Ok(json) = serde_json::to_string(&entries) {
            let _ = std::fs::write("/run/katana/service-status.json", json);
        }
        let store = self.store.clone();
        tokio::spawn(async move {
            store.upsert_many(resources).await;
            store.publish_snapshot().await;
        });
    }
}

fn service_status_entry(service: &ServiceInstance) -> serde_json::Value {
    let (state, pid) = match &service.state {
        ServiceState::Pending => ("pending".to_string(), 0),
        ServiceState::Running { pid } => ("running".to_string(), *pid),
        ServiceState::Restarting { attempt, .. } => (format!("restarting(attempt={attempt})"), 0),
        ServiceState::Stopped { exit_code } => (format!("stopped(code={exit_code:?})"), 0),
        ServiceState::Failed { reason } => (format!("failed: {reason}"), 0),
    };

    serde_json::json!({
        "name": service.entry.name,
        "state": state,
        "pid": pid,
        "restart_count": service.restart_attempt,
    })
}

struct OrphanReaperController;

impl OrphanReaperController {
    fn spawn(tx: mpsc::Sender<Pid1ControllerEvent>) {
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(Duration::from_secs(1));
            ticker.tick().await;
            loop {
                ticker.tick().await;
                if tx.send(Pid1ControllerEvent::OrphanReapTick).await.is_err() {
                    return;
                }
            }
        });
    }

    /// Reap zombie processes that have been reparented to us (PID 1) but are
    /// **not** managed by the service runner.
    ///
    /// This must NEVER call `waitpid(-1)` — that would race with tokio's
    /// `Child::try_wait()` for managed services and leave them stuck in
    /// `Running` forever after the kernel hands the exit status to the orphan
    /// reaper instead of tokio.
    fn reap(runner: &ServiceControllerRunner) {
        let owned: std::collections::HashSet<i32> = runner
            .services
            .iter()
            .filter_map(|service| match service.state {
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

            let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
                continue;
            };
            let Some(after_comm) = stat.rsplit_once(')').map(|x| x.1) else {
                continue;
            };
            let mut fields = after_comm.split_whitespace();
            let state = fields.next();
            let ppid: Option<i32> = fields.next().and_then(|s| s.parse().ok());

            if state != Some("Z") || ppid != Some(self_pid) {
                continue;
            }

            match waitpid(Pid::from_raw(pid), Some(WaitPidFlag::WNOHANG)) {
                Ok(WaitStatus::StillAlive) => {}
                Ok(status) => {
                    warn!(pid, status = ?status, "reaped orphaned process");
                }
                Err(_) => {}
            }
        }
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
    event_tx: broadcast::Sender<ServiceEvent>,
    _event_rx: broadcast::Receiver<ServiceEvent>,
    controller_rx: mpsc::Receiver<Pid1ControllerEvent>,
    reaper_rx: reaper::Receiver,
    stop_requested: bool,
    registry: Arc<Registry>,
    service_runner: ServiceControllerRunner,
    resource_publisher: ResourcePublisherController,
    dev_mode: bool,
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
                    entry.health_check = Some(HealthCheckKind::UnixSocket {
                        path: "/run/katana/internal.sock",
                    });
                }
                ServiceInstance::new(entry)
            })
            .partition(|s| {
                !maintenance_mode
                    || matches!(
                        s.entry.name,
                        "katana-network" | "containerd" | "katana-trustd" | "katana-api"
                    )
            });

        let mut service_runner = ServiceControllerRunner::new(services, deferred);
        let service_queue_rx = service_runner.take_queue_receiver();

        Self {
            event_tx,
            _event_rx,
            controller_rx: Pid1FacadeControllerRuntime::spawn(
                Arc::clone(&registry),
                service_queue_rx,
            ),
            reaper_rx,
            stop_requested: false,
            registry,
            service_runner,
            resource_publisher: ResourcePublisherController::new(),
            dev_mode,
            extensions_loaded: false,
        }
    }

    /// Register extension services.
    ///
    /// **MUST be called at most once per process lifetime** — the strings
    /// loaded from each YAML file are promoted to `'static` to fit the
    /// `ServiceEntry` definition, so repeated calls are rejected and logged.
    pub fn add_extension_services(&mut self, specs: Vec<ExtensionServiceSpec>) {
        if self.extensions_loaded {
            warn!(
                "ServiceReconciler::add_extension_services called twice — \
                    extension entries leak strings to satisfy the &'static \
                    bound on ServiceEntry; ignoring duplicate registration"
            );
            return;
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
            self.service_runner
                .services
                .push(ServiceInstance::new(entry));
            info!(name, bin_path = bin, "extension service registered");
        }
    }

    pub fn adopt_running_child(&mut self, name: &str, child: Child) {
        for idx in 0..self.service_runner.services.len() {
            if self.service_runner.services[idx].entry.name != name {
                continue;
            }

            let old = self.service_runner.services[idx].state.clone();
            let pid = ServiceControllerRunner::adopt_child(
                &mut self.service_runner.services[idx].runtime,
                child,
            );
            self.service_runner.services[idx].state = ServiceState::Running { pid };
            self.service_runner.services[idx].restart_attempt = 0;
            self.service_runner.services[idx]
                .event_log
                .push(ServiceHistoryEvent::new(EventKind::Started));
            self.emit_event(
                self.service_runner.services[idx].entry.name,
                old,
                self.service_runner.services[idx].state.clone(),
            );
            info!(service = name, pid, "adopted already-running service");
            self.ensure_health_watcher(idx);
            return;
        }

        warn!(service = name, "adopt_running_child: service not found");
    }

    #[allow(dead_code)]
    pub fn event_sender(&self) -> broadcast::Sender<ServiceEvent> {
        self.event_tx.clone()
    }

    /// Launch every currently-ready service, then enter the reactive reconcile loop.
    pub async fn run(&mut self) -> anyhow::Result<()> {
        self.resource_publisher
            .spawn_typed_resource_controller_runtime();
        NetworkPkiPromotionController::spawn(self.dev_mode, Arc::clone(&self.registry));
        info!("ServiceReconciler: initial concurrent ready-set launch");
        self.spawn_ready_pending().await;
        info!(
            count = self.service_runner.services.len(),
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

    pub fn sigterm_all(&mut self) {
        for svc in &mut self.service_runner.services {
            if let ServiceState::Running { pid } = svc.state {
                info!(service = svc.entry.name, pid, "sending SIGTERM");
                let _ = ServiceControllerRunner::send_signal(pid, ServiceSignal::Terminate);
            }
            // Stop probing health endpoints during shutdown — services are
            // about to disappear and we don't want their last few cycles
            // overwriting the registry with stale "unhealthy" entries.
            ServiceControllerRunner::abort_health(&mut svc.runtime);
        }
    }

    pub fn sigkill_all(&mut self) {
        for svc in &mut self.service_runner.services {
            if let ServiceState::Running { pid } = svc.state {
                warn!(service = svc.entry.name, pid, "sending SIGKILL");
                let _ = ServiceControllerRunner::send_signal(pid, ServiceSignal::Kill);
            }
            ServiceControllerRunner::abort_health(&mut svc.runtime);
        }
    }

    pub fn all_stopped(&self) -> bool {
        self.service_runner.all_stopped()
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
        self.service_runner
            .enqueue_ready_pending(Arc::clone(&self.registry))
            .await;
    }

    /// Start a health-watcher for service `i` if one isn't already running.
    /// The handle is stored in the controller-owned runtime and aborted when
    /// the service permanently stops. Idempotent across restarts: a single
    /// watcher outlives child process restarts because it polls the network
    /// endpoint, not the PID.
    fn ensure_health_watcher(&mut self, i: usize) {
        self.service_runner
            .ensure_health_watcher_for(i, Arc::clone(&self.registry));
    }

    // ── Reconcile loop ────────────────────────────────────────────────────────

    /// The main event-driven loop.
    ///
    /// Wakes from the PID1 facade controller runtime. Individual controller
    /// tasks own registry watches, lifecycle ticks, orphan-reap ticks, and
    /// control socket polling; this loop consumes their typed events and applies
    /// the service-controller runner decisions.
    async fn reconcile_loop(&mut self) {
        while let Some(event) = self.controller_rx.recv().await {
            if self.stop_requested {
                info!("ServiceReconciler: stop requested — exiting reconcile loop");
                break;
            }

            self.handle_controller_event(event).await;
        }
    }

    async fn handle_controller_event(&mut self, event: Pid1ControllerEvent) {
        match event {
            Pid1ControllerEvent::ServiceQueueAction(action) => {
                self.apply_service_queue_action(action).await;
            }
            Pid1ControllerEvent::Control(command) => {
                self.apply_control_command(command);
                self.reconcile_services().await;
            }
            Pid1ControllerEvent::OrphanReapTick => {
                self.reaper_rx.try_recv();
                self.check_children();
                OrphanReaperController::reap(&self.service_runner);
            }
            Pid1ControllerEvent::RegistryChanged | Pid1ControllerEvent::ServiceLifecycleTick => {
                self.reconcile_services().await;
            }
        }
    }

    async fn reconcile_services(&mut self) {
        self.reaper_rx.try_recv();
        self.check_children();
        OrphanReaperController::reap(&self.service_runner);
        self.check_maintenance_exit().await;
        self.spawn_ready_pending().await;
        self.check_dep_violations().await;
        self.handle_restarts().await;
    }

    /// Detect when a RUNNING service has lost a dependency and transition it back
    /// to `Restarting`.  This is the key mechanism for graceful dep-violation recovery.
    ///
    /// Examples that trigger this:
    ///   - `katana-api` running, then `katana-trustd` health check starts failing.
    ///   - A service with `NetworkDep::AddressAssigned` running when katana-network
    ///     removes the DHCP readiness marker.
    async fn check_dep_violations(&mut self) {
        for transition in self
            .service_runner
            .check_dependency_violations(Arc::clone(&self.registry))
            .await
        {
            self.emit_transition(transition);
        }
    }

    /// If maintenance mode was exited (flag file removed), activate deferred services.
    async fn check_maintenance_exit(&mut self) {
        self.service_runner
            .activate_deferred_if_ready(Arc::clone(&self.registry));
    }

    async fn handle_restarts(&mut self) {
        self.service_runner
            .handle_restarts(Arc::clone(&self.registry))
            .await;
    }

    async fn apply_service_queue_action(&mut self, action: ServiceQueuedAction) {
        if let Some(transition) = self
            .service_runner
            .handle_queued_action(action, Arc::clone(&self.registry))
            .await
        {
            self.emit_transition(transition);
        }
    }

    fn check_children(&mut self) {
        for transition in self.service_runner.check_children(self.stop_requested) {
            self.emit_transition(transition);
        }
    }

    fn emit_transition(&self, transition: ServiceStateTransition) {
        self.emit_event(transition.name, transition.old_state, transition.new_state);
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
        self.resource_publisher
            .publish_service_snapshot(&self.service_runner.services);
    }

    fn apply_control_command(&mut self, command: ServiceControlCommand) {
        if let Some(transition) = ControlSocketController::apply(&mut self.service_runner, command)
        {
            self.emit_transition(transition);
        }
    }
}

pub(super) fn machine_config_resource() -> crate::resources::MachineResource {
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

pub(super) fn boot_meta_resource() -> Option<crate::resources::MachineResource> {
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

pub(super) fn boot_measurement_resource() -> crate::resources::MachineResource {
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
    let factory_lock_digests = config
        .as_ref()
        .and_then(|loaded| loaded.config.machine.factory.lock.as_ref())
        .map(|lock| {
            let mut digests = serde_json::Map::new();
            if let Some(digest) = lock.boot_assets_digest.as_ref() {
                digests.insert("boot_assets_manifest".into(), serde_json::json!(digest));
            }
            if let Some(digest) = lock.installer_manifest_digest.as_ref() {
                digests.insert("installer_manifest".into(), serde_json::json!(digest));
            }
            if let Some(digest) = lock.extension_catalog_digest.as_ref() {
                digests.insert("extension_catalog".into(), serde_json::json!(digest));
            }
            for (name, artifact) in &lock.artifacts {
                if let Some(digest) = artifact.digest.as_ref() {
                    digests.insert(format!("artifact:{name}"), serde_json::json!(digest));
                }
            }
            serde_json::Value::Object(digests)
        });
    let complete = rootfs_sha256
        .as_deref()
        .is_some_and(|value| !value.starts_with("computed-"))
        && verity_root_hash
            .as_deref()
            .is_some_and(|value| !value.starts_with("computed-"));
    let tpm_pcrs = read_tpm_pcrs();
    let tpm_eventlog_path = ["/sys/kernel/security/tpm0/binary_bios_measurements"]
        .into_iter()
        .find(|path| std::path::Path::new(path).exists())
        .map(str::to_string);
    let tpm_eventlog_sha256 = tpm_eventlog_path.as_deref().and_then(read_file_sha256sum);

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
            "factory_lock_digests": factory_lock_digests,
            "rootfs_sha256": rootfs_sha256,
            "verity_root_hash": verity_root_hash,
            "tpm_eventlog_path": tpm_eventlog_path,
            "tpm_eventlog_sha256": tpm_eventlog_sha256,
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

fn read_file_sha256sum(path: &str) -> Option<String> {
    let bytes = std::fs::read(path).ok()?;
    let digest = Sha256::digest(bytes);
    Some(format!("{digest:x}"))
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

pub(super) fn network_address_resource() -> crate::resources::MachineResource {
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

pub(super) fn network_link_resource() -> crate::resources::MachineResource {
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

pub(super) fn network_lease_resource() -> crate::resources::MachineResource {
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

pub(super) fn connectivity_resource() -> crate::resources::MachineResource {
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

pub(super) fn state_disk_resource() -> crate::resources::MachineResource {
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

pub(super) fn pki_identity_resource() -> crate::resources::MachineResource {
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

pub(super) fn factory_artifact_resource() -> crate::resources::MachineResource {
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

pub(super) fn upgrade_health_policy_resource() -> crate::resources::MachineResource {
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

pub(super) fn runtime_class_resource() -> crate::resources::MachineResource {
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

pub(super) fn runtime_status_resource() -> crate::resources::MachineResource {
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
    fn service_snapshot_preserves_dashboard_status_contract() {
        let mut service = ServiceInstance::new(crate::services::SERVICE_TABLE[0]);
        service.state = ServiceState::Running { pid: 42 };

        assert_eq!(
            service_status_entry(&service),
            serde_json::json!({
                "name": service.entry.name,
                "state": "running",
                "pid": 42,
                "restart_count": 0,
            })
        );
    }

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
