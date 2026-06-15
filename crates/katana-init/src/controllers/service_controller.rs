//! ServiceController decision layer.
//!
//! The current PID1 still stores process state in `ServiceReconciler`, but the
//! restart/backoff policy and service process construction are centralized here
//! so the next step can move process supervision behind a real typed reconcile
//! queue without changing service semantics.

use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use tokio::io::AsyncBufReadExt;
use tokio::process::{Child, Command};
use tokio::task::JoinHandle;
use tracing::{error, info, warn};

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

#[derive(Debug, Default)]
pub(super) struct ServiceController;

#[derive(Debug, Default)]
pub(super) struct ServiceControllerRunner;

impl ServiceControllerRunner {
    pub(super) fn reconcile(&self, request: ReconcileRequest) -> ReconcileAction {
        ServiceController::reconcile_action(&request.state, request.deps_healthy, request.now)
    }

    pub(super) fn spawn_plan(&self, entry: ServiceEntry) -> ServiceSpawnPlan {
        ServiceController::spawn_plan(entry)
    }

    pub(super) fn health_watch_plan(&self, entry: ServiceEntry) -> Option<HealthWatchPlan> {
        ServiceController::health_watch_plan(entry)
    }

    pub(super) fn spawn_process(&self, plan: ServiceSpawnPlan) -> std::io::Result<SpawnedService> {
        info!(
            service = plan.name,
            bin_path = plan.bin_path,
            "spawning service process"
        );

        let mut child = Command::new(plan.bin_path)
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

    pub(super) fn spawn_health_watcher(
        &self,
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
                        info!(service = plan.name, "health check OK");
                    } else {
                        warn!(service = plan.name, "health check FAILED");
                    }
                    registry.notify();
                }
            }
        })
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
            ServiceState::Stopped { .. } | ServiceState::Failed { .. }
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
    if let Some(stdout) = child.stdout.take() {
        tokio::spawn(async move {
            let mut lines = tokio::io::BufReader::new(stdout).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                info!(service, "{}", line);
            }
        });
    }

    if let Some(stderr) = child.stderr.take() {
        tokio::spawn(async move {
            let mut lines = tokio::io::BufReader::new(stderr).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                log_service_stderr(service, &line);
            }
        });
    }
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
